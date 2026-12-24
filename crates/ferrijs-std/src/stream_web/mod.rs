//! The web's streams: `ReadableStream`, `WritableStream` and `TransformStream`,
//! after the [Streams Standard](https://streams.spec.whatwg.org).
//!
//! A stream and its controller are one state in Rust, whose values the
//! collector follows; the controller a script sees is a small object that leads
//! to it. Within that state three things keep a chunk cheap:
//!
//! - The standard reacts to promises that are settled when it looks at them. Such
//!   a reaction is one microtask, so that is what is queued, and no promise is
//!   made: see `react`.
//! - `read()` has nothing to wait for when a chunk is there, or when `pull` puts
//!   one there before it returns. Its promise is then made settled.
//! - `closed` and `ready` exist once a script asks for them: see `promised`.

use std::ops::Deref;
use std::rc::Rc;

use rquickjs::object::Property;
use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

use crate::node::{coded, make_error};
use crate::utils::kept::{Held, Kept, Kind, Slot};
use crate::utils::native::{Call, Native, class, getter, methods, native};
use crate::utils::primordials::Primordial;
use crate::utils::raw::{Engine, Name, Own, Ref};

mod bytes;
mod from;
mod iterate;
mod pipe;
mod promised;
mod queue;
mod react;
mod readable;
mod reader;
pub(crate) mod show;
mod source;
mod strategy;
mod tee;
mod transform;
mod views;
mod writable;
mod writer;

#[cfg(test)]
mod tests;

pub(crate) use readable::{Standing, fail_from_outside as fail, watch};
pub use source::{Feed, Outlet, Pulled, ReadableStream, Reader, Source, Transformer, transform_stream};

use bytes::ByobRequest;
use iterate::Iterating;
use pipe::Pipe;
use readable::Readable;
use reader::Reading;
use tee::Tee;
use transform::Transform;
use writable::Writable;
use writer::Writing;

/// What a controller is to a script: a way to its stream.
struct Link(Slot);

impl Held for Link {
  const NAME: &'static std::ffi::CStr = c"StreamController";

  fn each(&self, visit: &mut dyn FnMut(rquickjs::qjs::JSValue)) {
    visit(self.0.raw());
  }
}

macro_rules! names {
  ($($name:ident: $text:literal),* $(,)?) => {
    struct Names<'js> { $($name: Name<'js>),* }

    impl<'js> Names<'js> {
      fn new(ctx: &Ctx<'js>) -> Result<Self> {
        Ok(Self { $($name: Name::new(ctx, $text)?),* })
      }
    }
  };
}

names! {
  start: "start", pull: "pull", cancel: "cancel", kind: "type", auto_allocate: "autoAllocateChunkSize",
  write: "write", close: "close", abort: "abort", transform: "transform", flush: "flush",
  readable_type: "readableType", writable_type: "writableType", high_water_mark: "highWaterMark", size: "size",
  value: "value", done: "done", byte_length: "byteLength", next: "next", returns: "return", mode: "mode", min: "min",
  prevent_cancel: "preventCancel", prevent_abort: "preventAbort", prevent_close: "preventClose", signal: "signal",
  readable: "readable", writable: "writable", transfer: "transfer", prototype: "prototype", reason: "reason",
}

/// The prototypes, in the order of [`Web::prototypes`].
#[derive(Clone, Copy)]
enum P {
  Readable,
  DefaultReader,
  ByobReader,
  DefaultController,
  ByteController,
  ByobRequest,
  Writable,
  Writer,
  WritableController,
  Transform,
  TransformController,
  ByteLength,
  Count,
}

pub(crate) struct Web<'js> {
  n: Names<'js>,
  prototypes: Vec<Value<'js>>,
  readables: Kind<Readable>,
  readers: Kind<Reading>,
  sinks: Kind<Writable>,
  writers: Kind<Writing>,
  transforms: Kind<Transform>,
  default_controllers: Kind<Link>,
  byte_controllers: Kind<Link>,
  writable_controllers: Kind<Link>,
  transform_controllers: Kind<Link>,
  byob_requests: Kind<ByobRequest>,
  marks: Kind<strategy::Mark>,
  tees: Kind<Tee>,
  pipes: Kind<Pipe>,
  iterators: Kind<Iterating>,
  /// Of the async iterators, made with the first of them.
  iterator: std::cell::OnceCell<Value<'js>>,
  null: Value<'js>,
  plain: Value<'js>,
  /// The `size` functions of the two strategies, which are never called for.
  size_bytes: Value<'js>,
  size_one: Value<'js>,
  views: views::Views<'js>,
  async_iterator: Name<'js>,
  sync_iterator: Name<'js>,
}

/// The realm's web streams, made with the first of the classes that is looked at.
#[derive(Clone)]
pub(crate) struct Loaded<'js>(Rc<Web<'js>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

impl<'js> Primordial<'js> for Loaded<'js> {
  const LAZY_GLOBAL: Option<&'static str> = Some("ReadableStream");

  fn new(ctx: &Ctx<'js>) -> Result<Self> {
    Web::new(ctx).map(|web| Self(Rc::new(web)))
  }
}

fn web<'js>(ctx: &Ctx<'js>) -> Result<Rc<Web<'js>>> {
  Loaded::get(ctx).map(|loaded| Rc::clone(&loaded.0))
}

/// The realm's web streams, for the length of a call.
#[derive(Clone, Copy)]
pub(crate) struct W<'a, 'js> {
  ctx: &'a Ctx<'js>,
  s: &'a Web<'js>,
}

/// Run `body` with the realm's web streams at hand.
fn within<'js, T>(ctx: &Ctx<'js>, body: impl for<'a> FnOnce(W<'a, 'js>) -> Result<T>) -> Result<T> {
  let web = web(ctx)?;
  body(W { ctx, s: &web })
}

/// A native method: its body sees the call and the realm's web streams, and
/// answers with a value of the call's.
macro_rules! method {
  (|$call:ident, $w:ident| $body:expr) => {
    |call| {
      let $call = &call;
      let web = $crate::stream_web::web(call.ctx())?;
      let $w = $crate::stream_web::W {
        ctx: call.ctx(),
        s: &web,
      };
      let answer: rquickjs::Result<$crate::utils::raw::Own<'_>> = $body;
      answer.map(|answer| call.give(answer))
    }
  };
}

/// The same for one that answers with a promise, and fails through it.
macro_rules! promising {
  (|$call:ident, $w:ident| $body:expr) => {
    |call| {
      let $call = &call;
      let web = $crate::stream_web::web(call.ctx())?;
      let $w = $crate::stream_web::W {
        ctx: call.ctx(),
        s: &web,
      };
      let answer: rquickjs::Result<$crate::utils::raw::Own<'_>> = $crate::stream_web::attempt(|| $body);
      let answer = match answer {
        Ok(answer) => answer,
        Err(error) => $w.broken($w.caught(error)?.by_ref())?,
      };
      Ok(call.give(answer))
    }
  };
}
use {method, promising};

/// Where a `?` of a method's body ends.
fn attempt<T>(body: impl FnOnce() -> Result<T>) -> Result<T> {
  body()
}

type Stream<'a> = Kept<'a, Readable>;

impl<'a, 'js> W<'a, 'js> {
  fn engine(self) -> Engine<'a> {
    Engine::new(self.ctx)
  }

  /// A borrowed value seen from this call.
  #[allow(unsafe_code)]
  fn here<'x>(self, value: Ref<'x, '_>) -> Ref<'x, 'a> {
    // SAFETY: there is one context, and the borrow stays as it was.
    unsafe { Ref::from_raw(self.engine(), value.raw()) }
  }

  fn own(self, value: Ref<'_, '_>) -> Own<'a> {
    self.here(value).to_own()
  }

  fn undefined(self) -> Own<'a> {
    self.engine().undefined()
  }

  fn prototype(self, of: P) -> Ref<'a, 'a> {
    Ref::of(&self.s.prototypes[of as usize])
  }

  fn get(self, object: Ref<'_, '_>, name: &Name<'js>) -> Result<Own<'a>> {
    self.here(object).get(name.id())
  }

  /// A promise kept with `undefined`.
  fn kept(self) -> Result<Own<'a>> {
    self.engine().settled(self.undefined().by_ref(), true)
  }

  fn broken(self, reason: Ref<'_, '_>) -> Result<Own<'a>> {
    self.engine().settled(reason, false)
  }

  /// `{ value, done }`
  fn result(self, value: Own<'_>, done: bool) -> Result<Own<'a>> {
    let made = self.engine().object(Ref::of(&self.s.plain))?;
    made.by_ref().define(self.s.n.value.id(), value)?;
    made.by_ref().define(self.s.n.done.id(), self.engine().bool(done))?;
    Ok(made)
  }

  /// What was thrown, as a value; an error that ends the script stays one.
  fn caught(self, error: rquickjs::Error) -> Result<Own<'a>> {
    crate::utils::native::caught(self.ctx, error).map(|error| Own::from_value(error, self.engine()))
  }

  fn throw(self, error: Ref<'_, '_>) -> rquickjs::Error {
    self.ctx.throw(error.to_value(self.ctx))
  }

  /// `ERR_INVALID_STATE`, not thrown.
  fn state_error(self, message: &str) -> Result<Own<'a>> {
    make_error(
      self.ctx,
      "TypeError",
      Some("ERR_INVALID_STATE"),
      &format!("Invalid state: {message}"),
    )
    .map(|error| Own::from_value(error, self.engine()))
  }

  fn invalid_state(self, message: &str) -> rquickjs::Error {
    coded(
      self.ctx,
      "TypeError",
      "ERR_INVALID_STATE",
      &format!("Invalid state: {message}"),
    )
  }

  fn invalid_this(self, class: &str) -> rquickjs::Error {
    let message = format!("Value of \"this\" must be of type {class}");
    coded(self.ctx, "TypeError", "ERR_INVALID_THIS", &message)
  }

  /// `ERR_INVALID_ARG_VALUE`
  fn invalid_value(self, kind: &str, name: &str, value: Ref<'_, '_>) -> rquickjs::Error {
    let shown = crate::node::util::inspect_function(self.ctx)
      .and_then(|inspect| inspect.call::<_, String>((value.to_value(self.ctx),)));
    let shown = match shown {
      Ok(shown) => shown,
      Err(error) => return error,
    };
    let what = if name.contains('.') { "property" } else { "argument" };
    let message = format!("The {what} '{name}' is invalid. Received {shown}");
    coded(self.ctx, kind, "ERR_INVALID_ARG_VALUE", &message)
  }

  /// A dictionary: `undefined` and `null` are an empty one.
  fn dictionary(self, value: Ref<'_, '_>, name: &str) -> Result<Option<Own<'a>>> {
    if value.is_nullish() {
      return Ok(None);
    }
    if value.is_object() {
      return Ok(Some(self.own(value)));
    }
    Err(crate::node::check::invalid_type(
      self.ctx,
      name,
      "of type object",
      &value.to_value(self.ctx),
    ))
  }

  /// A member that is a function, `undefined` where there is none.
  fn callback(self, object: Ref<'_, '_>, member: &Name<'js>, name: &str) -> Result<Own<'a>> {
    let found = self.get(object, member)?;
    if found.by_ref().is_undefined() || found.by_ref().is_function() {
      return Ok(found);
    }
    let found = found.into_value(self.ctx);
    Err(crate::node::check::invalid_type(
      self.ctx,
      name,
      "of type function",
      &found,
    ))
  }

  /// The prototype `new` asks for: that of the class it was used on.
  fn asked(self, call: &Call<'_, 'js>, of: P, class: &str) -> Result<Own<'a>> {
    let this = call.this_ref();
    if !this.is_function() {
      let message = format!("Class constructor {class} cannot be invoked without 'new'");
      return Err(rquickjs::Exception::throw_type(self.ctx, &message));
    }
    let asked = self.get(this, &self.s.n.prototype)?;
    Ok(if asked.by_ref().is_object() {
      asked
    } else {
      self.prototype(of).to_own()
    })
  }

  fn link(self, kind: &Kind<Link>, prototype: P, to: Ref<'_, '_>) -> Result<Own<'a>> {
    let link = Link(Slot::default());
    link.0.put(self.own(to));
    Ok(kind.make(self.engine(), self.prototype(prototype), link)?.into_object())
  }

  /// The stream a controller leads to.
  fn linked<T: Held>(self, kind: &Kind<Link>, to: &Kind<T>, link: Ref<'_, '_>, class: &str) -> Result<Kept<'a, T>> {
    kind
      .of(self.own(link))
      .and_then(|link| to.of(link.0.get(self.engine())))
      .ok_or_else(|| self.invalid_this(class))
  }

  /// Settle a promise through one of the functions that were made with it.
  fn settle(self, function: Ref<'_, '_>, value: Ref<'_, '_>) -> Result<()> {
    if function.is_function() {
      self
        .here(function)
        .call(self.undefined().by_ref(), &[self.here(value)])?;
    }
    Ok(())
  }
}

const ILLEGAL: Native = |call| {
  Err(coded(
    call.ctx(),
    "TypeError",
    "ERR_ILLEGAL_CONSTRUCTOR",
    "Illegal constructor",
  ))
};

/// A class as the web defines one: its members enumerable, on a prototype that
/// says what it is.
struct Defined {
  name: &'static str,
  length: i32,
  make: Native,
  methods: &'static [(&'static str, i32, Native)],
  getters: &'static [(&'static str, Native)],
}

/// In the order of [`P`].
const CLASSES: [Defined; 13] = [
  readable::CLASS,
  reader::DEFAULT,
  reader::BYOB,
  readable::CONTROLLER,
  bytes::CONTROLLER,
  bytes::REQUEST,
  writable::CLASS,
  writer::CLASS,
  writable::CONTROLLER,
  transform::CLASS,
  transform::CONTROLLER,
  strategy::BYTE_LENGTH,
  strategy::COUNT,
];

impl<'js> Web<'js> {
  fn new(ctx: &Ctx<'js>) -> Result<Self> {
    let symbol: Object<'js> = ctx.globals().get("Symbol")?;
    let known = |name: &str| Name::of(&symbol.get::<_, Value<'js>>(name)?);
    let mut prototypes = Vec::with_capacity(CLASSES.len());
    for defined in &CLASSES {
      let prototype = Object::new(ctx.clone())?;
      methods(&prototype, true, defined.methods)?;
      for (name, body) in defined.getters {
        getter(&prototype, true, name, *body)?;
      }
      prototype.prop(
        rquickjs::atom::PredefinedAtom::SymbolToStringTag,
        Property::from(defined.name).configurable(),
      )?;
      show::define(&prototype, prototypes.len())?;
      prototypes.push(prototype.into_value());
    }
    Ok(Self {
      n: Names::new(ctx)?,
      prototypes,
      readables: Kind::define(ctx)?,
      readers: Kind::define(ctx)?,
      sinks: Kind::define(ctx)?,
      writers: Kind::define(ctx)?,
      transforms: Kind::define(ctx)?,
      default_controllers: Kind::define(ctx)?,
      byte_controllers: Kind::define(ctx)?,
      writable_controllers: Kind::define(ctx)?,
      transform_controllers: Kind::define(ctx)?,
      byob_requests: Kind::define(ctx)?,
      marks: Kind::define(ctx)?,
      tees: Kind::define(ctx)?,
      pipes: Kind::define(ctx)?,
      iterators: Kind::define(ctx)?,
      iterator: std::cell::OnceCell::new(),
      null: Value::new_null(ctx.clone()),
      plain: ctx.globals().get::<_, Object<'js>>("Object")?.get("prototype")?,
      size_bytes: native(ctx, "size", 1, &[], strategy::SIZE_BYTES)?.into_value(),
      size_one: native(ctx, "size", 0, &[], strategy::SIZE_ONE)?.into_value(),
      views: views::Views::new(ctx)?,
      async_iterator: known("asyncIterator")?,
      sync_iterator: known("iterator")?,
    })
  }
}

/// Keeps the engine's shape for a promise in use. It drops one that no object
/// has, and every asynchronous run would build it anew, some 200 instructions.
#[derive(JsLifetime)]
struct PromiseShape<'js>(#[allow(dead_code, reason = "it is there to be there")] Value<'js>);

/// Reserve the place of what [`init`] makes, for a realm that installs the
/// streams lazily: see `crate::utils::primordials::Reserved`.
pub(crate) fn reserve_primordials(ctx: &Ctx<'_>) -> Result<()> {
  keep_shape(ctx)?;
  Loaded::reserve(ctx);
  Ok(())
}

fn keep_shape(ctx: &Ctx<'_>) -> Result<()> {
  if ctx.userdata::<PromiseShape<'_>>().is_none() {
    let engine = Engine::new(ctx);
    let promise = engine.settled(engine.undefined().by_ref(), true)?.into_value(ctx);
    let _ = ctx.store_userdata(PromiseShape(promise));
  }
  Ok(())
}

/// Define the classes on the global object.
pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  Loaded::init(ctx)?;
  within(ctx, |w| {
    let globals = ctx.globals();
    for (defined, prototype) in CLASSES.iter().zip(&w.s.prototypes) {
      let prototype: Object<'_> = prototype.get()?;
      let made = class(ctx, defined.name, defined.length, &prototype, &[], defined.make)?;
      if defined.name == readable::CLASS.name {
        let methods: &[(&str, i32, Native)] = &[("from", 1, from::FROM)];
        crate::utils::native::methods(made.as_object().ok_or(rquickjs::Error::Unknown)?, true, methods)?;
        let iterate: Value<'_> = prototype.get("values")?;
        prototype.prop(
          rquickjs::atom::PredefinedAtom::SymbolAsyncIterator,
          Property::from(iterate).configurable().writable(),
        )?;
      }
      globals.prop(defined.name, Property::from(made).configurable().writable())?;
    }
    Ok(())
  })
}

/// Values a state holds in a list. Like the state, it lets go of them only when
/// it is told to or collected.
#[derive(Default)]
struct Values(std::cell::RefCell<Vec<rquickjs::qjs::JSValue>>);

impl Values {
  fn add(&self, value: Own<'_>) {
    self.0.borrow_mut().push(value.into_raw());
  }

  fn take<'a>(&self, w: W<'a, '_>) -> Vec<Own<'a>> {
    let all = std::mem::take(&mut *self.0.borrow_mut());
    all.into_iter().map(|value| w.engine().plain(value)).collect()
  }

  fn each(&self, visit: &mut dyn FnMut(rquickjs::qjs::JSValue)) {
    self.0.borrow().iter().for_each(|value| visit(*value));
  }
}

/// Bits that are set and unset one by one.
#[derive(Default)]
struct Flags(std::cell::Cell<u32>);

impl Flags {
  fn has(&self, flag: u32) -> bool {
    self.0.get() & flag != 0
  }

  fn set(&self, flag: u32) {
    self.0.set(self.0.get() | flag);
  }

  fn unset(&self, flag: u32) {
    self.0.set(self.0.get() & !flag);
  }

  /// Unset it, and answer whether it was set.
  fn take(&self, flag: u32) -> bool {
    let was = self.has(flag);
    self.unset(flag);
    was
  }
}

impl<'js> Deref for Loaded<'js> {
  type Target = Web<'js>;

  fn deref(&self) -> &Web<'js> {
    &self.0
  }
}
