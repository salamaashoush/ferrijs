//! `node:events`, after Node's own `lib/events.js`.
//!
//! An emitter's state is public in practice: libraries read and write
//! `_events` and `_maxListeners`, and call the constructor on objects of their
//! own. So it is kept in those properties, on any object at all, and not in a
//! class of ours.

pub(crate) mod emitter;
mod resource;
pub(crate) mod waiting;

use rquickjs::object::{Accessor, Property};
use rquickjs::{Ctx, Object, Result, Value};

use super::bundled::bundled_module;
use super::check;
use crate::utils::native::{Call, methods};
use emitter::{Emitters, emitters};

const EITHER: &str = "an instance of EventEmitter or EventTarget";

/// The listeners of an `EventTarget` for a name; `None` for anything else.
fn target_listeners<'js>(target: &Value<'js>, name: &Value<'js>) -> Result<Option<Vec<Value<'js>>>> {
  let Some(target) = target.as_object() else {
    return Ok(None);
  };
  if let Some(found) = crate::events::listeners_of(target, name)? {
    return Ok(Some(found));
  }
  let is_target = target.get::<_, Value<'js>>("addEventListener")?.is_function();
  Ok(is_target.then(Vec::new))
}

/// The most listeners a target should have; `None` where it does not matter.
pub(crate) fn most_for_target<'js>(ctx: &Ctx<'js>, target: &Value<'js>) -> Result<Option<f64>> {
  let is_signal = target
    .as_object()
    .is_some_and(|target| rquickjs::Class::<crate::abort::AbortSignal<'js>>::from_object(target).is_some());
  // Until the module is loaded nothing can have asked for another number.
  let Some(emitters) = emitter::loaded(ctx) else {
    return Ok((!is_signal).then_some(DEFAULT_MOST));
  };
  if let Some(target) = target.as_object()
    && let Some(own) = target.get::<_, Value<'js>>(emitters.target_most.atom())?.as_number()
  {
    return Ok(Some(own));
  }
  Ok((!is_signal).then(|| emitters.default_most.get()))
}

const DEFAULT_MOST: f64 = 10.0;

/// Warn, once, of a target with more than that.
pub(crate) fn warn_for_target<'js>(
  ctx: &Ctx<'js>,
  target: &Value<'js>,
  kind: &str,
  count: usize,
  most: f64,
) -> Result<()> {
  namespace(ctx)?;
  let emitters = emitters(ctx)?;
  let Some(object) = target.as_object() else {
    return Ok(());
  };
  if object.contains_key(emitters.target_warned.atom())? {
    return Ok(());
  }
  object.prop(emitters.target_warned.atom(), true)?;
  let kind = rquickjs::String::from_str(ctx.clone(), kind)?.into_value();
  emitter::warn(object, &kind, count, most, &emitter::EVENT_TARGET)
}

/// `value[name]` where it is a function.
fn method<'js>(value: &Value<'js>, name: &str) -> Result<Option<Value<'js>>> {
  let Some(object) = value.as_object() else {
    return Ok(None);
  };
  let method: Value<'js> = object.get(name)?;
  Ok(method.is_function().then_some(method))
}

fn get_event_listeners<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let (target, name) = (call.arg(0), call.arg(1));
  if method(&target, "listeners")?.is_some() {
    return emitter::invoke(&target, "listeners", &[name]);
  }
  match target_listeners(&target, &name)? {
    Some(found) => call.answer(found),
    None => Err(check::invalid_type(call.ctx(), "emitter", EITHER, &target)),
  }
}

fn listener_count<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let (target, name) = (call.arg(0), call.arg(1));
  if method(&target, "listenerCount")?.is_some() {
    return emitter::invoke(&target, "listenerCount", &[name]);
  }
  match target_listeners(&target, &name)? {
    Some(found) => call.answer(found.len()),
    None => Err(check::invalid_type(call.ctx(), "emitter", EITHER, &target)),
  }
}

fn set_max_listeners<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let emitters = emitters(ctx)?;
  let mut most = call.arg(0);
  if most.is_undefined() {
    most = Value::new_number(ctx.clone(), emitters.default_most.get());
  }
  let number = check::number(ctx, &most, "setMaxListeners", 0.0)?;
  let targets = call.args(1);
  if targets.is_empty() {
    emitters.default_most.set(number);
  }
  for target in targets {
    if method(&target, "addEventListener")?.is_some()
      && let Some(target) = target.as_object()
    {
      target.prop(
        emitters.target_most.atom(),
        Property::from(most.clone()).configurable().writable(),
      )?;
    } else if method(&target, "setMaxListeners")?.is_some() {
      emitter::invoke(&target, "setMaxListeners", &[most.clone()])?;
    } else {
      return Err(check::invalid_type(ctx, "eventTargets", EITHER, &target));
    }
  }
  call.undefined()
}

fn get_max_listeners<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let emitters = emitters(call.ctx())?;
  let target = call.arg(0);
  if let Some(object) = target.as_object() {
    let own: Value<'js> = object.get(emitters.target_most.atom())?;
    if own.is_number() {
      return Ok(own);
    }
    if method(&target, "getMaxListeners")?.is_some() {
      return emitters.most(object);
    }
    if method(&target, "addEventListener")?.is_some() {
      // A signal is made to be listened to by as many as like.
      let is_signal = object.contains_key("aborted")?;
      return call.answer(if is_signal { 0.0 } else { emitters.default_most.get() });
    }
  }
  Err(check::invalid_type(call.ctx(), "emitter", EITHER, &target))
}

fn settings<'js>(class: &Object<'js>) -> Result<()> {
  class.prop(
    "captureRejections",
    Accessor::new(
      |ctx: Ctx<'js>| -> Result<Value<'js>> {
        let emitters = emitters(&ctx)?;
        emitters.prototype.get(emitters.capture.atom())
      },
      |ctx: Ctx<'js>, value: Value<'js>| -> Result<()> {
        let capture = check::boolean(&ctx, &value, "EventEmitter.captureRejections")?;
        let emitters = emitters(&ctx)?;
        emitters.prototype.set(emitters.capture.atom(), capture)
      },
    )
    .enumerable(),
  )?;
  class.prop(
    "defaultMaxListeners",
    Accessor::new(
      |ctx: Ctx<'js>| -> Result<f64> { Ok(emitters(&ctx)?.default_most.get()) },
      |ctx: Ctx<'js>, value: Value<'js>| -> Result<()> {
        let most = check::number(&ctx, &value, "defaultMaxListeners", 0.0)?;
        emitters(&ctx)?.default_most.set(most);
        Ok(())
      },
    )
    .enumerable(),
  )
}

/// Node's `module.exports` for this module is the class, with the rest on it.
fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let class = emitter::build(ctx)?;
  let exports = class.as_object().ok_or(rquickjs::Error::Unknown)?.clone();
  let emitters: std::rc::Rc<Emitters<'js>> = emitters(ctx)?;
  methods(
    &exports,
    true,
    &[
      ("addAbortListener", 2, waiting::add_abort_listener),
      ("once", 2, waiting::once),
      ("on", 2, waiting::on),
      ("getEventListeners", 2, get_event_listeners),
      ("getMaxListeners", 1, get_max_listeners),
      ("listenerCount", 2, listener_count),
    ],
  )?;
  exports.set("EventEmitter", class)?;
  exports.set("usingDomains", false)?;
  exports.set("captureRejectionSymbol", emitters.rejection.clone())?;
  settings(&exports)?;
  resource::define(&exports)?;
  exports.set("errorMonitor", emitters.monitor.clone())?;
  methods(
    &exports,
    true,
    &[
      ("setMaxListeners", 0, set_max_listeners),
      ("init", 1, |call| {
        let this = call.this();
        let this = this
          .as_object()
          .ok_or_else(|| rquickjs::Exception::throw_type(call.ctx(), "init of what is no object"))?;
        emitter::emitters(call.ctx())?.init(this, &call.arg(0))?;
        call.undefined()
      }),
    ],
  )?;
  Ok(exports)
}

bundled_module!(
  /// `import { EventEmitter } from 'node:events'`.
  EventsModule,
  build,
  [
    "EventEmitter",
    "EventEmitterAsyncResource",
    "addAbortListener",
    "captureRejectionSymbol",
    "captureRejections",
    "defaultMaxListeners",
    "errorMonitor",
    "getEventListeners",
    "getMaxListeners",
    "init",
    "listenerCount",
    "on",
    "once",
    "setMaxListeners",
    "usingDomains"
  ]
);
