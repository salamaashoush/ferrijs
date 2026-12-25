//! `node:stream`, after Node 27's `lib/internal/streams`.
//!
//! A stream is an object of the script's class with two of ours on it,
//! `_readableState` and `_writableState`, which is where Node keeps them and
//! where libraries look. Each holds a [`State`] in Rust. What runs for every
//! chunk goes from one to the next without a call into the engine wherever the
//! script has put nothing of its own in between, which is looked at each time.

mod compose;
mod destroy;
mod duplex;
mod finished;
mod from;
mod iterate;
mod legacy;
mod operators;
mod pipeline;
mod readable;
mod state;
mod utils;
mod web;
mod writable;

use std::cell::Cell;
use std::rc::Rc;

use rquickjs::{Ctx, Function, JsLifetime, Object, Result, Value};

use super::events::emitter::{Emitters, emitters};
use super::{check, make_error};
use crate::buffer::coding::Coding;
use crate::uncaught::{Tick, tick};
use crate::utils::chars::Text;
use crate::utils::kept::{Kept, Kind, Record};
use crate::utils::native::{Args, Call, Native, native_raw};
use crate::utils::raw::{Engine, Name, Own, Ref};
use state::State;

macro_rules! names {
  ($($field:ident: $text:literal),+ $(,)?) => {
    /// The names streams use, made into atoms once.
    #[derive(JsLifetime)]
    pub(crate) struct Names<'js> {
      $(pub $field: Name<'js>,)+
    }

    impl<'js> Names<'js> {
      fn new(ctx: &Ctx<'js>) -> Result<Self> {
        Ok(Self { $($field: Name::new(ctx, $text)?,)+ })
      }
    }
  };
}

names! {
  r: "_readableState", w: "_writableState", events: "_events",
  read_: "_read", write_: "_write", writev_: "_writev", final_: "_final", destroy_: "_destroy",
  construct_: "_construct", transform_: "_transform", flush_: "_flush", closed_: "_closed",
  emit: "emit", on: "on", once: "once", pipe: "pipe", end: "end", destroy: "destroy", close: "close",
  abort: "abort", destroyed: "destroyed", closed: "closed", readable: "readable", writable: "writable",
  push: "push", resume: "resume", pause: "pause", read: "read", write: "write", unpipe: "unpipe",
  remove_listener: "removeListener", req: "req", request: "request",
  data: "data", error: "error", finish: "finish", prefinish: "prefinish", drain: "drain",
  aborted: "aborted", complete: "complete", length: "length", then: "then", value: "value", done: "done",
  next: "next", signal: "signal", errored: "errored", ended: "ended",
  finished: "finished", end_emitted: "endEmitted", error_emitted: "errorEmitted", auto_destroy: "autoDestroy",
  emit_close: "emitClose", pendingcb: "pendingcb", socket: "socket",
  set_header: "setHeader", allow_half_open: "allowHalfOpen", writable_ended: "writableEnded",
  writable_finished: "writableFinished", readable_ended: "readableEnded", writable_need_drain: "writableNeedDrain",
  writable_errored: "writableErrored", readable_errored: "readableErrored", readable_did_read: "readableDidRead",
  readable_aborted: "readableAborted", readable_object_mode: "readableObjectMode",
  writable_object_mode: "writableObjectMode", object_mode: "objectMode", high_water_mark: "highWaterMark",
  has_unpiped: "hasUnpiped", is_stdio: "_isStdio", code: "code", name: "name", utf8: "utf8", buffer: "buffer",
  empty: "", encoding: "encoding", get_reader: "getReader", get_writer: "getWriter",
  pipe_through: "pipeThrough", cancel: "cancel", stream: "stream", prepend_listener: "prependListener",
  slice: "slice", concat: "concat", subarray: "subarray", all_buffers: "allBuffers", errors: "errors",
  message: "message", to_string: "toString", prototype: "prototype", writable_high_water_mark: "writableHighWaterMark",
  readable_high_water_mark: "readableHighWaterMark",
}

/// What a realm that loaded the module keeps.
#[derive(JsLifetime)]
pub(crate) struct Streams<'js> {
  emitters: Rc<Emitters<'js>>,
  pub(crate) n: Names<'js>,
  states: Kind<State>,
  records: Kind<Record>,
  /// What the two kinds of state, and records, inherit.
  readable_state: Object<'js>,
  writable_state: Object<'js>,
  null: Value<'js>,
  /// `Object.prototype`, and what an iterator of ours inherits.
  plain: Value<'js>,
  iterator: Object<'js>,
  /// The prototypes of the classes.
  pub(crate) readable: Object<'js>,
  pub(crate) writable: Object<'js>,
  pub(crate) duplex: Object<'js>,
  pass_through: Object<'js>,
  /// Functions of ours that are looked for before they are called.
  ours: Ours<'js>,
  buffer: Value<'js>,
  buffer_from: Value<'js>,
  symbols: Symbols<'js>,
  /// The water marks a stream has when it asks for none.
  mark_bytes: Cell<f64>,
  told_bytes: Cell<bool>,
  mark_objects: Cell<f64>,
}

#[derive(JsLifetime)]
struct Ours<'js> {
  emit: Value<'js>,
  read: Value<'js>,
  push: Value<'js>,
  write: Value<'js>,
  destroyed: Value<'js>,
  transform_write: Value<'js>,
  transform_final: Value<'js>,
  pass: Value<'js>,
}

#[derive(JsLifetime)]
struct Symbols<'js> {
  destroyed: Name<'js>,
  errored: Name<'js>,
  readable: Name<'js>,
  writable: Name<'js>,
  disturbed: Name<'js>,
  iterator: Name<'js>,
  async_iterator: Name<'js>,
}

#[derive(JsLifetime)]
struct Loaded<'js>(Rc<Streams<'js>>);

pub(crate) fn streams<'js>(ctx: &Ctx<'js>) -> Result<Rc<Streams<'js>>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(Rc::clone(&loaded.0));
  }
  Err(rquickjs::Exception::throw_internal(ctx, "streams are not loaded"))
}

/// The realm's streams, for the length of a call.
#[derive(Clone, Copy)]
pub(crate) struct K<'a, 'js> {
  pub ctx: &'a Ctx<'js>,
  pub s: &'a Streams<'js>,
}

/// Run the body of a native function with the realm's streams at hand.
macro_rules! with {
  ($call:ident, $k:ident, $body:expr) => {{
    let streams = $crate::node::streams::streams($call.ctx())?;
    let $k = $crate::node::streams::K {
      ctx: $call.ctx(),
      s: &streams,
    };
    // Named, so that what it borrows is let go of before the streams are.
    let answer = $body;
    answer
  }};
}
/// The same for the body of a tick.
macro_rules! within {
  ($ctx:ident, $k:ident, $body:expr) => {{
    let streams = $crate::node::streams::streams($ctx)?;
    let $k = $crate::node::streams::K { ctx: $ctx, s: &streams };
    let answer = $body;
    answer
  }};
}
pub(crate) use {with, within};

pub(crate) type Stated<'c> = Kept<'c, State>;
type Rec<'c> = Kept<'c, Record>;

impl<'a, 'js> K<'a, 'js> {
  pub fn engine(self) -> Engine<'a> {
    Engine::new(self.ctx)
  }

  /// `stream._readableState`, where it is one of ours.
  pub fn r(self, stream: Ref<'_, '_>) -> Result<Option<Stated<'a>>> {
    self.state(stream, &self.s.n.r)
  }

  /// `stream._writableState`, where it is one of ours.
  pub fn w(self, stream: Ref<'_, '_>) -> Result<Option<Stated<'a>>> {
    self.state(stream, &self.s.n.w)
  }

  fn state(self, stream: Ref<'_, '_>, name: &Name<'js>) -> Result<Option<Stated<'a>>> {
    // SAFETY: the same value, for the life of this call's engine.
    let stream = self.here(stream);
    Ok(self.s.states.of(stream.get(name.id())?))
  }

  /// A borrowed value seen from this call.
  #[allow(unsafe_code)]
  pub fn here<'x>(self, value: Ref<'x, '_>) -> Ref<'x, 'a> {
    // SAFETY: there is one context, and the borrow stays as it was.
    unsafe { Ref::from_raw(self.engine(), value.raw()) }
  }

  fn readable_of(self, stream: Ref<'_, '_>) -> Result<Stated<'a>> {
    self
      .r(stream)?
      .ok_or_else(|| rquickjs::Exception::throw_type(self.ctx, "the stream has no _readableState of node:stream's"))
  }

  fn writable_of(self, stream: Ref<'_, '_>) -> Result<Stated<'a>> {
    self
      .w(stream)?
      .ok_or_else(|| rquickjs::Exception::throw_type(self.ctx, "the stream has no _writableState of node:stream's"))
  }

  /// `stream.emit(name, ...args)`, without the call where `emit` is ours.
  pub fn emit(self, stream: Ref<'_, '_>, name: &Name<'js>, args: &[Ref<'_, '_>]) -> Result<bool> {
    let emit = self.here(stream).get(self.s.n.emit.id())?;
    if emit.by_ref().is_same(Ref::of(&self.s.ours.emit)) {
      let mut room = [rquickjs::qjs::JS_UNDEFINED; 6];
      let args = Args::of(args, &mut room);
      return self
        .s
        .emitters
        .send(self.ctx, stream, name.id(), Ref::of(name.value()), args);
    }
    let mut all = vec![Ref::of(name.value())];
    all.extend(args.iter().map(|arg| self.here(*arg)));
    Ok(emit.by_ref().call(stream, &all)?.by_ref().is_true())
  }

  /// `stream[method](name, listener)`: `on`, `once` or `removeListener`.
  fn listening(self, stream: Ref<'_, '_>, method: &Name<'js>, name: &Name<'js>, listener: Ref<'_, '_>) -> Result<()> {
    self
      .here(stream)
      .invoke(method.id(), &[Ref::of(name.value()), listener])?;
    Ok(())
  }

  fn on(self, stream: Ref<'_, '_>, name: &Name<'js>, listener: Ref<'_, '_>) -> Result<()> {
    self.listening(stream, &self.s.n.on, name, listener)
  }

  fn once(self, stream: Ref<'_, '_>, name: &Name<'js>, listener: Ref<'_, '_>) -> Result<()> {
    self.listening(stream, &self.s.n.once, name, listener)
  }

  fn off(self, stream: Ref<'_, '_>, name: &Name<'js>, listener: Ref<'_, '_>) -> Result<()> {
    self.listening(stream, &self.s.n.remove_listener, name, listener)
  }

  fn listener_count(self, stream: Ref<'_, '_>, name: &Name<'js>) -> Result<u32> {
    self.s.emitters.count(stream, name.id())
  }

  fn tick(self, body: Tick, args: &[Ref<'_, '_>]) -> Result<()> {
    tick(self.ctx, body, args)
  }

  /// `process.nextTick(callback, ...args)`
  fn tick_call(self, callback: Ref<'_, '_>, args: &[Ref<'_, '_>]) -> Result<()> {
    let mut all = vec![self.here(callback)];
    all.extend(args.iter().map(|arg| self.here(*arg)));
    self.tick(
      |ctx, args| {
        if let [callback, args @ ..] = args {
          callback.call(Engine::new(ctx).undefined().by_ref(), args)?;
        }
        Ok(())
      },
      &all,
    )
  }

  fn call(self, function: Ref<'_, '_>, args: &[Ref<'_, '_>]) -> Result<Own<'a>> {
    self.here(function).call(self.engine().undefined().by_ref(), args)
  }

  fn record(self, size: usize) -> Result<Rec<'a>> {
    self
      .s
      .records
      .make(self.engine(), Ref::of(&self.s.null), Record::new(size))
  }

  /// A function over a record, and up to seven values more.
  fn over(self, record: &Rec<'_>, length: i32, body: Native) -> Result<Own<'a>> {
    native_raw(self.engine(), c"", length, &[record.object()], body)
  }

  /// The record a function made by [`Self::over`] holds.
  fn recorded(self, call: &Call<'_, 'js>) -> Result<Rec<'a>> {
    self
      .s
      .records
      .of(self.here(call.held_ref(0)).to_own())
      .ok_or_else(|| rquickjs::Exception::throw_internal(self.ctx, "a function without its record"))
  }

  /// An error as Node makes it, not thrown.
  fn error(self, kind: &str, code: &str, message: &str) -> Result<Own<'a>> {
    make_error(self.ctx, kind, Some(code), message).map(|error| Own::from_value(error, self.engine()))
  }

  /// `new AbortError(undefined, { cause: signal.reason })`
  fn abort_error(self, signal: Option<Ref<'_, '_>>) -> Result<Own<'a>> {
    let signal = signal.and_then(|signal| signal.to_value(self.ctx).into_object());
    check::abort_error(self.ctx, signal.as_ref()).map(|error| Own::from_value(error, self.engine()))
  }

  /// `aggregateTwoErrors(inner, outer)`: whichever there is, or both in one.
  fn both_errors(self, inner: Ref<'_, '_>, outer: Ref<'_, '_>) -> Result<Own<'a>> {
    let (inner, outer) = (self.here(inner), self.here(outer));
    if !inner.is_true() || !outer.is_true() || inner.is(outer) {
      return Ok(if inner.is_true() {
        inner.to_own()
      } else {
        outer.to_own()
      });
    }
    let errors = outer.get(self.s.n.errors.id())?;
    if errors.by_ref().is_array() {
      let end = errors.by_ref().len()?;
      errors.by_ref().put(end, inner.to_own())?;
      return Ok(outer.to_own());
    }
    let class: rquickjs::function::Constructor<'js> = self.ctx.globals().get("AggregateError")?;
    let message = outer.get(self.s.n.message.id())?.into_value(self.ctx);
    let list = vec![outer.to_value(self.ctx), inner.to_value(self.ctx)];
    let made: Value<'js> = class.construct((list, message))?;
    let made = Own::from_value(made, self.engine());
    made.by_ref().set(self.s.n.code.id(), outer.get(self.s.n.code.id())?)?;
    Ok(made)
  }

  /// What was thrown, as a value; an error that ends the script stays one.
  fn caught(self, error: rquickjs::Error) -> Result<Own<'a>> {
    crate::utils::native::caught(self.ctx, error).map(|error| Own::from_value(error, self.engine()))
  }

  fn throw(self, error: Own<'_>) -> rquickjs::Error {
    self.ctx.throw(error.into_value(self.ctx))
  }

  /// Whether a chunk is a `Buffer`.
  fn is_buffer(self, chunk: Ref<'_, '_>) -> Result<bool> {
    if chunk.bytes().is_none() {
      return Ok(false);
    }
    let prototype = self.here(chunk).prototype()?;
    Ok(prototype.by_ref().is_same(Ref::of(&self.s.buffer)) || chunk.inherits(Ref::of(&self.s.buffer))?)
  }

  /// `chunk.length`
  fn size(self, chunk: Ref<'_, '_>) -> Result<i64> {
    match chunk.bytes() {
      Some(bytes) => Ok(i64::try_from(bytes.len()).unwrap_or(i64::MAX)),
      None if chunk.is_string() => chunk.len().map(i64::from),
      None => {
        let length = self.here(chunk).get(self.s.n.length.id())?;
        #[allow(clippy::cast_possible_truncation)] // A length.
        Ok(length.by_ref().as_number().unwrap_or(0.0) as i64)
      },
    }
  }

  /// `Buffer.from(text, encoding)`
  pub fn buffer_from(self, text: Ref<'_, '_>, encoding: Ref<'_, '_>) -> Result<Own<'a>> {
    let utf8 = encoding.is_undefined() || encoding.is(Ref::of(self.s.n.utf8.value()));
    if utf8 && text.is_string() {
      let whole = super::render::with_text(&text.to_value(self.ctx), |bytes| {
        std::str::from_utf8(bytes).is_ok().then(|| bytes.to_vec())
      })?;
      if let Some(bytes) = whole {
        return self.buffer_of(bytes);
      }
    }
    self.call(Ref::of(&self.s.buffer_from), &[text, encoding])
  }

  fn buffer_of(self, bytes: Vec<u8>) -> Result<Own<'a>> {
    use rquickjs::IntoJs as _;
    let made = crate::buffer::Buffer(bytes).into_js(self.ctx)?;
    Ok(Own::from_value(made, self.engine()))
  }

  /// A view of any other kind as a `Buffer` over the same memory; `None` for
  /// what is no view.
  fn view(self, chunk: Ref<'_, '_>) -> Result<Option<Own<'a>>> {
    let value = chunk.to_value(self.ctx);
    let Some(object) = value.as_object() else {
      return Ok(None);
    };
    if !object.contains_key("byteOffset")? || !object.contains_key("buffer")? {
      return Ok(None);
    }
    let from: Function<'js> = self.s.buffer_from.get()?;
    let made: Value<'js> = from.call((
      object.get::<_, Value<'js>>("buffer")?,
      object.get::<_, Value<'js>>("byteOffset")?,
      object.get::<_, Value<'js>>("byteLength")?,
    ))?;
    Ok(Some(Own::from_value(made, self.engine())))
  }

  fn invalid_chunk(self, chunk: Ref<'_, '_>) -> Result<Own<'a>> {
    let message = format!(
      "The \"chunk\" argument must be of type string or an instance of Buffer, TypedArray, or DataView. Received {}",
      super::path::received(self.ctx, &chunk.to_value(self.ctx))
    );
    self.error("TypeError", "ERR_INVALID_ARG_TYPE", &message)
  }

  /// Whether `encoding` is one a `Buffer` knows.
  pub fn is_encoding(self, encoding: Ref<'_, '_>) -> Result<bool> {
    if encoding.is(Ref::of(self.s.n.utf8.value())) {
      return Ok(true);
    }
    if !encoding.is_string() {
      return Ok(false);
    }
    Ok(Coding::named(Text::of(encoding)?.bytes()).is_some())
  }

  fn unknown_encoding(self, encoding: Ref<'_, '_>) -> rquickjs::Error {
    let given = encoding.to_value(self.ctx);
    let shown = if given.is_object() {
      super::util::inspect_function(self.ctx).and_then(|inspect| inspect.call::<_, String>((given,)))
    } else {
      super::render::text_of(&given)
    };
    let shown = match shown {
      Ok(shown) => shown,
      Err(error) => return error,
    };
    super::coded(
      self.ctx,
      "TypeError",
      "ERR_UNKNOWN_ENCODING",
      &format!("Unknown encoding: {shown}"),
    )
  }
}

/// What `setDefaultHighWaterMark` was told for bytes, if it was.
pub(crate) fn user_high_water_mark(ctx: &Ctx<'_>) -> Result<Option<f64>> {
  let streams = streams(ctx)?;
  Ok(streams.told_bytes.get().then(|| streams.mark_bytes.get()))
}

/// Whether a stream has nothing to write and nothing in the way of its next
/// write, which would go through `write` of ours.
#[cfg(feature = "net")]
pub(crate) fn writes_nothing<'js>(ctx: &Ctx<'js>, stream: &Object<'js>) -> Result<bool> {
  let streams = streams(ctx)?;
  let k = K { ctx, s: &streams };
  let of = Ref::of(stream.as_value());
  let Some(state) = k.w(of)? else {
    return Ok(false);
  };
  Ok(
    state.is_at_rest()
      && of
        .get(streams.n.write.id())?
        .by_ref()
        .is_same(Ref::of(&streams.ours.write)),
  )
}

/// Whether it is a stream that takes what is written, of Node's or alike.
pub(crate) fn can_write<'js>(ctx: &Ctx<'js>, stream: &Value<'js>) -> Result<bool> {
  super::stream::stream_namespace(ctx)?;
  let streams = streams(ctx)?;
  Ok(utils::is_writable(K { ctx, s: &streams }, Ref::of(stream))? == Some(true))
}

/// Fail a stream as its own code would, for code outside of here.
pub(crate) fn error_or_destroy<'js>(ctx: &Ctx<'js>, stream: &Object<'js>, error: &Value<'js>) -> Result<()> {
  let streams = streams(ctx)?;
  let k = K { ctx, s: &streams };
  destroy::error_or_destroy(k, Ref::of(stream.as_value()), Ref::of(error), false)
}

/// Everything `node:stream` exports, on `Stream` itself.
pub(super) fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let events = crate::modules::events_namespace(ctx)?;
  let emitters = emitters(ctx)?;
  let object = || Object::new(ctx.clone());
  let child = |of: &Object<'js>| Object::new_proto(ctx.clone(), Some(of));
  let legacy = child(&emitters.prototype)?;
  let readable = child(&legacy)?;
  let writable = child(&legacy)?;
  let duplex = child(&readable)?;
  let transform = child(&duplex)?;
  let pass_through = child(&transform)?;
  let (readable_state, writable_state) = (object()?, object()?);
  let nothing = Value::new_undefined(ctx.clone());

  // The classes and their methods, which find the rest when they are called.
  let stream = legacy::define(ctx, &legacy)?;
  let base = events.clone();
  stream.set_prototype(Some(&base))?;
  let reader = readable::define(ctx, &readable, &readable_state)?;
  let writer = writable::define(ctx, &writable, &writable_state)?;
  let duplexes = duplex::define(ctx, &duplex, &writable)?;
  let transforms = duplex::define_transform(ctx, &transform)?;
  let passes = duplex::define_pass_through(ctx, &pass_through)?;
  for (class, of) in [
    (&reader, &stream),
    (&writer, &stream),
    (&duplexes, &reader),
    (&transforms, &duplexes),
    (&passes, &transforms),
  ] {
    class.set_prototype(of.as_object())?;
  }
  operators::define(&readable)?;

  let symbol: Object<'js> = ctx.globals().get("Symbol")?;
  let known = |name: &str| Name::of(&symbol.get::<_, Value<'js>>(name)?);
  let shared = |name: &str| {
    let shared: Function<'js> = symbol.get("for")?;
    Name::of(&shared.call::<_, Value<'js>>((name,))?)
  };
  let buffer: Object<'js> = ctx.globals().get("Buffer")?;
  let streams = Streams {
    n: Names::new(ctx)?,
    states: Kind::define(ctx)?,
    records: Kind::define(ctx)?,
    null: Value::new_null(ctx.clone()),
    plain: ctx.globals().get::<_, Object<'js>>("Object")?.get("prototype")?,
    iterator: iterate::prototype(ctx)?,
    ours: Ours {
      emit: emitters.prototype.get("emit")?,
      read: readable.get("read")?,
      push: readable.get("push")?,
      write: writable.get("write")?,
      destroyed: readable.get("_destroy")?,
      transform_write: transform.get("_write")?,
      transform_final: transform.get("_final")?,
      pass: pass_through.get("_transform")?,
    },
    emitters,
    readable_state,
    writable_state,
    readable,
    writable,
    duplex,
    pass_through,
    buffer: buffer.get("prototype")?,
    buffer_from: buffer.get("from")?,
    symbols: Symbols {
      destroyed: shared("nodejs.stream.destroyed")?,
      errored: shared("nodejs.stream.errored")?,
      readable: shared("nodejs.stream.readable")?,
      writable: shared("nodejs.stream.writable")?,
      disturbed: shared("nodejs.stream.disturbed")?,
      iterator: known("iterator")?,
      async_iterator: known("asyncIterator")?,
    },
    mark_bytes: Cell::new(65_536.0),
    told_bytes: Cell::new(false),
    mark_objects: Cell::new(16.0),
  };
  crate::utils::userdata::keep(ctx, Loaded(Rc::new(streams)));
  drop(nothing);

  let exports = stream.as_object().ok_or(rquickjs::Error::Unknown)?.clone();
  utils::define(&exports)?;
  exports.set("Readable", reader)?;
  exports.set("Writable", writer)?;
  exports.set("Duplex", duplexes)?;
  exports.set("Transform", transforms)?;
  exports.set("PassThrough", passes)?;
  duplex::define_pair(&exports)?;
  let promises = object()?;
  pipeline::define(&exports, &promises)?;
  finished::define(&exports, &promises)?;
  compose::define(&exports)?;
  exports.set("promises", promises)?;
  exports.set("Stream", stream)?;
  legacy::define_views(&exports)?;
  web::define(&exports)?;
  Ok(exports)
}
