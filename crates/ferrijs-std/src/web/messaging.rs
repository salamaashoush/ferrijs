//! `MessageChannel` and the events a host or a library constructs by name
//! (`messaging.js`), and `reportError`.
//!
//! Both ends of a channel are in this realm: there is no worker to hand a
//! port to, so transferring one is a `DataCloneError`.

use rquickjs::object::Property;
use rquickjs::{Ctx, Function, Object, Result, Value};

use crate::node::bundled::Bundled;

static MESSAGING: Bundled = Bundled::new("ferrijs:messaging", include_str!("messaging.js"));

pub(crate) const NAMES: &[&str] = &[
  "ErrorEvent",
  "MessageChannel",
  "MessageEvent",
  "MessagePort",
  "PromiseRejectionEvent",
];

/// # Errors
///
/// Propagates the module's evaluation and the global writes.
pub fn install(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();
  let factory: Function<'_> = MESSAGING.evaluate(ctx)?.get()?;
  let classes: Object<'_> = factory.call((globals.clone(),))?;
  for name in NAMES {
    globals.prop(
      *name,
      Property::from(classes.get::<_, Value<'_>>(*name)?)
        .writable()
        .configurable(),
    )?;
  }
  Ok(())
}

/// `reportError(value)`: what a throw nothing caught does, without the throw.
pub(crate) fn report_error<'js>(ctx: Ctx<'js>, error: Value<'js>) {
  crate::uncaught::report(&ctx, error);
}
