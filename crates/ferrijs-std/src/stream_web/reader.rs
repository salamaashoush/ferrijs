//! The two readers of a `ReadableStream`, and what reads that wait are answered
//! with.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::task::Waker;

use rquickjs::{Result, qjs};

use super::promised::{Phase, Promised};
use super::readable::{self, DISTURBED, Status};
use super::{Defined, P, Stream, W, bytes, iterate, method, pipe, promising, tee, views};
use crate::utils::kept::{Held, Kept, Slot};
use crate::utils::native::Call;
use crate::utils::raw::{Own, Ref};

pub(super) struct Reading {
  pub stream: Slot,
  pub closed: Promised,
  pub byob: bool,
  requests: RefCell<VecDeque<Request>>,
  /// The pipe that reads through it.
  pub pipe: Slot,
}

impl Held for Reading {
  const NAME: &'static std::ffi::CStr = c"ReadableStreamReader";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    visit(self.stream.raw());
    visit(self.pipe.raw());
    self.closed.each(visit);
    self.requests.borrow().iter().for_each(|request| request.each(visit));
  }
}

pub(super) type Reads<'a> = Kept<'a, Reading>;

impl Reading {
  pub fn is_waiting(&self) -> bool {
    !self.requests.borrow().is_empty()
  }

  pub fn waiting(&self) -> usize {
    self.requests.borrow().len()
  }

  pub fn next_request(&self) -> Option<Request> {
    self.requests.borrow_mut().pop_front()
  }

  pub fn add(&self, request: Request) {
    self.requests.borrow_mut().push_back(request);
  }
}

/// What a read came to before anyone could wait for it, or for Rust that does.
#[derive(Default)]
pub(super) struct Direct {
  pub state: Cell<DirectState>,
  pub value: Slot,
  pub waker: Cell<Option<Waker>>,
  /// Who asked is not there any more.
  pub gone: Cell<bool>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum DirectState {
  #[default]
  Open,
  Chunk,
  Done,
  Failed,
}

impl Direct {
  fn answer(&self, state: DirectState, value: Own<'_>) {
    if self.gone.get() {
      return;
    }
    self.state.set(state);
    self.value.put(value);
    if let Some(waker) = self.waker.take() {
      waker.wake();
    }
  }
}

/// A read that waits, by what it is answered through. The values are its own.
pub(super) enum Request {
  /// The functions of the promise a script was given.
  Promise(qjs::JSValue, qjs::JSValue),
  Direct(Rc<Direct>),
  Pipe(qjs::JSValue),
  Tee(qjs::JSValue),
  /// The tee of a stream of bytes, reading as a default reader.
  TeeBytes(qjs::JSValue),
  /// The same, reading into the memory of its first branch or its second.
  TeeInto(qjs::JSValue, bool),
  Iterate(qjs::JSValue),
}

impl Request {
  pub fn promise<'a>(w: W<'a, '_>) -> Result<(Own<'a>, Self)> {
    let (promise, keep, fail) = w.engine().promise()?;
    Ok((promise, Self::Promise(keep.into_raw(), fail.into_raw())))
  }

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    match self {
      Self::Promise(keep, fail) => {
        visit(*keep);
        visit(*fail);
      },
      Self::Direct(direct) => visit(direct.value.raw()),
      Self::Pipe(on) | Self::Tee(on) | Self::TeeBytes(on) | Self::TeeInto(on, _) | Self::Iterate(on) => visit(*on),
    }
  }

  pub fn chunk(self, w: W<'_, '_>, chunk: Own<'_>) -> Result<()> {
    let own = |value| w.engine().plain(value);
    match self {
      Self::Promise(keep, fail) => {
        let (keep, _fail) = (own(keep), own(fail));
        w.settle(keep.by_ref(), w.result(chunk, false)?.by_ref())
      },
      Self::Direct(direct) => {
        direct.answer(DirectState::Chunk, chunk);
        Ok(())
      },
      Self::Pipe(on) => pipe::chunk(w, own(on).by_ref(), chunk),
      Self::Tee(on) => tee::read(w, own(on).by_ref(), chunk),
      Self::TeeBytes(on) => bytes::tee_read(w, own(on).by_ref(), chunk),
      Self::TeeInto(on, second) => bytes::tee_read_into(w, own(on).by_ref(), second, chunk),
      Self::Iterate(on) => iterate::chunk(w, own(on).by_ref(), chunk),
    }
  }

  /// There is no more. A read into memory of its own gets that memory back.
  pub fn close(self, w: W<'_, '_>, memory: Option<Own<'_>>) -> Result<()> {
    let own = |value| w.engine().plain(value);
    match self {
      Self::Promise(keep, fail) => {
        let (keep, _fail) = (own(keep), own(fail));
        let value = memory.map_or_else(|| w.undefined(), |memory| w.own(memory.by_ref()));
        w.settle(keep.by_ref(), w.result(value, true)?.by_ref())
      },
      Self::Direct(direct) => {
        direct.answer(DirectState::Done, w.undefined());
        Ok(())
      },
      Self::Pipe(on) => {
        drop(own(on));
        Ok(())
      },
      Self::Tee(on) => tee::over(w, own(on).by_ref()),
      Self::TeeBytes(on) => bytes::tee_over(w, own(on).by_ref()),
      Self::TeeInto(on, second) => bytes::tee_into_over(w, own(on).by_ref(), second, memory),
      Self::Iterate(on) => iterate::over(w, own(on).by_ref()),
    }
  }

  pub fn fail(self, w: W<'_, '_>, reason: Ref<'_, '_>) -> Result<()> {
    let own = |value| w.engine().plain(value);
    match self {
      Self::Promise(keep, fail) => {
        let (_keep, fail) = (own(keep), own(fail));
        w.settle(fail.by_ref(), reason)
      },
      Self::Direct(direct) => {
        direct.answer(DirectState::Failed, w.own(reason));
        Ok(())
      },
      Self::Pipe(on) => {
        drop(own(on));
        Ok(())
      },
      Self::Tee(on) => {
        tee::not_reading(w, own(on).by_ref());
        Ok(())
      },
      Self::TeeBytes(on) | Self::TeeInto(on, _) => {
        tee::not_reading(w, own(on).by_ref());
        Ok(())
      },
      Self::Iterate(on) => iterate::failed(w, own(on).by_ref(), reason),
    }
  }
}

pub(super) fn fail_requests(w: W<'_, '_>, reader: &Reads<'_>, reason: Ref<'_, '_>) -> Result<()> {
  let requests = std::mem::take(&mut *reader.requests.borrow_mut());
  for request in requests {
    request.fail(w, reason)?;
  }
  Ok(())
}

impl<'a> W<'a, '_> {
  pub(super) fn reader_of(self, stream: &Stream<'_>) -> Option<Reads<'a>> {
    if stream.reader.is_empty() {
      return None;
    }
    self.s.readers.of(stream.reader.get(self.engine()))
  }

  fn this_reader(self, this: Ref<'_, '_>, byob: bool) -> Result<Reads<'a>> {
    let class = if byob { BYOB.name } else { DEFAULT.name };
    self
      .s
      .readers
      .of(self.own(this))
      .filter(|reader| reader.byob == byob)
      .ok_or_else(|| self.invalid_this(class))
  }

  /// The stream a reader has not released.
  pub(super) fn read_by(self, reader: &Reads<'_>) -> Result<Stream<'a>> {
    self
      .readable(reader.stream.get(self.engine()).by_ref())
      .ok_or_else(|| self.invalid_state("The reader is not attached to a stream"))
  }
}

/// `AcquireReadableStreamDefaultReader` and its like for bytes.
pub(super) fn acquire<'a>(w: W<'a, '_>, stream: &Stream<'_>, byob: bool, prototype: Ref<'_, '_>) -> Result<Reads<'a>> {
  if stream.is_locked() {
    return Err(w.invalid_state("ReadableStream is locked"));
  }
  if byob && !stream.is_bytes() {
    return Err(w.invalid_value("TypeError", "stream", stream.object()));
  }
  let reading = Reading {
    stream: Slot::default(),
    closed: Promised::default(),
    byob,
    requests: RefCell::default(),
    pipe: Slot::default(),
  };
  match stream.status.get() {
    Status::Readable => {},
    Status::Closed => reading.closed.renew(w, Phase::Kept),
    Status::Errored => reading.closed.fail(w, stream.error.get(w.engine()).by_ref())?,
  }
  reading.stream.put(w.own(stream.object()));
  let reader = w.s.readers.make(w.engine(), prototype, reading)?;
  stream.reader.put(w.own(reader.object()));
  Ok(reader)
}

/// `ReadableStreamDefaultReaderRelease` and its like for bytes.
pub(super) fn release(w: W<'_, '_>, reader: &Reads<'_>) -> Result<()> {
  let Some(stream) = w.readable(reader.stream.get(w.engine()).by_ref()) else {
    return Ok(());
  };
  let error = w.state_error("Reader released")?;
  reader.closed.ensure_broken(w, error.by_ref())?;
  bytes::released(&stream);
  stream.reader.clear(w.engine());
  reader.stream.clear(w.engine());
  if reader.is_waiting() {
    let error = w.state_error("Releasing reader")?;
    fail_requests(w, reader, error.by_ref())?;
  }
  Ok(())
}

/// `ReadableStreamDefaultReaderRead`
pub(super) fn read(w: W<'_, '_>, reader: &Reads<'_>, stream: &Stream<'_>, request: Request) -> Result<()> {
  stream.flags.set(DISTURBED);
  match stream.status.get() {
    Status::Closed => request.close(w, None),
    Status::Errored => request.fail(w, stream.error.get(w.engine()).by_ref()),
    Status::Readable if stream.has_chunks() => {
      let chunk = readable::take_chunk(w, stream)?;
      request.chunk(w, chunk)
    },
    Status::Readable => {
      if stream.is_bytes()
        && let Err(error) = bytes::allocate(w, stream)
      {
        return request.fail(w, w.caught(error)?.by_ref());
      }
      reader.add(request);
      readable::pull_if_needed(w, stream)
    },
  }
}

/// `reader.read()`: the promise is only one that waits when there is something
/// to wait for.
pub(super) fn read_promise<'a>(w: W<'a, '_>, reader: &Reads<'_>, stream: &Stream<'_>) -> Result<Own<'a>> {
  let settled = |value: Own<'_>, done| w.engine().settled(w.result(value, done)?.by_ref(), true);
  match stream.status.get() {
    Status::Readable if stream.has_chunks() => {
      stream.flags.set(DISTURBED);
      return settled(readable::take_chunk(w, stream)?, false);
    },
    // A source that is still at it will not answer before this returns.
    Status::Readable if stream.flags.has(readable::PULLING) || !stream.flags.has(readable::STARTED) => {
      let (promise, request) = Request::promise(w)?;
      read(w, reader, stream, request)?;
      return Ok(promise);
    },
    _ => {},
  }
  let direct = Rc::new(Direct::default());
  read(w, reader, stream, Request::Direct(Rc::clone(&direct)))?;
  let value = direct.value.take(w.engine());
  match direct.state.get() {
    DirectState::Chunk => settled(value, false),
    DirectState::Done => settled(value, true),
    DirectState::Failed => w.broken(value.by_ref()),
    DirectState::Open => {
      let (promise, request) = Request::promise(w)?;
      let mut requests = reader.requests.borrow_mut();
      let place = requests
        .iter_mut()
        .find(|one| matches!(one, Request::Direct(one) if Rc::ptr_eq(one, &direct)));
      if let Some(place) = place {
        *place = request;
      }
      Ok(promise)
    },
  }
}

fn cancel<'a>(w: W<'a, '_>, call: &Call<'_, '_>, byob: bool) -> Result<Own<'a>> {
  let reader = w.this_reader(call.this_ref(), byob)?;
  let stream = w.read_by(&reader)?;
  readable::cancel(w, &stream, call.arg_ref(0))
}

fn construct<'a, 'js>(w: W<'a, 'js>, call: &Call<'_, 'js>, byob: bool) -> Result<Own<'a>> {
  let (of, class) = if byob {
    (P::ByobReader, BYOB.name)
  } else {
    (P::DefaultReader, DEFAULT.name)
  };
  let prototype = w.asked(call, of, class)?;
  let stream = w
    .readable(call.arg_ref(0))
    .ok_or_else(|| crate::node::check::invalid_type(w.ctx, "stream", "an instance of ReadableStream", &call.arg(0)))?;
  Ok(acquire(w, &stream, byob, prototype.by_ref())?.into_object())
}

pub(super) const DEFAULT: Defined = Defined {
  name: "ReadableStreamDefaultReader",
  length: 1,
  make: method!(|call, w| construct(w, call, false)),
  methods: &[
    ("cancel", 0, promising!(|call, w| cancel(w, call, false))),
    (
      "read",
      0,
      promising!(|call, w| {
        let reader = w.this_reader(call.this_ref(), false)?;
        let stream = w.read_by(&reader)?;
        read_promise(w, &reader, &stream)
      }),
    ),
    (
      "releaseLock",
      0,
      method!(|call, w| {
        release(w, &w.this_reader(call.this_ref(), false)?)?;
        Ok(w.undefined())
      }),
    ),
  ],
  getters: &[(
    "closed",
    promising!(|call, w| w.this_reader(call.this_ref(), false)?.closed.get(w)),
  )],
};

pub(super) const BYOB: Defined = Defined {
  name: "ReadableStreamBYOBReader",
  length: 1,
  make: method!(|call, w| construct(w, call, true)),
  methods: &[
    ("cancel", 0, promising!(|call, w| cancel(w, call, true))),
    (
      "read",
      1,
      promising!(|call, w| {
        let reader = w.this_reader(call.this_ref(), true)?;
        let (view, least) = views::to_fill(w, call.arg_ref(0), call.arg_ref(1))?;
        let stream = w.read_by(&reader)?;
        let (promise, request) = Request::promise(w)?;
        bytes::read_into(w, &reader, &stream, view, least, request)?;
        Ok(promise)
      }),
    ),
    (
      "releaseLock",
      0,
      method!(|call, w| {
        release(w, &w.this_reader(call.this_ref(), true)?)?;
        Ok(w.undefined())
      }),
    ),
  ],
  getters: &[(
    "closed",
    promising!(|call, w| w.this_reader(call.this_ref(), true)?.closed.get(w)),
  )],
};
