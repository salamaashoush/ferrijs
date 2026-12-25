//! `node:timers` and `node:timers/promises`.
//!
//! The callback forms are the runtime's own timer globals, re-exported —
//! there is one scheduler, and it is the host's. The promise forms are
//! built on those same globals.

use rquickjs::{Ctx, Object, Result, Value};

pub const TIMERS_MEMBERS: &[&str] = &[
  "clearImmediate",
  "clearInterval",
  "clearTimeout",
  "promises",
  "setImmediate",
  "setInterval",
  "setTimeout",
];

pub const TIMERS_PROMISES_MEMBERS: &[&str] = &["scheduler", "setImmediate", "setInterval", "setTimeout"];

/// Re-export of the host's timer globals.
///
/// # Errors
///
/// Propagates the global reads and property writes.
pub fn timers_object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let timers = Object::new(ctx.clone())?;
  for name in TIMERS_MEMBERS {
    if let Ok(value) = ctx.globals().get::<_, Value<'js>>(*name)
      && !value.is_undefined()
    {
      timers.set(*name, value)?;
    }
  }
  timers.set("promises", timers_promises_object(ctx)?)?;
  Ok(timers)
}

#[derive(rquickjs::JsLifetime)]
struct Instance<'js>(Object<'js>);

/// The promise-returning timer surface.
///
/// # Errors
///
/// Propagates the module's evaluation.
pub fn timers_promises_object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  if let Some(instance) = ctx.userdata::<Instance<'js>>() {
    return Ok(instance.0.clone());
  }
  let promises = super::timers_promises::build(ctx)?;
  crate::utils::userdata::keep(ctx, Instance(promises.clone()));
  Ok(promises)
}
