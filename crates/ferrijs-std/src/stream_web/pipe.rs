//! `pipeTo` and `pipeThrough`: from one stream's queue to the other's, with no
//! promise for a chunk on either side.

use std::cell::Cell;

use rquickjs::{Object, Result, qjs};

use super::promised::Deferred;
use super::react::{Answer, Settled, Step, later, react};
use super::readable::{self, Status as Reading};
use super::reader::{self, Reads, Request};
use super::writable::{self, Status as Writing, Write, Writes};
use super::writer::{self, Writer};
use super::{Flags, P, Stream, W};
use crate::events::event_target::follow_abort;
use crate::node::check;
use crate::utils::kept::{Held, Kept, Slot};
use crate::utils::native::native_raw;
use crate::utils::raw::{Own, Ref};

const PREVENT_CLOSE: u32 = 1;
const PREVENT_ABORT: u32 = 1 << 1;
const PREVENT_CANCEL: u32 = 1 << 2;
/// A microtask is queued that looks at how things stand.
const NOTICED: u32 = 1 << 3;
/// A read waits for the source.
const READING: u32 = 1 << 4;
const SHUTTING_DOWN: u32 = 1 << 5;
/// What ends the pipe has begun.
const ENDING: u32 = 1 << 6;
const HAS_ERROR: u32 = 1 << 7;

/// What is done to the streams as the pipe ends.
#[derive(Clone, Copy, Default)]
enum End {
  #[default]
  Nothing,
  AbortDestination,
  CancelSource,
  CloseDestination,
  /// The signal was aborted.
  Both,
}

#[derive(Default)]
pub(super) struct Pipe {
  reader: Slot,
  writer: Slot,
  /// A chunk that was read and has not been written.
  chunk: Slot,
  has_chunk: Cell<bool>,
  /// How many writes are not done.
  writes: Cell<usize>,
  flags: Flags,
  end: Cell<End>,
  error: Slot,
  signal: Slot,
  on_abort: Slot,
  done: Deferred,
}

impl Held for Pipe {
  const NAME: &'static std::ffi::CStr = c"ReadableStreamPipe";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    for slot in [
      &self.reader,
      &self.writer,
      &self.chunk,
      &self.error,
      &self.signal,
      &self.on_abort,
    ] {
      visit(slot.raw());
    }
    self.done.each(visit);
  }
}

type Pipes<'a> = Kept<'a, Pipe>;

struct Ends<'a> {
  reader: Reads<'a>,
  source: Stream<'a>,
  writer: Writer<'a>,
  destination: Writes<'a>,
}

impl Pipe {
  /// Both ends, until the pipe lets go of them.
  fn ends<'a>(&self, w: W<'a, '_>) -> Option<Ends<'a>> {
    let reader = w.s.readers.of(self.reader.get(w.engine()))?;
    let writer = w.s.writers.of(self.writer.get(w.engine()))?;
    let source = w.readable(reader.stream.get(w.engine()).by_ref())?;
    let destination = w.writable(writer.stream.get(w.engine()).by_ref())?;
    Some(Ends {
      reader,
      source,
      writer,
      destination,
    })
  }
}

struct Options<'a> {
  flags: u32,
  signal: Option<Own<'a>>,
}

fn options<'a>(w: W<'a, '_>, value: Ref<'_, '_>) -> Result<Options<'a>> {
  let mut options = Options { flags: 0, signal: None };
  let Some(given) = w.dictionary(value, "options")? else {
    return Ok(options);
  };
  let names = &w.s.n;
  for (name, flag) in [
    (&names.prevent_abort, PREVENT_ABORT),
    (&names.prevent_cancel, PREVENT_CANCEL),
    (&names.prevent_close, PREVENT_CLOSE),
  ] {
    if w.get(given.by_ref(), name)?.by_ref().is_true() {
      options.flags |= flag;
    }
  }
  let signal = w.get(given.by_ref(), &names.signal)?;
  if !signal.by_ref().is_undefined() {
    let value = signal.by_ref().to_value(w.ctx);
    let is_signal = value
      .as_object()
      .is_some_and(|object| rquickjs::Class::<crate::abort::AbortSignal<'_>>::from_object(object).is_some());
    if !is_signal {
      return Err(check::invalid_type(
        w.ctx,
        "options.signal",
        "an instance of AbortSignal",
        &value,
      ));
    }
    options.signal = Some(signal);
  }
  Ok(options)
}

fn unlocked(w: W<'_, '_>, source: &Stream<'_>, destination: &Writes<'_>) -> Result<()> {
  if source.is_locked() {
    return Err(w.invalid_state("The ReadableStream is locked"));
  }
  if destination.is_locked() {
    return Err(w.invalid_state("The WritableStream is locked"));
  }
  Ok(())
}

pub(super) fn to<'a>(w: W<'a, '_>, this: Ref<'_, '_>, into: Ref<'_, '_>, given: Ref<'_, '_>) -> Result<Own<'a>> {
  let source = w.this_readable(this)?;
  let destination = w.writable(into).ok_or_else(|| {
    check::invalid_type(
      w.ctx,
      "destination",
      "an instance of WritableStream",
      &into.to_value(w.ctx),
    )
  })?;
  let options = options(w, given)?;
  unlocked(w, &source, &destination)?;
  start(w, &source, &destination, options)
}

pub(super) fn through<'a>(w: W<'a, '_>, this: Ref<'_, '_>, pair: Ref<'_, '_>, given: Ref<'_, '_>) -> Result<Own<'a>> {
  let source = w.this_readable(this)?;
  if !pair.is_object() {
    return Err(check::invalid_type(
      w.ctx,
      "transform",
      "of type object",
      &pair.to_value(w.ctx),
    ));
  }
  let side = |value: &Own<'_>, name: &str, class: &str| {
    let value = value.by_ref().to_value(w.ctx);
    check::invalid_type(w.ctx, name, &format!("an instance of {class}"), &value)
  };
  let readable = w.get(pair, &w.s.n.readable)?;
  if w.readable(readable.by_ref()).is_none() {
    return Err(side(&readable, "transform.readable", "ReadableStream"));
  }
  let writable = w.get(pair, &w.s.n.writable)?;
  let destination = w
    .writable(writable.by_ref())
    .ok_or_else(|| side(&writable, "transform.writable", "WritableStream"))?;
  let options = options(w, given)?;
  unlocked(w, &source, &destination)?;
  let done = start(w, &source, &destination, options)?;
  done.by_ref().mark_handled();
  Ok(readable)
}

fn start<'a>(w: W<'a, '_>, source: &Stream<'_>, destination: &Writes<'_>, options: Options<'_>) -> Result<Own<'a>> {
  let reader = reader::acquire(w, source, false, w.prototype(P::DefaultReader))?;
  let writer = writer::acquire(w, destination, w.prototype(P::Writer))?;
  source.flags.set(readable::DISTURBED);
  let pipe = w.s.pipes.make(w.engine(), Ref::of(&w.s.null), Pipe::default())?;
  pipe.flags.set(options.flags);
  pipe.reader.put(w.own(reader.object()));
  pipe.writer.put(w.own(writer.object()));
  reader.pipe.put(w.own(pipe.object()));
  writer.pipe.put(w.own(pipe.object()));
  let done = pipe.done.make(w)?;
  if let Some(signal) = options.signal {
    let signal: Object<'_> = signal.into_value(w.ctx).get()?;
    pipe.signal.put(Ref::of(signal.as_value()).to_own());
    if check::is_aborted(Some(&signal))? {
      abort(w, &pipe)?;
      return Ok(done);
    }
    let on_abort = native_raw(
      w.engine(),
      c"",
      0,
      &[pipe.object()],
      super::method!(|call, w| {
        if let Some(pipe) = w.s.pipes.of(w.own(call.held_ref(0))) {
          abort(w, &pipe)?;
        }
        Ok(w.undefined())
      }),
    )?;
    follow_abort(&signal, &on_abort.by_ref().to_value(w.ctx), true)?;
    pipe.on_abort.put(on_abort);
  }
  if let Some(ends) = pipe.ends(w)
    && !look(w, &pipe, &ends)?
  {
    look_later(w, &pipe)?;
  }
  Ok(done)
}

fn abort(w: W<'_, '_>, pipe: &Pipes<'_>) -> Result<()> {
  let signal = pipe.signal.get(w.engine());
  let reason = w.get(signal.by_ref(), &w.s.n.reason)?;
  shut_down(w, pipe, End::Both, Some(reason.by_ref()))
}

/// Something changed at one end.
pub(super) fn notice(w: W<'_, '_>, pipe: &Slot) -> Result<()> {
  if pipe.is_empty() {
    return Ok(());
  }
  match w.s.pipes.of(pipe.get(w.engine())) {
    Some(pipe) => look_later(w, &pipe),
    None => Ok(()),
  }
}

fn look_later(w: W<'_, '_>, pipe: &Pipes<'_>) -> Result<()> {
  if pipe.flags.has(NOTICED) {
    return Ok(());
  }
  pipe.flags.set(NOTICED);
  later(w, pipe.object(), Step::PipeOn, Ok(w.undefined()))
}

/// A read was answered. It is written in a microtask: a source must not find its
/// sink called from inside `enqueue`.
pub(super) fn chunk(w: W<'_, '_>, on: Ref<'_, '_>, chunk: Own<'_>) -> Result<()> {
  let Some(pipe) = w.s.pipes.of(w.own(on)) else {
    return Ok(());
  };
  pipe.flags.unset(READING);
  pipe.chunk.put(chunk);
  pipe.has_chunk.set(true);
  look_later(w, &pipe)
}

/// A write is done, or will never be.
pub(super) fn written(w: W<'_, '_>, on: Ref<'_, '_>) -> Result<()> {
  let Some(pipe) = w.s.pipes.of(w.own(on)) else {
    return Ok(());
  };
  pipe.writes.set(pipe.writes.get().saturating_sub(1));
  if pipe.flags.has(SHUTTING_DOWN) && pipe.writes.get() == 0 {
    look_later(w, &pipe)?;
  }
  Ok(())
}

pub(super) fn go_on(w: W<'_, '_>, on: Ref<'_, '_>, _: Settled<'_>) -> Result<()> {
  let Some(pipe) = w.s.pipes.of(w.own(on)) else {
    return Ok(());
  };
  pipe.flags.unset(NOTICED);
  let Some(ends) = pipe.ends(w) else {
    return Ok(());
  };
  if pipe.has_chunk.take() {
    let chunk = pipe.chunk.take(w.engine());
    write(w, &pipe, &ends, chunk.by_ref())?;
  }
  if pipe.flags.has(SHUTTING_DOWN) {
    return end_when_written(w, &pipe, &ends);
  }
  while !look(w, &pipe, &ends)? {
    if !ends.destination.room().is_some_and(|room| room > 0.0) || pipe.flags.has(READING) {
      return Ok(());
    }
    if !ends.source.has_chunks() {
      pipe.flags.set(READING);
      let request = Request::Pipe(w.own(on).into_raw());
      return reader::read(w, &ends.reader, &ends.source, request);
    }
    let chunk = readable::take_chunk(w, &ends.source)?;
    write(w, &pipe, &ends, chunk.by_ref())?;
  }
  Ok(())
}

fn write(w: W<'_, '_>, pipe: &Pipes<'_>, ends: &Ends<'_>, chunk: Ref<'_, '_>) -> Result<()> {
  let destination = &ends.destination;
  let size = writable::measure(w, destination, chunk)?;
  if !destination.is_writable() || destination.is_closing() {
    return Ok(());
  }
  pipe.writes.set(pipe.writes.get() + 1);
  let asked = Write::Pipe(w.own(pipe.object()).into_raw());
  writable::write(w, destination, chunk, size, asked)
}

/// Whether one end is over, which ends the pipe.
fn look(w: W<'_, '_>, pipe: &Pipes<'_>, ends: &Ends<'_>) -> Result<bool> {
  let flags = &pipe.flags;
  let unless = |flag: u32, end: End| if flags.has(flag) { End::Nothing } else { end };
  if ends.source.status.get() == Reading::Errored {
    let error = ends.source.error.get(w.engine());
    let end = unless(PREVENT_ABORT, End::AbortDestination);
    shut_down(w, pipe, end, Some(error.by_ref()))?;
  } else if ends.destination.is_failed() {
    let error = ends.destination.error.get(w.engine());
    let end = unless(PREVENT_CANCEL, End::CancelSource);
    shut_down(w, pipe, end, Some(error.by_ref()))?;
  } else if ends.source.status.get() == Reading::Closed {
    shut_down(w, pipe, unless(PREVENT_CLOSE, End::CloseDestination), None)?;
  } else if ends.destination.is_closing() || ends.destination.status.get() == Writing::Closed {
    let error = w.state_error("Destination WritableStream is closed")?;
    let end = unless(PREVENT_CANCEL, End::CancelSource);
    shut_down(w, pipe, end, Some(error.by_ref()))?;
  } else {
    return Ok(false);
  }
  Ok(true)
}

/// End the pipe, once what was read has been written.
fn shut_down(w: W<'_, '_>, pipe: &Pipes<'_>, end: End, error: Option<Ref<'_, '_>>) -> Result<()> {
  if pipe.flags.has(SHUTTING_DOWN) {
    return Ok(());
  }
  pipe.flags.set(SHUTTING_DOWN);
  pipe.end.set(end);
  if let Some(error) = error {
    pipe.flags.set(HAS_ERROR);
    pipe.error.put(w.own(error));
  }
  match pipe.ends(w) {
    // Even with nothing to wait for, the wait for the writes is one.
    Some(ends) if ends.destination.is_writable() && !ends.destination.is_closing() => look_later(w, pipe),
    Some(ends) => end_when_written(w, pipe, &ends),
    None => Ok(()),
  }
}

fn end_when_written(w: W<'_, '_>, pipe: &Pipes<'_>, ends: &Ends<'_>) -> Result<()> {
  if pipe.flags.has(ENDING) {
    return Ok(());
  }
  let destination = &ends.destination;
  if destination.is_writable() && !destination.is_closing() && (pipe.has_chunk.get() || pipe.writes.get() > 0) {
    return Ok(());
  }
  pipe.flags.set(ENDING);
  let error = pipe.error.get(w.engine());
  let abort = || writable::abort(w, destination, error.by_ref());
  let cancel = || readable::cancel(w, &ends.source, error.by_ref());
  let answer = match pipe.end.get() {
    End::Nothing => return finish(w, pipe, None),
    End::AbortDestination => abort(),
    End::CancelSource => cancel(),
    End::CloseDestination => close(w, destination),
    End::Both => both(w, pipe, ends),
  };
  react(w, answer.map(Answer::Value), pipe.object(), Step::PipeEnded)
}

/// `CloseWithErrorPropagation`
fn close<'a>(w: W<'a, '_>, destination: &Writes<'_>) -> Result<Own<'a>> {
  if destination.is_closing() || destination.status.get() == Writing::Closed {
    return Ok(w.undefined());
  }
  if destination.status.get() == Writing::Errored {
    return Err(w.throw(destination.error.get(w.engine()).by_ref()));
  }
  writable::close(w, destination)
}

/// Abort the one and cancel the other, and wait for both.
fn both<'a>(w: W<'a, '_>, pipe: &Pipes<'_>, ends: &Ends<'_>) -> Result<Own<'a>> {
  let error = pipe.error.get(w.engine());
  let mut asked = Vec::new();
  if !pipe.flags.has(PREVENT_ABORT) && ends.destination.is_writable() {
    asked.push(writable::abort(w, &ends.destination, error.by_ref())?);
  }
  if !pipe.flags.has(PREVENT_CANCEL) && ends.source.is_readable() {
    asked.push(readable::cancel(w, &ends.source, error.by_ref())?);
  }
  match asked.len() {
    0 => Ok(w.undefined()),
    1 => Ok(asked.remove(0)),
    _ => {
      let list = w.engine().list(&asked.iter().map(Own::by_ref).collect::<Vec<_>>())?;
      let promise: Object<'_> = w.ctx.globals().get("Promise")?;
      let all: rquickjs::Function<'_> = promise.get("all")?;
      let all = Ref::of(all.as_value()).call(Ref::of(promise.as_value()), &[list.by_ref()])?;
      Ok(w.own(all.by_ref()))
    },
  }
}

pub(super) fn ended(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let Some(pipe) = w.s.pipes.of(w.own(on)) else {
    return Ok(());
  };
  finish(w, &pipe, settled.err().as_ref().map(Own::by_ref))
}

/// Let go of both ends and settle the promise.
fn finish(w: W<'_, '_>, pipe: &Pipes<'_>, error: Option<Ref<'_, '_>>) -> Result<()> {
  if let Some(ends) = pipe.ends(w) {
    ends.reader.pipe.clear(w.engine());
    ends.writer.pipe.clear(w.engine());
    writer::release(w, &ends.writer)?;
    reader::release(w, &ends.reader)?;
  }
  let on_abort = pipe.on_abort.take(w.engine());
  if on_abort.by_ref().is_function() {
    let signal: Object<'_> = pipe.signal.take(w.engine()).into_value(w.ctx).get()?;
    follow_abort(&signal, &on_abort.into_value(w.ctx), false)?;
  }
  if let Some(error) = error {
    return pipe.done.fail(w, error);
  }
  if pipe.flags.has(HAS_ERROR) {
    return pipe.done.fail(w, pipe.error.get(w.engine()).by_ref());
  }
  pipe.done.keep(w, w.undefined().by_ref())
}
