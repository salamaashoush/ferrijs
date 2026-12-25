//! `net.Server`, after Node 27's `lib/net.js`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Class, Ctx, Function, Object, Result, Value};

use super::address::{Rules, parse_ip, port};
use super::args::{Asked, after_a_turn, emit, flag, invoke, is, made, number, once, spread, this, whole};
use super::socket::{delay_of, hears};
use super::wire::{self, Handle, Place};
use super::{Net, net};
use crate::events::event_target::follow_abort;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::uncaught::{report_error, tick};
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, accessor, apply, caught, class, methods, native};
use crate::utils::raw::{Engine, Ref};

const BACKLOG: f64 = 511.0;

const SERVER: Native = |call| {
  let ctx = call.ctx();
  let net = net(ctx)?;
  let (given, mut listener) = (call.arg(0), call.arg(1));
  let Some(server) = made(&call, &net.server)? else {
    let class: Constructor<'_> = net.server.read("constructor")?;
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
  // It reads `captureRejections`.
  apply(&net.emitter, server.as_value(), &[options.clone().into_value()])?;
  if listener.is_function() {
    invoke(
      &server,
      "on",
      &[
        rquickjs::String::from_str(ctx.clone(), "connection")?.into_value(),
        listener,
      ],
    )?;
  }
  let delay = delay_of(ctx, &options)?;
  let mark: Value<'_> = options.read("highWaterMark")?;
  if !mark.is_undefined() && !mark.is_number() {
    return Err(check::invalid_type(
      ctx,
      "options.highWaterMark",
      "of type number",
      &mark,
    ));
  }
  server.write("_connections", 0)?;
  server.write("_handle", Value::new_null(ctx.clone()))?;
  server.write("_listening", false)?;
  server.write("_unref", false)?;
  server.write("_listeningId", 1)?;
  for (name, of) in [
    ("allowHalfOpen", "allowHalfOpen"),
    ("pauseOnConnect", "pauseOnConnect"),
    ("noDelay", "noDelay"),
    ("keepAlive", "keepAlive"),
  ] {
    server.set(name, is(&options, of)?)?;
  }
  server.write("keepAliveInitialDelay", delay)?;
  if mark.as_number().is_some_and(|mark| mark >= 0.0) {
    server.write("highWaterMark", mark)?;
  }
  let list: Value<'_> = options.read("blockList")?;
  if Rules::of(ctx, &list)?.is_some() {
    server.write("blockList", list)?;
  }
  Ok(server.into_value())
};

// ---- listening

fn id_of(server: &Object<'_>) -> Result<i32> {
  server.read("_listeningId")
}

fn no_longer_listening(server: &Object<'_>) -> Result<()> {
  server.write("_listening", false)?;
  drop_signal(server)
}

fn drop_signal(server: &Object<'_>) -> Result<()> {
  let kept: Option<Vec<Value<'_>>> = server.read("_abort")?;
  if let Some([signal, listener]) = kept.as_deref() {
    if let Some(signal) = signal.as_object() {
      follow_abort(signal, listener, false)?;
    }
    server.remove("_abort")?;
  }
  Ok(())
}

/// Close the server when `signal` is aborted.
fn follow_signal<'js>(ctx: &Ctx<'js>, server: &Object<'js>, options: &Object<'js>) -> Result<()> {
  let Some(signal) = check::abort_signal(ctx, &options.read("signal")?, "options.signal")? else {
    return Ok(());
  };
  if check::is_aborted(Some(&signal))? {
    return tick(
      ctx,
      |ctx, args| {
        let server: Object<'_> = args[0].to_value(ctx).get()?;
        invoke(&server, "close", &[]).map(drop)
      },
      &[Ref::of(server.as_value())],
    );
  }
  let close = native(ctx, "", 0, &[server.clone().into_value()], |call| {
    invoke(&call.held_as(0)?, "close", &[])
  })?
  .into_value();
  follow_abort(&signal, &close, true)?;
  let kept = vec![signal.into_value(), close];
  server.prop("_abort", Property::from(kept).writable().configurable())
}

/// Say on a later turn that listening failed, or that it began.
fn say_later<'js>(server: &Object<'js>, error: Option<&Value<'js>>) -> Result<()> {
  let ctx = server.ctx();
  if let Some(error) = error {
    server.write("_listening", false)?;
    drop_signal(server)?;
    return tick(
      ctx,
      |ctx, args| {
        let server: Object<'_> = args[0].to_value(ctx).get()?;
        emit(&server, ("error", args[1].to_value(ctx)))
      },
      &[Ref::of(server.as_value()), Ref::of(error)],
    );
  }
  tick(
    ctx,
    |ctx, args| {
      let server: Object<'_> = args[0].to_value(ctx).get()?;
      if is(&server, "_handle")? {
        emit(&server, ("listening",))?;
      }
      Ok(())
    },
    &[Ref::of(server.as_value())],
  )
}

/// Listen on the first of `places` that can be had.
fn open<'js>(ctx: &Ctx<'js>, server: &Object<'js>, places: &[Place], backlog: f64) -> Result<()> {
  let mut failed = None;
  for place in places {
    // What the grant refuses is the caller's mistake, not the network's.
    wire::may_listen(ctx, place)?;
    let heard = native(ctx, "", 2, &[server.clone().into_value()], |call| {
      let server: Object<'_> = call.held_as(0)?;
      invoke(&server, "_accept", &[call.arg(1)])
    })?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It saturates.
    let backlog = backlog as u32;
    match wire::listen(ctx, place, backlog, heard)? {
      Ok(listening) => {
        if is(server, "_unref")? {
          listening.borrow().unref();
        }
        server.write("_handle", listening)?;
        if let Place::Address { ip, port, .. } = place {
          let family = if ip.is_ipv4() { 4 } else { 6 };
          server.write("_connectionKey", format!("{family}:{ip}:{port}"))?;
        }
        return say_later(server, None);
      },
      Err(error) => failed = Some(error),
    }
  }
  match failed {
    Some(error) => say_later(server, Some(&error)),
    None => Ok(()),
  }
}

const LISTEN: Native = |call| {
  let ctx = call.ctx();
  let server = this(&call)?;
  if cfg!(not(feature = "net")) {
    return Err(rquickjs::Exception::throw_type(
      ctx,
      "Connections are not part of this build",
    ));
  }
  let args = call.args(0);
  let Asked { options, callback } = Asked::read(ctx, &args)?;
  if is(&server, "_handle")? || is(&server, "_listening")? {
    let message = "Listen method has been called more than once without closing.";
    return Err(coded(ctx, "Error", "ERR_SERVER_ALREADY_LISTEN", message));
  }
  drop_signal(&server)?;
  if let Some(callback) = callback {
    once(&server, "listening", callback)?;
  }
  server.write("_listeningId", id_of(&server)? + 1)?;
  follow_signal(ctx, &server, &options)?;
  if let Err(error) = listen_as_asked(ctx, &server, &options, &args) {
    let error = caught(ctx, error)?;
    server.write("_listeningId", id_of(&server)? + 1)?;
    no_longer_listening(&server)?;
    return Err(ctx.throw(error));
  }
  Ok(server.into_value())
};

fn listen_as_asked<'js>(
  ctx: &Ctx<'js>,
  server: &Object<'js>,
  options: &Object<'js>,
  args: &[Value<'js>],
) -> Result<()> {
  let given = |at: usize| args.get(at).and_then(whole).filter(|number| *number > 0.0);
  let backlog: Value<'js> = options.read("backlog")?;
  let backlog = backlog
    .as_number()
    .filter(|backlog| *backlog > 0.0)
    .or_else(|| given(1))
    .or_else(|| given(2))
    .unwrap_or(BACKLOG);
  let fd: Value<'js> = options.read("fd")?;
  if fd.as_number().is_some_and(|fd| fd >= 0.0) {
    // The descriptors a script may name are files of this realm's.
    let error = std::io::Error::from_raw_os_error(libc::EINVAL);
    let error = crate::node::system_error::call(ctx, &error, "listen")?;
    return say_later(server, Some(&error));
  }
  let mut wanted: Value<'js> = options.read("port")?;
  let none = args.is_empty()
    || args[0].is_function()
    || (wanted.is_undefined() && options.contains_key("port")?)
    || wanted.is_null();
  if none {
    wanted = number(ctx, 0.0);
  }
  if wanted.is_number() || wanted.is_string() {
    let port = port(ctx, &wanted, "options.port")?;
    let (only_v6, share) = (is(options, "ipv6Only")?, is(options, "reusePort")?);
    let place = |ip: IpAddr| Place::Address {
      ip,
      port,
      only_v6,
      share,
    };
    server.write("_listening", true)?;
    if !is(options, "host")? {
      // Every interface: IPv6's own takes IPv4 as well, where there is one.
      let every = [place(Ipv6Addr::UNSPECIFIED.into()), place(Ipv4Addr::UNSPECIFIED.into())];
      return open(ctx, server, &every, backlog);
    }
    let host = text_of(&options.read("host")?)?;
    if let Some(ip) = parse_ip(&host) {
      return open(ctx, server, &[place(ip)], backlog);
    }
    return listen_on_name(ctx, server, host, (port, only_v6, share), backlog);
  }
  let path: Value<'js> = options.read("path")?;
  if path.is_string() && whole(&path).is_none() {
    server.write("_listening", true)?;
    server.write("_pipeName", path.clone())?;
    let mut everybody = 0;
    for (name, mode) in [("readableAll", 0o444), ("writableAll", 0o222)] {
      if options.get::<_, Value<'js>>(name)?.as_bool() == Some(true) {
        everybody |= mode;
      }
    }
    let path = text_of(&path)?.into();
    return open(ctx, server, &[Place::File { path, everybody }], backlog);
  }
  let options_value = options.as_value();
  let reason = if options.contains_key("port")? || options.contains_key("path")? {
    "is invalid"
  } else {
    "must have the property \"port\" or \"path\""
  };
  Err(check::invalid_value(ctx, "TypeError", "options", options_value, reason))
}

fn is_link_local(ip: IpAddr) -> bool {
  matches!(ip, IpAddr::V6(ip) if ip.segments()[0] & 0xffc0 == 0xfe80)
}

fn listen_on_name<'js>(
  ctx: &Ctx<'js>,
  server: &Object<'js>,
  host: String,
  (port, only_v6, share): (u16, bool, bool),
  backlog: f64,
) -> Result<()> {
  crate::permissions::check_net(ctx, &host, (port != 0).then_some(port))?;
  let text = host.clone();
  let id = id_of(server)?;
  let listen = move |ctx: &Ctx<'js>, server: &Object<'js>, found: &[IpAddr]| -> Result<()> {
    let usable = found.iter().find(|ip| !is_link_local(**ip)).or_else(|| found.first());
    let Some(ip) = usable else {
      no_longer_listening(server)?;
      let error = crate::node::system_error::not_found(ctx, &host)?;
      return emit(server, ("error", error));
    };
    let place = Place::Address {
      ip: *ip,
      port,
      only_v6,
      share,
    };
    if let Err(error) = open(ctx, server, &[place], backlog) {
      let error = caught(ctx, error)?;
      no_longer_listening(server)?;
      return emit(server, ("error", error));
    }
    Ok(())
  };
  let lookup = super::other_lookup(ctx)?;
  let asked = if lookup.is_function() {
    let options = Object::new(ctx.clone())?;
    options.write("all", true)?;
    let (promise, resolve, reject) = Engine::new(ctx).promise()?;
    let held = [resolve.into_value(ctx), reject.into_value(ctx)];
    let answer = native(ctx, "", 2, &held, |call| {
      let error = call.arg(0);
      let failed = check::truthy(&error)?;
      let (settle, with) = if failed { (1, error) } else { (0, call.arg(1)) };
      apply(&call.held(settle), &call.undefined()?, &[with])
    })?;
    let name = rquickjs::String::from_str(ctx.clone(), &text)?.into_value();
    let undefined = Value::new_undefined(ctx.clone());
    apply(&lookup, &undefined, &[name, options.into_value(), answer.into_value()])?;
    let promise: rquickjs::Promise<'js> = promise.into_value(ctx).get()?;
    Some(promise.into_future::<Vec<Object<'js>>>())
  } else {
    None
  };
  let (ctx, server) = (ctx.clone(), server.clone());
  crate::background::start(&ctx.clone(), async move {
    let found: Result<Vec<IpAddr>> = match asked {
      Some(asked) => asked.await.and_then(|found| {
        let addresses = found.into_iter().map(|one| one.read::<String>("address"));
        let addresses = addresses.collect::<Result<Vec<_>>>()?;
        Ok(addresses.iter().filter_map(|address| parse_ip(address)).collect())
      }),
      None => Ok(wire::resolve(text).await.unwrap_or_default()),
    };
    crate::background::turn(&ctx).await;
    let done = match (found, id_of(&server)) {
      (Ok(found), Ok(now)) if now == id => listen(&ctx, &server, &found),
      (Err(error), Ok(now)) => caught(&ctx, error).and_then(|error| {
        if now != id {
          return Ok(());
        }
        no_longer_listening(&server)?;
        emit(&server, ("error", error))
      }),
      (_, now) => now.map(drop),
    };
    if let Err(error) = done {
      report_error(&ctx, &error);
    }
  });
  Ok(())
}

// ---- connections

fn drop_connection<'js>(ctx: &Ctx<'js>, server: &Object<'js>, handle: &Class<'js, Handle<'js>>) -> Result<Value<'js>> {
  let names = handle.borrow().names(ctx.clone())?;
  let told = match names {
    Some(names) => {
      let told = Object::new_proto(ctx.clone(), None)?;
      for (at, end) in ["local", "remote"].into_iter().enumerate() {
        let name: Object<'js> = names.get(at)?;
        for (part, of) in [("Address", "address"), ("Port", "port"), ("Family", "family")] {
          told.set(format!("{end}{part}"), name.get::<_, Value<'js>>(of)?)?;
        }
      }
      told.into_value()
    },
    None => Value::new_undefined(ctx.clone()),
  };
  emit(server, ("drop", told))?;
  handle.borrow().close();
  Ok(Value::new_null(ctx.clone()))
}

/// Make a socket of a connection, and answer with what hears for it.
const ACCEPT: Native = |call| {
  let ctx = call.ctx();
  let server = this(&call)?;
  let handle: Class<'_, Handle<'_>> = call.arg(0).get()?;
  let (most, open): (Value<'_>, f64) = (server.read("maxConnections")?, server.read("_connections")?);
  if most.as_number().is_some_and(|most| open >= most) {
    return drop_connection(ctx, &server, &handle);
  }
  if let Some(rules) = Rules::of(ctx, &server.read("blockList")?)?
    && let Some(names) = handle.borrow().names(ctx.clone())?
  {
    let remote: Object<'_> = names.get(1)?;
    let ip = parse_ip(&remote.read::<String>("address")?);
    if ip.is_none_or(|ip| rules.has(ip)) {
      handle.borrow().close();
      return Ok(Value::new_null(ctx.clone()));
    }
  }
  let options = Object::new(ctx.clone())?;
  options.write("handle", handle)?;
  options.write("allowHalfOpen", is(&server, "allowHalfOpen")?)?;
  options.write("pauseOnCreate", is(&server, "pauseOnConnect")?)?;
  options.write("noDelay", is(&server, "noDelay")?)?;
  let mark: Value<'_> = server.read("highWaterMark")?;
  if !mark.is_undefined() {
    options.write("highWaterMark", mark)?;
  }
  let socket: Object<'_> = invoke(&server, "_socket", &[options.into_value()])?.get()?;
  let hearing = hears(ctx, &socket)?;
  if is(&server, "noDelay")? {
    let handle: Object<'_> = call.arg(0).get()?;
    invoke(&handle, "setNoDelay", &[flag(ctx, true)])?;
  }
  if is(&server, "keepAlive")? {
    let delay: Value<'_> = server.read("keepAliveInitialDelay")?;
    let ms = number(ctx, delay.as_number().unwrap_or(0.0) * 1000.0);
    invoke(&socket, "setKeepAlive", &[flag(ctx, true), ms])?;
  }
  server.write("_connections", open + 1.0)?;
  socket.write("server", server.clone())?;
  socket.write("_server", server.clone())?;
  // What a listener throws is not the connection's fault.
  if let Err(error) = invoke(&server, "_arrived", &[socket.into_value()]) {
    report_error(ctx, &error);
  }
  call.answer(hearing)
};

const CLOSE: Native = |call| {
  let ctx = call.ctx();
  let server = this(&call)?;
  server.write("_listeningId", id_of(&server)? + 1)?;
  no_longer_listening(&server)?;
  let callback = call.arg(0);
  let handle: Value<'_> = server.read("_handle")?;
  if callback.is_function() {
    if handle.is_object() {
      once(&server, "close", callback)?;
    } else {
      let refuse = native(ctx, "close", 0, &[callback], |call| {
        let thrown = coded(call.ctx(), "Error", "ERR_SERVER_NOT_RUNNING", "Server is not running.");
        let error = caught(call.ctx(), thrown)?;
        apply(&call.held(0), &call.undefined()?, &[error])
      })?;
      once(&server, "close", refuse)?;
    }
  }
  if let Some(handle) = handle.as_object() {
    invoke(handle, "close", &[])?;
    server.write("_handle", Value::new_null(ctx.clone()))?;
  }
  invoke(&server, "_emitCloseIfDrained", &[])?;
  Ok(server.into_value())
};

fn refer<'js>(call: &Call<'_, 'js>, name: &'static str, unref: bool) -> Result<Value<'js>> {
  let server = this(call)?;
  server.write("_unref", unref)?;
  if let Some(handle) = server.read::<Value<'js>>("_handle")?.as_object() {
    invoke(handle, name, &[])?;
  }
  Ok(call.this())
}

const METHODS: &[(&str, i32, Native)] = &[
  ("listen", 0, LISTEN),
  ("_accept", 1, ACCEPT),
  ("_socket", 1, |call| {
    let net = net(call.ctx())?;
    let class: Constructor<'_> = net.socket.read("constructor")?;
    class.construct((call.arg(0),))
  }),
  ("_arrived", 1, |call| {
    emit(&this(&call)?, ("connection", call.arg(0)))?;
    call.undefined()
  }),
  ("address", 0, |call| {
    let server = this(&call)?;
    let handle: Value<'_> = server.read("_handle")?;
    let Some(handle) = handle.as_object() else {
      return call.answer(rquickjs::Null);
    };
    let name: Value<'_> = handle.read("name")?;
    if name.is_object() {
      return call.answer(spread(call.ctx(), &name)?);
    }
    Ok(name)
  }),
  ("getConnections", 1, |call| {
    let server = this(&call)?;
    let open: Value<'_> = server.read("_connections")?;
    tick(
      call.ctx(),
      |ctx, args| {
        let engine = Engine::new(ctx);
        let (undefined, null) = (engine.undefined(), engine.null());
        args[0].call(undefined.by_ref(), &[null.by_ref(), args[1]]).map(drop)
      },
      &[call.arg_ref(0), Ref::of(&open)],
    )?;
    Ok(call.this())
  }),
  ("close", 1, CLOSE),
  ("_emitCloseIfDrained", 0, |call| {
    let server = this(&call)?;
    if is(&server, "_handle")? || is(&server, "_connections")? {
      return call.undefined();
    }
    let nothing = call.undefined()?;
    after_a_turn(&server, nothing, |server, _| emit(server, ("close",)));
    call.undefined()
  }),
  ("ref", 0, |call| refer(&call, "ref", false)),
  ("unref", 0, |call| refer(&call, "unref", true)),
];

const DISPOSE: Native = |call| {
  let engine = call.engine();
  let ctx = call.ctx();
  let server = this(&call)?;
  let (promise, resolve, reject) = engine.promise()?;
  let undefined = engine.undefined();
  if !is(&server, "_handle")? {
    resolve.by_ref().call(undefined.by_ref(), &[])?;
    return Ok(call.give(promise));
  }
  let held = [resolve.into_value(ctx), reject.into_value(ctx)];
  let closed = native(ctx, "", 1, &held, |call| {
    let error = call.arg(0);
    if check::truthy(&error)? {
      return apply(&call.held(1), &call.undefined()?, &[error]);
    }
    apply(&call.held(0), &call.undefined()?, &[])
  })?;
  invoke(&server, "close", &[closed.into_value()])?;
  Ok(call.give(promise))
};

pub(super) fn define<'js>(net: &Net<'js>, prototype: &Object<'js>) -> Result<Function<'js>> {
  let ctx = prototype.ctx();
  methods(prototype, true, METHODS)?;
  accessor(
    prototype,
    true,
    "listening",
    &[],
    |call| call.answer(is(&this(&call)?, "_handle")?),
    None,
  )?;
  if let Some(name) = async_dispose(ctx)? {
    let dispose = native(ctx, "[Symbol.asyncDispose]", 0, &[], DISPOSE)?;
    prototype.prop(name, Property::from(dispose).writable().configurable())?;
  }
  let connections = native(ctx, "[Symbol.asyncIterator]", 0, &[], |call| {
    let ctx = call.ctx();
    let options = Object::new(ctx.clone())?;
    options.write("close", vec!["close"])?;
    let event = rquickjs::String::from_str(ctx.clone(), "connection")?.into_value();
    crate::node::events::waiting::iterate(ctx, call.this(), event, Some(options), true)
  })?;
  let name = rquickjs::atom::PredefinedAtom::SymbolAsyncIterator;
  prototype.prop(name, Property::from(connections).writable().configurable())?;
  // What an `async` listener is rejected with ends the connection it was for.
  let rejection = rquickjs::Symbol::new_global(ctx.clone(), "nodejs.rejection")?;
  let rejected = native(ctx, "[captureRejection]", 3, &[], |call| {
    let is_connection = call.arg_ref(1).is_string() && text_of(&call.arg(1))? == "connection";
    if is_connection && let Some(socket) = call.arg(2).as_object() {
      return invoke(socket, "destroy", &[call.arg(0)]);
    }
    emit(&this(&call)?, ("error", call.arg(0)))?;
    call.undefined()
  })?;
  prototype.prop(rejection, Property::from(rejected).writable().configurable())?;
  let server = class(ctx, "Server", 2, prototype, &[], SERVER)?;
  server.set_prototype(net.emitter.as_object())?;
  Ok(server)
}

fn async_dispose<'js>(ctx: &Ctx<'js>) -> Result<Option<rquickjs::Symbol<'js>>> {
  let symbol: Object<'js> = ctx.globals().read("Symbol")?;
  let name: Value<'js> = symbol.read("asyncDispose")?;
  Ok(name.into_symbol())
}
