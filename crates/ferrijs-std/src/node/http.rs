//! `node:http`: HTTP/1.1 both ways over [`node:net`](super::net), which is
//! where the `net` grant is asked. Messages are read and heads made in
//! `http_wire`; `http.js` has the classes a script meets.

use rquickjs::function::Func;
use rquickjs::{Array, Ctx, Function, Object, Result, Value};

use super::bundled::{Bundled, bundled_module};
use super::http_wire;
use crate::utils::given::Given;

static HTTP: Bundled = Bundled::new("ferrijs:http", include_str!("http.js"));

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let deps = Object::new(ctx.clone())?;
  deps.set("net", super::net::namespace(ctx)?)?;
  deps.set("stream", super::stream::stream_namespace(ctx)?)?;
  deps.set("events", crate::modules::events_namespace(ctx)?)?;
  deps.set("Buffer", ctx.globals().get::<_, Value<'js>>("Buffer")?)?;
  let native = Object::new(ctx.clone())?;
  http_wire::natives(&native)?;
  super::http_server::natives(ctx, &native)?;
  let codes = Object::new(ctx.clone())?;
  for (code, reason) in http_wire::REASONS {
    codes.set(*code, *reason)?;
  }
  native.set("STATUS_CODES", codes)?;
  native.set("hears", super::net::inner(ctx)?.get::<_, Value<'js>>("hears")?)?;
  native.set("METHODS", http_wire::METHODS.to_vec())?;
  native.set("gather", Func::from(http_wire::gather))?;
  native.set("frame", Func::from(http_wire::frame))?;
  native.set(
    "checkName",
    Func::from(|ctx: Ctx<'js>, name: Value<'js>, label: Given<String>| {
      http_wire::check_name(&ctx, &name, label.0.as_deref().unwrap_or("Header name"))
    }),
  )?;
  native.set(
    "checkValue",
    Func::from(|ctx: Ctx<'js>, name: String, value: Value<'js>| http_wire::check_value(&ctx, &name, &value)),
  )?;
  deps.set("native", native)?;
  let load: Function<'js> = HTTP.evaluate(ctx)?.get()?;
  let made: Array<'js> = load.call((deps,))?;
  #[cfg(feature = "tls")]
  let _ = ctx.store_userdata(secure::Make(made.get(1)?));
  made.get(0)
}

#[cfg(feature = "tls")]
pub(crate) mod secure {
  use rquickjs::{Ctx, Function, Object, Result};

  use super::super::bundled::bundled_module;

  /// What makes `node:https` out of `node:http` and `node:tls`.
  #[derive(rquickjs::JsLifetime)]
  pub(super) struct Make<'js>(pub(super) Function<'js>);

  fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    super::namespace(ctx)?;
    let make = ctx
      .userdata::<Make<'js>>()
      .map(|make| make.0.clone())
      .ok_or(rquickjs::Error::Unknown)?;
    make.call((crate::node::tls::namespace(ctx)?,))
  }

  bundled_module!(
    /// `import https from 'node:https'`.
    HttpsModule,
    build,
    ["Agent", "Server", "createServer", "get", "globalAgent", "request"]
  );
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
