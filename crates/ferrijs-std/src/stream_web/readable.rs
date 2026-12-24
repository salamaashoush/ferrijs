//! `ReadableStream`, and the controller of one that holds any kind of chunk.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rquickjs::{Coerced, Ctx, FromJs as _, Result, Value, qjs};

use super::bytes::{self, Bytes};
use super::queue::Queue;
use super::react::{Answer, Settled, Step, emptied, react};
use super::reader;
use super::source::{Feed, Pulled, Source};
use super::strategy::Strategy;
use super::{Defined, Flags, ILLEGAL, P, Stream, Values, W, from, iterate, method, pipe, promising, tee, transform};
use super::{views, within, writable};
use crate::node::check;
use crate::utils::kept::{Held, Slot};
use crate::utils::raw::{Own, Ref};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Status {
  #[default]
  Readable,
  Closed,
  Errored,
}

pub(super) const DISTURBED: u32 = 1;
/// Its chunks are bytes, and its controller a `ReadableByteStreamController`.
pub(super) const BYTES: u32 = 1 << 1;
/// It takes the memory of what is put in, as the proposal for `type: 'owning'` has it.
const OWNING: u32 = 1 << 2;
pub(super) const STARTED: u32 = 1 << 3;
pub(super) const PULLING: u32 = 1 << 4;
const PULL_AGAIN: u32 = 1 << 5;
pub(super) const CLOSE_REQUESTED: u32 = 1 << 6;

/// Where chunks come from.
#[derive(Clone, Default)]
pub(super) enum Algorithm {
  /// Nowhere, or nowhere any more.
  #[default]
  None,
  /// The functions the stream was made with.
  Script,
  Native(Rc<dyn Source>),
  /// The writable side of a transform.
  Transform,
  /// Another stream, by its first branch or its second.
  Tee(bool),
  /// An iterator.
  From,
}

#[derive(Default)]
pub(super) struct Readable {
  pub status: Cell<Status>,
  pub flags: Flags,
  pub error: Slot,
  pub reader: Slot,
  controller: Slot,
  /// What the algorithm works on: the script's source, the transform, the tee or
  /// the iterator.
  pub origin: Slot,
  pub pull: Slot,
  pub cancel: Slot,
  pub algorithm: RefCell<Algorithm>,
  pub queue: Queue,
  pub bytes: Bytes,
  pub watchers: Values,
}

impl Held for Readable {
  const NAME: &'static std::ffi::CStr = c"ReadableStream";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    for slot in [
      &self.error,
      &self.reader,
      &self.controller,
      &self.origin,
      &self.pull,
      &self.cancel,
    ] {
      visit(slot.raw());
    }
    self.queue.each(visit);
    self.bytes.each(visit);
    self.watchers.each(visit);
  }
}

impl Readable {
  pub fn is_readable(&self) -> bool {
    self.status.get() == Status::Readable
  }

  pub fn is_locked(&self) -> bool {
    !self.reader.is_empty()
  }

  pub fn is_bytes(&self) -> bool {
    self.flags.has(BYTES)
  }

  /// `CanCloseOrEnqueue`
  pub fn is_open(&self) -> bool {
    self.is_readable() && !self.flags.has(CLOSE_REQUESTED)
  }

  pub fn has_chunks(&self) -> bool {
    if self.is_bytes() {
      self.bytes.total.get() > 0
    } else {
      !self.queue.is_empty()
    }
  }

  /// `GetDesiredSize`
  pub fn room(&self) -> Option<f64> {
    match self.status.get() {
      Status::Errored => None,
      Status::Closed => Some(0.0),
      #[allow(clippy::cast_precision_loss)] // No memory is that large.
      Status::Readable if self.is_bytes() => Some(self.queue.mark.get() - self.bytes.total.get() as f64),
      Status::Readable => Some(self.queue.room()),
    }
  }

  /// `ClearAlgorithms`
  pub fn forget_source(&self, w: W<'_, '_>) {
    let gone = self.algorithm.take();
    drop(gone);
    for slot in [&self.origin, &self.pull, &self.cancel, &self.queue.size_of] {
      slot.clear(w.engine());
    }
  }
}

impl<'a> W<'a, '_> {
  pub(super) fn readable(self, value: Ref<'_, '_>) -> Option<Stream<'a>> {
    self.s.readables.of(self.own(value))
  }

  pub(super) fn this_readable(self, value: Ref<'_, '_>) -> Result<Stream<'a>> {
    self.readable(value).ok_or_else(|| self.invalid_this("ReadableStream"))
  }
}

/// A stream of ours, that no source has been given to yet.
pub(super) fn create<'a>(w: W<'a, '_>, prototype: Ref<'_, '_>, algorithm: Algorithm, mark: f64) -> Result<Stream<'a>> {
  let state = Readable {
    algorithm: RefCell::new(algorithm),
    ..Readable::default()
  };
  state.queue.mark.set(mark);
  w.s.readables.make(w.engine(), prototype, state)
}

/// The controller, made when it is first wanted: a source in Rust never does.
pub(super) fn controller<'a>(w: W<'a, '_>, stream: &Stream<'_>) -> Result<Own<'a>> {
  if stream.controller.is_empty() {
    let made = if stream.is_bytes() {
      w.link(&w.s.byte_controllers, P::ByteController, stream.object())?
    } else {
      w.link(&w.s.default_controllers, P::DefaultController, stream.object())?
    };
    stream.controller.put(made);
  }
  Ok(stream.controller.get(w.engine()))
}

fn construct<'a>(w: W<'a, '_>, prototype: Ref<'_, '_>, source: Ref<'_, '_>, strategy: Ref<'_, '_>) -> Result<Own<'a>> {
  let source = w.own(source);
  let source = source.by_ref();
  if !source.is_undefined() && !source.is_object() {
    return Err(check::invalid_type(
      w.ctx,
      "source",
      "of type object",
      &source.to_value(w.ctx),
    ));
  }
  let strategy = Strategy::read(w, strategy, "strategy")?;
  let stream = create(w, prototype, Algorithm::Script, 1.0)?;
  if source.is_undefined() {
    strategy.apply(w, &stream.queue, 1.0)?;
    react(w, Ok(Answer::Value(w.undefined())), stream.object(), Step::Started)?;
    return Ok(stream.into_object());
  }
  let auto = w.get(source, &w.s.n.auto_allocate)?;
  let auto = if auto.by_ref().is_undefined() {
    None
  } else {
    Some(views::whole(w, auto.by_ref(), "source.autoAllocateChunkSize")?)
  };
  stream.cancel.put(w.callback(source, &w.s.n.cancel, "source.cancel")?);
  stream.pull.put(w.callback(source, &w.s.n.pull, "source.pull")?);
  let start = w.callback(source, &w.s.n.start, "source.start")?;
  let kind = w.get(source, &w.s.n.kind)?;
  if !kind.by_ref().is_undefined() {
    let name = Coerced::<String>::from_js(w.ctx, kind.by_ref().to_value(w.ctx))?.0;
    match name.as_str() {
      "bytes" => stream.flags.set(BYTES),
      "owning" => stream.flags.set(OWNING),
      _ => return Err(w.invalid_value("TypeError", "source.type", kind.by_ref())),
    }
  }
  if stream.is_bytes() {
    if !strategy.size.by_ref().is_undefined() {
      return Err(w.invalid_value("RangeError", "strategy.size", strategy.size.by_ref()));
    }
    stream.queue.mark.set(strategy.mark(w, 0.0)?);
    if auto == Some(0) {
      return Err(w.invalid_value("TypeError", "source.autoAllocateChunkSize", w.engine().int(0).by_ref()));
    }
    stream.bytes.auto.set(auto.unwrap_or(0));
  } else {
    strategy.apply(w, &stream.queue, 1.0)?;
  }
  stream.origin.put(source.to_own());
  let started = if start.by_ref().is_undefined() {
    start
  } else {
    let controller = controller(w, &stream)?;
    start.by_ref().call(source, &[controller.by_ref()])?
  };
  react(w, Ok(Answer::Value(started)), stream.object(), Step::Started)?;
  Ok(stream.into_object())
}

pub(super) fn started(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let Some(stream) = w.readable(on) else {
    return Ok(());
  };
  match settled {
    Ok(_) => {
      stream.flags.set(STARTED);
      pull_if_needed(w, &stream)
    },
    Err(reason) => fail(w, &stream, reason.by_ref()),
  }
}

/// `CallPullIfNeeded`
pub(super) fn pull_if_needed(w: W<'_, '_>, stream: &Stream<'_>) -> Result<()> {
  if !stream.flags.has(STARTED) || !should_pull(w, stream) {
    return Ok(());
  }
  if stream.flags.has(PULLING) {
    stream.flags.set(PULL_AGAIN);
    return Ok(());
  }
  stream.flags.set(PULLING);
  let answer = ask(w, stream);
  react(w, answer, stream.object(), Step::Pulled)
}

/// `ShouldCallPull`, of a stream that has started.
pub(super) fn should_pull(w: W<'_, '_>, stream: &Stream<'_>) -> bool {
  if !stream.is_open() {
    return false;
  }
  if let Some(reader) = w.reader_of(stream)
    && reader.is_waiting()
  {
    return true;
  }
  stream.room().is_some_and(|room| room > 0.0)
}

fn ask<'a>(w: W<'a, '_>, stream: &Stream<'_>) -> Result<Answer<'a>> {
  let algorithm = stream.algorithm.borrow().clone();
  let nothing = || Ok(Answer::Value(w.undefined()));
  match algorithm {
    Algorithm::None => nothing(),
    Algorithm::Script => {
      let pull = stream.pull.get(w.engine());
      if pull.by_ref().is_undefined() {
        return nothing();
      }
      let controller = controller(w, stream)?;
      let source = stream.origin.get(w.engine());
      pull
        .by_ref()
        .call(source.by_ref(), &[controller.by_ref()])
        .map(Answer::Value)
    },
    Algorithm::Native(source) => match source.pull(w.ctx, &Feed::new(w.ctx, stream.object()))? {
      Pulled::Now => nothing(),
      Pulled::Later => Ok(Answer::Later),
    },
    Algorithm::Transform => transform::pull(w, stream.origin.get(w.engine()).by_ref()),
    Algorithm::Tee(second) => {
      tee::pull(w, stream.origin.get(w.engine()).by_ref(), second)?;
      nothing()
    },
    Algorithm::From => from::pull(w, stream),
  }
}

pub(super) fn pulled(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let Some(stream) = w.readable(on) else {
    return Ok(());
  };
  if let Err(reason) = settled {
    return fail(w, &stream, reason.by_ref());
  }
  stream.flags.unset(PULLING);
  if stream.flags.take(PULL_AGAIN) {
    pull_if_needed(w, &stream)?;
  }
  Ok(())
}

/// Take the chunk that is next, of a stream that has one.
pub(super) fn take_chunk<'a>(w: W<'a, '_>, stream: &Stream<'_>) -> Result<Own<'a>> {
  if stream.is_bytes() {
    return bytes::take_chunk(w, stream);
  }
  let chunk = stream.queue.pop(w).unwrap_or_else(|| w.undefined());
  if stream.flags.has(CLOSE_REQUESTED) && stream.queue.is_empty() {
    stream.forget_source(w);
    close(w, stream)?;
  } else {
    pull_if_needed(w, stream)?;
  }
  Ok(chunk)
}

/// `ReadableStreamDefaultControllerEnqueue`, of a stream that is open.
pub(super) fn enqueue(w: W<'_, '_>, stream: &Stream<'_>, chunk: Own<'_>) -> Result<()> {
  if let Some(request) = w.reader_of(stream).and_then(|reader| reader.next_request()) {
    request.chunk(w, chunk)?;
  } else {
    let queued = stream
      .queue
      .measure(w, chunk.by_ref())
      .and_then(|size| stream.queue.push(w, chunk, size));
    if let Err(error) = queued {
      let error = w.caught(error)?;
      fail(w, stream, error.by_ref())?;
      return Err(w.throw(error.by_ref()));
    }
  }
  pull_if_needed(w, stream)
}

/// `ReadableStreamDefaultControllerClose`, of a stream that is open.
pub(super) fn request_close(w: W<'_, '_>, stream: &Stream<'_>) -> Result<()> {
  stream.flags.set(CLOSE_REQUESTED);
  if stream.queue.is_empty() {
    stream.forget_source(w);
    close(w, stream)?;
  }
  Ok(())
}

/// The controller's `error`, of either kind.
pub(super) fn fail(w: W<'_, '_>, stream: &Stream<'_>, reason: Ref<'_, '_>) -> Result<()> {
  if !stream.is_readable() {
    return Ok(());
  }
  stream.queue.clear(w);
  stream.bytes.clear(w);
  stream.forget_source(w);
  // `ReadableStreamError`
  stream.status.set(Status::Errored);
  stream.error.put(w.own(reason));
  if let Some(reader) = w.reader_of(stream) {
    reader.closed.fail(w, reason)?;
    reader::fail_requests(w, &reader, reason)?;
    pipe::notice(w, &reader.pipe)?;
  }
  tell(w, &stream.watchers, Some(reason))
}

/// `ReadableStreamClose`
pub(super) fn close(w: W<'_, '_>, stream: &Stream<'_>) -> Result<()> {
  stream.status.set(Status::Closed);
  if let Some(reader) = w.reader_of(stream) {
    reader.closed.keep(w)?;
    if !reader.byob {
      while let Some(request) = reader.next_request() {
        request.close(w, None)?;
      }
    }
    pipe::notice(w, &reader.pipe)?;
  }
  tell(w, &stream.watchers, None)
}

/// Tell those who wait for the end, each in a microtask of its own.
pub(super) fn tell(w: W<'_, '_>, watchers: &Values, error: Option<Ref<'_, '_>>) -> Result<()> {
  for watcher in watchers.take(w) {
    let mut args = vec![watcher.by_ref()];
    args.extend(error.map(|error| w.here(error)));
    crate::uncaught::tick(
      w.ctx,
      |ctx, args| {
        if let [watcher, args @ ..] = args {
          watcher.call(crate::utils::raw::Engine::new(ctx).undefined().by_ref(), args)?;
        }
        Ok(())
      },
      &args,
    )?;
  }
  Ok(())
}

/// `ReadableStreamCancel`
pub(super) fn cancel<'a>(w: W<'a, '_>, stream: &Stream<'_>, reason: Ref<'_, '_>) -> Result<Own<'a>> {
  stream.flags.set(DISTURBED);
  match stream.status.get() {
    Status::Closed => return w.kept(),
    Status::Errored => return w.broken(stream.error.get(w.engine()).by_ref()),
    Status::Readable => {},
  }
  close(w, stream)?;
  if let Some(reader) = w.reader_of(stream)
    && reader.byob
  {
    while let Some(request) = reader.next_request() {
      request.close(w, None)?;
    }
  }
  stream.queue.clear(w);
  stream.bytes.clear(w);
  let answer = ask_to_cancel(w, stream, reason);
  stream.forget_source(w);
  let answer = match answer {
    Ok(answer) => answer,
    Err(error) => w.broken(w.caught(error)?.by_ref())?,
  };
  emptied(w, &answer)
}

fn ask_to_cancel<'a>(w: W<'a, '_>, stream: &Stream<'_>, reason: Ref<'_, '_>) -> Result<Own<'a>> {
  let algorithm = stream.algorithm.borrow().clone();
  let origin = stream.origin.get(w.engine());
  match algorithm {
    Algorithm::None => Ok(w.undefined()),
    Algorithm::Script => {
      let cancel = stream.cancel.get(w.engine());
      if cancel.by_ref().is_undefined() {
        return Ok(cancel);
      }
      cancel.by_ref().call(origin.by_ref(), &[w.here(reason)])
    },
    Algorithm::Native(source) => {
      source.cancel();
      Ok(w.undefined())
    },
    Algorithm::Transform => transform::cancel(w, origin.by_ref(), reason),
    Algorithm::Tee(second) => tee::cancel(w, origin.by_ref(), second, reason),
    Algorithm::From => from::cancel(w, stream, reason),
  }
}

/// Take over the memory of a chunk, for a stream that owns what it holds.
fn take_over<'a>(w: W<'a, '_>, stream: &Stream<'_>, chunk: Ref<'_, '_>, options: Ref<'_, '_>) -> Result<Own<'a>> {
  let mut taken = w.own(chunk);
  let Some(options) = w.dictionary(options, "options")? else {
    return Ok(taken);
  };
  let list = w.get(options.by_ref(), &w.s.n.transfer)?;
  if !list.by_ref().is_array() {
    return Ok(taken);
  }
  let count = list.by_ref().len()?;
  if count > 0 && !stream.flags.has(OWNING) {
    return Err(rquickjs::Exception::throw_type(
      w.ctx,
      "only a stream of type 'owning' takes over the memory of its chunks",
    ));
  }
  for at in 0..count {
    let buffer = list.by_ref().at(at)?;
    if !views::is_buffer(buffer.by_ref()) {
      return Err(rquickjs::Exception::throw_type(
        w.ctx,
        "transfer list item is not an ArrayBuffer",
      ));
    }
    let moved = views::transfer(w, buffer.by_ref())?;
    if buffer.by_ref().is_same(chunk) {
      taken = moved;
    }
  }
  Ok(taken)
}

fn get_reader<'a>(w: W<'a, '_>, this: Ref<'_, '_>, options: Ref<'_, '_>) -> Result<Own<'a>> {
  let stream = w.this_readable(this)?;
  let mode = match w.dictionary(options, "options")? {
    Some(options) => w.get(options.by_ref(), &w.s.n.mode)?,
    None => w.undefined(),
  };
  let byob = if mode.by_ref().is_undefined() {
    false
  } else if Coerced::<String>::from_js(w.ctx, mode.by_ref().to_value(w.ctx))?.0 == "byob" {
    true
  } else {
    return Err(w.invalid_value("TypeError", "options.mode", mode.by_ref()));
  };
  let prototype = w.prototype(if byob { P::ByobReader } else { P::DefaultReader });
  Ok(reader::acquire(w, &stream, byob, prototype)?.into_object())
}

pub(super) const CLASS: Defined = Defined {
  name: "ReadableStream",
  length: 0,
  make: method!(|call, w| {
    let prototype = w.asked(call, P::Readable, "ReadableStream")?;
    construct(w, prototype.by_ref(), call.arg_ref(0), call.arg_ref(1))
  }),
  methods: &[
    (
      "cancel",
      0,
      promising!(|call, w| {
        let stream = w.this_readable(call.this_ref())?;
        if stream.is_locked() {
          return Err(w.invalid_state("ReadableStream is locked"));
        }
        cancel(w, &stream, call.arg_ref(0))
      }),
    ),
    (
      "getReader",
      0,
      method!(|call, w| get_reader(w, call.this_ref(), call.arg_ref(0))),
    ),
    (
      "pipeThrough",
      1,
      method!(|call, w| pipe::through(w, call.this_ref(), call.arg_ref(0), call.arg_ref(1))),
    ),
    (
      "pipeTo",
      1,
      promising!(|call, w| pipe::to(w, call.this_ref(), call.arg_ref(0), call.arg_ref(1))),
    ),
    (
      "tee",
      0,
      method!(|call, w| {
        let stream = w.this_readable(call.this_ref())?;
        let (one, other) = tee::tee(w, &stream)?;
        w.engine().list(&[one.object(), other.object()])
      }),
    ),
    (
      "values",
      0,
      method!(|call, w| iterate::values(w, call.this_ref(), call.arg_ref(0))),
    ),
  ],
  getters: &[(
    "locked",
    method!(|call, w| {
      let stream = w.this_readable(call.this_ref())?;
      Ok(w.engine().bool(stream.is_locked()))
    }),
  )],
};

impl<'a> W<'a, '_> {
  fn this_controller(self, this: Ref<'_, '_>) -> Result<Stream<'a>> {
    self.linked(
      &self.s.default_controllers,
      &self.s.readables,
      this,
      "ReadableStreamDefaultController",
    )
  }
}

pub(super) const CONTROLLER: Defined = Defined {
  name: "ReadableStreamDefaultController",
  length: 0,
  make: ILLEGAL,
  methods: &[
    (
      "close",
      0,
      method!(|call, w| {
        let stream = w.this_controller(call.this_ref())?;
        if !stream.is_open() {
          return Err(w.invalid_state("Controller is already closed"));
        }
        request_close(w, &stream)?;
        Ok(w.undefined())
      }),
    ),
    (
      "enqueue",
      0,
      method!(|call, w| {
        let stream = w.this_controller(call.this_ref())?;
        let chunk = if stream.flags.has(OWNING) || call.arg_ref(1).is_object() {
          take_over(w, &stream, call.arg_ref(0), call.arg_ref(1))?
        } else {
          w.own(call.arg_ref(0))
        };
        if !stream.is_open() {
          return Err(w.invalid_state("Controller is already closed"));
        }
        enqueue(w, &stream, chunk)?;
        Ok(w.undefined())
      }),
    ),
    (
      "error",
      0,
      method!(|call, w| {
        let stream = w.this_controller(call.this_ref())?;
        fail(w, &stream, call.arg_ref(0))?;
        Ok(w.undefined())
      }),
    ),
  ],
  getters: &[(
    "desiredSize",
    method!(|call, w| {
      let stream = w.this_controller(call.this_ref())?;
      Ok(room(w, stream.room()))
    }),
  )],
};

pub(super) fn room<'a>(w: W<'a, '_>, room: Option<f64>) -> Own<'a> {
  room.map_or_else(|| w.engine().null(), |room| w.engine().number(room))
}

/// How a stream of either kind stands.
pub(crate) enum Standing<'js> {
  Open,
  /// With its error if it had one.
  Over(Option<Value<'js>>),
}

/// Have `watcher` called once a stream is over, with its error if it has one.
/// `None` for what is no stream of the web's.
pub(crate) fn watch<'js>(ctx: &Ctx<'js>, stream: &Value<'js>, watcher: &Value<'js>) -> Result<Option<Standing<'js>>> {
  within(ctx, |w| {
    let (over, error, watchers): (bool, Option<Value<'js>>, &Values);
    let (readable, writes) = (w.readable(Ref::of(stream)), w.writable(Ref::of(stream)));
    if let Some(stream) = &readable {
      over = !stream.is_readable();
      error = (stream.status.get() == Status::Errored).then(|| stream.error.get(w.engine()).into_value(ctx));
      watchers = &stream.watchers;
    } else if let Some(stream) = &writes {
      (over, error) = writable::standing(w, stream);
      watchers = &stream.watchers;
    } else {
      return Ok(None);
    }
    if over {
      return Ok(Some(Standing::Over(error)));
    }
    watchers.add(w.own(Ref::of(watcher)));
    Ok(Some(Standing::Open))
  })
}

/// Fail a stream of either kind, as its controller would.
pub(crate) fn fail_from_outside<'js>(ctx: &Ctx<'js>, stream: &Value<'js>, error: &Value<'js>) -> Result<()> {
  within(ctx, |w| {
    if let Some(stream) = w.readable(Ref::of(stream)) {
      return fail(w, &stream, Ref::of(error));
    }
    match w.writable(Ref::of(stream)) {
      Some(stream) => writable::fail(w, &stream, Ref::of(error)),
      None => Ok(()),
    }
  })
}
