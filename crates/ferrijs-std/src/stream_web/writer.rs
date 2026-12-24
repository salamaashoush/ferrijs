//! `WritableStreamDefaultWriter`

use rquickjs::{Result, qjs};

use super::promised::{Phase, Promised};
use super::writable::{self, BACKPRESSURE, Status, Write, Writes};
use super::{Defined, P, W, method, promising};
use crate::utils::kept::{Held, Kept, Slot};
use crate::utils::raw::{Own, Ref};

#[derive(Default)]
pub(super) struct Writing {
  pub stream: Slot,
  pub ready: Promised,
  pub closed: Promised,
  /// The pipe that writes through it.
  pub pipe: Slot,
}

impl Held for Writing {
  const NAME: &'static std::ffi::CStr = c"WritableStreamDefaultWriter";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    visit(self.stream.raw());
    visit(self.pipe.raw());
    self.ready.each(visit);
    self.closed.each(visit);
  }
}

pub(super) type Writer<'a> = Kept<'a, Writing>;

impl<'a> W<'a, '_> {
  pub(super) fn writer_of(self, stream: &Writes<'_>) -> Option<Writer<'a>> {
    if stream.writer.is_empty() {
      return None;
    }
    self.s.writers.of(stream.writer.get(self.engine()))
  }

  fn this_writer(self, this: Ref<'_, '_>) -> Result<Writer<'a>> {
    self
      .s
      .writers
      .of(self.own(this))
      .ok_or_else(|| self.invalid_this("WritableStreamDefaultWriter"))
  }

  fn written_by(self, writer: &Writer<'_>) -> Result<Writes<'a>> {
    self
      .writable(writer.stream.get(self.engine()).by_ref())
      .ok_or_else(|| self.invalid_state("Writer is not bound to a WritableStream"))
  }
}

/// `AcquireWritableStreamDefaultWriter`
pub(super) fn acquire<'a>(w: W<'a, '_>, stream: &Writes<'_>, prototype: Ref<'_, '_>) -> Result<Writer<'a>> {
  if stream.is_locked() {
    return Err(w.invalid_state("WritableStream is locked"));
  }
  let writing = Writing::default();
  let error = stream.error.get(w.engine());
  match stream.status.get() {
    Status::Writable => {
      if stream.is_closing() || !stream.flags.has(BACKPRESSURE) {
        writing.ready.renew(w, Phase::Kept);
      }
    },
    Status::Erroring => writing.ready.fail(w, error.by_ref())?,
    Status::Closed => {
      writing.ready.renew(w, Phase::Kept);
      writing.closed.renew(w, Phase::Kept);
    },
    Status::Errored => {
      writing.ready.fail(w, error.by_ref())?;
      writing.closed.fail(w, error.by_ref())?;
    },
  }
  writing.stream.put(w.own(stream.object()));
  let writer = w.s.writers.make(w.engine(), prototype, writing)?;
  stream.writer.put(w.own(writer.object()));
  Ok(writer)
}

/// `WritableStreamDefaultWriterRelease`
pub(super) fn release(w: W<'_, '_>, writer: &Writer<'_>) -> Result<()> {
  let Some(stream) = w.writable(writer.stream.get(w.engine()).by_ref()) else {
    return Ok(());
  };
  let error = w.state_error("Writer has been released")?;
  writer.ready.ensure_broken(w, error.by_ref())?;
  writer.closed.ensure_broken(w, error.by_ref())?;
  stream.writer.clear(w.engine());
  writer.stream.clear(w.engine());
  Ok(())
}

/// `WritableStreamDefaultWriterWrite`
fn write<'a>(w: W<'a, '_>, writer: &Writer<'_>, chunk: Ref<'_, '_>) -> Result<Own<'a>> {
  let stream = w.written_by(writer)?;
  let size = writable::measure(w, &stream, chunk)?;
  // The strategy may have done anything.
  if !writer.stream.get(w.engine()).by_ref().is_same(stream.object()) {
    return Err(w.invalid_state("Mismatched WritableStreams"));
  }
  match stream.status.get() {
    Status::Errored | Status::Erroring => return w.broken(stream.error.get(w.engine()).by_ref()),
    Status::Closed => return Err(w.invalid_state("WritableStream is closed")),
    Status::Writable if stream.is_closing() => return Err(w.invalid_state("WritableStream is closed")),
    Status::Writable => {},
  }
  let (promise, keep, fail) = w.engine().promise()?;
  let asked = Write::Promise(keep.into_raw(), fail.into_raw());
  writable::write(w, &stream, chunk, size, asked)?;
  Ok(promise)
}

pub(super) const CLASS: Defined = Defined {
  name: "WritableStreamDefaultWriter",
  length: 1,
  make: method!(|call, w| {
    let prototype = w.asked(call, P::Writer, "WritableStreamDefaultWriter")?;
    let stream = w.writable(call.arg_ref(0)).ok_or_else(|| {
      crate::node::check::invalid_type(w.ctx, "stream", "an instance of WritableStream", &call.arg(0))
    })?;
    Ok(acquire(w, &stream, prototype.by_ref())?.into_object())
  }),
  methods: &[
    (
      "abort",
      0,
      promising!(|call, w| {
        let writer = w.this_writer(call.this_ref())?;
        writable::abort(w, &w.written_by(&writer)?, call.arg_ref(0))
      }),
    ),
    (
      "close",
      0,
      promising!(|call, w| {
        let writer = w.this_writer(call.this_ref())?;
        let stream = w.written_by(&writer)?;
        if stream.is_closing() {
          return Err(w.invalid_state("Failure to close WritableStream"));
        }
        writable::close(w, &stream)
      }),
    ),
    (
      "releaseLock",
      0,
      method!(|call, w| {
        release(w, &w.this_writer(call.this_ref())?)?;
        Ok(w.undefined())
      }),
    ),
    (
      "write",
      0,
      promising!(|call, w| write(w, &w.this_writer(call.this_ref())?, call.arg_ref(0))),
    ),
  ],
  getters: &[
    (
      "closed",
      promising!(|call, w| w.this_writer(call.this_ref())?.closed.get(w)),
    ),
    (
      "desiredSize",
      method!(|call, w| {
        let writer = w.this_writer(call.this_ref())?;
        Ok(super::readable::room(w, w.written_by(&writer)?.room()))
      }),
    ),
    (
      "ready",
      promising!(|call, w| w.this_writer(call.this_ref())?.ready.get(w)),
    ),
  ],
};
