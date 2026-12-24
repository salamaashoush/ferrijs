//! `node:events` (`events.js`), after Node's own `lib/events.js`.
//!
//! It is JavaScript because its state is public in practice: libraries read
//! and write `_events` and `_maxListeners`, call the constructor on objects of
//! their own, and depend on an `error` nobody listens for being thrown.

use rquickjs::{Ctx, Function, Object, Result};

use super::bundled::{Bundled, bundled_module};

static EVENTS: Bundled = Bundled::new("ferrijs:events", include_str!("events.js"));

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let deps = Object::new(ctx.clone())?;
  deps.set("inspect", super::util::inspect_function(ctx)?)?;
  let factory: Function<'js> = EVENTS.evaluate(ctx)?.get()?;
  factory.call((deps,))
}

bundled_module!(
  /// `import { EventEmitter } from 'node:events'`.
  EventsModule,
  build,
  [
    "EventEmitter",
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
