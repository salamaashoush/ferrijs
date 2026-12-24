//! `node:http` (`http.js`): HTTP/1.1 both ways over [`node:net`](super::net),
//! which is where the `net` grant is asked.

use rquickjs::{Ctx, Function, Object, Result, Value};

use super::bundled::{Bundled, bundled_module};

static HTTP: Bundled = Bundled::new("ferrijs:http", include_str!("http.js"));

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let deps = Object::new(ctx.clone())?;
  deps.set("net", super::net::namespace(ctx)?)?;
  deps.set("stream", super::stream::stream_namespace(ctx)?)?;
  deps.set("events", crate::modules::events_namespace(ctx)?)?;
  deps.set("Buffer", ctx.globals().get::<_, Value<'js>>("Buffer")?)?;
  let load: Function<'js> = HTTP.evaluate(ctx)?.get()?;
  load.call((deps,))
}

bundled_module!(
  /// `import http from 'node:http'`.
  HttpModule,
  build,
  [
    "Agent",
    "ClientRequest",
    "IncomingMessage",
    "METHODS",
    "OutgoingMessage",
    "STATUS_CODES",
    "Server",
    "ServerResponse",
    "createServer",
    "get",
    "globalAgent",
    "maxHeaderSize",
    "request",
    "setMaxIdleHTTPParsers",
    "validateHeaderName",
    "validateHeaderValue"
  ]
);
