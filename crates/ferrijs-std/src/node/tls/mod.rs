//! `node:tls`: TLS over a socket of [`node:net`](super::net), or over any other
//! stream. A connection becomes a TLS one where it is, whether it was just made
//! or has spoken in the clear first, as database protocols do.

mod certificate;
mod setup;
mod socket;

use std::rc::Rc;

use rquickjs::object::Property;
use rquickjs::{Array, Ctx, JsLifetime, Object, Result, Value};

use super::net::args::{Asked, invoke, is, made, once, spread};
use crate::node::check;
use crate::node::render::text_of;
use crate::utils::native::{Native, class, methods};
pub(super) use setup::Setup;

/// What a realm that loaded the module keeps: the prototypes of its classes.
pub(super) struct Tls<'js> {
  socket: Object<'js>,
  server: Object<'js>,
  context: Object<'js>,
}

struct Loaded<'js> {
  tls: Rc<Tls<'js>>,
  module: Object<'js>,
}

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

fn tls<'js>(ctx: &Ctx<'js>) -> Result<Rc<Tls<'js>>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(Rc::clone(&loaded.tls));
  }
  Err(rquickjs::Exception::throw_internal(ctx, "node:tls is not loaded"))
}

/// The names OpenSSL has for the ciphers that rustls speaks, best first.
const CIPHERS: &[(&str, &str)] = &[
  ("TLS_AES_256_GCM_SHA384", "TLS_AES_256_GCM_SHA384"),
  ("TLS_AES_128_GCM_SHA256", "TLS_AES_128_GCM_SHA256"),
  ("TLS_CHACHA20_POLY1305_SHA256", "TLS_CHACHA20_POLY1305_SHA256"),
  (
    "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
    "ECDHE-ECDSA-AES256-GCM-SHA384",
  ),
  (
    "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
    "ECDHE-ECDSA-AES128-GCM-SHA256",
  ),
  (
    "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
    "ECDHE-ECDSA-CHACHA20-POLY1305",
  ),
  ("TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384", "ECDHE-RSA-AES256-GCM-SHA384"),
  ("TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256", "ECDHE-RSA-AES128-GCM-SHA256"),
  (
    "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
    "ECDHE-RSA-CHACHA20-POLY1305",
  ),
];

fn open_ssl_name(standard: &str) -> &str {
  let found = CIPHERS.iter().find(|(name, _)| *name == standard);
  found.map_or(standard, |(_, name)| name)
}

/// What a `SecureContext` was made with; `None` for anything else.
fn options_of<'js>(context: &Value<'js>) -> Result<Option<Object<'js>>> {
  let Some(object) = context.as_object() else {
    return Ok(None);
  };
  if !object.contains_key("context")? {
    return Ok(None);
  }
  object.get("_options")
}

/// `createSecureContext(options)`, which says at once what is wrong with them.
fn context<'js>(ctx: &Ctx<'js>, options: &Value<'js>) -> Result<Value<'js>> {
  let class: rquickjs::function::Constructor<'js> = tls(ctx)?.context.get("constructor")?;
  class.construct((options.clone(),))
}

const CONTEXT: Native = |call| {
  let ctx = call.ctx();
  let Some(own) = made(&call, &tls(ctx)?.context)? else {
    return context(ctx, &call.arg(0));
  };
  let options = spread(ctx, &call.arg(0))?;
  setup::try_out(ctx, &options)?;
  own.prop("_options", Property::from(options))?;
  own.set("context", Object::new(ctx.clone())?)?;
  Ok(own.into_value())
};

/// Whether the environment says to believe every certificate.
fn believes_all(ctx: &Ctx<'_>) -> Result<bool> {
  let process = super::process::process_object(ctx)?;
  let env: Value<'_> = process.get("env")?;
  let Some(env) = env.as_object() else {
    return Ok(false);
  };
  let says: Value<'_> = env.get("NODE_TLS_REJECT_UNAUTHORIZED")?;
  Ok(!says.is_undefined() && text_of(&says)? == "0")
}

const CONNECT: Native = |call| {
  let ctx = call.ctx();
  let args = call.args(0);
  let Asked { options, callback } = Asked::read(ctx, &args)?;
  let all = Object::new(ctx.clone())?;
  all.set("rejectUnauthorized", !believes_all(ctx)?)?;
  // `connect(port, host, options, callback)` has them further on.
  let further = args.iter().skip(1).filter(|arg| arg.is_object() && !arg.is_function());
  for options in std::iter::once(options.as_value()).chain(further) {
    if let Some(options) = options.as_object() {
      for name in options.keys::<rquickjs::Atom<'_>>() {
        let name = name?;
        all.set(name.clone(), options.get::<_, Value<'_>>(name)?)?;
      }
    }
  }
  let under: Value<'_> = all.get("socket")?;
  let is_under = check::truthy(&under)?;
  let given = spread(ctx, all.as_value())?;
  given.remove("handle")?;
  given.set("isServer", false)?;
  let class: rquickjs::function::Constructor<'_> = tls(ctx)?.socket.get("constructor")?;
  let socket: Object<'_> = class.construct((under, given))?;
  if let Some(callback) = callback {
    once(&socket, "secureConnect", callback)?;
  }
  if is_under {
    if is(&all, "timeout")? {
      invoke(&socket, "setTimeout", &[all.get("timeout")?])?;
    }
  } else {
    invoke(&socket, "connect", &[all.into_value()])?;
  }
  call.answer(socket)
};

const FUNCTIONS: &[(&str, i32, Native)] = &[
  ("checkServerIdentity", 2, socket::CHECK_IDENTITY),
  ("connect", 0, CONNECT),
  ("createSecureContext", 1, |call| context(call.ctx(), &call.arg(0))),
  ("createServer", 2, |call| {
    let class: rquickjs::function::Constructor<'_> = tls(call.ctx())?.server.get("constructor")?;
    class.construct((call.arg(0), call.arg(1)))
  }),
  ("getCiphers", 0, |call| {
    let mut names: Vec<String> = CIPHERS.iter().map(|(_, name)| name.to_lowercase()).collect();
    names.sort();
    call.answer(names)
  }),
  ("convertALPNProtocols", 2, |call| {
    let ctx = call.ctx();
    let options = Object::new(ctx.clone())?;
    options.set("ALPNProtocols", call.arg(0))?;
    let mut bytes = Vec::new();
    for name in setup::alpn(ctx, &options)? {
      bytes.push(u8::try_from(name.len()).unwrap_or(u8::MAX));
      bytes.extend(name);
    }
    if let Some(out) = call.arg(1).as_object()
      && call.arg(0).is_object()
    {
      out.set("ALPNProtocols", crate::buffer::Buffer(bytes))?;
    }
    call.undefined()
  }),
];

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  super::net::namespace(ctx)?;
  let net = super::net::net(ctx)?;
  let tls = Rc::new(Tls {
    socket: Object::new_proto(ctx.clone(), Some(&net.socket))?,
    server: Object::new_proto(ctx.clone(), Some(&net.server))?,
    context: Object::new(ctx.clone())?,
  });
  let module = Object::new(ctx.clone())?;
  methods(&module, true, FUNCTIONS)?;
  let names: Vec<&str> = CIPHERS.iter().map(|(_, name)| *name).collect();
  module.set("DEFAULT_CIPHERS", names.join(":"))?;
  module.set("DEFAULT_ECDH_CURVE", "auto")?;
  module.set("DEFAULT_MAX_VERSION", "TLSv1.3")?;
  module.set("DEFAULT_MIN_VERSION", "TLSv1.2")?;
  module.set(
    "SecureContext",
    class(ctx, "SecureContext", 1, &tls.context, &[], CONTEXT)?,
  )?;
  module.set(
    "TLSSocket",
    socket::define(ctx, &tls.socket, &net.socket.get("constructor")?)?,
  )?;
  module.set("Server", socket::define_server(&tls, &net.server.get("constructor")?)?)?;
  // The system keeps its own and does not list them.
  let freeze: rquickjs::Function<'js> = ctx.globals().get::<_, Object<'js>>("Object")?.get("freeze")?;
  let none: Value<'js> = freeze.call((Array::new(ctx.clone())?,))?;
  module.set("rootCertificates", none)?;
  crate::utils::userdata::keep(
    ctx,
    Loaded {
      tls,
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
  "DEFAULT_CIPHERS",
  "DEFAULT_ECDH_CURVE",
  "DEFAULT_MAX_VERSION",
  "DEFAULT_MIN_VERSION",
  "SecureContext",
  "Server",
  "TLSSocket",
  "checkServerIdentity",
  "connect",
  "convertALPNProtocols",
  "createSecureContext",
  "createServer",
  "getCiphers",
  "rootCertificates",
];

/// `import tls from 'node:tls'`.
pub struct TlsModule;

impl rquickjs::module::ModuleDef for TlsModule {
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
