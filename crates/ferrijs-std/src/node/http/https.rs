//! `node:https`, after Node 27's `lib/https.js`: the messages of `node:http`,
//! over sockets that `node:tls` made.

use std::fmt::Write as _;

use rquickjs::function::Constructor;
use rquickjs::{Ctx, Function, IntoJs as _, Object, Result, Value};

use super::client::wanted;
use super::{Http, http, server};
use crate::node::check;
use crate::node::net::args::{invoke, is, made, spread, this};
use crate::node::net::is_ip;
use crate::node::render::text_of;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Native, accessor, apply, class, methods};
use crate::utils::raw::Ref;

// ---- telling connections apart

/// A text that is the same for two options only where they are. A program's own
/// objects are told apart by which they are.
fn key_of<'js>(http: &Http<'js>, value: &Value<'js>) -> Result<String> {
  if value.is_undefined() {
    return Ok(String::new());
  }
  if value.is_null() {
    return Ok("n".to_owned());
  }
  if let Some(list) = value.as_array() {
    let mut key = format!("a{}", list.len());
    for one in list.iter::<Value<'js>>() {
      let one = key_of(http, &one?)?;
      let _ = write!(key, ":{}:{one}", one.len());
    }
    return Ok(key);
  }
  if let Some(bytes) = Ref::of(value).bytes() {
    use base64::Engine as _;
    let text = base64::engine::general_purpose::STANDARD.encode(bytes);
    return Ok(format!("v{}:{text}", bytes.len()));
  }
  if let Some(object) = value.as_object() {
    let known = invoke(&http.numbered, "get", std::slice::from_ref(value))?;
    let number = if let Some(number) = known.as_number() {
      number
    } else {
      let next = http.last_number.get() + 1.0;
      http.last_number.set(next);
      let args = [
        object.clone().into_value(),
        Value::new_number(object.ctx().clone(), next),
      ];
      invoke(&http.numbered, "set", &args)?;
      next
    };
    return Ok(format!("o{number}"));
  }
  let kind = match value.type_of() {
    rquickjs::Type::Bool => 'b',
    rquickjs::Type::String => 's',
    _ => 'n',
  };
  let text = text_of(value)?;
  Ok(format!("{kind}{}:{text}", text.len()))
}

/// The key of a certificate's key, with what opens it, each of which may come on
/// its own or in a list.
fn material<'js>(http: &Http<'js>, options: &Object<'js>, name: &str, inside: &str) -> Result<String> {
  let (value, pass): (Value<'js>, Value<'js>) = (options.get(name)?, options.read("passphrase")?);
  let pair = |value: &Value<'js>, pass: &Value<'js>| -> Result<String> {
    Ok(format!("{}:{}", key_of(http, value)?, key_of(http, pass)?))
  };
  let Some(list) = value.as_array() else {
    return pair(&value, &pass);
  };
  let mut key = format!("a{}", list.len());
  for one in list.iter::<Value<'js>>() {
    let one = one?;
    let (mut raw, mut own) = (one.clone(), pass.clone());
    if let Some(object) = one.as_object().filter(|_| Ref::of(&one).bytes().is_none()) {
      let (inner, opens): (Value<'js>, Value<'js>) = (object.get(inside)?, object.read("passphrase")?);
      if !inner.is_undefined() {
        raw = inner;
      }
      if !opens.is_undefined() {
        own = opens;
      }
    }
    let one = pair(&raw, &own)?;
    let _ = write!(key, ":{}:{one}", one.len());
  }
  Ok(key)
}

/// How an option counts towards the name of a connection.
#[derive(Clone, Copy, PartialEq)]
enum Counts {
  /// Where it is truthy.
  Truthy,
  /// Where it was given at all.
  Given,
  Key,
  Pfx,
  Server,
}

/// Everything that decides whom a connection trusts, and as whom it speaks: two
/// requests that differ in any of it must not share one.
const IDENTITY: &[(&str, Counts)] = &[
  ("ca", Counts::Truthy),
  ("cert", Counts::Truthy),
  ("ciphers", Counts::Truthy),
  ("key", Counts::Key),
  ("pfx", Counts::Pfx),
  ("rejectUnauthorized", Counts::Given),
  ("servername", Counts::Server),
  ("minVersion", Counts::Truthy),
  ("maxVersion", Counts::Truthy),
  ("secureProtocol", Counts::Truthy),
  ("crl", Counts::Truthy),
  ("honorCipherOrder", Counts::Given),
  ("ecdhCurve", Counts::Given),
  ("dhparam", Counts::Truthy),
  ("secureOptions", Counts::Given),
  ("sessionIdContext", Counts::Truthy),
  ("sigalgs", Counts::Truthy),
  ("secureContext", Counts::Truthy),
  ("allowPartialTrustChain", Counts::Given),
  ("ALPNProtocols", Counts::Truthy),
  ("certificateCompression", Counts::Truthy),
  ("minDHSize", Counts::Given),
  ("pskCallback", Counts::Truthy),
  ("requestOCSP", Counts::Given),
  ("session", Counts::Truthy),
  ("allowRenegotiation", Counts::Given),
];

const GET_NAME: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let options = spread(ctx, &call.arg(0))?;
  let base: Value<'_> = http.agent.read("getName")?;
  let mut name = text_of(&apply(&base, &call.this(), &[options.clone().into_value()])?)?;
  for (option, counts) in IDENTITY {
    name.push(':');
    let value: Value<'_> = options.get(*option)?;
    let given = match counts {
      Counts::Given => !value.is_undefined(),
      Counts::Server => {
        let host: Value<'_> = options.read("host")?;
        !value.is_undefined() && !value.is_null() && !Ref::of(&value).is(Ref::of(&host))
      },
      _ => check::truthy(&value)?,
    };
    if given {
      name.push_str(&match counts {
        Counts::Key => material(&http, &options, option, "pem")?,
        Counts::Pfx => material(&http, &options, option, "buf")?,
        _ => key_of(&http, &value)?,
      });
    }
  }
  // Whom one request would refuse, another must not have let in for it.
  let checks: Value<'_> = options.read("checkServerIdentity")?;
  if checks.is_function() {
    let usual: Value<'_> = crate::node::tls::namespace(ctx)?.read("checkServerIdentity")?;
    if checks != usual {
      name.push(':');
      name.push_str(&key_of(&http, &checks)?);
    }
  }
  call.answer(name)
};

// ---- the agent

const AGENT: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let Some(agent) = made(&call, &http.secure_agent)? else {
    let class: Constructor<'_> = http.secure_agent.read("constructor")?;
    return class.construct((call.arg(0),));
  };
  let options = http.bare(&call.arg(0))?;
  for (name, usual) in [("defaultPort", 443.into_js(ctx)?), ("protocol", "https:".into_js(ctx)?)] {
    let given: Value<'_> = options.get(name)?;
    if given.is_undefined() || given.is_null() {
      options.set(name, usual)?;
    }
  }
  let most: Value<'_> = options.read("maxCachedSessions")?;
  let base: Value<'_> = http.agent.read("constructor")?;
  apply(&base, agent.as_value(), &[options.into_value()])?;
  agent.write(
    "maxCachedSessions",
    if most.is_undefined() { 100.into_js(ctx)? } else { most },
  )?;
  Ok(agent.into_value())
};

const CREATE_CONNECTION: Native = |call| {
  let ctx = call.ctx();
  let (first, second, third) = (call.arg(0), call.arg(1), call.arg(2));
  let plain = |value: &Value<'_>| value.is_object() && !value.is_function();
  let options = [&first, &second, &third].into_iter().find(|value| plain(value));
  let options = match options {
    Some(options) => spread(ctx, options)?,
    None => Object::new(ctx.clone())?,
  };
  if first.is_number() {
    options.write("port", first)?;
  }
  if second.is_string() {
    options.write("host", second)?;
  }
  let named: Value<'_> = options.read("servername")?;
  if named.is_undefined() || named.is_null() {
    let host: Value<'_> = options.read("host")?;
    if host.is_string() {
      let is_address = is_ip(&text_of(&host)?);
      options.write("servername", if is_address { "".into_js(ctx)? } else { host })?;
    }
  }
  let connect: Value<'_> = crate::node::tls::namespace(ctx)?.read("connect")?;
  apply(&connect, &call.undefined()?, &[options.into_value()])
};

// ---- the server

const SERVER: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let (mut given, mut listener) = (call.arg(0), call.arg(1));
  let Some(server) = made(&call, &http.secure_server)? else {
    let class: Constructor<'_> = http.secure_server.read("constructor")?;
    return class.construct((given, listener));
  };
  if given.is_function() {
    listener = std::mem::replace(&mut given, call.undefined()?);
  } else if !given.is_undefined() && !given.is_null() {
    check::object(ctx, &given, "options")?;
  }
  let given = spread(ctx, &given)?;
  server::configure(ctx, &server, &given)?;
  let options = Object::new(ctx.clone())?;
  options.write("noDelay", true)?;
  if !is(&given, "ALPNProtocols")? && !is(&given, "ALPNCallback")? {
    options.write("ALPNProtocols", vec!["http/1.1"])?;
  }
  for pair in given.props::<rquickjs::Atom<'_>, Value<'_>>() {
    let (name, value) = pair?;
    options.set(name, value)?;
  }
  options.write("allowHalfOpen", true)?;
  let base: Value<'_> = crate::node::tls::namespace(ctx)?.read("Server")?;
  apply(
    &base,
    server.as_value(),
    &[options.into_value(), http.connected.clone()],
  )?;
  invoke(&server, "on", &["listening".into_js(ctx)?, http.listens.clone()])?;
  if check::truthy(&listener)? {
    invoke(&server, "on", &["request".into_js(ctx)?, listener])?;
  }
  let failed = crate::utils::native::native(ctx, "", 2, &[], |call| {
    let args = ["clientError".into_js(call.ctx())?, call.arg(0), call.arg(1)];
    if !check::truthy(&invoke(&this(&call)?, "emit", &args)?)? {
      invoke(&call.arg(1).get()?, "destroy", &[call.arg(0)])?;
    }
    call.undefined()
  })?;
  invoke(&server, "on", &["tlsClientError".into_js(ctx)?, failed.into_value()])?;
  Ok(server.into_value())
};

fn send<'js>(ctx: &Ctx<'js>, args: [Value<'js>; 3]) -> Result<Object<'js>> {
  let http = http(ctx)?;
  let asked = wanted(ctx, args)?;
  asked
    .options
    .write("_defaultAgent", http.secure_global.borrow().clone())?;
  let class: Constructor<'js> = http.request.read("constructor")?;
  class.construct((asked.options, asked.callback))
}

const FUNCTIONS: &[(&str, i32, Native)] = &[
  ("createServer", 2, |call| {
    let class: Constructor<'_> = http(call.ctx())?.secure_server.read("constructor")?;
    class.construct((call.arg(0), call.arg(1)))
  }),
  ("get", 3, |call| {
    let request = send(call.ctx(), [call.arg(0), call.arg(1), call.arg(2)])?;
    invoke(&request, "end", &[])?;
    Ok(request.into_value())
  }),
  ("request", 3, |call| {
    let request = send(call.ctx(), [call.arg(0), call.arg(1), call.arg(2)])?;
    Ok(request.into_value())
  }),
];

const GLOBAL: Native = |call| Ok(http(call.ctx())?.secure_global.borrow().clone());
const PUT_GLOBAL: Native = |call| {
  http(call.ctx())?.secure_global.replace(call.arg(0));
  call.undefined()
};

pub(super) fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  super::namespace(ctx)?;
  let tls = crate::node::tls::namespace(ctx)?;
  let http = http(ctx)?;
  let base: Object<'js> = tls.read("Server")?;

  let prototype = &http.secure_agent;
  methods(
    prototype,
    true,
    &[("getName", 0, GET_NAME), ("createConnection", 0, CREATE_CONNECTION)],
  )?;
  http.secure_get_name.replace(prototype.read("getName")?);
  let agent: Function<'js> = class(ctx, "Agent", 1, prototype, &[], AGENT)?;
  agent.set_prototype(Some(&http.agent.read::<Object<'js>>("constructor")?))?;

  let prototype = &http.secure_server;
  prototype.set_prototype(Some(&base.read::<Object<'js>>("prototype")?))?;
  methods(prototype, true, server::SHARED)?;
  methods(
    prototype,
    true,
    &[("close", 2, |call| {
      let base: Object<'_> = crate::node::tls::namespace(call.ctx())?.read("Server")?;
      server::close(&this(&call)?, &base.read("prototype")?, call.arg(0), call.arg(1))?;
      Ok(call.this())
    })],
  )?;
  let server: Function<'js> = class(ctx, "Server", 2, prototype, &[], SERVER)?;
  server.set_prototype(Some(&base))?;

  http.secure_global.replace(super::usual_agent(ctx, &http.secure_agent)?);
  let module = Object::new(ctx.clone())?;
  module.write("Agent", agent)?;
  module.write("Server", server)?;
  methods(&module, true, FUNCTIONS)?;
  accessor(&module, true, "globalAgent", &[], GLOBAL, Some(PUT_GLOBAL))?;
  Ok(module)
}
