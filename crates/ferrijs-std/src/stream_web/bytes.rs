//! `ReadableByteStreamController`: streams of bytes, whose readers may bring
//! the memory that is read into.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use rquickjs::{Result, qjs};

use super::queue::borrowed;
use super::react::{Settled, Step, later, react};
use super::readable::{self, CLOSE_REQUESTED, DISTURBED, Status};
use super::reader::{self, Reads, Request};
use super::tee::{self, READING, Teed};
use super::views::{self, Class, UINT8, View};
use super::{Defined, ILLEGAL, P, Stream, W, method};
use crate::utils::kept::{Held, Slot};
use crate::utils::raw::{Own, Ref};

/// Bytes that wait to be read.
struct Piece {
  buffer: qjs::JSValue,
  offset: usize,
  length: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum For {
  Default,
  Byob,
  /// Who asked has let go of the stream.
  Nobody,
}

/// Memory that waits to be filled.
#[derive(Clone, Copy)]
struct Wanted {
  buffer: qjs::JSValue,
  /// The length of all of the buffer.
  whole: usize,
  offset: usize,
  length: usize,
  filled: usize,
  least: usize,
  element: usize,
  class: Class,
  reader: For,
}

#[derive(Default)]
pub(super) struct Bytes {
  pub auto: Cell<usize>,
  pub total: Cell<usize>,
  pieces: RefCell<VecDeque<Piece>>,
  wanted: RefCell<VecDeque<Wanted>>,
  request: Slot,
}

impl Bytes {
  pub fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    self.pieces.borrow().iter().for_each(|piece| visit(piece.buffer));
    self.wanted.borrow().iter().for_each(|wanted| visit(wanted.buffer));
    visit(self.request.raw());
  }

  /// Let go of the bytes and of the memory that waits for more.
  pub fn clear(&self, w: W<'_, '_>) {
    let pieces = std::mem::take(&mut *self.pieces.borrow_mut());
    self.total.set(0);
    for piece in pieces {
      drop(w.engine().plain(piece.buffer));
    }
    invalidate(w, self);
    let wanted = std::mem::take(&mut *self.wanted.borrow_mut());
    for one in wanted {
      drop(w.engine().plain(one.buffer));
    }
  }

  fn first(&self) -> Option<Wanted> {
    self.wanted.borrow().front().copied()
  }

  pub fn is_wanted(&self) -> bool {
    !self.wanted.borrow().is_empty()
  }

  /// Take the first; its buffer is the caller's from then on.
  fn shift(&self) -> Option<Wanted> {
    self.wanted.borrow_mut().pop_front()
  }

  /// Put another buffer in the place of the first's.
  fn replace_first(&self, w: W<'_, '_>, buffer: Own<'_>) {
    let old = match self.wanted.borrow_mut().front_mut() {
      Some(first) => std::mem::replace(&mut first.buffer, buffer.into_raw()),
      None => buffer.into_raw(),
    };
    drop(w.engine().plain(old));
  }

  fn push(&self, buffer: Own<'_>, offset: usize, length: usize) {
    self.total.set(self.total.get() + length);
    self.pieces.borrow_mut().push_back(Piece {
      buffer: buffer.into_raw(),
      offset,
      length,
    });
  }
}

/// `ReadableStreamBYOBRequest`: a view on the memory that is wanted.
pub(super) struct ByobRequest {
  stream: Slot,
  view: Slot,
}

impl Held for ByobRequest {
  const NAME: &'static std::ffi::CStr = c"ReadableStreamBYOBRequest";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    visit(self.stream.raw());
    visit(self.view.raw());
  }
}

/// `InvalidateBYOBRequest`
fn invalidate(w: W<'_, '_>, bytes: &Bytes) {
  if let Some(request) = w.s.byob_requests.of(bytes.request.take(w.engine())) {
    request.stream.clear(w.engine());
    request.view.put(w.engine().null());
  }
}

/// The request a source fills, `null` when no memory waits.
pub(super) fn byob_request<'a>(w: W<'a, '_>, stream: &Stream<'_>) -> Result<Own<'a>> {
  let bytes = &stream.bytes;
  if bytes.request.is_empty() {
    let Some(first) = bytes.first() else {
      return Ok(w.engine().null());
    };
    let view = views::bytes_of(
      w,
      borrowed(w, first.buffer),
      first.offset + first.filled,
      first.length - first.filled,
    )?;
    let request = ByobRequest {
      stream: Slot::default(),
      view: Slot::default(),
    };
    request.stream.put(w.own(stream.object()));
    request.view.put(view);
    let made = w
      .s
      .byob_requests
      .make(w.engine(), w.prototype(P::ByobRequest), request)?;
    bytes.request.put(made.into_object());
  }
  Ok(bytes.request.get(w.engine()))
}

/// Memory for a read that brings none, where the source asked for that.
pub(super) fn allocate(w: W<'_, '_>, stream: &Stream<'_>) -> Result<()> {
  let length = stream.bytes.auto.get();
  if length == 0 {
    return Ok(());
  }
  let buffer = views::allocate(w, length)?;
  stream.bytes.wanted.borrow_mut().push_back(Wanted {
    buffer: buffer.into_raw(),
    whole: length,
    offset: 0,
    length,
    filled: 0,
    least: 1,
    element: 1,
    class: UINT8,
    reader: For::Default,
  });
  Ok(())
}

/// The reader is gone: what it wanted is nobody's, and only the first may be
/// being filled.
pub(super) fn released(stream: &Stream<'_>) {
  let w = stream.object().engine();
  let gone: Vec<Wanted> = {
    let mut wanted = stream.bytes.wanted.borrow_mut();
    if let Some(first) = wanted.front_mut() {
      first.reader = For::Nobody;
    }
    let from = wanted.len().min(1);
    wanted.drain(from..).collect()
  };
  for one in gone {
    drop(w.plain(one.buffer));
  }
}

/// `HandleQueueDrain`
fn drained(w: W<'_, '_>, stream: &Stream<'_>) -> Result<()> {
  if stream.bytes.total.get() == 0 && stream.flags.has(CLOSE_REQUESTED) {
    stream.forget_source(w);
    return readable::close(w, stream);
  }
  readable::pull_if_needed(w, stream)
}

pub(super) fn take_chunk<'a>(w: W<'a, '_>, stream: &Stream<'_>) -> Result<Own<'a>> {
  let piece = stream.bytes.pieces.borrow_mut().pop_front();
  let Some(piece) = piece else {
    return Ok(w.undefined());
  };
  let buffer = w.engine().plain(piece.buffer);
  stream.bytes.total.set(stream.bytes.total.get() - piece.length);
  drained(w, stream)?;
  views::bytes_of(w, buffer.by_ref(), piece.offset, piece.length)
}

/// `FillPullIntoDescriptorFromQueue`, for the first that waits or one that does
/// not wait yet. Whether it is ready to be given out.
fn fill_from_queue(w: W<'_, '_>, bytes: &Bytes, wanted: &mut Wanted) -> Result<bool> {
  let most = bytes.total.get().min(wanted.length - wanted.filled);
  let end = wanted.filled + most;
  let aligned = end - end % wanted.element;
  let ready = aligned >= wanted.least;
  let mut left = if ready { aligned - wanted.filled } else { most };
  while left > 0 {
    let Some((buffer, offset, length)) = bytes
      .pieces
      .borrow()
      .front()
      .map(|piece| (piece.buffer, piece.offset, piece.length))
    else {
      break;
    };
    let count = left.min(length);
    views::copy(
      w,
      (borrowed(w, wanted.buffer), wanted.offset + wanted.filled),
      (borrowed(w, buffer), offset),
      count,
    )?;
    if count == length {
      bytes.pieces.borrow_mut().pop_front();
      drop(w.engine().plain(buffer));
    } else if let Some(piece) = bytes.pieces.borrow_mut().front_mut() {
      piece.offset += count;
      piece.length -= count;
    }
    bytes.total.set(bytes.total.get() - count);
    wanted.filled += count;
    left -= count;
  }
  Ok(ready)
}

/// `ProcessPullIntoDescriptorsUsingQueue`: those that could be filled.
fn fill_wanted(w: W<'_, '_>, bytes: &Bytes) -> Result<Vec<Wanted>> {
  let mut ready = Vec::new();
  while bytes.total.get() > 0
    && let Some(mut first) = bytes.first()
  {
    let filled = fill_from_queue(w, bytes, &mut first)?;
    if let Some(place) = bytes.wanted.borrow_mut().front_mut() {
      place.filled = first.filled;
    }
    if filled && let Some(first) = bytes.shift() {
      ready.push(first);
    }
  }
  Ok(ready)
}

/// `ConvertPullIntoDescriptor`; the buffer is used up.
fn filled_view<'a>(w: W<'a, '_>, wanted: &Wanted) -> Result<Own<'a>> {
  let buffer = w.engine().plain(wanted.buffer);
  let buffer = views::transfer(w, buffer.by_ref())?;
  views::make(
    w,
    wanted.class,
    buffer.by_ref(),
    wanted.offset,
    wanted.filled,
    wanted.element,
  )
}

/// `CommitPullIntoDescriptor`
fn commit(w: W<'_, '_>, stream: &Stream<'_>, wanted: &Wanted) -> Result<()> {
  let view = filled_view(w, wanted)?;
  let Some(request) = w.reader_of(stream).and_then(|reader| reader.next_request()) else {
    return Ok(());
  };
  if stream.status.get() == Status::Closed {
    request.close(w, (wanted.reader == For::Byob).then_some(view))
  } else {
    request.chunk(w, view)
  }
}

/// `EnqueueClonedChunkToQueue`
fn push_copy(w: W<'_, '_>, stream: &Stream<'_>, buffer: Ref<'_, '_>, offset: usize, length: usize) -> Result<()> {
  let copied = views::allocate(w, length)
    .and_then(|copy| views::copy(w, (copy.by_ref(), 0), (buffer, offset), length).map(|()| copy));
  match copied {
    Ok(copy) => {
      stream.bytes.push(copy, 0, length);
      Ok(())
    },
    Err(error) => {
      let error = w.caught(error)?;
      readable::fail(w, stream, error.by_ref())?;
      Err(w.throw(error.by_ref()))
    },
  }
}

/// `EnqueueDetachedPullIntoToQueue`: what was filled for a reader that is gone.
fn requeue_first(w: W<'_, '_>, stream: &Stream<'_>) -> Result<()> {
  let Some(first) = stream.bytes.shift() else {
    return Ok(());
  };
  let buffer = w.engine().plain(first.buffer);
  if first.filled > 0 {
    push_copy(w, stream, buffer.by_ref(), first.offset, first.filled)?;
  }
  Ok(())
}

/// `ReadableByteStreamControllerEnqueue`, of a stream that is open.
pub(super) fn enqueue(w: W<'_, '_>, stream: &Stream<'_>, view: &View<'_>) -> Result<()> {
  if !stream.is_open() {
    return Ok(());
  }
  if views::is_detached(w, view.buffer.by_ref())? {
    return Err(w.invalid_state("Viewed ArrayBuffer is detached"));
  }
  let buffer = views::transfer(w, view.buffer.by_ref())?;
  let bytes = &stream.bytes;
  if let Some(first) = bytes.first() {
    let waiting = borrowed(w, first.buffer).to_own();
    if views::is_detached(w, waiting.by_ref())? {
      return Err(w.invalid_state("Destination ArrayBuffer is detached"));
    }
    invalidate(w, bytes);
    bytes.replace_first(w, views::transfer(w, waiting.by_ref())?);
    if first.reader == For::Nobody {
      requeue_first(w, stream)?;
    }
  }
  give(w, stream, buffer, view.offset, view.length)
}

/// Bytes that are the stream's own: to whoever reads, or to the queue.
pub(super) fn give(w: W<'_, '_>, stream: &Stream<'_>, buffer: Own<'_>, offset: usize, length: usize) -> Result<()> {
  let bytes = &stream.bytes;
  match w.reader_of(stream) {
    Some(reader) if !reader.byob => {
      // `ProcessReadRequestsUsingQueue`
      while bytes.total.get() > 0
        && let Some(request) = reader.next_request()
      {
        let chunk = take_chunk(w, stream)?;
        request.chunk(w, chunk)?;
      }
      if let Some(request) = reader.next_request() {
        if let Some(first) = bytes.shift() {
          drop(w.engine().plain(first.buffer));
        }
        let view = views::bytes_of(w, buffer.by_ref(), offset, length)?;
        request.chunk(w, view)?;
      } else {
        bytes.push(buffer, offset, length);
      }
    },
    Some(_) => {
      bytes.push(buffer, offset, length);
      for ready in fill_wanted(w, bytes)? {
        commit(w, stream, &ready)?;
      }
    },
    None => bytes.push(buffer, offset, length),
  }
  readable::pull_if_needed(w, stream)
}

/// `ReadableByteStreamControllerClose`
pub(super) fn request_close(w: W<'_, '_>, stream: &Stream<'_>) -> Result<()> {
  if !stream.is_open() {
    return Ok(());
  }
  if stream.bytes.total.get() > 0 {
    stream.flags.set(CLOSE_REQUESTED);
    return Ok(());
  }
  if let Some(first) = stream.bytes.first()
    && first.filled % first.element != 0
  {
    let error = w.state_error("Partial read")?;
    readable::fail(w, stream, error.by_ref())?;
    return Err(w.throw(error.by_ref()));
  }
  stream.forget_source(w);
  readable::close(w, stream)
}

/// `ReadableByteStreamControllerPullInto`
pub(super) fn read_into(
  w: W<'_, '_>,
  reader: &Reads<'_>,
  stream: &Stream<'_>,
  view: View<'_>,
  least: usize,
  request: Request,
) -> Result<()> {
  stream.flags.set(DISTURBED);
  if stream.status.get() == Status::Errored {
    return request.fail(w, stream.error.get(w.engine()).by_ref());
  }
  let whole = views::length_of(w, view.buffer.by_ref())?;
  let buffer = match views::transfer(w, view.buffer.by_ref()) {
    Ok(buffer) => buffer,
    Err(error) => return request.fail(w, w.caught(error)?.by_ref()),
  };
  if stream.status.get() == Status::Closed {
    let empty = views::make(w, view.class, buffer.by_ref(), view.offset, 0, view.element)?;
    return request.close(w, Some(empty));
  }
  let bytes = &stream.bytes;
  let mut wanted = Wanted {
    buffer: buffer.into_raw(),
    whole,
    offset: view.offset,
    length: view.length,
    filled: 0,
    least,
    element: view.element,
    class: view.class,
    reader: For::Byob,
  };
  if !bytes.is_wanted() && bytes.total.get() > 0 {
    if fill_from_queue(w, bytes, &mut wanted)? {
      let view = filled_view(w, &wanted)?;
      drained(w, stream)?;
      return request.chunk(w, view);
    }
    if stream.flags.has(CLOSE_REQUESTED) {
      drop(w.engine().plain(wanted.buffer));
      let error = w.state_error("ReadableStream closed")?;
      readable::fail(w, stream, error.by_ref())?;
      return request.fail(w, error.by_ref());
    }
  }
  let first = !bytes.is_wanted();
  bytes.wanted.borrow_mut().push_back(wanted);
  reader.add(request);
  if first {
    readable::pull_if_needed(w, stream)?;
  }
  Ok(())
}

/// `ReadableByteStreamControllerRespond`
pub(super) fn respond(w: W<'_, '_>, stream: &Stream<'_>, count: usize) -> Result<()> {
  let Some(first) = stream.bytes.first() else {
    return Ok(());
  };
  #[allow(clippy::cast_precision_loss)] // For the message.
  let given = || w.engine().number(count as f64);
  if stream.status.get() == Status::Closed {
    if count != 0 {
      return Err(w.invalid_value("TypeError", "bytesWritten", given().by_ref()));
    }
  } else if count == 0 {
    return Err(w.invalid_value("TypeError", "bytesWritten", given().by_ref()));
  } else if first.filled + count > first.length {
    return Err(w.invalid_value("RangeError", "bytesWritten", given().by_ref()));
  }
  let buffer = views::transfer(w, borrowed(w, first.buffer))?;
  stream.bytes.replace_first(w, buffer);
  respond_with(w, stream, count)
}

/// `RespondInternal`
fn respond_with(w: W<'_, '_>, stream: &Stream<'_>, count: usize) -> Result<()> {
  let bytes = &stream.bytes;
  invalidate(w, bytes);
  if stream.status.get() == Status::Closed {
    respond_closed(w, stream)?;
  } else {
    respond_readable(w, stream, count)?;
  }
  readable::pull_if_needed(w, stream)
}

fn respond_closed(w: W<'_, '_>, stream: &Stream<'_>) -> Result<()> {
  let bytes = &stream.bytes;
  if bytes.first().is_some_and(|first| first.reader == For::Nobody)
    && let Some(first) = bytes.shift()
  {
    drop(w.engine().plain(first.buffer));
  }
  if let Some(reader) = w.reader_of(stream).filter(|reader| reader.byob) {
    let ready: Vec<Wanted> = (0..reader.waiting()).map_while(|_| bytes.shift()).collect();
    for one in ready {
      commit(w, stream, &one)?;
    }
  }
  Ok(())
}

fn respond_readable(w: W<'_, '_>, stream: &Stream<'_>, count: usize) -> Result<()> {
  let bytes = &stream.bytes;
  let first = {
    let mut wanted = bytes.wanted.borrow_mut();
    let Some(first) = wanted.front_mut() else {
      return Ok(());
    };
    first.filled += count;
    *first
  };
  if first.reader == For::Nobody {
    requeue_first(w, stream)?;
  } else {
    if first.filled < first.least {
      return Ok(());
    }
    let Some(mut first) = bytes.shift() else {
      return Ok(());
    };
    // What does not make up an element is for the next read.
    let rest = first.filled % first.element;
    if rest > 0 {
      let end = first.offset + first.filled;
      push_copy(w, stream, borrowed(w, first.buffer), end - rest, rest)?;
    }
    first.filled -= rest;
    let ready = fill_wanted(w, bytes)?;
    commit(w, stream, &first)?;
    for one in ready {
      commit(w, stream, &one)?;
    }
    return Ok(());
  }
  for ready in fill_wanted(w, bytes)? {
    commit(w, stream, &ready)?;
  }
  Ok(())
}

/// `RespondWithNewView`
pub(super) fn respond_with_view(w: W<'_, '_>, stream: &Stream<'_>, value: Ref<'_, '_>) -> Result<()> {
  let view = views::wanted(w, value, "view")?;
  if views::is_detached(w, view.buffer.by_ref())? {
    return Err(w.invalid_state("Viewed ArrayBuffer is detached"));
  }
  let Some(first) = stream.bytes.first() else {
    return Ok(());
  };
  if stream.status.get() == Status::Closed {
    if view.length != 0 {
      return Err(w.invalid_state("View is not zero-length"));
    }
  } else if view.length == 0 {
    return Err(w.invalid_state("View is zero-length"));
  }
  if first.offset + first.filled != view.offset
    || first.whole != views::length_of(w, view.buffer.by_ref())?
    || first.filled + view.length > first.length
  {
    return Err(w.invalid_value("RangeError", "view", value));
  }
  let buffer = views::transfer(w, view.buffer.by_ref())?;
  stream.bytes.replace_first(w, buffer);
  respond_with(w, stream, view.length)
}

impl<'a> W<'a, '_> {
  fn this_byte_controller(self, this: Ref<'_, '_>) -> Result<Stream<'a>> {
    self.linked(
      &self.s.byte_controllers,
      &self.s.readables,
      this,
      "ReadableByteStreamController",
    )
  }

  /// The stream a request is for, while it is.
  fn requested_by(self, this: Ref<'_, '_>) -> Result<Stream<'a>> {
    let request = self
      .s
      .byob_requests
      .of(self.own(this))
      .ok_or_else(|| self.invalid_this("ReadableStreamBYOBRequest"))?;
    self
      .readable(request.stream.get(self.engine()).by_ref())
      .ok_or_else(|| self.invalid_state("This BYOB request has been invalidated"))
  }
}

pub(super) const CONTROLLER: Defined = Defined {
  name: "ReadableByteStreamController",
  length: 0,
  make: ILLEGAL,
  methods: &[
    (
      "close",
      0,
      method!(|call, w| {
        let stream = w.this_byte_controller(call.this_ref())?;
        if !stream.is_open() {
          return Err(w.invalid_state("Controller is already closed"));
        }
        request_close(w, &stream)?;
        Ok(w.undefined())
      }),
    ),
    (
      "enqueue",
      1,
      method!(|call, w| {
        let stream = w.this_byte_controller(call.this_ref())?;
        let view = views::wanted(w, call.arg_ref(0), "chunk")?;
        if view.length == 0 || views::length_of(w, view.buffer.by_ref())? == 0 {
          return Err(w.invalid_state("chunk ArrayBuffer is zero-length or detached"));
        }
        if !stream.is_open() {
          return Err(w.invalid_state("Controller is already closed"));
        }
        enqueue(w, &stream, &view)?;
        Ok(w.undefined())
      }),
    ),
    (
      "error",
      0,
      method!(|call, w| {
        let stream = w.this_byte_controller(call.this_ref())?;
        readable::fail(w, &stream, call.arg_ref(0))?;
        Ok(w.undefined())
      }),
    ),
  ],
  getters: &[
    (
      "byobRequest",
      method!(|call, w| byob_request(w, &w.this_byte_controller(call.this_ref())?)),
    ),
    (
      "desiredSize",
      method!(|call, w| {
        let stream = w.this_byte_controller(call.this_ref())?;
        Ok(readable::room(w, stream.room()))
      }),
    ),
  ],
};

pub(super) const REQUEST: Defined = Defined {
  name: "ReadableStreamBYOBRequest",
  length: 0,
  make: ILLEGAL,
  methods: &[
    (
      "respond",
      1,
      method!(|call, w| {
        let given = call.arg_ref(0);
        if call.count() == 0 {
          return Err(crate::node::check::missing(w.ctx, &["bytesWritten"]));
        }
        let count = views::whole(w, given, "bytesWritten")?;
        let stream = w.requested_by(call.this_ref())?;
        if let Some(first) = stream.bytes.first()
          && views::is_detached(w, borrowed(w, first.buffer))?
        {
          return Err(w.invalid_state("Viewed ArrayBuffer is detached"));
        }
        respond(w, &stream, count)?;
        Ok(w.undefined())
      }),
    ),
    (
      "respondWithNewView",
      1,
      method!(|call, w| {
        let given = call.arg_ref(0);
        views::wanted(w, given, "view")?;
        let stream = w.requested_by(call.this_ref())?;
        respond_with_view(w, &stream, given)?;
        Ok(w.undefined())
      }),
    ),
  ],
  getters: &[(
    "view",
    method!(|call, w| {
      let request = w
        .s
        .byob_requests
        .of(w.own(call.this_ref()))
        .ok_or_else(|| w.invalid_this("ReadableStreamBYOBRequest"))?;
      Ok(request.view.get(w.engine()))
    }),
  )],
};

// The tee of a stream of bytes. A branch whose reader brings memory has the
// stream read into that memory, so the tee changes the reader it uses.

/// Watch a reader for the failure of its stream.
pub(super) fn follow(w: W<'_, '_>, teed: &Teed<'_>, reader: &Reads<'_>) -> Result<()> {
  let on = w.engine().list(&[teed.object(), reader.object()])?;
  react(
    w,
    Ok(super::react::Answer::Value(reader.closed.get(w)?)),
    on.by_ref(),
    Step::TeeBytesFailed,
  )
}

pub(super) fn tee_failed(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let Err(reason) = settled else {
    return Ok(());
  };
  let (teed, reader) = (on.at(0)?, on.at(1)?);
  let Some(teed) = w.s.tees.of(w.own(teed.by_ref())) else {
    return Ok(());
  };
  if !teed.reader.get(w.engine()).by_ref().is_same(reader.by_ref()) {
    return Ok(());
  }
  teed.fail_both(w, reason.by_ref())
}

/// Read with the other kind of reader from here on.
fn change_reader<'a>(w: W<'a, '_>, teed: &Teed<'_>, stream: &Stream<'_>, byob: bool) -> Result<Option<Reads<'a>>> {
  let Some(reader) = w.s.readers.of(teed.reader.get(w.engine())) else {
    return Ok(None);
  };
  if reader.byob == byob {
    return Ok(Some(reader));
  }
  reader::release(w, &reader)?;
  let prototype = w.prototype(if byob { P::ByobReader } else { P::DefaultReader });
  let reader = reader::acquire(w, stream, byob, prototype)?;
  teed.reader.put(w.own(reader.object()));
  follow(w, teed, &reader)?;
  Ok(Some(reader))
}

pub(super) fn tee_pull(w: W<'_, '_>, teed: &Teed<'_>, second: bool) -> Result<()> {
  if teed.flags.has(READING) {
    teed.flags.set(tee::again(second));
    return Ok(());
  }
  teed.flags.set(READING);
  let (Some(stream), Some(branch)) = (w.readable(teed.stream.get(w.engine()).by_ref()), teed.branch(w, second)) else {
    return Ok(());
  };
  let request = byob_request(w, &branch)?;
  if let Some(request) = w.s.byob_requests.of(request) {
    let view = request.view.get(w.engine());
    if let Some(reader) = change_reader(w, teed, &stream, true)? {
      let view = views::wanted(w, view.by_ref(), "view")?;
      let on = w.own(teed.object()).into_raw();
      read_into(w, &reader, &stream, view, 1, Request::TeeInto(on, second))?;
    }
  } else if let Some(reader) = change_reader(w, teed, &stream, false)? {
    let on = w.own(teed.object()).into_raw();
    reader::read(w, &reader, &stream, Request::TeeBytes(on))?;
  }
  Ok(())
}

pub(super) fn tee_read(w: W<'_, '_>, on: Ref<'_, '_>, chunk: Own<'_>) -> Result<()> {
  later(w, on, Step::TeeBytes, Ok(chunk))
}

pub(super) fn tee_read_into(w: W<'_, '_>, on: Ref<'_, '_>, second: bool, chunk: Own<'_>) -> Result<()> {
  let step = if second { Step::TeeInto2 } else { Step::TeeInto1 };
  later(w, on, step, Ok(chunk))
}

/// Give a branch bytes that are its own.
fn give_branch(w: W<'_, '_>, branch: &Stream<'_>, chunk: Ref<'_, '_>) -> Result<()> {
  enqueue(w, branch, &views::wanted(w, chunk, "chunk")?)
}

/// A copy of a chunk; both branches fail where there can be none.
fn copy_or_fail<'a>(w: W<'a, '_>, teed: &Teed<'_>, chunk: Ref<'_, '_>) -> Result<Option<Own<'a>>> {
  match views::clone(w, chunk) {
    Ok(copy) => Ok(Some(copy)),
    Err(error) => {
      let error = w.caught(error)?;
      for second in [false, true] {
        if let Some(branch) = teed.branch(w, second) {
          readable::fail(w, &branch, error.by_ref())?;
        }
      }
      if let Some(stream) = w.readable(teed.stream.get(w.engine()).by_ref()) {
        let canceled = readable::cancel(w, &stream, error.by_ref())?;
        teed.canceled.keep(w, canceled.by_ref())?;
      }
      Ok(None)
    },
  }
}

fn read_on(w: W<'_, '_>, teed: &Teed<'_>) -> Result<()> {
  teed.flags.unset(READING);
  if teed.flags.has(tee::again(false)) {
    return tee_pull(w, teed, false);
  }
  if teed.flags.has(tee::again(true)) {
    return tee_pull(w, teed, true);
  }
  Ok(())
}

pub(super) fn tee_chunk(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let (Some(teed), Ok(chunk)) = (w.s.tees.of(w.own(on)), settled) else {
    return Ok(());
  };
  teed.flags.unset(tee::again(false) | tee::again(true));
  let (first, second) = (!teed.is_canceled(false), !teed.is_canceled(true));
  let copy = if first && second {
    match copy_or_fail(w, &teed, chunk.by_ref())? {
      Some(copy) => copy,
      None => return Ok(()),
    }
  } else {
    w.own(chunk.by_ref())
  };
  if first && let Some(branch) = teed.branch(w, false) {
    give_branch(w, &branch, chunk.by_ref())?;
  }
  if second && let Some(branch) = teed.branch(w, true) {
    give_branch(w, &branch, copy.by_ref())?;
  }
  read_on(w, &teed)
}

pub(super) fn tee_into_1(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  tee_into(w, on, false, settled)
}

pub(super) fn tee_into_2(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  tee_into(w, on, true, settled)
}

fn tee_into(w: W<'_, '_>, on: Ref<'_, '_>, second: bool, settled: Settled<'_>) -> Result<()> {
  let (Some(teed), Ok(chunk)) = (w.s.tees.of(w.own(on)), settled) else {
    return Ok(());
  };
  teed.flags.unset(tee::again(false) | tee::again(true));
  let (this, other) = (teed.branch(w, second), teed.branch(w, !second));
  let copy = if teed.is_canceled(!second) {
    None
  } else {
    match copy_or_fail(w, &teed, chunk.by_ref())? {
      Some(copy) => Some(copy),
      None => return Ok(()),
    }
  };
  if !teed.is_canceled(second)
    && let Some(this) = this
  {
    respond_with_view(w, &this, chunk.by_ref())?;
  }
  if let (Some(copy), Some(other)) = (copy, other) {
    give_branch(w, &other, copy.by_ref())?;
  }
  read_on(w, &teed)
}

pub(super) fn tee_over(w: W<'_, '_>, on: Ref<'_, '_>) -> Result<()> {
  let Some(teed) = w.s.tees.of(w.own(on)) else {
    return Ok(());
  };
  teed.flags.unset(READING);
  for second in [false, true] {
    if !teed.is_canceled(second)
      && let Some(branch) = teed.branch(w, second)
    {
      request_close(w, &branch)?;
    }
  }
  for second in [false, true] {
    if let Some(branch) = teed.branch(w, second)
      && branch.bytes.is_wanted()
    {
      respond(w, &branch, 0)?;
    }
  }
  teed.over(w)
}

pub(super) fn tee_into_over(w: W<'_, '_>, on: Ref<'_, '_>, second: bool, memory: Option<Own<'_>>) -> Result<()> {
  let Some(teed) = w.s.tees.of(w.own(on)) else {
    return Ok(());
  };
  teed.flags.unset(READING);
  let (this, other) = (teed.branch(w, second), teed.branch(w, !second));
  let (this, other) = (
    this.filter(|_| !teed.is_canceled(second)),
    other.filter(|_| !teed.is_canceled(!second)),
  );
  for branch in [&this, &other].into_iter().flatten() {
    request_close(w, branch)?;
  }
  if let Some(memory) = memory {
    if let Some(this) = &this {
      respond_with_view(w, this, memory.by_ref())?;
    }
    if let Some(other) = &other
      && other.bytes.is_wanted()
    {
      respond(w, other, 0)?;
    }
  }
  teed.over(w)
}
