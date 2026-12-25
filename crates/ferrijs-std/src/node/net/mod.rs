//! `node:net`, after Node 27's `lib/net.js`.
//!
//! A socket is an object of the script's class, a `Duplex` whose connection is
//! in `_handle`. `wire` has the connection; what comes from it goes through the
//! function that `socket::hears` makes.

mod address;
pub(crate) mod args;
mod server;
mod socket;
mod wire;

use std::cell::Cell;
use std::rc::Rc;

use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

use crate::node::check;
use crate::node::render::text_of;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Native, methods};
use crate::utils::raw::Name;
#[cfg(feature = "tls")]
pub(super) use address::parse_ip;
use args::{Asked, invoke};
pub(super) use socket::{adopt, hears};
#[cfg(feature = "net")]
pub(super) use socket::{now as time, send_past_stream};
pub(super) use wire::{Handle, Shared, Stream, over};
#[cfg(feature = "net")]
pub(super) use wire::{Order, Orders, let_go, relay, resolve};
#[cfg(feature = "tls")]
pub(super) use wire::{Under, pair};

/// `dns.ADDRCONFIG` and its like, which `hints` is made of. Nothing here passes
/// them on to the system, so they are the same on every one.
pub(super) const ALL: i32 = 256;
pub(super) const ADDRCONFIG: i32 = 1024;
pub(super) const V4MAPPED: i32 = 2048;

/// What a realm that loaded the module keeps.
pub(super) struct Net<'js> {
  handle: Name<'js>,
  tap: Name<'js>,
  connecting: Name<'js>,
  timer: Name<'js>,
  /// The prototypes of the two classes, and what they extend.
  pub(super) socket: Object<'js>,
  pub(super) server: Object<'js>,
  duplex: Value<'js>,
  emitter: Value<'js>,
  on_end: Value<'js>,
  /// Whether several addresses of a name are tried, and for how many
  /// milliseconds each before the next.
  auto_select: Cell<bool>,
  patience: Cell<f64>,
}

struct Loaded<'js> {
  net: Rc<Net<'js>>,
  module: Object<'js>,
}

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

pub(super) fn net<'js>(ctx: &Ctx<'js>) -> Result<Rc<Net<'js>>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(Rc::clone(&loaded.net));
  }
  Err(rquickjs::Exception::throw_internal(ctx, "node:net is not loaded"))
}

/// What a script put in the place of `dns.lookup`, or `undefined`.
fn other_lookup<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  #[cfg(feature = "net")]
  return super::dns::other_lookup(ctx);
  #[cfg(not(feature = "net"))]
  Ok(Value::new_undefined(ctx.clone()))
}

/// Whether a text is an address rather than a name.
#[cfg(feature = "net")]
pub(super) fn is_ip(text: &str) -> bool {
  address::parse_ip(text).is_some()
}

/// Which family of address a text is, or 0.
fn family(value: &Value<'_>) -> Result<u8> {
  if !value.is_string() && !value.is_object() {
    return Ok(0);
  }
  Ok(match address::parse_ip(&text_of(value)?) {
    Some(ip) if ip.is_ipv4() => 4,
    Some(_) => 6,
    None => 0,
  })
}

const FUNCTIONS: &[(&str, i32, Native)] = &[
  ("connect", 0, |call| {
    let ctx = call.ctx();
    let Asked { options, callback } = Asked::read(ctx, &call.args(0))?;
    let class: rquickjs::function::Constructor<'_> = net(ctx)?.socket.read("constructor")?;
    let socket: Object<'_> = class.construct((options.clone(),))?;
    let mut args = vec![options.into_value()];
    args.extend(callback);
    invoke(&socket, "connect", &args)
  }),
  ("createServer", 2, |call| {
    let class: rquickjs::function::Constructor<'_> = net(call.ctx())?.server.read("constructor")?;
    class.construct((call.arg(0), call.arg(1)))
  }),
  ("getDefaultAutoSelectFamily", 0, |call| {
    call.answer(net(call.ctx())?.auto_select.get())
  }),
  ("setDefaultAutoSelectFamily", 1, |call| {
    let on = check::boolean(call.ctx(), &call.arg(0), "value")?;
    net(call.ctx())?.auto_select.set(on);
    call.undefined()
  }),
  ("getDefaultAutoSelectFamilyAttemptTimeout", 0, |call| {
    call.answer(net(call.ctx())?.patience.get())
  }),
  ("setDefaultAutoSelectFamilyAttemptTimeout", 1, |call| {
    let ms = check::between(call.ctx(), &call.arg(0), "value", 1.0, 2_147_483_647.0)?;
    net(call.ctx())?.patience.set(ms.max(10.0));
    call.undefined()
  }),
  ("isIP", 1, |call| call.answer(family(&call.arg(0))?)),
  ("isIPv4", 1, |call| call.answer(family(&call.arg(0))? == 4)),
  ("isIPv6", 1, |call| call.answer(family(&call.arg(0))? == 6)),
];

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let streams = super::stream::stream_namespace(ctx)?;
  let duplex: Object<'js> = streams.read("Duplex")?;
  let events = crate::modules::events_namespace(ctx)?;
  let emitter: Object<'js> = events.read("EventEmitter")?;
  let under = |base: &Object<'js>| Object::new_proto(ctx.clone(), Some(&base.read::<Object<'js>>("prototype")?));
  let net = Rc::new(Net {
    handle: Name::new(ctx, "_handle")?,
    tap: Name::new(ctx, "_tap")?,
    connecting: Name::new(ctx, "connecting")?,
    timer: Name::new(ctx, "_timer")?,
    socket: under(&duplex)?,
    server: under(&emitter)?,
    duplex: duplex.clone().into_value(),
    emitter: emitter.clone().into_value(),
    on_end: socket::on_end(ctx)?,
    auto_select: Cell::new(true),
    patience: Cell::new(500.0),
  });

  let module = Object::new(ctx.clone())?;
  address::install(ctx, &module)?;
  methods(&module, true, FUNCTIONS)?;
  let class = socket::define(ctx, &net.socket, &duplex)?;
  module.write("Socket", class.clone())?;
  module.write("Stream", class)?;
  module.write("Server", server::define(&net, &net.server)?)?;
  module.write("createConnection", module.read::<Value<'js>>("connect")?)?;
  crate::utils::userdata::keep(
    ctx,
    Loaded {
      net,
      module: module.clone(),
    },
  );
  Ok(module)
}

pub(crate) fn namespace<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(loaded.module.clone());
  }
  build(ctx)
}

const EXPORTS: &[&str] = &[
  "BlockList",
  "Server",
  "Socket",
  "SocketAddress",
  "Stream",
  "connect",
  "createConnection",
  "createServer",
  "getDefaultAutoSelectFamily",
  "getDefaultAutoSelectFamilyAttemptTimeout",
  "isIP",
  "isIPv4",
  "isIPv6",
  "setDefaultAutoSelectFamily",
  "setDefaultAutoSelectFamilyAttemptTimeout",
];

/// `import net from 'node:net'`.
pub struct NetModule;

impl rquickjs::module::ModuleDef for NetModule {
  fn declare(declare: &rquickjs::module::Declarations<'_>) -> Result<()> {
    declare.declare("default")?;
    EXPORTS.iter().try_for_each(|name| declare.declare(*name).map(drop))
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &rquickjs::module::Exports<'js>) -> Result<()> {
    let module = namespace(ctx)?;
    for name in EXPORTS {
      exports.export(*name, module.get::<_, Value<'js>>(*name)?)?;
    }
    exports.export("default", module)?;
    Ok(())
  }
}
