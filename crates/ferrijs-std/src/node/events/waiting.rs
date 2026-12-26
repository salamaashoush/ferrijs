//! Events as promises: `once`, `on` and `addAbortListener`.

use std::collections::VecDeque;

use rquickjs::atom::PredefinedAtom;
use rquickjs::class::Trace;
use rquickjs::object::Property;
use rquickjs::{Array, Class, Ctx, Function, JsLifetime, Object, Promise, Result, Value};

use super::emitter::invoke;
use super::method;
use crate::events::event_target::follow_abort;
use crate::node::check;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, caught, native};
use crate::utils::raw::{Engine, Id, Own, Ref};

fn text<'js>(ctx: &Ctx<'js>, text: &str) -> Result<Value<'js>> {
  Ok(rquickjs::String::from_str(ctx.clone(), text)?.into_value())
}

/// Listen on an emitter or an `EventTarget`.
fn listen<'js>(target: &Value<'js>, name: &Value<'js>, listener: &Value<'js>, once: bool) -> Result<()> {
  let ctx = target.ctx();
  if method(target, "on")?.is_some() {
    invoke(
      target,
      if once { "once" } else { "on" },
      &[name.clone(), listener.clone()],
    )?;
  } else if method(target, "addEventListener")?.is_some() {
    let flags = Object::new(ctx.clone())?;
    flags.write("once", once)?;
    invoke(
      target,
      "addEventListener",
      &[name.clone(), listener.clone(), flags.into_value()],
    )?;
  } else {
    return Err(check::invalid_type(
      ctx,
      "emitter",
      "an instance of EventEmitter",
      target,
    ));
  }
  Ok(())
}

fn unlisten<'js>(target: &Value<'js>, name: &Value<'js>, listener: &Value<'js>) -> Result<()> {
  let remove = if method(target, "removeListener")?.is_some() {
    "removeListener"
  } else if method(target, "removeEventListener")?.is_some() {
    "removeEventListener"
  } else {
    return Ok(());
  };
  invoke(target, remove, &[name.clone(), listener.clone()])?;
  Ok(())
}

pub(super) fn add_abort_listener<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (signal, listener) = (call.arg(0), call.arg(1));
  if signal.is_undefined() {
    return Err(check::invalid_type(
      ctx,
      "signal",
      "an instance of AbortSignal",
      &signal,
    ));
  }
  let aborted = check::is_aborted(check::abort_signal(ctx, &signal, "signal")?.as_ref())?;
  check::function(ctx, &listener, "listener")?;
  let scope = Object::new(ctx.clone())?;
  let held: Vec<Value<'js>> = if aborted {
    let run = native(ctx, "", 0, std::slice::from_ref(&listener), |call| {
      crate::utils::native::apply(&call.held(0), &call.undefined()?, &[])
    })?;
    crate::node::process::next_tick(ctx.clone(), run.into_value(), rquickjs::function::Rest(vec![]))?;
    vec![]
  } else {
    follow_abort(&signal.get()?, &listener, true)?;
    vec![signal, listener]
  };
  let body: Native = if held.is_empty() {
    |call| call.undefined()
  } else {
    |call| {
      follow_abort(&call.held_as(0)?, &call.held(1), false)?;
      call.undefined()
    }
  };
  let dispose: Value<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get("dispose")?;
  scope.prop(
    dispose,
    Property::from(native(ctx, "[Symbol.dispose]", 0, &held, body)?)
      .configurable()
      .writable()
      .enumerable(),
  )?;
  call.answer(scope)
}

/// `events.once`: whatever goes wrong, it answers with a promise.
pub(super) fn once<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (promise, resolve, reject) = Promise::new(ctx)?;
  if let Err(error) = wait_once(&call, resolve, &reject) {
    reject.call::<_, ()>((caught(ctx, error)?,))?;
  }
  Ok(promise.into_value())
}

/// What `once` listens with, and to what: one array that all of its listeners
/// hold, emptied as the first of them runs.
const PARTS: usize = 8;

fn over<'js>(call: &Call<'_, 'js>) -> Result<Option<[Value<'js>; PARTS]>> {
  let state: Array<'js> = call.held_as(0)?;
  if state.is_empty() {
    return Ok(None);
  }
  let mut parts = Vec::with_capacity(PARTS);
  for at in 0..PARTS {
    parts.push(state.get::<Value<'js>>(at)?);
  }
  state.as_object().write("length", 0)?;
  let Ok(parts) = <[Value<'js>; PARTS]>::try_from(parts) else {
    return Ok(None);
  };
  let [target, name, signal, resolver, failed, aborted, ..] = &parts;
  let ctx = call.ctx();
  if !failed.is_undefined() {
    unlisten(target, &text(ctx, "error")?, failed)?;
  }
  unlisten(target, name, resolver)?;
  if let Some(signal) = signal.as_object() {
    follow_abort(signal, aborted, false)?;
  }
  Ok(Some(parts))
}

fn wait_once<'js>(call: &Call<'_, 'js>, resolve: Function<'js>, reject: &Function<'js>) -> Result<()> {
  let ctx = call.ctx();
  let (target, name) = (call.arg(0), call.arg(1));
  let signal = match check::options(ctx, &call.arg(2), "options")? {
    Some(options) => check::abort_signal(ctx, &options.read("signal")?, "options.signal")?,
    None => None,
  };
  if check::is_aborted(signal.as_ref())? {
    return Err(ctx.throw(check::abort_error(ctx, signal.as_ref())?));
  }
  let state = Array::new(ctx.clone())?;
  let held = [state.clone().into_value()];
  let resolver = native(ctx, "resolver", 0, &held, |call| {
    if let Some([.., resolve, _]) = over(&call)? {
      let resolve: Function<'_> = resolve.get()?;
      resolve.call::<_, ()>((call.args(0),))?;
    }
    call.undefined()
  })?
  .into_value();
  let failed = native(ctx, "errorListener", 1, &held, |call| {
    if let Some([.., reject]) = over(&call)? {
      let reject: Function<'_> = reject.get()?;
      reject.call::<_, ()>((call.arg(0),))?;
    }
    call.undefined()
  })?
  .into_value();
  let aborted = native(ctx, "abortListener", 0, &held, |call| {
    if let Some([_, _, signal, .., reject]) = over(&call)? {
      let reject: Function<'_> = reject.get()?;
      reject.call::<_, ()>((check::abort_error(call.ctx(), signal.as_object())?,))?;
    }
    call.undefined()
  })?
  .into_value();
  let error = text(ctx, "error")?;
  let nothing = call.undefined()?;
  // An `EventTarget` has no such meaning for `error`.
  let watches = !Ref::of(&name).is(Ref::of(&error)) && method(&target, "once")?.is_some();
  let signal = signal.map_or_else(|| nothing.clone(), Object::into_value);
  let parts = [
    target.clone(),
    name.clone(),
    signal.clone(),
    resolver.clone(),
    if watches { failed.clone() } else { nothing },
    aborted.clone(),
    resolve.into_value(),
    reject.clone().into_value(),
  ];
  for (at, part) in parts.into_iter().enumerate() {
    state.set(at, part)?;
  }
  listen(&target, &name, &resolver, true)?;
  if watches {
    invoke(&target, "once", &[error, failed])?;
  }
  if let Some(signal) = signal.as_object() {
    follow_abort(signal, &aborted, true)?;
  }
  Ok(())
}

/// The state of an `events.on` iterator.
#[derive(Trace)]
#[rquickjs::class]
struct Walk<'js> {
  target: Value<'js>,
  /// What came before anyone asked for it.
  values: VecDeque<Value<'js>>,
  /// Who asked before anything came: how to resolve and reject each.
  waiting: VecDeque<(Function<'js>, Function<'js>)>,
  failure: Option<Value<'js>>,
  /// What it listens to, for what, and with what.
  listening: Vec<(Value<'js>, Value<'js>, Value<'js>)>,
  signal: Option<(Object<'js>, Value<'js>)>,
  finished: bool,
  paused: bool,
  /// Whether only the first of what an event came with is given.
  firsts: bool,
  low: f64,
  high: f64,
}

// SAFETY: every value in it belongs to the context of the class it is in;
// `Changed` only renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Walk<'js> {
  type Changed<'to> = Walk<'to>;
}

fn result<'js>(ctx: &Ctx<'js>, value: Value<'js>, done: bool) -> Result<Object<'js>> {
  let engine = Engine::new(ctx);
  let result = Object::new(ctx.clone())?;
  let of = Ref::of(result.as_value());
  of.define(Id::known(PredefinedAtom::Value), Own::from_value(value, engine))?;
  of.define(Id::known(PredefinedAtom::Done), engine.bool(done))?;
  Ok(result)
}

fn settled<'js>(ctx: &Ctx<'js>, value: Value<'js>, fulfilled: bool) -> Result<Value<'js>> {
  let promise = Engine::new(ctx).settled(Ref::of(&value), fulfilled)?;
  Ok(promise.into_value(ctx))
}

fn walk<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, Walk<'js>>> {
  call.held_as(0)
}

/// Stop listening and tell whoever waits that there is no more.
fn close<'js>(ctx: &Ctx<'js>, walk: &Class<'js, Walk<'js>>) -> Result<Value<'js>> {
  let listening = std::mem::take(&mut walk.borrow_mut().listening);
  for (target, name, listener) in listening.iter().rev() {
    unlisten(target, name, listener)?;
  }
  let signal = walk.borrow_mut().signal.take();
  if let Some((signal, aborted)) = signal {
    follow_abort(&signal, &aborted, false)?;
  }
  let waiting = {
    let mut walk = walk.borrow_mut();
    walk.finished = true;
    walk.paused = false;
    std::mem::take(&mut walk.waiting)
  };
  let nothing = Value::new_undefined(ctx.clone());
  for (resolve, _) in waiting {
    resolve.call::<_, ()>((result(ctx, nothing.clone(), true)?,))?;
  }
  settled(ctx, result(ctx, nothing, true)?.into_value(), true)
}

fn fail<'js>(ctx: &Ctx<'js>, walk: &Class<'js, Walk<'js>>, error: Value<'js>) -> Result<()> {
  let next = walk.borrow_mut().waiting.pop_front();
  match next {
    Some((_, reject)) => reject.call::<_, ()>((error,))?,
    None => walk.borrow_mut().failure = Some(error),
  }
  close(ctx, walk)?;
  Ok(())
}

fn take<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let (ctx, walk) = (call.ctx(), walk(&call)?);
  let value = if walk.borrow().firsts {
    call.arg(0)
  } else {
    call.answer(call.args(0))?
  };
  let next = walk.borrow_mut().waiting.pop_front();
  if let Some((resolve, _)) = next {
    resolve.call::<_, ()>((result(ctx, value, false)?,))?;
    return call.undefined();
  }
  let full = {
    let mut walk = walk.borrow_mut();
    walk.values.push_back(value);
    let full = !walk.paused && walk.values.len() as f64 > walk.high;
    walk.paused |= full;
    full.then(|| walk.target.clone())
  };
  if let Some(target) = full {
    invoke(&target, "pause", &[])?;
  }
  call.undefined()
}

fn next<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let (ctx, walk) = (call.ctx(), walk(&call)?);
  let (value, drained) = {
    let mut walk = walk.borrow_mut();
    let value = walk.values.pop_front();
    let drained = value.is_some() && walk.paused && (walk.values.len() as f64) < walk.low;
    walk.paused &= !drained;
    (value, drained.then(|| walk.target.clone()))
  };
  if let Some(target) = drained {
    invoke(&target, "resume", &[])?;
  }
  if let Some(value) = value {
    return settled(ctx, result(ctx, value, false)?.into_value(), true);
  }
  let failure = walk.borrow_mut().failure.take();
  if let Some(failure) = failure {
    return settled(ctx, failure, false);
  }
  if walk.borrow().finished {
    return close(ctx, &walk);
  }
  let (promise, resolve, reject) = Promise::new(ctx)?;
  walk.borrow_mut().waiting.push_back((resolve, reject));
  Ok(promise.into_value())
}

const ITERATOR: &[(&str, i32, Native)] = &[
  ("next", 0, next),
  ("return", 0, |call| close(call.ctx(), &walk(&call)?)),
  ("throw", 1, |call| {
    let error = call.arg(0);
    if !error.is_error() {
      return Err(check::invalid_type(
        call.ctx(),
        "EventEmitter.AsyncIterator",
        "an instance of Error",
        &error,
      ));
    }
    fail(call.ctx(), &walk(&call)?, error)?;
    call.undefined()
  }),
];

/// The first of two spellings of an option that is given, or `default`.
fn mark<'js>(ctx: &Ctx<'js>, options: Option<&Object<'js>>, names: [&str; 2], default: f64) -> Result<f64> {
  if let Some(options) = options {
    for name in names {
      let value: Value<'js> = options.get(name)?;
      if !value.is_undefined() && !value.is_null() {
        return check::integer(ctx, &value, &format!("options.{}", names[0]), 1.0);
      }
    }
  }
  Ok(default)
}

/// `events.on`.
pub(super) fn on<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let options = check::options(call.ctx(), &call.arg(2), "options")?;
  iterate(call.ctx(), call.arg(0), call.arg(1), options, false)
}

/// An iterator over an event: of all it came with each time, or of the first
/// thing alone.
pub(crate) fn iterate<'js>(
  ctx: &Ctx<'js>,
  target: Value<'js>,
  name: Value<'js>,
  options: Option<Object<'js>>,
  firsts: bool,
) -> Result<Value<'js>> {
  let signal = match &options {
    Some(options) => check::abort_signal(ctx, &options.read("signal")?, "options.signal")?,
    None => None,
  };
  if check::is_aborted(signal.as_ref())? {
    return Err(ctx.throw(check::abort_error(ctx, signal.as_ref())?));
  }
  let high = mark(ctx, options.as_ref(), ["highWaterMark", "highWatermark"], f64::INFINITY)?;
  let low = mark(ctx, options.as_ref(), ["lowWaterMark", "lowWatermark"], 1.0)?;
  let walk = Class::instance(
    ctx.clone(),
    Walk {
      target: target.clone(),
      values: VecDeque::new(),
      waiting: VecDeque::new(),
      failure: None,
      listening: Vec::new(),
      signal: None,
      finished: false,
      paused: false,
      firsts,
      low,
      high,
    },
  )?;
  let held = [walk.clone().into_value()];
  let make = |name: &str, body: Native| Ok::<_, rquickjs::Error>(native(ctx, name, 0, &held, body)?.into_value());
  let failed = make("errorHandler", |call| {
    fail(call.ctx(), &self::walk(&call)?, call.arg(0))?;
    call.undefined()
  })?;
  let closed = make("closeHandler", |call| close(call.ctx(), &self::walk(&call)?))?;
  let error = text(ctx, "error")?;
  let mut wanted = vec![(target.clone(), name.clone(), make("", take)?)];
  if !Ref::of(&name).is(Ref::of(&error)) && method(&target, "on")?.is_some() {
    wanted.push((target.clone(), error, failed));
  }
  if let Some(options) = &options
    && let Some(ends) = options.read::<Value<'js>>("close")?.as_array()
  {
    for end in ends.iter() {
      wanted.push((target.clone(), end?, closed.clone()));
    }
  }
  for (target, name, listener) in &wanted {
    listen(target, name, listener, false)?;
  }
  if let Some(signal) = signal {
    let signal = signal.into_value();
    let aborted = native(ctx, "abortListener", 0, &[held[0].clone(), signal.clone()], |call| {
      let error = check::abort_error(call.ctx(), call.held(1).as_object())?;
      fail(call.ctx(), &self::walk(&call)?, error)?;
      call.undefined()
    })?
    .into_value();
    follow_abort(&signal.get()?, &aborted, true)?;
    walk.borrow_mut().signal = Some((signal.get()?, aborted));
  }
  walk.borrow_mut().listening = wanted;

  let iterator = Object::new(ctx.clone())?;
  for (name, length, body) in ITERATOR {
    iterator.set(*name, native(ctx, name, *length, &held, *body)?)?;
  }
  let itself = native(ctx, "[Symbol.asyncIterator]", 0, &[], |call| Ok(call.this()))?;
  iterator.set(PredefinedAtom::SymbolAsyncIterator, itself)?;
  let dispose: Value<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get("asyncDispose")?;
  if dispose.is_symbol() {
    iterator.prop(dispose, Property::from(closed).configurable().writable())?;
  }
  Ok(iterator.into_value())
}
