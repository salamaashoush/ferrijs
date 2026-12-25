//! `tls.TLSSocket` and `tls.Server`.

use rquickjs::function::This;
use rquickjs::object::Property;
use rquickjs::{Array, Class, Ctx, Function, IntoJs as _, Object, Result, Value};

use super::certificate::{check_identity, describe};
use super::setup::Setup;
use super::{Tls, options_of, tls};
use crate::node::net::args::{emit, flag, invoke, is, made, once, spread, this};
use crate::node::net::{self, Handle};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, apply, caught, class, methods, native};
use crate::utils::raw::Ref;

fn hide<'js>(object: &Object<'js>, name: &str, value: impl rquickjs::IntoJs<'js>) -> Result<()> {
  let value = value.into_js(object.ctx())?;
  object.prop(name, Property::from(value).writable().configurable())
}

/// What a socket was made with, and its context beneath.
fn wanted<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Object<'js>> {
  let context: Value<'js> = options.get("secureContext")?;
  let Some(under) = options_of(&context)? else {
    return Ok(options.clone());
  };
  let all = spread(ctx, under.as_value())?;
  for entry in options.props::<rquickjs::Atom<'js>, Value<'js>>() {
    let (name, value) = entry?;
    if !value.is_undefined() {
      all.set(name, value)?;
    }
  }
  Ok(all)
}

const SOCKET: Native = |call| {
  let ctx = call.ctx();
  let tls = tls(ctx)?;
  let (under, given) = (call.arg(0), call.arg(1));
  let Some(socket) = made(&call, &tls.socket)? else {
    let class: rquickjs::function::Constructor<'_> = tls.socket.get("constructor")?;
    return class.construct((under, given));
  };
  let options = spread(ctx, &given)?;
  let is_server = is(&options, "isServer")?;
  hide(&socket, "_tls", options.clone())?;
  socket.set("encrypted", true)?;
  socket.set("authorized", false)?;
  for name in ["authorizationError", "alpnProtocol", "servername", "ssl"] {
    socket.set(name, Value::new_null(ctx.clone()))?;
  }
  socket.set("secureConnecting", true)?;
  if !is_server && is(&options, "servername")? {
    socket.set("servername", options.get::<_, Value<'_>>("servername")?)?;
  }
  let base = Object::new(ctx.clone())?;
  for name in [
    "handle",
    "allowHalfOpen",
    "pauseOnCreate",
    "highWaterMark",
    "signal",
    "onread",
    "manualStart",
    "noDelay",
  ] {
    let value: Value<'_> = options.get(name)?;
    if !value.is_undefined() {
      base.set(name, value)?;
    }
  }
  if let Some(under) = under.as_object() {
    base.set("allowHalfOpen", under.get::<_, Value<'_>>("allowHalfOpen")?)?;
  }
  let net = net::net(ctx)?;
  let plain: Value<'_> = net.socket.get("constructor")?;
  apply(&plain, socket.as_value(), &[base.into_value()])?;
  if let Some(under) = under.as_object() {
    if under.is_instance_of(&plain) {
      take(ctx, &socket, under, is_server)?;
    } else {
      take_stream(ctx, &socket, under)?;
    }
  } else if !under.is_undefined() && !under.is_null() {
    return Err(check::invalid_type(ctx, "socket", "an instance of Duplex", &under));
  }
  Ok(socket.into_value())
};

/// Begin the handshake on a connection that is the socket's.
fn secure<'js>(call: &Call<'_, 'js>, ahead: Vec<u8>) -> Result<()> {
  let ctx = call.ctx();
  let socket = this(call)?;
  let handle: Class<'js, Handle<'js>> = call.arg(0).get()?;
  let options: Object<'js> = socket.get("_tls")?;
  let wanted = wanted(ctx, &options)?;
  let setup = if is(&options, "isServer")? {
    let choose = options.get::<_, Value<'js>>("SNICallback")?.into_function();
    Setup::server(ctx, &wanted, choose)?
  } else {
    let mut host = String::new();
    for named in [
      options.get::<_, Value<'js>>("servername")?,
      options.get("host")?,
      socket.get("_host")?,
    ] {
      if host.is_empty() && check::truthy(&named)? {
        host = text_of(&named)?;
      }
    }
    if host.is_empty() {
      "localhost".clone_into(&mut host);
    }
    let bare = host
      .strip_prefix('[')
      .and_then(|host| host.strip_suffix(']'))
      .map(str::to_owned);
    Setup::client(ctx, &wanted, bare.unwrap_or(host))?
  };
  handle.borrow().secure(setup, ahead);
  Ok(())
}

/// Carry on where a plain socket is: the connection changes hands, and what was
/// the socket is left with nothing to say.
fn take<'js>(ctx: &Ctx<'js>, own: &Object<'js>, socket: &Object<'js>, is_server: bool) -> Result<()> {
  own.set("_parent", socket.clone())?;
  own.set("connecting", true)?;
  if own.get::<_, Value<'js>>("_host")?.is_null() {
    own.set("_host", socket.get::<_, Value<'js>>("_host")?)?;
  }
  let held = [own.clone().into_value(), socket.clone().into_value()];
  let over = native(ctx, "", 0, &held, |call| {
    take_connection(call.ctx(), &call.held_as(0)?, &call.held_as(1)?)?;
    call.undefined()
  })?;
  let failed = native(ctx, "", 1, &held[..1], |call| {
    invoke(&call.held_as(0)?, "destroy", &[call.arg(0)])
  })?;
  let on: Function<'js> = socket.get("on")?;
  on.call::<_, Value<'js>>((This(socket.clone()), "error", failed))?;
  let closed = native(ctx, "", 0, &held[..1], |call| invoke(&call.held_as(0)?, "destroy", &[]))?;
  once(socket, "close", closed)?;
  let ended = native(ctx, "", 0, &held[1..], |call| invoke(&call.held_as(0)?, "destroy", &[]))?;
  once(own, "close", ended)?;
  if is(socket, "connecting")? {
    return once(socket, "connect", over);
  }
  if is_server {
    // Before anything more of the handshake is read as the plain socket's.
    return take_connection(ctx, own, socket);
  }
  // Whoever made this one is still to listen to it.
  crate::uncaught::queue(ctx, &over, &[])
}

fn take_connection<'js>(ctx: &Ctx<'js>, own: &Object<'js>, socket: &Object<'js>) -> Result<()> {
  let handle: Value<'js> = socket.get("_handle")?;
  let ours = Class::<Handle<'js>>::from_value(&handle).ok();
  let gone = is(own, "destroyed")?;
  let Some(ours) = ours.filter(|_| !gone) else {
    let error = if is(socket, "destroyed")? && !gone {
      let thrown = coded(ctx, "Error", "ECONNRESET", "socket hang up");
      caught(ctx, thrown)?
    } else {
      Value::new_undefined(ctx.clone())
    };
    return invoke(own, "destroy", &[error]).map(drop);
  };
  ours.borrow().read(ctx.clone(), false);
  // What it had read already is the start of what is to be deciphered.
  let mut ahead = Vec::new();
  loop {
    let chunk = invoke(socket, "read", &[])?;
    match Ref::of(&chunk).bytes() {
      Some(bytes) => ahead.extend_from_slice(bytes),
      None => break,
    }
  }
  ours.borrow().read(ctx.clone(), false);
  let owner: Value<'js> = socket.get("_owner")?;
  if let Some(owner) = owner.as_object() {
    owner.set("socket", own.clone())?;
    hide(own, "_owner", owner.clone())?;
  }
  socket.set("_handle", Value::new_null(ctx.clone()))?;
  own.set("connecting", false)?;
  if !ahead.is_empty() {
    hide(own, "_ahead", crate::buffer::Buffer(ahead).into_js(ctx)?)?;
  }
  if let Err(error) = net::adopt(&*net::net(ctx)?, own, &handle) {
    let error = caught(ctx, error)?;
    return invoke(own, "destroy", &[error]).map(drop);
  }
  if let Some(server) = socket.get::<_, Value<'js>>("_server")?.as_object() {
    own.set("_server", server.clone())?;
    own.set("server", server.clone())?;
    socket.set("_server", Value::new_null(ctx.clone()))?;
  }
  if !is(&own.get::<_, Object<'js>>("_tls")?, "isServer")? {
    emit(own, ("connect",))?;
  }
  invoke(own, "read", &[0.into_js(ctx)?]).map(drop)
}

/// TLS over any stream: one end of a pair is this socket's connection, and what
/// goes through the other is piped to the stream and back.
fn take_stream<'js>(ctx: &Ctx<'js>, own: &Object<'js>, stream: &Object<'js>) -> Result<()> {
  let is_method = |name: &str| stream.get::<_, Value<'js>>(name).map(|method| method.is_function());
  if !is_method("pipe")? || !is_method("write")? {
    return Err(check::invalid_type(
      ctx,
      "socket",
      "an instance of Duplex",
      stream.as_value(),
    ));
  }
  own.set("_parent", stream.clone())?;
  let net = net::net(ctx)?;
  let class: rquickjs::function::Constructor<'js> = net.socket.get("constructor")?;
  let carrier: Object<'js> = class.construct((spread(ctx, &half_open(ctx)?)?,))?;
  let [mine, other] = net::pair(ctx, [net::hears(ctx, own)?, net::hears(ctx, &carrier)?])?;
  net::adopt(&net, &carrier, &other.into_value())?;
  net::adopt(&net, own, &mine.into_value())?;
  for (from, to) in [(stream, &carrier), (&carrier, stream)] {
    invoke(from, "pipe", &[to.clone().into_value()])?;
  }
  let ends = |of: &Object<'js>, event: &str, what: &Object<'js>| -> Result<()> {
    let destroy = native(ctx, "", 1, &[what.clone().into_value()], |call| {
      let error = call.arg(0);
      let error = if error.is_object() { error } else { call.undefined()? };
      invoke(&call.held_as(0)?, "destroy", &[error])
    })?;
    let on: Function<'js> = of.get("on")?;
    on.call::<_, Value<'js>>((This(of.clone()), event, destroy)).map(drop)
  };
  ends(stream, "error", own)?;
  ends(stream, "close", &carrier)?;
  ends(&carrier, "error", own)?;
  ends(own, "close", stream)?;
  invoke(own, "read", &[0.into_js(ctx)?]).map(drop)
}

fn half_open<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  let options = Object::new(ctx.clone())?;
  options.set("allowHalfOpen", true)?;
  Ok(options.into_value())
}

/// What was not settled is `false`.
fn or_false(value: Value<'_>) -> Value<'_> {
  if value.is_undefined() {
    return flag(&value.ctx().clone(), false);
  }
  value
}

/// What the handshake settled.
const SECURED: Native = |call| {
  let ctx = call.ctx();
  let socket = this(&call)?;
  let how: Object<'_> = call.arg(0).get()?;
  let options: Object<'_> = socket.get("_tls")?;
  let is_server = is(&options, "isServer")?;
  socket.set("secureConnecting", false)?;
  hide(&socket, "_secureEstablished", true)?;
  hide(&socket, "_how", how.clone())?;
  let alpn: Value<'_> = how.get("alpn")?;
  socket.set("alpnProtocol", or_false(alpn))?;
  if is_server {
    socket.set("servername", or_false(how.get("servername")?))?;
  }
  let mut authorized = is(&how, "authorized")?;
  let mut problem: Value<'_> = how.get("problem")?;
  let checks: Value<'_> = options.get("checkServerIdentity")?;
  if problem.is_undefined() && !is_server {
    let mut host: Value<'_> = options.get("servername")?;
    for name in [options.get("host")?, socket.get("_host")?] {
      if !check::truthy(&host)? {
        host = name;
      }
    }
    let certificate = invoke(&socket, "getPeerCertificate", &[flag(ctx, true)])?;
    problem = if checks.is_function() {
      apply(&checks, &call.undefined()?, &[host, certificate])?
    } else {
      check_identity(ctx, &text_of(&host)?, &certificate.get()?)?
    };
    authorized &= !check::truthy(&problem)?;
  }
  let rejects = options.get::<_, Value<'_>>("rejectUnauthorized")?.as_bool() != Some(false);
  if check::truthy(&problem)? {
    let mut code = problem.clone();
    if let Some(problem) = problem.as_object() {
      code = problem.get("code")?;
      if !check::truthy(&code)? {
        code = problem.get("message")?;
      }
    }
    socket.set("authorizationError", code)?;
    socket.set("authorized", false)?;
    if rejects {
      return invoke(&socket, "destroy", &[problem]);
    }
  } else {
    if is_server && !authorized && is(&options, "requestCert")? {
      socket.set("authorizationError", "UNABLE_TO_GET_ISSUER_CERT")?;
    }
    socket.set("authorized", authorized)?;
  }
  emit(&socket, ("secure",))?;
  if !is_server {
    emit(&socket, ("secureConnect",))?;
  }
  if !is(&socket, "destroyed")? {
    invoke(&socket, "read", &[0.into_js(ctx)?])?;
  }
  call.undefined()
};

const PEER_CERTIFICATE: Native = |call| {
  let ctx = call.ctx();
  let socket = this(&call)?;
  let how: Option<Object<'_>> = socket.get("_how")?;
  let raw: Vec<Value<'_>> = match how {
    Some(how) => how.get("certificates")?,
    None => Vec::new(),
  };
  let mut chain = Vec::with_capacity(raw.len());
  let detailed = check::truthy(&call.arg(0))?;
  for certificate in &raw {
    chain.push(describe(ctx, Ref::of(certificate).bytes().unwrap_or_default())?);
    if !detailed {
      break;
    }
  }
  let Some(leaf) = chain.first() else {
    if is(&socket, "destroyed")? {
      return call.answer(rquickjs::Null);
    }
    return call.answer(Object::new(ctx.clone())?);
  };
  if detailed {
    for (at, certificate) in chain.iter().enumerate() {
      // The last is taken to be its own issuer.
      let above = chain.get(at + 1).unwrap_or(certificate);
      certificate.set("issuerCertificate", above.clone())?;
    }
  }
  call.answer(leaf.clone())
};

fn how<'js>(call: &Call<'_, 'js>, name: &str) -> Result<Value<'js>> {
  match this(call)?.get::<_, Option<Object<'js>>>("_how")? {
    Some(how) => how.get(name),
    None => call.undefined(),
  }
}

const METHODS: &[(&str, i32, Native)] = &[
  ("_secured", 1, SECURED),
  ("_secure", 1, |call| {
    let socket = this(&call)?;
    let ahead: Value<'_> = socket.get("_ahead")?;
    let bytes = Ref::of(&ahead).bytes().unwrap_or_default().to_vec();
    if !ahead.is_undefined() {
      hide(&socket, "_ahead", call.undefined()?)?;
    }
    secure(&call, bytes)?;
    call.undefined()
  }),
  // What a connection that was lost before it was secure was to.
  ("_failed", 1, |call| {
    let socket = this(&call)?;
    let options: Object<'_> = socket.get("_tls")?;
    if let Some(error) = call.arg(0).as_object()
      && !is(&options, "isServer")?
      && error
        .get::<_, Value<'_>>("code")?
        .get::<String>()
        .is_ok_and(|code| code == "ECONNRESET")
    {
      for name in ["path", "host", "port", "localAddress"] {
        error.set(name, options.get::<_, Value<'_>>(name)?)?;
      }
    }
    call.undefined()
  }),
  ("getPeerCertificate", 1, PEER_CERTIFICATE),
  ("getCertificate", 0, |call| {
    let ctx = call.ctx();
    let socket = this(&call)?;
    let options = wanted(ctx, &socket.get("_tls")?)?;
    match super::setup::own_certificate(ctx, &options)? {
      Some(certificate) => call.answer(describe(ctx, &certificate)?),
      None => call.answer(Object::new(ctx.clone())?),
    }
  }),
  ("getProtocol", 0, |call| {
    let protocol = how(&call, "protocol")?;
    if protocol.is_undefined() {
      return call.answer(rquickjs::Null);
    }
    Ok(protocol)
  }),
  ("getCipher", 0, |call| {
    let shown = Object::new(call.ctx().clone())?;
    let name = how(&call, "cipher")?;
    if name.is_undefined() {
      return call.answer(shown);
    }
    shown.set("name", super::open_ssl_name(&text_of(&name)?))?;
    shown.set("standardName", name)?;
    shown.set("version", how(&call, "protocol")?)?;
    call.answer(shown)
  }),
  ("isSessionReused", 0, |call| {
    call.answer(how(&call, "resumed")?.as_bool() == Some(true))
  }),
  ("getSession", 0, |call| call.undefined()),
  ("getTLSTicket", 0, |call| call.undefined()),
  ("getEphemeralKeyInfo", 0, |call| {
    call.answer(Object::new(call.ctx().clone())?)
  }),
  ("getFinished", 0, |call| call.undefined()),
  ("getPeerFinished", 0, |call| call.undefined()),
  ("setSession", 1, |call| call.undefined()),
  ("setMaxSendFragment", 1, |call| call.answer(true)),
  ("setServername", 1, |call| {
    let name = call.arg(0);
    check::string(call.ctx(), &name, "name")?;
    let socket = this(&call)?;
    socket.get::<_, Object<'_>>("_tls")?.set("servername", name.clone())?;
    socket.set("servername", name)?;
    call.undefined()
  }),
  ("disableRenegotiation", 0, |call| call.undefined()),
  ("enableTrace", 0, |call| call.undefined()),
  ("renegotiate", 2, |call| {
    // rustls has none, and neither has TLS 1.3.
    let callback = call.arg(1);
    let thrown = coded(
      call.ctx(),
      "Error",
      "ERR_TLS_RENEGOTIATE",
      "Attempt to renegotiate TLS session failed",
    );
    if !callback.is_function() {
      return Err(thrown);
    }
    let error = caught(call.ctx(), thrown)?;
    crate::uncaught::queue(call.ctx(), &callback.get()?, &[error])?;
    call.answer(false)
  }),
  ("setKeyCert", 1, |call| {
    let ctx = call.ctx();
    let options: Object<'_> = this(&call)?.get("_tls")?;
    let context = call.arg(0);
    let context = match options_of(&context)? {
      Some(_) => context,
      None => super::context(ctx, &context)?,
    };
    options.set("secureContext", context)?;
    call.undefined()
  }),
];

pub(super) fn define<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>, base: &Object<'js>) -> Result<Function<'js>> {
  methods(prototype, true, METHODS)?;
  let socket = class(ctx, "TLSSocket", 2, prototype, &[], SOCKET)?;
  socket.set_prototype(Some(base))?;
  Ok(socket)
}

// ---- the server

const SERVER: Native = |call| {
  let ctx = call.ctx();
  let tls = tls(ctx)?;
  let (given, mut listener) = (call.arg(0), call.arg(1));
  let Some(server) = made(&call, &tls.server)? else {
    let class: rquickjs::function::Constructor<'_> = tls.server.get("constructor")?;
    return class.construct((given, listener));
  };
  let options = if given.is_function() {
    listener = given;
    Object::new(ctx.clone())?
  } else if given.is_undefined() || given.is_null() || given.is_object() {
    spread(ctx, &given)?
  } else {
    return Err(check::invalid_type(ctx, "options", "of type object", &given));
  };
  let chooser: Value<'_> = options.get("SNICallback")?;
  if check::truthy(&chooser)? {
    check::function(ctx, &chooser, "options.SNICallback")?;
  }
  let patience: Value<'_> = options.get("handshakeTimeout")?;
  if !patience.is_undefined() {
    check::number(ctx, &patience, "options.handshakeTimeout", f64::NEG_INFINITY)?;
  }
  let plain: Value<'_> = net::net(ctx)?.server.get("constructor")?;
  apply(&plain, server.as_value(), &[options.clone().into_value()])?;
  super::setup::try_out(ctx, &wanted(ctx, &options)?)?;
  hide(&server, "_contexts", Array::new(ctx.clone())?)?;
  hide(&server, "_tls", options)?;
  let on: Function<'_> = server.get("on")?;
  let arrived = native(ctx, "tlsConnectionListener", 1, &[], ARRIVED)?;
  on.call::<_, Value<'_>>((This(server.clone()), "connection", arrived))?;
  if listener.is_function() {
    on.call::<_, Value<'_>>((This(server.clone()), "secureConnection", listener))?;
  }
  Ok(server.into_value())
};

/// The context added last for a name, an exact one before one with a star.
const CHOOSE: Native = |call| {
  let server: Object<'_> = call.held_as(0)?;
  let name = text_of(&call.arg(0))?.to_ascii_lowercase();
  let name = name.strip_suffix('.').unwrap_or(&name);
  let contexts: Vec<Vec<Value<'_>>> = server.get("_contexts")?;
  let mut found = call.undefined()?;
  for context in contexts.iter().rev() {
    let [pattern, context] = &context[..] else { continue };
    let pattern = text_of(pattern)?;
    let is = match pattern.split_once('*') {
      Some((before, after)) => name
        .strip_prefix(before)
        .and_then(|rest| rest.strip_suffix(after))
        .is_some_and(|label| !label.is_empty() && !label.contains('.')),
      None => pattern == name,
    };
    if is {
      found = context.clone();
      break;
    }
  }
  let nothing = Value::new_null(call.ctx().clone());
  apply(&call.arg(1), &call.undefined()?, &[nothing, found])
};

/// Shake hands on a connection, whether it came to the server or a script
/// brought it, and see that through before anybody hears of it.
const ARRIVED: Native = |call| {
  let ctx = call.ctx();
  let server = this(&call)?;
  let options = spread(ctx, &server.get::<_, Value<'_>>("_tls")?)?;
  options.set("isServer", true)?;
  for name in ["handle", "allowHalfOpen", "highWaterMark", "noDelay", "keepAlive"] {
    options.remove(name)?;
  }
  let contexts: Array<'_> = server.get("_contexts")?;
  if !options.get::<_, Value<'_>>("SNICallback")?.is_function() {
    options.remove("SNICallback")?;
    if !contexts.is_empty() {
      let choose = native(ctx, "SNICallback", 2, &[server.clone().into_value()], CHOOSE)?;
      options.set("SNICallback", choose)?;
    }
  }
  let class: rquickjs::function::Constructor<'_> = tls(ctx)?.socket.get("constructor")?;
  let socket: Object<'_> = class.construct((call.arg(0), options))?;
  let options: Object<'_> = server.get("_tls")?;
  let patience: Value<'_> = options.get("handshakeTimeout")?;
  let patience = patience.as_number().unwrap_or(120_000.0);
  let set: Function<'_> = ctx.globals().get("setTimeout")?;
  let late = native(ctx, "", 0, &[socket.clone().into_value()], |call| {
    let thrown = coded(
      call.ctx(),
      "Error",
      "ERR_TLS_HANDSHAKE_TIMEOUT",
      "TLS handshake timeout",
    );
    let error = caught(call.ctx(), thrown)?;
    invoke(&call.held_as(0)?, "destroy", &[error])
  })?;
  let timer: Object<'_> = set.call((late, patience))?;
  invoke(&timer, "unref", &[])?;
  let held = [server.into_value(), socket.clone().into_value(), timer.into_value()];
  // It stays on after the handshake: a client may refuse the certificate once
  // this side is done with it, which is no reason for a server whose script has
  // no listener to end.
  let failed = native(ctx, "", 1, &held, |call| {
    stop_timer(&call)?;
    let socket: Object<'_> = call.held_as(1)?;
    if is(&socket, "secureConnecting")? {
      let server: Object<'_> = call.held_as(0)?;
      emit(&server, ("tlsClientError", call.arg(0), socket))?;
    }
    call.undefined()
  })?;
  let on: Function<'_> = socket.get("on")?;
  on.call::<_, Value<'_>>((This(socket.clone()), "error", failed))?;
  let closed = native(ctx, "", 1, &held, |call| {
    stop_timer(&call)?;
    let socket: Object<'_> = call.held_as(1)?;
    if is(&socket, "secureConnecting")? && !check::truthy(&call.arg(0))? {
      let server: Object<'_> = call.held_as(0)?;
      let error = caught(call.ctx(), coded(call.ctx(), "Error", "ECONNRESET", "socket hang up"))?;
      emit(&server, ("tlsClientError", error, socket))?;
    }
    call.undefined()
  })?;
  once(&socket, "close", closed)?;
  let secured = native(ctx, "", 0, &held, |call| {
    stop_timer(&call)?;
    let server: Object<'_> = call.held_as(0)?;
    emit(&server, ("secureConnection", call.held(1)))?;
    call.undefined()
  })?;
  once(&socket, "secure", secured)?;
  call.undefined()
};

fn stop_timer(call: &Call<'_, '_>) -> Result<()> {
  let clear: Function<'_> = call.ctx().globals().get("clearTimeout")?;
  clear.call::<_, ()>((call.held(2),))
}

const SERVER_METHODS: &[(&str, i32, Native)] = &[
  ("addContext", 2, |call| {
    let ctx = call.ctx();
    let (name, context) = (call.arg(0), call.arg(1));
    if !check::truthy(&name)? {
      let message = "\"servername\" is required parameter for Server.addContext";
      return Err(coded(ctx, "Error", "ERR_TLS_REQUIRED_SERVER_NAME", message));
    }
    let name = text_of(&name)?.to_ascii_lowercase();
    let name = name.strip_suffix('.').unwrap_or(&name);
    let context = match options_of(&context)? {
      Some(_) => context,
      None => super::context(ctx, &context)?,
    };
    let contexts: Array<'_> = this(&call)?.get("_contexts")?;
    let entry = Array::new(ctx.clone())?;
    entry.set(0, name)?;
    entry.set(1, context)?;
    contexts.set(contexts.len(), entry)?;
    call.undefined()
  }),
  ("setSecureContext", 1, |call| {
    let ctx = call.ctx();
    let given = check::object(ctx, &call.arg(0), "options")?;
    super::setup::try_out(ctx, &wanted(ctx, &given)?)?;
    let options: Object<'_> = this(&call)?.get("_tls")?;
    for name in ["ca", "cert", "key", "minVersion", "maxVersion", "secureContext"] {
      options.set(name, given.get::<_, Value<'_>>(name)?)?;
    }
    call.undefined()
  }),
  ("getTicketKeys", 0, |call| {
    crate::buffer::Buffer(vec![0; 48]).into_js(call.ctx())
  }),
  ("setTicketKeys", 1, |call| call.undefined()),
];

pub(super) fn define_server<'js>(tls: &Tls<'js>, base: &Object<'js>) -> Result<Function<'js>> {
  methods(&tls.server, true, SERVER_METHODS)?;
  let server = class(base.ctx(), "Server", 2, &tls.server, &[], SERVER)?;
  server.set_prototype(Some(base))?;
  Ok(server)
}

/// `checkServerIdentity(host, certificate)`
pub(super) const CHECK_IDENTITY: Native = |call| {
  let host = text_of(&call.arg(0))?;
  check_identity(call.ctx(), &host, &call.arg(1).get()?)
};
