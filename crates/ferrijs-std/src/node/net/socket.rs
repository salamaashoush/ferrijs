//! `net.Socket`, after Node 27's `lib/net.js`.

use std::io::IoSlice;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use rquickjs::function::{Constructor, This};
use rquickjs::object::Property;
use rquickjs::{Class, Ctx, Function, IntoJs as _, Object, Result, Value};

use super::address::{Rules, parse_ip, port};
use super::args::{Asked, after_a_turn, emit, flag, invoke, is, made, number, once, spread, this};
use super::wire::{self, Dial, Handle, KeepAlive, Target};
use super::{Net, net};
use crate::node::render::text_of;
use crate::node::{check, coded, system_error};
use crate::uncaught::tick;
use crate::utils::bytes::ObjectBytes;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, accessor, apply, class, methods, native};
use crate::utils::raw::Ref;

/// The longest a timer waits.
const LONGEST: f64 = 2_147_483_647.0;

/// The connection of a socket, where it is one of ours.
fn handle_of<'js>(net: &Net<'js>, socket: &Object<'js>) -> Result<Option<Class<'js, Handle<'js>>>> {
  let handle: Value<'js> = socket.get(net.handle.atom())?;
  Ok(Class::from_value(&handle).ok())
}

/// Whatever is in the place of one.
fn any_handle<'js>(net: &Net<'js>, socket: &Object<'js>) -> Result<Option<Object<'js>>> {
  let handle: Value<'js> = socket.get(net.handle.atom())?;
  Ok(handle.into_object())
}

/// Set what is nobody else's business.
fn hide<'js>(object: &Object<'js>, name: &str, value: impl rquickjs::IntoJs<'js>) -> Result<()> {
  let value = value.into_js(object.ctx())?;
  object.prop(name, Property::from(value).writable().configurable())
}

fn error_of<'js>(ctx: &Ctx<'js>, class: &str, code: &str, message: &str) -> Result<Value<'js>> {
  crate::utils::native::caught(ctx, coded(ctx, class, code, message))
}

// ---- making one

const SOCKET: Native = |call| {
  let ctx = call.ctx();
  let net = net(ctx)?;
  let given = call.arg(0);
  let Some(socket) = made(&call, &net.socket)? else {
    let class: Constructor<'_> = net.socket.read("constructor")?;
    return class.construct((given,));
  };
  let options = if given.is_number() {
    let options = Object::new(ctx.clone())?;
    options.write("fd", given)?;
    options
  } else {
    spread(ctx, &given)?
  };
  for name in ["objectMode", "readableObjectMode", "writableObjectMode"] {
    if is(&options, name)? {
      let value: Value<'_> = options.get(name)?;
      let name = format!("options.{name}");
      return Err(check::invalid_value(
        ctx,
        "TypeError",
        &name,
        &value,
        "is not supported",
      ));
    }
  }
  let delay = delay_of(ctx, &options)?;
  let half_open = is(&options, "allowHalfOpen")?;
  options.write("allowHalfOpen", half_open)?;
  options.write("emitClose", false)?;
  options.write("autoDestroy", true)?;
  options.write("decodeStrings", true)?;

  socket.write("connecting", false)?;
  socket.write("_hadError", false)?;
  for name in ["_handle", "_parent", "_host"] {
    socket.set(name, Value::new_null(ctx.clone()))?;
  }
  apply(&net.duplex, socket.as_value(), &[options.clone().into_value()])?;

  let handle: Value<'_> = options.read("handle")?;
  let fd: Value<'_> = options.read("fd")?;
  if handle.is_undefined() && !fd.is_undefined() {
    // The descriptors a script may name are files of this realm's.
    check::integer(ctx, &fd, "options.fd", 0.0)?;
    let error = std::io::Error::from_raw_os_error(libc::EINVAL);
    return Err(ctx.throw(system_error::call(ctx, &error, "open")?));
  }
  hide(&socket, "_noDelay", is(&options, "noDelay")?)?;
  let alive = is(&options, "keepAlive")?;
  let settings = [flag(ctx, alive), number(ctx, delay)];
  hide(&socket, "_keepAlive", settings.to_vec())?;
  let service: Value<'_> = options.read("typeOfService")?;
  if !service.is_undefined() {
    check::between(ctx, &service, "options.typeOfService", 0.0, 255.0)?;
  }
  hide(&socket, "_typeOfService", service)?;
  let onread: Value<'_> = options.read("onread")?;
  if let Some(onread) = onread.as_object() {
    hide(&socket, "_onread", own_buffer(ctx, onread)?)?;
  }
  let on: Function<'_> = socket.read("on")?;
  on.call::<_, Value<'_>>((This(socket.clone()), "end", net.on_end.clone()))?;
  socket.write("server", Value::new_null(ctx.clone()))?;
  socket.write("_server", Value::new_null(ctx.clone()))?;
  let block_list: Value<'_> = options.read("blockList")?;
  if Rules::of(ctx, &block_list)?.is_some() {
    socket.write("blockList", block_list)?;
  }
  if check::truthy(&handle)? {
    adopt(&net, &socket, &handle)?;
    let readable: Value<'_> = options.read("readable")?;
    if readable.as_bool() != Some(false) {
      if is(&options, "pauseOnCreate")? {
        invoke(&socket, "pause", &[])?;
      } else if !is(&options, "manualStart")? {
        invoke(&socket, "read", &[number(ctx, 0.0)])?;
      }
    }
  }
  Ok(socket.into_value())
};

/// `keepAliveInitialDelay`, in whole seconds.
pub(super) fn delay_of<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<f64> {
  let delay: Value<'js> = options.read("keepAliveInitialDelay")?;
  if delay.is_undefined() {
    return Ok(0.0);
  }
  match delay.as_number() {
    Some(delay) => Ok(seconds(delay)),
    None => Err(check::invalid_type(
      ctx,
      "options.keepAliveInitialDelay",
      "of type number",
      &delay,
    )),
  }
}

fn seconds(ms: f64) -> f64 {
  if ms > 0.0 { (ms / 1000.0).trunc() } else { 0.0 }
}

/// `onread`: `[buffer, make, callback]`, where the script brings the memory.
fn own_buffer<'js>(ctx: &Ctx<'js>, onread: &Object<'js>) -> Result<Value<'js>> {
  let (buffer, callback): (Value<'js>, Value<'js>) = (onread.read("buffer")?, onread.read("callback")?);
  let undefined = Value::new_undefined(ctx.clone());
  if !callback.is_function() {
    return Ok(undefined);
  }
  if buffer.is_function() {
    let first = apply(&buffer, &undefined, &[])?;
    return vec![first, buffer, callback].into_js(ctx);
  }
  if Ref::of(&buffer).bytes().is_none() {
    return Ok(undefined);
  }
  vec![buffer, undefined, callback].into_js(ctx)
}

/// Give a socket its connection, with what was asked of it before there was
/// one.
pub(in crate::node) fn adopt<'js>(net: &Net<'js>, socket: &Object<'js>, handle: &Value<'js>) -> Result<()> {
  let ctx = socket.ctx();
  socket.set(net.handle.atom(), handle.clone())?;
  let Some(handle) = handle.as_object() else {
    return Ok(());
  };
  let onread: Value<'js> = socket.read("_onread")?;
  if let (Some(onread), Ok(ours)) = (onread.as_array(), Class::<Handle<'js>>::from_object(handle).ok_or(())) {
    ours.borrow().read_at_most(room_in(onread)?);
  }
  // Before anything is written, so that all of it goes in TLS.
  let secure: Value<'js> = socket.read("_secure")?;
  if secure.is_function()
    && let Err(error) = apply(&secure, socket.as_value(), &[handle.clone().into_value()])
  {
    // Not left dialling behind a socket nobody was given.
    socket.set(net.handle.atom(), Value::new_null(ctx.clone()))?;
    invoke(handle, "close", &[])?;
    return Err(error);
  }
  Ok(())
}

/// What a socket was told to be before it was connected.
fn settle<'js>(net: &Net<'js>, socket: &Object<'js>) -> Result<()> {
  let ctx = socket.ctx();
  let Some(handle) = any_handle(net, socket)? else {
    return Ok(());
  };
  let has = |name: &str| handle.get::<_, Value<'js>>(name).map(|method| method.is_function());
  if is(socket, "_noDelay")? && has("setNoDelay")? {
    invoke(&handle, "setNoDelay", &[flag(ctx, true)])?;
  }
  let alive: Vec<Value<'js>> = socket.read("_keepAlive")?;
  if alive.first().is_some_and(|on| on.as_bool() == Some(true)) && has("setKeepAlive")? {
    invoke(&handle, "setKeepAlive", &alive)?;
  }
  let service: Value<'js> = socket.read("_typeOfService")?;
  if !service.is_undefined() && has("setTypeOfService")? {
    invoke(&handle, "setTypeOfService", &[service])?;
  }
  Ok(())
}

// ---- what comes from the connection

/// A function that hears for `socket`. The owner, which it holds, is where a TLS
/// socket that takes the connection over puts itself.
pub(in crate::node) fn hears<'js>(ctx: &Ctx<'js>, socket: &Object<'js>) -> Result<Function<'js>> {
  let owner = Object::new(ctx.clone())?;
  owner.write("socket", socket.clone())?;
  hide(socket, "_owner", owner.clone())?;
  native(ctx, "", 2, &[owner.into_value()], |call| {
    let ctx = call.ctx();
    let net = net(ctx)?;
    let owner: Object<'_> = call.held_as(0)?;
    let socket: Object<'_> = owner.read("socket")?;
    if socket.read::<bool>("destroyed")? {
      return call.undefined();
    }
    active(&net, &socket)?;
    let detail = call.arg(1);
    let name = text_of(&call.arg(0))?;
    match name.as_str() {
      "data" => data(&net, &socket, detail)?,
      "end" => {
        invoke(&socket, "push", &[Value::new_null(ctx.clone())])?;
        invoke(&socket, "read", &[number(ctx, 0.0)])?;
      },
      "connect" => connected(&net, &socket)?,
      "secure" => {
        invoke(&socket, "_secured", &[detail])?;
      },
      "error" => {
        socket.write("connecting", false)?;
        if socket.read::<Value<'_>>("_failed")?.is_function() {
          invoke(&socket, "_failed", std::slice::from_ref(&detail))?;
        }
        invoke(&socket, "destroy", &[detail])?;
      },
      "lookup" => {
        let told: Vec<Value<'_>> = detail.get()?;
        send(&socket, "lookup", told)?;
      },
      "attempt" => {
        let told: Vec<Value<'_>> = detail.get()?;
        let tried: Value<'_> = socket.read("autoSelectFamilyAttemptedAddresses")?;
        if let (Some(tried), [ip, port, ..]) = (tried.as_array(), &told[..]) {
          tried.set(tried.len(), format!("{}:{}", text_of(ip)?, text_of(port)?))?;
        }
        send(&socket, "connectionAttempt", told)?;
      },
      "attemptFailed" => send(&socket, "connectionAttemptFailed", detail.get()?)?,
      "attemptTimeout" => send(&socket, "connectionAttemptTimeout", detail.get()?)?,
      _ => {},
    }
    call.undefined()
  })
}

fn send<'js>(socket: &Object<'js>, event: &str, told: Vec<Value<'js>>) -> Result<()> {
  emit(socket, (event, rquickjs::function::Rest(told)))
}

fn connected<'js>(net: &Net<'js>, socket: &Object<'js>) -> Result<()> {
  socket.write("connecting", false)?;
  settle(net, socket)?;
  emit(socket, ("connect",))?;
  emit(socket, ("ready",))?;
  if !socket.read::<bool>("destroyed")? && !invoke(socket, "isPaused", &[])?.get::<bool>()? {
    invoke(socket, "read", &[number(socket.ctx(), 0.0)])?;
  }
  Ok(())
}

fn data<'js>(net: &Net<'js>, socket: &Object<'js>, chunk: Value<'js>) -> Result<()> {
  let undefined = Value::new_undefined(socket.ctx().clone());
  let onread: Value<'js> = socket.read("_onread")?;
  let more = if let Some(onread) = onread.as_array() {
    fill(net, socket, onread, &chunk)?
  } else {
    // `node:http` reads for itself, past what a stream does for others.
    let tap: Value<'js> = socket.get(net.tap.atom())?;
    if tap.is_function() && socket.read::<f64>("readableLength")? <= 0.0 {
      return apply(&tap, &undefined, &[chunk]).map(drop);
    }
    invoke(socket, "push", &[chunk])?.as_bool() == Some(true)
  };
  if !more && let Some(handle) = any_handle(net, socket)? {
    invoke(&handle, "read", &[flag(socket.ctx(), false)])?;
  }
  Ok(())
}

/// Copy what came, which is no more than there is room for, into the memory the
/// script brought, and say so. Answers whether it wants more.
fn fill<'js>(net: &Net<'js>, socket: &Object<'js>, onread: &rquickjs::Array<'js>, chunk: &Value<'js>) -> Result<bool> {
  let ctx = onread.ctx();
  let undefined = Value::new_undefined(ctx.clone());
  let (make, callback): (Value<'js>, Value<'js>) = (onread.get(1)?, onread.get(2)?);
  let buffer: Value<'js> = onread.get(0)?;
  let took = write_into(&buffer, Ref::of(chunk).bytes().unwrap_or_default());
  #[allow(clippy::cast_precision_loss)] // At most a chunk.
  let answer = apply(&callback, socket.as_value(), &[number(ctx, took as f64), buffer])?;
  if make.is_function() {
    let next = apply(&make, &undefined, &[])?;
    if Ref::of(&next).bytes().is_some() {
      onread.set(0, next)?;
    }
  }
  let room = room_in(onread)?;
  if let Some(handle) = handle_of(net, socket)? {
    handle.borrow().read_at_most(room);
  }
  Ok(room > 0 && answer.as_bool() != Some(false))
}

/// How much goes into the memory the script brought: none once it was given
/// away.
fn room_in(onread: &rquickjs::Array<'_>) -> Result<usize> {
  let buffer: Value<'_> = onread.get(0)?;
  Ok(Ref::of(&buffer).bytes().map_or(0, <[u8]>::len))
}

/// How much of `bytes` went into a `Uint8Array`: none where it has no memory.
#[allow(unsafe_code)]
fn write_into(buffer: &Value<'_>, bytes: &[u8]) -> usize {
  let Some(room) = Ref::of(buffer).bytes() else {
    return 0;
  };
  let count = room.len().min(bytes.len());
  // SAFETY: the memory of a live array, of which nothing else holds a borrow,
  // and no script runs meanwhile.
  unsafe { std::ptr::copy(bytes.as_ptr(), room.as_ptr().cast_mut(), count) };
  count
}

// ---- time

/// The clock that `_last` is read off, in milliseconds.
pub(in crate::node) fn now() -> f64 {
  thread_local! {
    static START: Instant = Instant::now();
  }
  START.with(|start| start.elapsed().as_secs_f64() * 1000.0)
}

/// Send what the system takes of `bytes` at once, past what a stream does for its
/// writes, where the socket has nothing else to do. Answers how much that was.
#[cfg(feature = "net")]
pub(in crate::node) fn send_past_stream<'js>(socket: &Object<'js>, bytes: &[u8]) -> Result<usize> {
  let ctx = socket.ctx();
  let net = net(ctx)?;
  let handle: Value<'js> = socket.get(net.handle.atom())?;
  let Some(handle) = crate::utils::instance::instance::<Handle<'js>>(&handle) else {
    return Ok(0);
  };
  let connecting: Value<'js> = socket.get(net.connecting.atom())?;
  if connecting.as_bool() == Some(true) || !crate::node::streams::writes_nothing(ctx, socket)? {
    return Ok(0);
  }
  active(&net, socket)?;
  let sent = handle.borrow().send_now(bytes);
  Ok(sent)
}

/// Note that something happened. The timer is left as it is: moving one for
/// every packet costs more than looking at the time when it goes off. One that
/// went off already is started again.
pub(super) fn active<'js>(net: &Net<'js>, socket: &Object<'js>) -> Result<()> {
  let timer: Value<'js> = socket.get(net.timer.atom())?;
  if timer.is_undefined() {
    return Ok(());
  }
  hide(socket, "_last", now())?;
  if timer.is_null() {
    start_timer(socket, socket.read("timeout")?)?;
  }
  Ok(())
}

fn start_timer<'js>(socket: &Object<'js>, ms: f64) -> Result<()> {
  let ctx = socket.ctx();
  let expired = native(ctx, "", 0, &[socket.clone().into_value()], |call| {
    let socket: Object<'_> = call.held_as(0)?;
    let left = socket.read::<f64>("_last")? + socket.read::<f64>("timeout")? - now();
    if left > 1.0 {
      start_timer(&socket, left)?;
      return call.undefined();
    }
    hide(&socket, "_timer", Value::new_null(call.ctx().clone()))?;
    invoke(&socket, "_onTimeout", &[])
  })?;
  let set: Function<'js> = ctx.globals().read("setTimeout")?;
  let timer: Object<'js> = set.call((expired, ms))?;
  invoke(&timer, "unref", &[])?;
  hide(socket, "_timer", timer)
}

fn stop_timer(socket: &Object<'_>) -> Result<()> {
  let ctx = socket.ctx();
  let timer: Value<'_> = socket.read("_timer")?;
  if timer.is_object() {
    let clear: Function<'_> = ctx.globals().read("clearTimeout")?;
    clear.call::<_, ()>((timer.clone(),))?;
  }
  if !timer.is_undefined() {
    hide(socket, "_timer", Value::new_undefined(ctx.clone()))?;
  }
  Ok(())
}

const SET_TIMEOUT: Native = |call| {
  let ctx = call.ctx();
  let socket = this(&call)?;
  if socket.read::<bool>("destroyed")? {
    return Ok(call.this());
  }
  let (ms, callback) = (call.arg(0), call.arg(1));
  socket.write("timeout", ms.clone())?;
  let Some(wanted) = ms.as_number() else {
    return Err(check::invalid_type(ctx, "msecs", "of type number", &ms));
  };
  if !wanted.is_finite() || wanted < 0.0 {
    return Err(check::out_of_range(ctx, "msecs", "a non-negative finite number", &ms));
  }
  stop_timer(&socket)?;
  if !callback.is_undefined() {
    check::function(ctx, &callback, "callback")?;
  }
  if wanted <= 0.0 {
    if callback.is_function() {
      let off: Function<'_> = socket.read("removeListener")?;
      off.call::<_, Value<'_>>((This(socket), "timeout", callback))?;
    }
    return Ok(call.this());
  }
  let kept = wanted.min(LONGEST);
  if kept < wanted {
    socket.write("timeout", kept)?;
  }
  hide(&socket, "_last", now())?;
  start_timer(&socket, kept)?;
  if callback.is_function() {
    once(&socket, "timeout", callback)?;
  }
  Ok(call.this())
};

// ---- connecting

fn connect_now<'js>(net: &Net<'js>, socket: &Object<'js>, dial: Dial) -> Result<()> {
  let ctx = socket.ctx();
  let handle = wire::connect(ctx, dial, hears(ctx, socket)?)?;
  adopt(net, socket, &handle.into_value())
}

/// The address a script's own lookup gave, which may be wrong in every way.
fn looked_up<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let net = net(ctx)?;
  let (socket, options): (Object<'js>, Object<'js>) = (call.held_as(0)?, call.held_as(1)?);
  if !is(&socket, "connecting")? {
    return call.undefined();
  }
  let host = call.held(2);
  let (error, found) = (call.arg(0), call.arg(1));
  if check::truthy(&error)? {
    let undefined = call.undefined()?;
    send(
      &socket,
      "lookup",
      vec![error.clone(), undefined.clone(), undefined, host],
    )?;
    return destroy_later(&socket, &error).and_then(|()| call.undefined());
  }
  let mut addresses = Vec::new();
  let one = |ip: &Value<'js>, family: &Value<'js>| -> Result<std::result::Result<std::net::IpAddr, Value<'js>>> {
    let Some(address) = ip
      .is_string()
      .then(|| text_of(ip).ok())
      .flatten()
      .and_then(|t| parse_ip(&t))
    else {
      let message = format!("Invalid IP address: {}", text_of(ip)?);
      return error_of(ctx, "TypeError", "ERR_INVALID_IP_ADDRESS", &message).map(Err);
    };
    if !matches!(crate::node::check::int(family), Some(4 | 6)) {
      let (host, port): (Value<'js>, Value<'js>) = (options.read("host")?, options.read("port")?);
      let message = format!(
        "Invalid address family: {} {}:{}",
        text_of(family)?,
        text_of(&host)?,
        text_of(&port)?
      );
      let error = error_of(ctx, "RangeError", "ERR_INVALID_ADDRESS_FAMILY", &message)?;
      if let Some(error) = error.as_object() {
        error.write("host", host)?;
        error.write("port", port)?;
      }
      return Ok(Err(error));
    }
    Ok(Ok(address))
  };
  let mut wrong = None;
  if let Some(list) = found.as_array() {
    for item in list.iter::<Object<'js>>() {
      let item = item?;
      let (ip, family): (Value<'js>, Value<'js>) = (item.read("address")?, item.read("family")?);
      send(
        &socket,
        "lookup",
        vec![error.clone(), ip.clone(), family.clone(), host.clone()],
      )?;
      if !is(&socket, "connecting")? {
        return call.undefined();
      }
      match one(&ip, &family)? {
        Ok(address) => addresses.push(address),
        Err(error) => wrong = wrong.or(Some(error)),
      }
    }
  } else {
    let family = call.arg(2);
    send(
      &socket,
      "lookup",
      vec![error, found.clone(), family.clone(), host.clone()],
    )?;
    if !is(&socket, "connecting")? {
      return call.undefined();
    }
    match one(&found, &family)? {
      Ok(address) => addresses.push(address),
      Err(error) => wrong = Some(error),
    }
  }
  if addresses.is_empty() {
    if let Some(error) = wrong {
      destroy_later(&socket, &error)?;
    }
    return call.undefined();
  }
  let mut dial = dial_of(ctx, &socket, &options)?;
  if let Target::Host { found, .. } = &mut dial.target {
    *found = Some(addresses);
  }
  let dialled = wire::may_dial(ctx, &dial).and_then(|()| connect_now(&net, &socket, dial));
  if let Err(error) = dialled {
    let error = crate::utils::native::caught(ctx, error)?;
    invoke(&socket, "destroy", &[error])?;
  }
  call.undefined()
}

fn destroy_later<'js>(socket: &Object<'js>, error: &Value<'js>) -> Result<()> {
  tick(
    socket.ctx(),
    |ctx, args| {
      let socket: Object<'_> = args[0].to_value(ctx).get()?;
      invoke(&socket, "destroy", &[args[1].to_value(ctx)]).map(drop)
    },
    &[Ref::of(socket.as_value()), Ref::of(error)],
  )
}

/// Read and check everything `connect` takes.
fn dial_of<'js>(ctx: &Ctx<'js>, socket: &Object<'js>, options: &Object<'js>) -> Result<Dial> {
  let blocked = Rules::of(ctx, &socket.read("blockList")?)?;
  if is(options, "path")? {
    let path: Value<'js> = options.read("path")?;
    check::string(ctx, &path, "options.path")?;
    return Ok(Dial {
      target: Target::File(text_of(&path)?.into()),
      family: 0,
      local: None,
      patience: None,
      blocked: None,
    });
  }
  let host = if is(options, "host")? {
    let host: Value<'js> = options.read("host")?;
    check::string(ctx, &host, "options.host")?;
    let text = text_of(&host)?;
    if text.contains('\0') {
      let reason = "must be a string without null bytes";
      return Err(check::invalid_value(ctx, "TypeError", "options.host", &host, reason));
    }
    text
  } else {
    "localhost".to_owned()
  };
  let mut from = None;
  if is(options, "localAddress")? {
    let address: Value<'js> = options.read("localAddress")?;
    let text = text_of(&address)?;
    from = Some(parse_ip(&text).ok_or_else(|| {
      let message = format!("Invalid IP address: {text}");
      coded(ctx, "TypeError", "ERR_INVALID_IP_ADDRESS", &message)
    })?);
  }
  let mut from_port = 0;
  if is(options, "localPort")? {
    let given: Value<'js> = options.read("localPort")?;
    if !given.is_number() {
      return Err(check::invalid_type(ctx, "options.localPort", "of type number", &given));
    }
    from_port = port(ctx, &given, "options.localPort")?;
  }
  let to: Value<'js> = options.read("port")?;
  if !to.is_number() && !to.is_string() {
    let expected = "one of type number or string";
    return Err(check::invalid_type(ctx, "options.port", expected, &to));
  }
  let to = port(ctx, &to, "Port")?;

  let selects: Value<'js> = options.read("autoSelectFamily")?;
  let net = net(ctx)?;
  let selects = if selects.is_undefined() || selects.is_null() {
    net.auto_select.get()
  } else {
    check::boolean(ctx, &selects, "options.autoSelectFamily")?
  };
  let patience: Value<'js> = options.read("autoSelectFamilyAttemptTimeout")?;
  let patience = if patience.is_undefined() || patience.is_null() {
    net.patience.get()
  } else {
    let name = "options.autoSelectFamilyAttemptTimeout";
    check::between(ctx, &patience, name, 1.0, LONGEST)?.max(10.0)
  };
  let family: Value<'js> = options.read("family")?;
  let family = match crate::node::check::int(&family) {
    Some(4) => 4,
    Some(6) => 6,
    _ if family.is_string() => match text_of(&family)?.as_str() {
      "IPv4" => 4,
      "IPv6" => 6,
      _ => 0,
    },
    _ => 0,
  };
  let family = match from {
    Some(ip) if ip.is_ipv4() => 4,
    Some(_) => 6,
    None => family,
  };
  let local = (from.is_some() || from_port > 0).then(|| {
    let any = std::net::IpAddr::from([0, 0, 0, 0]);
    SocketAddr::new(from.unwrap_or(any), from_port)
  });
  Ok(Dial {
    target: Target::Host {
      host,
      port: to,
      found: None,
    },
    family,
    local,
    patience: (selects && family == 0).then(|| Duration::from_secs_f64(patience / 1000.0)),
    blocked,
  })
}

/// `hints`, as `dns.lookup` checks them.
fn hints<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Value<'js>> {
  let hints: Value<'js> = options.read("hints")?;
  if !check::truthy(&hints)? {
    return Ok(number(ctx, 0.0));
  }
  let known = super::ADDRCONFIG | super::V4MAPPED | super::ALL;
  match crate::node::check::int(&hints) {
    Some(given) if given & !known == 0 => Ok(hints),
    _ => Err(check::invalid_value(ctx, "TypeError", "hints", &hints, "is invalid")),
  }
}

const CONNECT: Native = |call| {
  let ctx = call.ctx();
  let net = net(ctx)?;
  let socket = this(&call)?;
  if cfg!(not(feature = "net")) {
    return Err(rquickjs::Exception::throw_type(
      ctx,
      "Connections are not part of this build",
    ));
  }
  let Asked { options, callback } = Asked::read(ctx, &call.args(0))?;
  if let Some(callback) = callback {
    once(&socket, "connect", callback)?;
  }
  if let Some(parent) = socket.read::<Option<Object<'_>>>("_parent")?
    && is(&parent, "connecting")?
  {
    return Ok(call.this());
  }
  let path: Value<'_> = options.read("path")?;
  let no_path = path.is_undefined() || path.is_null();
  if options.read::<Value<'_>>("port")?.is_undefined() && no_path {
    let message = "The \"options\" or \"port\" or \"path\" argument must be specified";
    return Err(coded(ctx, "TypeError", "ERR_MISSING_ARGS", message));
  }
  // An end that was met puts another in its place.
  if Ref::of(socket.as_value())
    .own(crate::utils::raw::Name::new(ctx, "write")?.id())?
    .is_some()
  {
    socket.remove("write")?;
  }
  if is(&socket, "destroyed")? {
    socket.set(net.handle.atom(), Value::new_null(ctx.clone()))?;
    hide(&socket, "_names", call.undefined()?)?;
  }
  invoke(&socket, "_undestroy", &[])?;
  active(&net, &socket)?;
  socket.write("connecting", true)?;
  let dial = dial_of(ctx, &socket, &options)?;
  let hints = hints(ctx, &options)?;
  if options.read::<Value<'_>>("noDelay")?.as_bool() == Some(true) {
    hide(&socket, "_noDelay", true)?;
  }
  if is(&options, "keepAlive")? {
    let settings = [flag(ctx, true), number(ctx, delay_of(ctx, &options)?)];
    hide(&socket, "_keepAlive", settings.to_vec())?;
  }
  let limit: Value<'_> = options.read("timeout")?;
  if check::truthy(&limit)? {
    invoke(&socket, "setTimeout", &[limit])?;
  }
  let Target::Host { host, .. } = &dial.target else {
    wire::may_dial(ctx, &dial)?;
    connect_now(&net, &socket, dial)?;
    return Ok(call.this());
  };
  socket.write("_host", host.as_str())?;
  let several = dial.patience.is_some() && parse_ip(host).is_none();
  let mut lookup: Value<'_> = options.read("lookup")?;
  if lookup.is_undefined() || lookup.is_null() {
    // What a library put in the place of `dns.lookup` is asked as well.
    lookup = super::other_lookup(ctx)?;
  }
  if parse_ip(host).is_none() && !lookup.is_undefined() && !lookup.is_null() {
    check::function(ctx, &lookup, "options.lookup")?;
    let asked = Object::new(ctx.clone())?;
    asked.write("family", options.read::<Value<'_>>("family")?)?;
    if dial.family != 0 {
      asked.write("family", dial.family)?;
    }
    asked.write("hints", hints)?;
    if several {
      asked.write("all", true)?;
      socket.write("autoSelectFamilyAttemptedAddresses", rquickjs::Array::new(ctx.clone())?)?;
    }
    let host = host.as_str().into_js(ctx)?;
    // As it is now: the defaults may have changed once there is an answer.
    let options = spread(ctx, options.as_value())?;
    options.write("autoSelectFamily", several)?;
    let held = [socket.clone().into_value(), options.into_value(), host.clone()];
    let answer = native(ctx, "", 3, &held, looked_up)?;
    let undefined = call.undefined()?;
    apply(&lookup, &undefined, &[host, asked.into_value(), answer.into_value()])?;
    return Ok(call.this());
  }
  wire::may_dial(ctx, &dial)?;
  if several {
    socket.write("autoSelectFamilyAttemptedAddresses", rquickjs::Array::new(ctx.clone())?)?;
  }
  connect_now(&net, &socket, dial)?;
  Ok(call.this())
};

// ---- reading and writing

/// Do `run` once there is a connection. `callback` is told where there never
/// is one.
fn once_connected<'js>(
  socket: &Object<'js>,
  callback: Option<Value<'js>>,
  run: Native,
  held: &[Value<'js>],
) -> Result<()> {
  let ctx = socket.ctx();
  if let Some(callback) = callback {
    let closed = native(ctx, "", 0, &[callback], |call| {
      let message = "Socket closed before the connection was established";
      let error = error_of(call.ctx(), "Error", "ERR_SOCKET_CLOSED_BEFORE_CONNECTION", message)?;
      apply(&call.held(0), &call.undefined()?, &[error])
    })?;
    once(socket, "close", closed.clone())?;
    let mut all = vec![socket.clone().into_value(), closed.into_value()];
    all.extend_from_slice(held);
    let run_value = native(ctx, "", 0, &all, run)?;
    return once(socket, "connect", run_value);
  }
  let mut all = vec![socket.clone().into_value(), Value::new_undefined(ctx.clone())];
  all.extend_from_slice(held);
  once(socket, "connect", native(ctx, "", 0, &all, run)?)
}

/// The socket a function of [`once_connected`] is about, which no longer waits
/// to hear that it was closed.
fn connected_one<'js>(call: &Call<'_, 'js>) -> Result<Object<'js>> {
  let socket: Object<'js> = call.held_as(0)?;
  if call.held_ref(1).is_function() {
    let off: Function<'js> = socket.read("removeListener")?;
    off.call::<_, Value<'js>>((This(socket.clone()), "close", call.held(1)))?;
  }
  Ok(socket)
}

const READ: Native = |call| {
  let net = net(call.ctx())?;
  let socket = this(&call)?;
  let connecting = socket.get::<_, Value<'_>>(net.connecting.atom())?.as_bool() == Some(true);
  match any_handle(&net, &socket)?.filter(|_| !connecting) {
    Some(handle) => match Class::<Handle<'_>>::from_object(&handle) {
      Some(handle) => handle.borrow().read(call.ctx().clone(), true),
      None => drop(invoke(&handle, "readStart", &[])?),
    },
    // The stream asks once and waits, so a read that comes early is kept.
    None => once_connected(
      &socket,
      None,
      |call| {
        let socket = connected_one(&call)?;
        invoke(&socket, "_read", &[])
      },
      &[],
    )?,
  }
  call.undefined()
};

/// Write one chunk or a list of them, and call back once the system has it all.
fn write<'js>(net: &Net<'js>, socket: &Object<'js>, chunks: &Value<'js>, callback: &Value<'js>) -> Result<()> {
  let ctx = socket.ctx();
  let undefined = Value::new_undefined(ctx.clone());
  let Some(handle) = handle_of(net, socket)? else {
    let error = error_of(ctx, "Error", "ERR_SOCKET_CLOSED", "Socket is closed")?;
    return apply(callback, &undefined, &[error]).map(drop);
  };
  active(net, socket)?;
  let bytes_of = |chunk: &Value<'js>| ObjectBytes::from(ctx, chunk);
  let left = if let Some(list) = chunks.as_array() {
    let mut pieces = Vec::with_capacity(list.len());
    for item in list.iter::<Object<'js>>() {
      pieces.push(bytes_of(&item?.read("chunk")?)?);
    }
    let pieces: Vec<&[u8]> = pieces.iter().map(|piece| piece.as_bytes(ctx)).collect::<Result<_>>()?;
    let slices: Vec<IoSlice<'_>> = pieces.iter().map(|piece| IoSlice::new(piece)).collect();
    let total: usize = pieces.iter().map(|piece| piece.len()).sum();
    let mut sent = handle.borrow().send_all_now(&slices);
    if sent == total {
      None
    } else {
      let mut left = Vec::with_capacity(total - sent);
      for piece in pieces {
        let skipped = sent.min(piece.len());
        sent -= skipped;
        left.extend_from_slice(&piece[skipped..]);
      }
      Some(left)
    }
  } else {
    let chunk = bytes_of(chunks)?;
    let bytes = chunk.as_bytes(ctx)?;
    let sent = handle.borrow().send_now(bytes);
    (sent < bytes.len()).then(|| bytes[sent..].to_vec())
  };
  let Some(left) = left else {
    return apply(callback, &undefined, &[]).map(drop);
  };
  let done = native(ctx, "", 1, &[socket.clone().into_value(), callback.clone()], |call| {
    let socket: Object<'_> = call.held_as(0)?;
    active(&*net_of(&call)?, &socket)?;
    apply(&call.held(1), &call.undefined()?, &[call.arg(0)])
  })?;
  handle.borrow().send(left, done);
  Ok(())
}

fn net_of<'js>(call: &Call<'_, 'js>) -> Result<std::rc::Rc<Net<'js>>> {
  net(call.ctx())
}

fn write_or_wait<'js>(call: &Call<'_, 'js>, chunks: Value<'js>, callback: Value<'js>) -> Result<Value<'js>> {
  let net = net_of(call)?;
  let socket = this(call)?;
  if socket.get::<_, Value<'js>>(net.connecting.atom())?.as_bool() != Some(true) {
    write(&net, &socket, &chunks, &callback)?;
    return call.undefined();
  }
  hide(&socket, "_pendingData", chunks.clone())?;
  once_connected(
    &socket,
    Some(callback.clone()),
    |call| {
      let socket = connected_one(&call)?;
      hide(&socket, "_pendingData", call.undefined()?)?;
      write(&*net_of(&call)?, &socket, &call.held(2), &call.held(3))?;
      call.undefined()
    },
    &[chunks, callback],
  )?;
  call.undefined()
}

const FINAL: Native = |call| {
  let net = net_of(&call)?;
  let socket = this(&call)?;
  if is(&socket, "connecting")? {
    once_connected(
      &socket,
      None,
      |call| {
        let socket = connected_one(&call)?;
        invoke(&socket, "_final", &[call.held(2)])
      },
      &[call.arg(0)],
    )?;
    return call.undefined();
  }
  let handle = handle_of(&net, &socket)?;
  let Some(handle) = handle.filter(|handle| !handle.borrow().finish_now()) else {
    return apply(&call.arg(0), &call.undefined()?, &[]);
  };
  let done = native(call.ctx(), "", 1, &[call.arg(0)], |call| {
    // The other side has gone, which is as finished as it can be.
    let error = call.arg(0);
    let gone = match error.as_object() {
      Some(error) => error.read::<Option<String>>("code")?.as_deref() == Some("ENOTCONN"),
      None => true,
    };
    let error = if gone { call.undefined()? } else { error };
    apply(&call.held(0), &call.undefined()?, &[error])
  })?;
  handle.borrow().finish(done);
  call.undefined()
};

/// `Duplex`'s own method. Where the script brought the memory nothing is kept in
/// the stream, so whether to read is for the connection.
fn flow<'js>(call: &Call<'_, 'js>, name: &str, on: bool) -> Result<Value<'js>> {
  let net = net_of(call)?;
  let socket = this(call)?;
  if socket.read::<Value<'js>>("_onread")?.is_array()
    && !is(&socket, "connecting")?
    && let Some(handle) = handle_of(&net, &socket)?
  {
    handle.borrow().read(call.ctx().clone(), on);
  }
  let duplex: Object<'js> = net.duplex.get()?;
  let prototype: Object<'js> = duplex.read("prototype")?;
  apply(&prototype.get(name)?, &call.this(), &call.args(0))
}

/// What a socket that the other side has ended answers a write with.
const WRITE_AFTER_END: Native = |call| {
  let ctx = call.ctx();
  let net = net_of(&call)?;
  let socket = this(&call)?;
  if !is(&socket, "writableEnded")? {
    let duplex: Object<'_> = net.duplex.get()?;
    let prototype: Object<'_> = duplex.read("prototype")?;
    return apply(&prototype.read("write")?, &call.this(), &call.args(0));
  }
  let callback = if call.arg(1).is_function() {
    call.arg(1)
  } else {
    call.arg(2)
  };
  let error = error_of(ctx, "Error", "EPIPE", "This socket has been ended by the other party")?;
  if callback.is_function() {
    tick(
      ctx,
      |ctx, args| {
        let undefined = crate::utils::raw::Engine::new(ctx).undefined();
        args[0].call(undefined.by_ref(), &args[1..]).map(drop)
      },
      &[Ref::of(&callback), Ref::of(&error)],
    )?;
  }
  invoke(&socket, "destroy", &[error])?;
  call.answer(false)
};

const ON_END: Native = |call| {
  let socket = this(&call)?;
  if !is(&socket, "allowHalfOpen")? {
    let write = native(call.ctx(), "writeAfterFIN", 3, &[], WRITE_AFTER_END)?;
    hide(&socket, "write", write)?;
  }
  call.undefined()
};

// ---- the end

const DESTROY: Native = |call| {
  let ctx = call.ctx();
  let net = net_of(&call)?;
  let socket = this(&call)?;
  let (error, callback) = (call.arg(0), call.arg(1));
  socket.write("connecting", false)?;
  stop_timer(&socket)?;
  if let Some(handle) = any_handle(&net, &socket)? {
    if let Some(handle) = Class::<Handle<'_>>::from_object(&handle) {
      let handle = handle.borrow();
      hide(&socket, "_came", handle.came())?;
      hide(&socket, "_sent", handle.sent())?;
      if socket.read::<Value<'_>>("_names")?.is_undefined() {
        hide(&socket, "_names", handle.names(ctx.clone())?)?;
      }
      if is(&socket, "resetAndClosing")? {
        socket.write("resetAndClosing", false)?;
        handle.reset();
      } else {
        handle.close();
      }
    } else {
      invoke(&handle, "close", &[])?;
    }
    socket.set(net.handle.atom(), Value::new_null(ctx.clone()))?;
  }
  apply(&callback, &call.undefined()?, std::slice::from_ref(&error))?;
  let failed = flag(ctx, check::truthy(&error)?);
  after_a_turn(&socket, failed, |socket, failed| emit(socket, ("close", failed)));
  if let Some(server) = socket.read::<Option<Object<'_>>>("_server")? {
    server.write("_connections", server.read::<f64>("_connections")? - 1.0)?;
    invoke(&server, "_emitCloseIfDrained", &[])?;
    socket.write("_server", Value::new_null(ctx.clone()))?;
  }
  call.undefined()
};

const DESTROY_SOON: Native = |call| {
  let socket = this(&call)?;
  if is(&socket, "_destroyingOnFinish")? {
    return call.undefined();
  }
  if is(&socket, "writable")? {
    invoke(&socket, "end", &[])?;
  }
  if is(&socket, "writableFinished")? {
    invoke(&socket, "destroy", &[])?;
    return call.undefined();
  }
  hide(&socket, "_destroyingOnFinish", true)?;
  let finish = native(call.ctx(), "", 0, &[socket.clone().into_value()], |call| {
    let socket: Object<'_> = call.held_as(0)?;
    hide(&socket, "_destroyingOnFinish", false)?;
    invoke(&socket, "destroy", &[])
  })?;
  once(&socket, "finish", finish)?;
  call.undefined()
};

const RESET: Native = |call| {
  let ctx = call.ctx();
  let net = net_of(&call)?;
  let socket = this(&call)?;
  let Some(handle) = handle_of(&net, &socket)? else {
    let error = error_of(ctx, "Error", "ERR_SOCKET_CLOSED", "Socket is closed")?;
    invoke(&socket, "destroy", &[error])?;
    return Ok(call.this());
  };
  if !handle.borrow().is_tcp() {
    let message = "This handle type cannot be sent";
    return Err(coded(ctx, "TypeError", "ERR_INVALID_HANDLE_TYPE", message));
  }
  if is(&socket, "connecting")? {
    once_connected(
      &socket,
      None,
      |call| {
        let socket = connected_one(&call)?;
        invoke(&socket, "_reset", &[])
      },
      &[],
    )?;
  } else {
    invoke(&socket, "_reset", &[])?;
  }
  Ok(call.this())
};

// ---- options

const SET_NO_DELAY: Native = |call| {
  let ctx = call.ctx();
  let net = net_of(&call)?;
  let socket = this(&call)?;
  let on = call.arg_ref(0).is_undefined() || check::truthy(&call.arg(0))?;
  let was = is(&socket, "_noDelay")?;
  hide(&socket, "_noDelay", on)?;
  if on != was
    && let Some(handle) = any_handle(&net, &socket)?
    && handle.read::<Value<'_>>("setNoDelay")?.is_function()
  {
    invoke(&handle, "setNoDelay", &[flag(ctx, on)])?;
  }
  Ok(call.this())
};

const SET_KEEP_ALIVE: Native = |call| {
  let ctx = call.ctx();
  let net = net_of(&call)?;
  let socket = this(&call)?;
  let mut given = [call.arg(0), call.arg(1), call.arg(2), call.arg(3)];
  if let Some(options) = call.arg(0).as_object() {
    given = [
      options.read("enable")?,
      options.read("initialDelay")?,
      options.read("interval")?,
      options.read("count")?,
    ];
  }
  let [on, delay, interval, count] = given;
  let on = check::truthy(&on)?;
  let interval = match interval.as_number() {
    Some(ms) => number(ctx, seconds(ms)),
    None => call.undefined()?,
  };
  let wanted = [
    flag(ctx, on),
    number(ctx, seconds(delay.as_number().unwrap_or(0.0))),
    interval,
    count,
  ];
  let was: Vec<Value<'_>> = socket.read("_keepAlive")?;
  hide(&socket, "_keepAlive", wanted.to_vec())?;
  let undefined = call.undefined()?;
  let changed = wanted.iter().enumerate().any(|(at, value)| {
    let was = was.get(at).unwrap_or(&undefined);
    (at == 0 || on) && !Ref::of(was).is(Ref::of(value))
  });
  if changed
    && let Some(handle) = any_handle(&net, &socket)?
    && handle.read::<Value<'_>>("setKeepAlive")?.is_function()
  {
    invoke(&handle, "setKeepAlive", &wanted)?;
  }
  Ok(call.this())
};

const SET_TYPE_OF_SERVICE: Native = |call| {
  let ctx = call.ctx();
  let net = net_of(&call)?;
  let socket = this(&call)?;
  let to = call.arg(0);
  if to.as_number().is_some_and(f64::is_nan) {
    return Err(check::invalid_type(ctx, "tos", "of type number", &to));
  }
  check::between(ctx, &to, "tos", 0.0, 255.0)?;
  let was: Value<'_> = socket.read("_typeOfService")?;
  hide(&socket, "_typeOfService", to.clone())?;
  if !Ref::of(&was).is(Ref::of(&to))
    && let Some(handle) = any_handle(&net, &socket)?
    && handle.read::<Value<'_>>("setTypeOfService")?.is_function()
  {
    invoke(&handle, "setTypeOfService", &[to])?;
  }
  Ok(call.this())
};

const GET_TYPE_OF_SERVICE: Native = |call| {
  let net = net_of(&call)?;
  let socket = this(&call)?;
  if let Some(handle) = handle_of(&net, &socket)?.filter(|_| !is(&socket, "connecting").unwrap_or(true)) {
    let service = handle.borrow().type_of_service();
    return match service {
      Ok(service) => call.answer(service),
      Err(error) => Err(system_error::throw_call(call.ctx(), &error, "getTypeOfService")),
    };
  }
  let kept: Value<'_> = socket.read("_typeOfService")?;
  if kept.is_undefined() { call.answer(0) } else { Ok(kept) }
};

fn refer<'js>(call: &Call<'_, 'js>, name: &'static str, again: Native) -> Result<Value<'js>> {
  let net = net_of(call)?;
  let socket = this(call)?;
  match any_handle(&net, &socket)? {
    Some(handle) if handle.get::<_, Value<'js>>(name)?.is_function() => {
      invoke(&handle, name, &[])?;
    },
    Some(_) => {},
    None => once_connected(&socket, None, again, &[])?,
  }
  Ok(call.this())
}

// ---- what it says of itself

fn names<'js>(socket: &Object<'js>, which: usize) -> Result<Option<Object<'js>>> {
  let net = net(socket.ctx())?;
  let mut names: Option<Vec<Object<'js>>> = socket.read("_names")?;
  if names.is_none()
    && let Some(handle) = handle_of(&net, socket)?
  {
    let found = handle.borrow().names(socket.ctx().clone())?;
    if let Some(found) = found {
      hide(socket, "_names", found.clone())?;
      names = Some(found.into_value().get()?);
    }
  }
  Ok(names.and_then(|names| names.into_iter().nth(which)))
}

/// A part of this end's address, or of the other's: held are which end and
/// which part.
fn name_part<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let which: usize = call.held_as(0)?;
  match names(&this(&call)?, which)? {
    Some(name) => name.get(call.held_as::<rquickjs::String<'js>>(1)?),
    None => call.undefined(),
  }
}

/// How many bytes came, or were given to be sent.
fn count(socket: &Object<'_>, came: bool) -> Result<f64> {
  let net = net(socket.ctx())?;
  #[allow(clippy::cast_precision_loss)] // Past 2^53 bytes, any count will do.
  if let Some(handle) = handle_of(&net, socket)? {
    let handle = handle.borrow();
    return Ok(if came { handle.came() } else { handle.sent() } as f64);
  }
  let kept: Option<f64> = socket.get(if came { "_came" } else { "_sent" })?;
  Ok(kept.unwrap_or(0.0))
}

/// What is waiting to be written, in bytes.
fn waiting<'js>(ctx: &Ctx<'js>, chunk: &Value<'js>) -> Result<f64> {
  if let Some(list) = chunk.as_array() {
    let mut total = 0.0;
    for item in list.iter::<Object<'js>>() {
      total += waiting(ctx, &item?.read("chunk")?)?;
    }
    return Ok(total);
  }
  if chunk.is_undefined() || chunk.is_null() {
    return Ok(0.0);
  }
  #[allow(clippy::cast_precision_loss)] // What is in memory.
  Ok(ObjectBytes::from(ctx, chunk)?.as_bytes(ctx)?.len() as f64)
}

const GETTERS: &[(&str, bool, Native)] = &[
  ("_connecting", false, |call| this(&call)?.read("connecting")),
  ("pending", false, |call| {
    let socket = this(&call)?;
    let pending = !is(&socket, "_handle")? || is(&socket, "connecting")?;
    call.answer(pending)
  }),
  ("readyState", false, |call| {
    let socket = this(&call)?;
    let state = if is(&socket, "connecting")? {
      "opening"
    } else {
      match (is(&socket, "readable")?, is(&socket, "writable")?) {
        (true, true) => "open",
        (true, false) => "readOnly",
        (false, true) => "writeOnly",
        (false, false) => "closed",
      }
    };
    call.answer(state)
  }),
  ("bufferSize", false, |call| {
    let socket = this(&call)?;
    if is(&socket, "_handle")? {
      socket.read("writableLength")
    } else {
      call.undefined()
    }
  }),
  ("bytesRead", true, |call| call.answer(count(&this(&call)?, true)?)),
  ("_bytesDispatched", true, |call| {
    call.answer(count(&this(&call)?, false)?)
  }),
  ("bytesWritten", true, |call| {
    let socket = this(&call)?;
    let buffered: Value<'_> = socket.read("writableBuffer")?;
    if buffered.is_undefined() || buffered.is_null() {
      return call.undefined();
    }
    let pending = waiting(call.ctx(), &socket.read("_pendingData")?)?;
    call.answer(count(&socket, false)? + waiting(call.ctx(), &buffered)? + pending)
  }),
];

const METHODS: &[(&str, i32, Native)] = &[
  ("connect", 0, CONNECT),
  ("_read", 1, READ),
  ("_write", 3, |call| {
    let (chunk, callback) = (call.arg(0), call.arg(2));
    write_or_wait(&call, chunk, callback)
  }),
  ("_writev", 2, |call| {
    let (chunks, callback) = (call.arg(0), call.arg(1));
    write_or_wait(&call, chunks, callback)
  }),
  ("_final", 1, FINAL),
  ("_destroy", 2, DESTROY),
  ("_reset", 0, |call| {
    let socket = this(&call)?;
    socket.write("resetAndClosing", true)?;
    invoke(&socket, "destroy", &[])
  }),
  ("pause", 0, |call| flow(&call, "pause", false)),
  ("resume", 0, |call| flow(&call, "resume", true)),
  ("read", 1, |call| flow(&call, "read", true)),
  ("destroySoon", 0, DESTROY_SOON),
  ("resetAndDestroy", 0, RESET),
  ("setTimeout", 2, SET_TIMEOUT),
  ("_onTimeout", 0, |call| {
    emit(&this(&call)?, ("timeout",))?;
    call.undefined()
  }),
  ("_unrefTimer", 0, |call| {
    active(&*net_of(&call)?, &this(&call)?)?;
    call.undefined()
  }),
  ("setNoDelay", 1, SET_NO_DELAY),
  ("setKeepAlive", 4, SET_KEEP_ALIVE),
  ("setTypeOfService", 1, SET_TYPE_OF_SERVICE),
  ("getTypeOfService", 0, GET_TYPE_OF_SERVICE),
  ("ref", 0, |call| {
    refer(&call, "ref", |call| invoke(&connected_one(&call)?, "ref", &[]))
  }),
  ("unref", 0, |call| {
    refer(&call, "unref", |call| invoke(&connected_one(&call)?, "unref", &[]))
  }),
  ("address", 0, |call| match names(&this(&call)?, 0)? {
    Some(name) => call.answer(name),
    None => call.answer(Object::new(call.ctx().clone())?),
  }),
  ("end", 3, |call| {
    let net = net_of(&call)?;
    let duplex: Object<'_> = net.duplex.get()?;
    let prototype: Object<'_> = duplex.read("prototype")?;
    apply(&prototype.read("end")?, &call.this(), &call.args(0))?;
    Ok(call.this())
  }),
];

pub(super) fn define<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>, duplex: &Object<'js>) -> Result<Function<'js>> {
  methods(prototype, true, METHODS)?;
  prototype.write("_active", prototype.read::<Value<'js>>("_unrefTimer")?)?;
  for (name, enumerable, body) in GETTERS {
    accessor(prototype, *enumerable, name, &[], *body, None)?;
  }
  for (which, end) in ["local", "remote"].into_iter().enumerate() {
    for (part, of) in [("Address", "address"), ("Family", "family"), ("Port", "port")] {
      let held = [which.into_js(ctx)?, of.into_js(ctx)?];
      accessor(prototype, true, &format!("{end}{part}"), &held, name_part, None)?;
    }
  }
  let socket = class(ctx, "Socket", 1, prototype, &[], SOCKET)?;
  socket.set_prototype(Some(duplex))?;
  Ok(socket)
}

/// The first listener of every socket for its end.
pub(super) fn on_end<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  native(ctx, "onReadableStreamEnd", 0, &[], ON_END).map(Function::into_value)
}

/// `KeepAlive` of what `setKeepAlive` passes.
pub(super) fn keep_alive_of(on: bool, delay: Option<f64>, interval: Option<f64>, count: Option<f64>) -> KeepAlive {
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It saturates.
  let whole = |value: Option<f64>| value.unwrap_or(0.0) as u32;
  KeepAlive {
    on,
    delay: whole(delay),
    interval: whole(interval),
    count: whole(count),
  }
}
