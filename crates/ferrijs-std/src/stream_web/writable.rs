//! `WritableStream` and its controller.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use rquickjs::{Result, Value, qjs};

use super::promised::{Deferred, Phase};
use super::queue::Queue;
use super::react::{Answer, Settled, Step, react};
use super::readable::tell;
use super::strategy::Strategy;
use super::{Defined, Flags, ILLEGAL, P, Values, W, method, pipe, promising, transform, writer};
use crate::node::check;
use crate::utils::kept::{Held, Kept, Slot};
use crate::utils::raw::{Own, Ref};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Status {
  #[default]
  Writable,
  /// It has failed, and waits for what the sink is at.
  Erroring,
  Errored,
  Closed,
}

const STARTED: u32 = 1;
pub(super) const BACKPRESSURE: u32 = 1 << 1;
/// The sink is at a chunk, the first of the queue.
const WRITING: u32 = 1 << 2;
/// The sink is closing.
const CLOSING: u32 = 1 << 3;
/// The end of the stream is in the queue, after its chunks.
const CLOSE_QUEUED: u32 = 1 << 4;
/// It was aborted while it was failing already.
const WAS_ERRORING: u32 = 1 << 5;
const ABORTED: u32 = 1 << 6;

/// Where chunks go.
#[derive(Clone, Copy, Default)]
pub(super) enum Algorithm {
  #[default]
  None,
  Script,
  Transform,
}

/// Who is to know that a chunk was written.
pub(super) enum Write {
  /// The functions of the promise a script was given.
  Promise(qjs::JSValue, qjs::JSValue),
  Pipe(qjs::JSValue),
}

impl Write {
  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    match self {
      Self::Promise(keep, fail) => {
        visit(*keep);
        visit(*fail);
      },
      Self::Pipe(on) => visit(*on),
    }
  }

  fn settle(self, w: W<'_, '_>, failed: Option<Ref<'_, '_>>) -> Result<()> {
    match self {
      Self::Promise(keep, fail) => {
        let (keep, fail) = (w.engine().plain(keep), w.engine().plain(fail));
        match failed {
          Some(reason) => w.settle(fail.by_ref(), reason),
          None => w.settle(keep.by_ref(), w.undefined().by_ref()),
        }
      },
      Self::Pipe(on) => pipe::written(w, w.engine().plain(on).by_ref()),
    }
  }
}

#[derive(Default)]
pub(super) struct Writable {
  pub status: Cell<Status>,
  pub flags: Flags,
  pub error: Slot,
  pub writer: Slot,
  controller: Slot,
  pub origin: Slot,
  write: Slot,
  close: Slot,
  abort: Slot,
  algorithm: Cell<Algorithm>,
  pub queue: Queue,
  writes: RefCell<VecDeque<Write>>,
  writing: RefCell<Option<Write>>,
  /// The promise of `close()`, while it is asked for and while it is done.
  closing: Deferred,
  aborting: Deferred,
  reason: Slot,
  /// The `AbortController` behind `controller.signal`.
  signal: Slot,
  pub watchers: Values,
}

impl Held for Writable {
  const NAME: &'static std::ffi::CStr = c"WritableStream";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    for slot in [
      &self.error,
      &self.writer,
      &self.controller,
      &self.origin,
      &self.write,
      &self.close,
      &self.abort,
      &self.reason,
      &self.signal,
    ] {
      visit(slot.raw());
    }
    self.queue.each(visit);
    self.writes.borrow().iter().for_each(|write| write.each(visit));
    self.writing.borrow().iter().for_each(|write| write.each(visit));
    self.closing.each(visit);
    self.aborting.each(visit);
    self.watchers.each(visit);
  }
}

pub(super) type Writes<'a> = Kept<'a, Writable>;

impl Writable {
  pub fn is_locked(&self) -> bool {
    !self.writer.is_empty()
  }

  /// `CloseQueuedOrInFlight`
  pub fn is_closing(&self) -> bool {
    self.closing.is_there()
  }

  pub fn is_writable(&self) -> bool {
    self.status.get() == Status::Writable
  }

  pub fn is_failed(&self) -> bool {
    matches!(self.status.get(), Status::Erroring | Status::Errored)
  }

  /// `WritableStreamDefaultWriterGetDesiredSize`
  pub fn room(&self) -> Option<f64> {
    match self.status.get() {
      Status::Erroring | Status::Errored => None,
      Status::Closed => Some(0.0),
      Status::Writable => Some(self.queue.room()),
    }
  }

  fn forget_sink(&self, w: W<'_, '_>) {
    self.algorithm.set(Algorithm::None);
    for slot in [&self.origin, &self.write, &self.close, &self.abort, &self.queue.size_of] {
      slot.clear(w.engine());
    }
    self.queue.size.set(super::queue::Size::One);
  }
}

impl<'a> W<'a, '_> {
  pub(super) fn writable(self, value: Ref<'_, '_>) -> Option<Writes<'a>> {
    self.s.sinks.of(self.own(value))
  }

  fn this_writable(self, value: Ref<'_, '_>) -> Result<Writes<'a>> {
    self.writable(value).ok_or_else(|| self.invalid_this("WritableStream"))
  }

  fn this_writable_controller(self, this: Ref<'_, '_>) -> Result<Writes<'a>> {
    self.linked(
      &self.s.writable_controllers,
      &self.s.sinks,
      this,
      "WritableStreamDefaultController",
    )
  }
}

pub(super) fn create<'a>(w: W<'a, '_>, prototype: Ref<'_, '_>, algorithm: Algorithm) -> Result<Writes<'a>> {
  let state = Writable {
    algorithm: Cell::new(algorithm),
    ..Writable::default()
  };
  state.queue.mark.set(1.0);
  w.s.sinks.make(w.engine(), prototype, state)
}

fn controller<'a>(w: W<'a, '_>, stream: &Writes<'_>) -> Result<Own<'a>> {
  if stream.controller.is_empty() {
    let made = w.link(&w.s.writable_controllers, P::WritableController, stream.object())?;
    stream.controller.put(made);
  }
  Ok(stream.controller.get(w.engine()))
}

fn construct<'a>(w: W<'a, '_>, prototype: Ref<'_, '_>, sink: Ref<'_, '_>, strategy: Ref<'_, '_>) -> Result<Own<'a>> {
  let sink = w.own(sink);
  let sink = sink.by_ref();
  if !sink.is_undefined() && !sink.is_object() {
    return Err(check::invalid_type(
      w.ctx,
      "sink",
      "of type object",
      &sink.to_value(w.ctx),
    ));
  }
  let strategy = Strategy::read(w, strategy, "strategy")?;
  let stream = create(w, prototype, Algorithm::Script)?;
  let mut started = w.undefined();
  if sink.is_undefined() {
    strategy.apply(w, &stream.queue, 1.0)?;
    settle_backpressure(w, &stream)?;
  } else {
    stream.abort.put(w.callback(sink, &w.s.n.abort, "sink.abort")?);
    stream.close.put(w.callback(sink, &w.s.n.close, "sink.close")?);
    let start = w.callback(sink, &w.s.n.start, "sink.start")?;
    let kind = w.get(sink, &w.s.n.kind)?;
    if !kind.by_ref().is_undefined() {
      return Err(w.invalid_value("RangeError", "type", kind.by_ref()));
    }
    stream.write.put(w.callback(sink, &w.s.n.write, "sink.write")?);
    strategy.apply(w, &stream.queue, 1.0)?;
    stream.origin.put(sink.to_own());
    settle_backpressure(w, &stream)?;
    if start.by_ref().is_function() {
      let controller = controller(w, &stream)?;
      started = start.by_ref().call(sink, &[controller.by_ref()])?;
    }
  }
  react(w, Ok(Answer::Value(started)), stream.object(), Step::SinkStarted)?;
  Ok(stream.into_object())
}

/// Say whether there is room, from what the queue holds.
pub(super) fn settle_backpressure(w: W<'_, '_>, stream: &Writes<'_>) -> Result<()> {
  let full = stream.queue.room() <= 0.0;
  if full == stream.flags.has(BACKPRESSURE) {
    return Ok(());
  }
  if full {
    stream.flags.set(BACKPRESSURE);
  } else {
    stream.flags.unset(BACKPRESSURE);
  }
  if let Some(writer) = w.writer_of(stream) {
    if full {
      writer.ready.renew(w, Phase::Open);
    } else {
      writer.ready.keep(w)?;
      pipe::notice(w, &writer.pipe)?;
    }
  }
  Ok(())
}

pub(super) fn started(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let Some(stream) = w.writable(on) else {
    return Ok(());
  };
  stream.flags.set(STARTED);
  match settled {
    Ok(_) => advance(w, &stream),
    Err(reason) => rejected(w, &stream, reason.by_ref()),
  }
}

/// `AdvanceQueueIfNeeded`
fn advance(w: W<'_, '_>, stream: &Writes<'_>) -> Result<()> {
  if !stream.flags.has(STARTED) || stream.flags.has(WRITING) {
    return Ok(());
  }
  if stream.status.get() == Status::Erroring {
    return finish_erroring(w, stream);
  }
  if let Some(chunk) = stream.queue.first(w) {
    stream.flags.set(WRITING);
    let write = stream.writes.borrow_mut().pop_front();
    let old = stream.writing.replace(write);
    debug_assert!(old.is_none(), "two writes at a time");
    let answer = write_chunk(w, stream, &chunk);
    return react(w, answer, stream.object(), Step::Wrote);
  }
  if stream.flags.take(CLOSE_QUEUED) {
    stream.flags.set(CLOSING);
    let answer = close_sink(w, stream);
    stream.forget_sink(w);
    return react(w, answer, stream.object(), Step::SinkClosed);
  }
  Ok(())
}

fn write_chunk<'a>(w: W<'a, '_>, stream: &Writes<'_>, chunk: &Own<'a>) -> Result<Answer<'a>> {
  let origin = stream.origin.get(w.engine());
  match stream.algorithm.get() {
    Algorithm::Script => {
      let write = stream.write.get(w.engine());
      if write.by_ref().is_undefined() {
        return Ok(Answer::Value(write));
      }
      let controller = controller(w, stream)?;
      write
        .by_ref()
        .call(origin.by_ref(), &[chunk.by_ref(), controller.by_ref()])
        .map(Answer::Value)
    },
    Algorithm::Transform => transform::write(w, origin.by_ref(), chunk),
    Algorithm::None => Ok(Answer::Value(w.undefined())),
  }
}

fn close_sink<'a>(w: W<'a, '_>, stream: &Writes<'_>) -> Result<Answer<'a>> {
  let origin = stream.origin.get(w.engine());
  match stream.algorithm.get() {
    Algorithm::Script => {
      let close = stream.close.get(w.engine());
      if close.by_ref().is_undefined() {
        return Ok(Answer::Value(close));
      }
      close.by_ref().call(origin.by_ref(), &[]).map(Answer::Value)
    },
    Algorithm::Transform => transform::close(w, origin.by_ref()).map(Answer::Value),
    Algorithm::None => Ok(Answer::Value(w.undefined())),
  }
}

fn abort_sink<'a>(w: W<'a, '_>, stream: &Writes<'_>, reason: Ref<'_, '_>) -> Result<Answer<'a>> {
  let origin = stream.origin.get(w.engine());
  match stream.algorithm.get() {
    Algorithm::Script => {
      let abort = stream.abort.get(w.engine());
      if abort.by_ref().is_undefined() {
        return Ok(Answer::Value(abort));
      }
      abort
        .by_ref()
        .call(origin.by_ref(), &[w.here(reason)])
        .map(Answer::Value)
    },
    Algorithm::Transform => transform::abort(w, origin.by_ref(), reason).map(Answer::Value),
    Algorithm::None => Ok(Answer::Value(w.undefined())),
  }
}

pub(super) fn wrote(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let Some(stream) = w.writable(on) else {
    return Ok(());
  };
  let write = stream.writing.take();
  stream.flags.unset(WRITING);
  match settled {
    Ok(_) => {
      drop(stream.queue.pop(w));
      if let Some(write) = write {
        write.settle(w, None)?;
      }
      if !stream.is_closing() && stream.is_writable() {
        settle_backpressure(w, &stream)?;
      }
      advance(w, &stream)
    },
    Err(reason) => {
      if stream.is_writable() {
        stream.forget_sink(w);
      }
      if let Some(write) = write {
        write.settle(w, Some(reason.by_ref()))?;
      }
      rejected(w, &stream, reason.by_ref())
    },
  }
}

pub(super) fn sink_closed(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let Some(stream) = w.writable(on) else {
    return Ok(());
  };
  stream.flags.unset(CLOSING);
  if let Err(reason) = settled {
    let reason = reason.by_ref();
    stream.closing.fail(w, reason)?;
    stream.closing.clear(w);
    if stream.aborting.is_there() {
      stream.aborting.fail(w, reason)?;
      stream.aborting.clear(w);
    }
    return rejected(w, &stream, reason);
  }
  let nothing = w.undefined();
  stream.closing.keep(w, nothing.by_ref())?;
  stream.closing.clear(w);
  if stream.status.get() == Status::Erroring {
    // It got there in spite of the failure.
    stream.error.clear(w.engine());
    if stream.aborting.is_there() {
      stream.aborting.keep(w, nothing.by_ref())?;
      stream.aborting.clear(w);
    }
  }
  stream.status.set(Status::Closed);
  if let Some(writer) = w.writer_of(&stream) {
    writer.closed.keep(w)?;
    pipe::notice(w, &writer.pipe)?;
  }
  tell(w, &stream.watchers, None)
}

/// `DealWithRejection`
fn rejected(w: W<'_, '_>, stream: &Writes<'_>, reason: Ref<'_, '_>) -> Result<()> {
  match stream.status.get() {
    Status::Writable => start_erroring(w, stream, reason),
    Status::Erroring => finish_erroring(w, stream),
    _ => Ok(()),
  }
}

/// `StartErroring`
fn start_erroring(w: W<'_, '_>, stream: &Writes<'_>, reason: Ref<'_, '_>) -> Result<()> {
  stream.status.set(Status::Erroring);
  stream.error.put(w.own(reason));
  if let Some(writer) = w.writer_of(stream) {
    writer.ready.ensure_broken(w, reason)?;
    pipe::notice(w, &writer.pipe)?;
  }
  if !stream.flags.has(WRITING | CLOSING) && stream.flags.has(STARTED) {
    return finish_erroring(w, stream);
  }
  Ok(())
}

/// `FinishErroring`
fn finish_erroring(w: W<'_, '_>, stream: &Writes<'_>) -> Result<()> {
  if stream.flags.has(WRITING | CLOSING) {
    return Ok(());
  }
  stream.status.set(Status::Errored);
  stream.queue.clear(w);
  stream.flags.unset(CLOSE_QUEUED);
  let error = stream.error.get(w.engine());
  let error = error.by_ref();
  let writes = std::mem::take(&mut *stream.writes.borrow_mut());
  for write in writes {
    write.settle(w, Some(error))?;
  }
  if !stream.aborting.is_there() {
    return reject_closed(w, stream);
  }
  if stream.flags.take(WAS_ERRORING) {
    stream.aborting.fail(w, error)?;
    stream.aborting.clear(w);
    return reject_closed(w, stream);
  }
  let reason = stream.reason.take(w.engine());
  let answer = abort_sink(w, stream, reason.by_ref());
  stream.forget_sink(w);
  react(w, answer, stream.object(), Step::SinkAborted)
}

pub(super) fn sink_aborted(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let Some(stream) = w.writable(on) else {
    return Ok(());
  };
  match settled {
    Ok(_) => stream.aborting.keep(w, w.undefined().by_ref())?,
    Err(reason) => stream.aborting.fail(w, reason.by_ref())?,
  }
  stream.aborting.clear(w);
  reject_closed(w, &stream)
}

/// `RejectCloseAndClosedPromiseIfNeeded`
fn reject_closed(w: W<'_, '_>, stream: &Writes<'_>) -> Result<()> {
  let error = stream.error.get(w.engine());
  if stream.closing.is_there() {
    stream.closing.fail(w, error.by_ref())?;
    stream.closing.clear(w);
  }
  if let Some(writer) = w.writer_of(stream) {
    writer.closed.fail(w, error.by_ref())?;
    pipe::notice(w, &writer.pipe)?;
  }
  tell(w, &stream.watchers, Some(error.by_ref()))
}

/// `WritableStreamDefaultControllerErrorIfNeeded`, and the controller's `error`.
pub(super) fn fail(w: W<'_, '_>, stream: &Writes<'_>, reason: Ref<'_, '_>) -> Result<()> {
  if !stream.is_writable() {
    return Ok(());
  }
  stream.forget_sink(w);
  start_erroring(w, stream, reason)
}

/// `WritableStreamAbort`
pub(super) fn abort<'a>(w: W<'a, '_>, stream: &Writes<'_>, reason: Ref<'_, '_>) -> Result<Own<'a>> {
  let over = || matches!(stream.status.get(), Status::Closed | Status::Errored);
  if over() {
    return w.kept();
  }
  if !stream.flags.has(ABORTED) {
    stream.flags.set(ABORTED);
    if stream.signal.is_empty() {
      // For a signal that is asked for afterwards.
      if stream.reason.is_empty() {
        stream.reason.put(w.own(reason));
      }
    } else {
      let controller = stream.signal.get(w.engine());
      controller.by_ref().invoke(w.s.n.abort.id(), &[w.here(reason)])?;
    }
  }
  if over() {
    return w.kept();
  }
  if stream.aborting.is_there() {
    return stream.aborting.make(w);
  }
  let was = stream.status.get() == Status::Erroring;
  let promise = stream.aborting.make(w)?;
  if was {
    stream.flags.set(WAS_ERRORING);
    stream.reason.clear(w.engine());
  } else {
    stream.reason.put(w.own(reason));
    start_erroring(w, stream, reason)?;
  }
  Ok(promise)
}

/// `WritableStreamClose`
pub(super) fn close<'a>(w: W<'a, '_>, stream: &Writes<'_>) -> Result<Own<'a>> {
  if matches!(stream.status.get(), Status::Closed | Status::Errored) {
    return Err(w.invalid_state("WritableStream is closed"));
  }
  let promise = stream.closing.make(w)?;
  if stream.flags.has(BACKPRESSURE)
    && stream.is_writable()
    && let Some(writer) = w.writer_of(stream)
  {
    writer.ready.keep(w)?;
  }
  stream.flags.set(CLOSE_QUEUED);
  advance(w, stream)?;
  Ok(promise)
}

/// The size of a chunk that is to be written. A strategy that fails fails the
/// stream, and the chunk counts for one.
pub(super) fn measure(w: W<'_, '_>, stream: &Writes<'_>, chunk: Ref<'_, '_>) -> Result<f64> {
  match stream.queue.measure(w, chunk) {
    Ok(size) => Ok(size),
    Err(error) => {
      let error = w.caught(error)?;
      fail(w, stream, error.by_ref())?;
      Ok(1.0)
    },
  }
}

/// Take a chunk of a stream that is writable.
pub(super) fn write(w: W<'_, '_>, stream: &Writes<'_>, chunk: Ref<'_, '_>, size: f64, write: Write) -> Result<()> {
  stream.writes.borrow_mut().push_back(write);
  if let Err(error) = stream.queue.push(w, w.own(chunk), size) {
    let error = w.caught(error)?;
    return fail(w, stream, error.by_ref());
  }
  if !stream.is_closing() && stream.is_writable() {
    settle_backpressure(w, stream)?;
  }
  advance(w, stream)
}

/// Whether it is over, and the error it is over with.
pub(super) fn standing<'js>(w: W<'_, 'js>, stream: &Writes<'_>) -> (bool, Option<Value<'js>>) {
  match stream.status.get() {
    Status::Writable | Status::Erroring => (false, None),
    Status::Closed => (true, None),
    Status::Errored => (true, Some(stream.error.get(w.engine()).into_value(w.ctx))),
  }
}

pub(super) const CLASS: Defined = Defined {
  name: "WritableStream",
  length: 0,
  make: method!(|call, w| {
    let prototype = w.asked(call, P::Writable, "WritableStream")?;
    construct(w, prototype.by_ref(), call.arg_ref(0), call.arg_ref(1))
  }),
  methods: &[
    (
      "abort",
      0,
      promising!(|call, w| {
        let stream = w.this_writable(call.this_ref())?;
        if stream.is_locked() {
          return Err(w.invalid_state("WritableStream is locked"));
        }
        abort(w, &stream, call.arg_ref(0))
      }),
    ),
    (
      "close",
      0,
      promising!(|call, w| {
        let stream = w.this_writable(call.this_ref())?;
        if stream.is_locked() {
          return Err(w.invalid_state("WritableStream is locked"));
        }
        if stream.is_closing() {
          return Err(w.invalid_state("Failure closing WritableStream"));
        }
        close(w, &stream)
      }),
    ),
    (
      "getWriter",
      0,
      method!(|call, w| {
        let stream = w.this_writable(call.this_ref())?;
        Ok(writer::acquire(w, &stream, w.prototype(P::Writer))?.into_object())
      }),
    ),
  ],
  getters: &[(
    "locked",
    method!(|call, w| {
      let stream = w.this_writable(call.this_ref())?;
      Ok(w.engine().bool(stream.is_locked()))
    }),
  )],
};

pub(super) const CONTROLLER: Defined = Defined {
  name: "WritableStreamDefaultController",
  length: 0,
  make: ILLEGAL,
  methods: &[(
    "error",
    0,
    method!(|call, w| {
      let stream = w.this_writable_controller(call.this_ref())?;
      fail(w, &stream, call.arg_ref(0))?;
      Ok(w.undefined())
    }),
  )],
  getters: &[(
    "signal",
    method!(|call, w| {
      let stream = w.this_writable_controller(call.this_ref())?;
      if stream.signal.is_empty() {
        let made = crate::abort::AbortController::new(w.ctx.clone())?;
        let made = rquickjs::Class::instance(w.ctx.clone(), made)?.into_value();
        let made = Ref::of(&made).to_own();
        if stream.flags.has(ABORTED) {
          let reason = stream.reason.get(w.engine());
          made.by_ref().invoke(w.s.n.abort.id(), &[reason.by_ref()])?;
        }
        stream.signal.put(made);
      }
      w.get(stream.signal.get(w.engine()).by_ref(), &w.s.n.signal)
    }),
  )],
};
