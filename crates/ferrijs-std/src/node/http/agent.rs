//! `http.Agent`, after Node 27's `lib/internal/http/agent.js`.
//!
//! Its lists are public, and other agents extend it by replacing its methods, so
//! everything here goes through the properties a script sees.

use std::fmt::Write as _;

use rquickjs::function::Constructor;
use rquickjs::{Array, Ctx, Function, IntoJs as _, Object, Result, Value};

use super::{http, instance_warning};
use crate::node::async_context;
use crate::node::check;
use crate::node::net::args::{emit, flag, invoke, is, made, number, this};
use crate::node::net::{Handle, is_ip, time};
use crate::node::render::text_of;
use crate::utils::instance::instance;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, apply, assign, class, methods, native};
use crate::utils::raw::Ref;

fn text<'js>(ctx: &Ctx<'js>, text: &str) -> Result<Value<'js>> {
  text.into_js(ctx)
}

fn listen<'js>(object: &Object<'js>, how: &'static str, event: &str, listener: Value<'js>) -> Result<()> {
  invoke(object, how, &[text(object.ctx(), event)?, listener]).map(drop)
}

/// `value || otherwise`
fn or<'js>(ctx: &Ctx<'js>, value: Value<'js>, otherwise: impl rquickjs::IntoJs<'js>) -> Result<Value<'js>> {
  if check::truthy(&value)? {
    return Ok(value);
  }
  otherwise.into_js(ctx)
}

// ---- lists of sockets and requests by name

fn table<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  Object::new_proto(ctx.clone(), None)
}

fn list<'js>(agent: &Object<'js>, table: &str, name: &str) -> Result<Option<Array<'js>>> {
  let table: Object<'js> = agent.get(table)?;
  Ok(table.get::<_, Value<'js>>(name)?.into_array())
}

/// The same, made where there is none.
fn some_list<'js>(agent: &Object<'js>, table: &str, name: &str) -> Result<Array<'js>> {
  if let Some(list) = list(agent, table, name)? {
    return Ok(list);
  }
  let made = Array::new(agent.ctx().clone())?;
  agent.get::<_, Object<'js>>(table)?.set(name, made.clone())?;
  Ok(made)
}

fn forget(agent: &Object<'_>, table: &str, name: &str) -> Result<()> {
  agent.get::<_, Object<'_>>(table)?.remove(name)
}

fn push<'js>(list: &Array<'js>, value: &Object<'js>) -> Result<()> {
  list.set(list.len(), value.clone())
}

fn take<'js>(list: &Array<'js>, method: &'static str) -> Result<Value<'js>> {
  invoke(list.as_object(), method, &[])
}

/// `agent.getName(options)`
fn name_of<'js>(agent: &Object<'js>, options: &Value<'js>) -> Result<String> {
  // The options that a socket was made with know it, unless the agent has a way
  // of its own to tell them apart.
  let http = http(agent.ctx())?;
  let get: Value<'js> = agent.read("getName")?;
  if let Some(options) = options.as_object()
    && (get == http.get_name || get == *http.secure_get_name.borrow())
  {
    let known: Value<'js> = options.read("_agentKey")?;
    if known.is_string() {
      return text_of(&known);
    }
    if get == http.get_name {
      return usual_name(Some(options));
    }
  }
  text_of(&invoke(agent, "getName", std::slice::from_ref(options))?)
}

// ---- a socket nobody uses

const FREE_FAILED: Native = |call| {
  let socket = this(&call)?;
  invoke(&socket, "destroy", &[])?;
  emit(&socket, ("agentRemove",))?;
  call.undefined()
};

/// Whatever a server says on a connection that nothing was asked on belongs to
/// no request, and must not be read as the answer to the next.
fn guard<'js>(socket: &Object<'js>) -> Result<()> {
  let ctx = socket.ctx();
  if socket.read::<Option<f64>>("readableLength")?.unwrap_or(0.0) > 0.0 {
    return invoke(socket, "destroy", &[]).map(drop);
  }
  let handle: Value<'js> = socket.read("_handle")?;
  let Some(handle) = handle.as_object() else {
    return Ok(());
  };
  let mut refuse: Value<'js> = socket.read("_guard")?;
  if refuse.is_undefined() {
    refuse = native(ctx, "", 1, &[socket.clone().into_value()], |call| {
      invoke(&call.held_as(0)?, "destroy", &[])
    })?
    .into_value();
    socket.write("_guard", refuse.clone())?;
  }
  socket.write("_tap", refuse)?;
  if handle.read::<Value<'js>>("read")?.is_function() {
    invoke(handle, "read", &[flag(ctx, true)])?;
  }
  Ok(())
}

// ---- making one

const FREE: Native = |call| {
  let ctx = call.ctx();
  let agent: Object<'_> = this(&call)?;
  let (socket, options): (Object<'_>, Value<'_>) = (call.arg(0).get()?, call.arg(1));
  let name = name_of(&agent, &options)?;
  let destroy = || invoke(&socket, "destroy", &[]).and_then(|_| call.undefined());
  if !is(&socket, "writable")? {
    return destroy();
  }
  if let Some(requests) = list(&agent, "requests", &name)?
    && !requests.is_empty()
  {
    if has_pending_read(&socket)? {
      // The request that waits gets another, once this is closed.
      return destroy();
    }
    let request: Object<'_> = take(&requests, "shift")?.get()?;
    let frame: Value<'_> = request.read("_frame")?;
    request.remove("_frame")?;
    async_context::within(ctx, frame, || give(&agent, &request, &socket))?;
    if requests.is_empty() {
      forget(&agent, "requests", &name)?;
    }
    return call.undefined();
  }
  let request: Value<'_> = socket.read("_httpMessage")?;
  let lasts = match request.as_object() {
    Some(request) => is(request, "shouldKeepAlive")? && is(&agent, "keepAlive")?,
    None => false,
  };
  if !lasts {
    return destroy();
  }
  let free = list(&agent, "freeSockets", &name)?.map_or_else(|| Array::new(ctx.clone()), Ok)?;
  let used = list(&agent, "sockets", &name)?.map_or(0, |list| list.len());
  #[allow(clippy::cast_precision_loss)] // A count of sockets.
  let (idle, count) = (free.len() as f64, (free.len() + used) as f64);
  if agent.read::<f64>("totalSocketCount")? > agent.read("maxTotalSockets")?
    || count > agent.read("maxSockets")?
    || idle >= agent.read("maxFreeSockets")?
    || !check::truthy(&invoke(
      &agent,
      "keepSocketAlive",
      std::slice::from_ref(socket.as_value()),
    )?)?
  {
    return destroy();
  }
  agent
    .read::<Object<'_>>("freeSockets")?
    .set(name.as_str(), free.clone())?;
  socket.write("_httpMessage", Value::new_null(ctx.clone()))?;
  invoke(&agent, "removeSocket", &[socket.clone().into_value(), options])?;
  let http = http(ctx)?;
  http.listen(&socket, true, &http.n.on_error, &http.free_failed)?;
  guard(&socket)?;
  push(&free, &socket)?;
  call.undefined()
};

/// `keylog` costs every socket a listener, so there are none until the agent has
/// one itself.
const NEW_LISTENER: Native = |call| {
  let ctx = call.ctx();
  if !call.arg_ref(0).is_string() || text_of(&call.arg(0))? != "keylog" {
    return call.undefined();
  }
  let agent = this(&call)?;
  let heard = native(ctx, "onkeylog", 1, &[agent.clone().into_value()], |call| {
    emit(&call.held_as(0)?, ("keylog", call.arg(0), call.this()))?;
    call.undefined()
  })?
  .into_value();
  let own: Value<'_> = agent.read("_onKeylog")?;
  if !own.is_undefined() {
    return call.undefined();
  }
  agent.write("_onKeylog", heard.clone())?;
  for socket in every_socket(&agent)? {
    listen(&socket, "on", "keylog", heard.clone())?;
  }
  call.undefined()
};

const AGENT: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let Some(agent) = made(&call, &http.agent)? else {
    instance_warning(ctx, "Agent")?;
    let class: Constructor<'_> = http.agent.read("constructor")?;
    return class.construct((call.arg(0),));
  };
  apply(&http.emitter, agent.as_value(), &[])?;
  let options = http.bare(&call.arg(0))?;
  let get = |name: &str| options.get::<_, Value<'_>>(name);
  agent.write("options", options.clone())?;
  agent.write("defaultPort", or(ctx, get("defaultPort")?, 80)?)?;
  agent.write("protocol", or(ctx, get("protocol")?, "http:")?)?;
  if get("noDelay")?.is_undefined() {
    options.write("noDelay", true)?;
  }
  // So that a path for the socket is never taken for the request's.
  options.write("path", Value::new_null(ctx.clone()))?;
  for lists in ["requests", "sockets", "freeSockets"] {
    agent.set(lists, table(ctx)?)?;
  }
  agent.write("keepAliveMsecs", or(ctx, get("keepAliveMsecs")?, 1000)?)?;
  agent.write("keepAlive", or(ctx, get("keepAlive")?, false)?)?;
  let most: Value<'_> = http
    .agent
    .read::<Object<'_>>("constructor")?
    .read("defaultMaxSockets")?;
  agent.write("maxSockets", or(ctx, get("maxSockets")?, most)?)?;
  agent.write("maxFreeSockets", or(ctx, get("maxFreeSockets")?, 256)?)?;
  let scheduling = or(ctx, get("scheduling")?, "lifo")?;
  agent.write("scheduling", scheduling.clone())?;
  agent.write("totalSocketCount", 0)?;
  let buffer = get("agentKeepAliveTimeoutBuffer")?
    .as_number()
    .filter(|buffer| buffer.is_finite() && *buffer >= 0.0);
  agent.write("agentKeepAliveTimeoutBuffer", buffer.unwrap_or(1000.0))?;
  let known = scheduling.is_string() && matches!(text_of(&scheduling)?.as_str(), "fifo" | "lifo");
  if !known {
    return Err(check::invalid_value(
      ctx,
      "TypeError",
      "scheduling",
      &scheduling,
      "must be one of: 'fifo', 'lifo'",
    ));
  }
  let total = get("maxTotalSockets")?;
  if total.is_undefined() {
    agent.write("maxTotalSockets", f64::INFINITY)?;
  } else {
    agent.write("maxTotalSockets", check::number(ctx, &total, "maxTotalSockets", 1.0)?)?;
  }
  listen(&agent, "on", "free", http.freed.clone())?;
  listen(&agent, "on", "newListener", http.agent_listened.clone())?;
  Ok(agent.into_value())
};

fn every_socket<'js>(agent: &Object<'js>) -> Result<Vec<Object<'js>>> {
  let mut sockets = Vec::new();
  for table in ["freeSockets", "sockets"] {
    for named in agent.get::<_, Object<'js>>(table)?.props::<String, Array<'js>>() {
      for socket in named?.1.iter::<Object<'js>>() {
        sockets.push(socket?);
      }
    }
  }
  Ok(sockets)
}

// ---- finding a request its socket

/// The name a TLS server is asked for by.
fn name_server<'js>(ctx: &Ctx<'js>, options: &Object<'js>, request: &Object<'js>) -> Result<()> {
  let known: Value<'js> = options.read("servername")?;
  if check::truthy(&known)? || (known.is_string() && Ref::of(&known).is_empty_text()) {
    return Ok(());
  }
  let mut name: Value<'js> = options.read("host")?;
  let header = invoke(request, "getHeader", &[text(ctx, "host")?])?;
  if check::truthy(&header)? {
    check::string(ctx, &header, "options.headers.host")?;
    let host = text_of(&header)?;
    let bare = match host.strip_prefix('[') {
      Some(inside) => inside.split_once(']').map_or(host.as_str(), |(inside, _)| inside),
      None => host.split(':').next().unwrap_or_default(),
    };
    name = text(ctx, bare)?;
  }
  if name.is_string() && is_ip(&text_of(&name)?) {
    name = text(ctx, "")?;
  }
  options.write("servername", name)
}

/// `{ ...options, ...agent.options }`, as a socket is named and made by.
fn merged<'js>(agent: &Object<'js>, options: &Value<'js>, request: &Object<'js>) -> Result<Object<'js>> {
  let ctx = agent.ctx();
  let all = http(ctx)?.bare(options)?;
  assign(&all, &agent.read("options")?)?;
  if is(&all, "socketPath")? {
    all.write("path", all.read::<Value<'js>>("socketPath")?)?;
  }
  name_server(ctx, &all, request)?;
  Ok(all)
}

/// Whether the idle timer of a socket is due and has only not gone off yet.
fn is_expired(socket: &Object<'_>) -> Result<bool> {
  let limit: Value<'_> = socket.read("timeout")?;
  let last: Value<'_> = socket.read("_last")?;
  let (Some(limit), Some(last)) = (limit.as_number(), last.as_number()) else {
    return Ok(false);
  };
  Ok(limit > 0.0 && socket.read::<Value<'_>>("_timer")?.is_object() && time() - last >= limit)
}

/// Whether anything came on a socket since the last answer on it was over. Whoever
/// has it next would take that for their own answer.
pub(super) fn has_pending_read<'js>(socket: &Object<'js>) -> Result<bool> {
  let handle: Value<'js> = socket.read("_handle")?;
  Ok(instance::<Handle<'js>>(&handle).is_some_and(|handle| handle.borrow().has_pending_read()))
}

/// One that is kept for `name` and still good.
fn find_free<'js>(agent: &Object<'js>, name: &str) -> Result<Option<Object<'js>>> {
  let Some(free) = list(agent, "freeSockets", name)? else {
    return Ok(None);
  };
  while !free.is_empty() && is(&free.get::<Object<'js>>(0)?, "destroyed")? {
    take(&free, "shift")?;
  }
  let first = text_of(&agent.read("scheduling")?)? == "fifo";
  let mut found = None;
  while !free.is_empty() {
    let socket: Object<'js> = take(&free, if first { "shift" } else { "pop" })?.get()?;
    if !is(&socket, "destroyed")? && !is_expired(&socket)? && !has_pending_read(&socket)? {
      found = Some(socket);
      break;
    }
    invoke(&socket, "destroy", &[])?;
    emit(&socket, ("agentRemove",))?;
  }
  if free.is_empty() {
    forget(agent, "freeSockets", name)?;
  }
  Ok(found)
}

const ADD_REQUEST: Native = |call| {
  let ctx = call.ctx();
  let agent = this(&call)?;
  let request: Object<'_> = call.arg(0).get()?;
  let mut given = call.arg(1);
  if given.is_string() {
    let options = Object::new(ctx.clone())?;
    options.write("host", given)?;
    options.write("port", call.arg(2))?;
    options.write("localAddress", call.arg(3))?;
    given = options.into_value();
  }
  let options = merged(&agent, &given, &request)?;
  let name = name_of(&agent, options.as_value())?;
  let used = some_list(&agent, "sockets", &name)?;
  if let Some(socket) = find_free(&agent, &name)? {
    let mark: Value<'_> = options.read("highWaterMark")?;
    if let Some(mark) = mark.as_number()
      && let Some(state) = socket.read::<Value<'_>>("_writableState")?.as_object()
    {
      state.write("highWaterMark", mark)?;
    }
    invoke(
      &agent,
      "reuseSocket",
      &[socket.clone().into_value(), request.clone().into_value()],
    )?;
    give(&agent, &request, &socket)?;
    push(&used, &socket)?;
    return call.undefined();
  }
  let free = list(&agent, "freeSockets", &name)?.map_or(0, |list| list.len());
  #[allow(clippy::cast_precision_loss)] // A count of sockets.
  let count = (free + used.len()) as f64;
  let total: f64 = agent.read("totalSocketCount")?;
  if count < agent.read("maxSockets")? && total < agent.read("maxTotalSockets")? {
    let done = native(
      ctx,
      "",
      2,
      &[agent.clone().into_value(), request.clone().into_value()],
      |call| {
        let (agent, request): (Object<'_>, Object<'_>) = (call.held_as(0)?, call.held_as(1)?);
        let (error, socket) = (call.arg(0), call.arg(1));
        if check::truthy(&error)? {
          return invoke(&request, "onSocket", &[socket, error]);
        }
        give(&agent, &request, &socket.get()?)?;
        call.undefined()
      },
    )?;
    let args = [request.into_value(), options.into_value(), done.into_value()];
    invoke(&agent, "createSocket", &args)?;
    return call.undefined();
  }
  request.write("_wanted", options)?;
  request.write("_frame", async_context::frame(ctx))?;
  push(&some_list(&agent, "requests", &name)?, &request)?;
  call.undefined()
};

fn give<'js>(agent: &Object<'js>, request: &Object<'js>, socket: &Object<'js>) -> Result<()> {
  invoke(request, "onSocket", std::slice::from_ref(socket.as_value()))?;
  let wanted: Value<'js> = request.read("timeout")?;
  let usual: Value<'js> = agent.read::<Object<'js>>("options")?.read("timeout")?;
  if !wanted.is_undefined() && wanted.as_number() != Some(usual.as_number().unwrap_or(0.0)) {
    invoke(socket, "setTimeout", &[wanted])?;
  }
  Ok(())
}

const CREATE_SOCKET: Native = |call| {
  let ctx = call.ctx();
  let agent = this(&call)?;
  let request: Object<'_> = call.arg(0).get()?;
  let options = merged(&agent, &call.arg(1), &request)?;
  let own: Object<'_> = agent.read("options")?;
  let timeout = or(ctx, request.read("timeout")?, own.read::<Value<'_>>("timeout")?)?;
  if check::truthy(&timeout)? {
    options.write("timeout", timeout)?;
  }
  let name = name_of(&agent, options.as_value())?;
  options.write("_agentKey", name.as_str())?;
  options.write("encoding", Value::new_null(ctx.clone()))?;
  if is(&agent, "keepAlive")? {
    options.write("keepAlive", agent.read::<Value<'_>>("keepAlive")?)?;
    options.write("keepAliveInitialDelay", agent.read::<Value<'_>>("keepAliveMsecs")?)?;
  }
  let held = [
    agent.clone().into_value(),
    options.clone().into_value(),
    text(ctx, &name)?,
    call.arg(2),
  ];
  let created = native(ctx, "", 2, &held, |call| {
    let answer = call.held(3);
    if !answer.is_function() {
      return call.undefined();
    }
    // Whether by its answer or by its callback, a socket comes once.
    call.hold(3, call.undefined()?);
    let error = call.arg(0);
    if check::truthy(&error)? {
      return apply(&answer, &call.undefined()?, &[error]);
    }
    let agent: Object<'_> = call.held_as(0)?;
    let socket: Object<'_> = call.arg(1).get()?;
    push(&some_list(&agent, "sockets", &text_of(&call.held(2))?)?, &socket)?;
    agent.write("totalSocketCount", agent.read::<f64>("totalSocketCount")? + 1.0)?;
    follow(&agent, &socket, call.held(1))?;
    let null = Value::new_null(call.ctx().clone());
    apply(&answer, &call.undefined()?, &[null, socket.into_value()])
  })?;
  let args = [options.into_value(), created.clone().into_value()];
  let socket = invoke(&agent, "createConnection", &args)?;
  if check::truthy(&socket)? {
    apply(
      created.as_value(),
      &call.undefined()?,
      &[Value::new_null(ctx.clone()), socket],
    )?;
  }
  call.undefined()
};

/// Listen for what becomes of a socket. The four listeners are held in one list,
/// so that the last of them can take them all away.
fn follow<'js>(agent: &Object<'js>, socket: &Object<'js>, options: Value<'js>) -> Result<()> {
  let ctx = agent.ctx();
  let own = Array::new(ctx.clone())?;
  let held = [
    agent.clone().into_value(),
    socket.clone().into_value(),
    options,
    own.clone().into_value(),
  ];
  const LISTENERS: [(&str, Native); 4] = [
    ("free", |call| {
      let http = http(call.ctx())?;
      http.say(
        &call.held_as(0)?,
        &http.n.on_free,
        &[call.held_ref(1), call.held_ref(2)],
      )?;
      call.undefined()
    }),
    ("close", |call| lose(&call)),
    ("timeout", |call| {
      let (agent, socket): (Object<'_>, Object<'_>) = (call.held_as(0)?, call.held_as(1)?);
      for named in agent.read::<Object<'_>>("freeSockets")?.props::<String, Array<'_>>() {
        for free in named?.1.iter::<Object<'_>>() {
          if free? == socket {
            return invoke(&socket, "destroy", &[]);
          }
        }
      }
      call.undefined()
    }),
    ("agentRemove", |call| {
      lose(&call)?;
      let socket: Object<'_> = call.held_as(1)?;
      let own: Vec<Value<'_>> = call.held_as(3)?;
      for ((event, _), listener) in LISTENERS.iter().zip(own) {
        listen(&socket, "removeListener", event, listener)?;
      }
      call.undefined()
    }),
  ];
  for (at, (event, body)) in LISTENERS.into_iter().enumerate() {
    let listener = native(ctx, "", 0, &held, body)?.into_value();
    own.set(at, listener.clone())?;
    listen(socket, "on", event, listener)?;
  }
  let keylog: Value<'js> = agent.read("_onKeylog")?;
  if keylog.is_function() {
    listen(socket, "on", "keylog", keylog)?;
  }
  Ok(())
}

fn lose<'js>(call: &Call<'_, 'js>) -> Result<Value<'js>> {
  let agent: Object<'js> = call.held_as(0)?;
  agent.write("totalSocketCount", agent.read::<f64>("totalSocketCount")? - 1.0)?;
  invoke(&agent, "removeSocket", &[call.held(1), call.held(2)])
}

fn drop_from<'js>(agent: &Object<'js>, table: &str, name: &str, socket: &Object<'js>) -> Result<()> {
  let ctx = agent.ctx();
  let Some(sockets) = list(agent, table, name)? else {
    return Ok(());
  };
  for (at, one) in sockets.iter::<Value<'js>>().enumerate() {
    if one? == *socket.as_value() {
      let at = i32::try_from(at).unwrap_or(i32::MAX).into_js(ctx)?;
      invoke(sockets.as_object(), "splice", &[at, 1.into_js(ctx)?])?;
      break;
    }
  }
  if sockets.is_empty() {
    forget(agent, table, name)?;
  }
  Ok(())
}

const REMOVE_SOCKET: Native = |call| {
  let ctx = call.ctx();
  let agent = this(&call)?;
  let socket: Object<'_> = call.arg(0).get()?;
  let mut options = call.arg(1);
  let name = name_of(&agent, &options)?;
  drop_from(&agent, "sockets", &name, &socket)?;
  if !is(&socket, "writable")? {
    drop_from(&agent, "freeSockets", &name, &socket)?;
  }
  // There is room for one more now, of this name or of any that has none.
  let mut next: Option<Object<'_>> = None;
  if let Some(requests) = list(&agent, "requests", &name)?.filter(|list| !list.is_empty()) {
    next = Some(requests.get(0)?);
  } else {
    let every: Object<'_> = agent.read("requests")?;
    let first = every.props::<String, Array<'_>>().next().transpose()?;
    if let Some((name, requests)) = first
      && list(&agent, "sockets", &name)?.is_none_or(|sockets| sockets.is_empty())
    {
      let request: Object<'_> = requests.get(0)?;
      options = request.read("_wanted")?;
      next = Some(request);
    }
  }
  let Some(request) = next else {
    return call.undefined();
  };
  if !check::truthy(&options)? {
    return call.undefined();
  }
  request.remove("_wanted")?;
  let created = native(ctx, "", 2, &[request.clone().into_value()], |call| {
    let error = call.arg(0);
    if check::truthy(&error)? {
      let null = Value::new_null(call.ctx().clone());
      return invoke(&call.held_as(0)?, "onSocket", &[null, error]);
    }
    // Which hands it to the first in the queue.
    emit(&call.arg(1).get()?, ("free",))?;
    call.undefined()
  })?;
  let args = [request.into_value(), options, created.into_value()];
  invoke(&agent, "createSocket", &args)?;
  call.undefined()
};

/// How long the server said it keeps an idle connection, in milliseconds.
fn hint_of(socket: &Object<'_>) -> Result<Option<f64>> {
  let request: Value<'_> = socket.read("_httpMessage")?;
  let Some(request) = request.as_object() else {
    return Ok(None);
  };
  let response: Value<'_> = request.read("res")?;
  let Some(response) = response.as_object() else {
    return Ok(None);
  };
  let Some(said) = super::incoming::raw_header(response, "keep-alive")? else {
    return Ok(None);
  };
  let Some(seconds) = said.strip_prefix("timeout=") else {
    return Ok(None);
  };
  let digits = seconds.len() - seconds.trim_start_matches(|c: char| c.is_ascii_digit()).len();
  Ok(seconds[..digits].parse::<f64>().ok().map(|seconds| seconds * 1000.0))
}

const KEEP_SOCKET_ALIVE: Native = |call| {
  let ctx = call.ctx();
  let agent = this(&call)?;
  let socket: Object<'_> = call.arg(0).get()?;
  invoke(
    &socket,
    "setKeepAlive",
    &[flag(ctx, true), agent.read("keepAliveMsecs")?],
  )?;
  invoke(&socket, "unref", &[])?;
  let own: Value<'_> = agent.read::<Object<'_>>("options")?.read("timeout")?;
  let mut limit = own.as_number().unwrap_or(0.0);
  let mut keeps = true;
  if let Some(hint) = hint_of(&socket)? {
    // Not to its last moment, when the server may be closing it already.
    let hint = hint - agent.read::<f64>("agentKeepAliveTimeoutBuffer")?;
    if hint <= 0.0 {
      keeps = false;
    } else if hint < limit {
      limit = hint;
    }
  }
  let now: Value<'_> = socket.read("timeout")?;
  if now.as_number() != Some(limit) {
    invoke(&socket, "setTimeout", &[number(ctx, limit)])?;
  }
  call.answer(keeps)
};

/// Where a socket for these options goes, and from where.
fn usual_name(options: Option<&Object<'_>>) -> Result<String> {
  let Some(options) = options else {
    return Ok("localhost::".to_owned());
  };
  let part = |name: &str| -> Result<String> {
    let value: Value<'_> = options.get(name)?;
    if check::truthy(&value)? {
      text_of(&value)
    } else {
      Ok(String::new())
    }
  };
  let mut name = part("host")?;
  if name.is_empty() {
    name.push_str("localhost");
  }
  for part in [part("port")?, part("localAddress")?] {
    name.push(':');
    name.push_str(&part);
  }
  let family: Value<'_> = options.read("family")?;
  if let Some(family) = family.as_number().filter(|family| matches!(*family, 4.0 | 6.0)) {
    let _ = write!(name, ":{family}");
  }
  let path = part("socketPath")?;
  if !path.is_empty() {
    name.push(':');
    name.push_str(&path);
  }
  Ok(name)
}

/// `getName`, which is looked for before it is called.
pub(super) fn get_name<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  let get = native(ctx, "getName", 0, &[], |call| {
    call.answer(usual_name(call.arg(0).as_object())?)
  })?;
  Ok(get.into_value())
}

const METHODS: &[(&str, i32, Native)] = &[
  ("createConnection", 0, |call| {
    let connect: Value<'_> = http(call.ctx())?.net.read("createConnection")?;
    apply(&connect, &call.undefined()?, &call.args(0))
  }),
  ("addRequest", 4, ADD_REQUEST),
  ("createSocket", 3, CREATE_SOCKET),
  ("removeSocket", 2, REMOVE_SOCKET),
  ("keepSocketAlive", 1, KEEP_SOCKET_ALIVE),
  ("reuseSocket", 2, |call| {
    let socket: Object<'_> = call.arg(0).get()?;
    let http = http(call.ctx())?;
    http.listen(&socket, false, &http.n.on_error, &http.free_failed)?;
    if !socket.read::<Value<'_>>("_tap")?.is_undefined() {
      socket.write("_tap", Value::new_null(call.ctx().clone()))?;
    }
    call.arg(1).get::<Object<'_>>()?.write("reusedSocket", true)?;
    invoke(&socket, "ref", &[])?;
    call.undefined()
  }),
  ("destroy", 0, |call| {
    for socket in every_socket(&this(&call)?)? {
      invoke(&socket, "destroy", &[])?;
    }
    call.undefined()
  }),
];

/// The listeners that are the same for every agent.
pub(super) fn listeners<'js>(ctx: &Ctx<'js>) -> Result<[Value<'js>; 3]> {
  Ok([
    native(ctx, "", 2, &[], FREE)?.into_value(),
    native(ctx, "maybeEnableKeylog", 1, &[], NEW_LISTENER)?.into_value(),
    native(ctx, "freeSocketErrorListener", 1, &[], FREE_FAILED)?.into_value(),
  ])
}

pub(super) fn define<'js>(ctx: &Ctx<'js>, http: &super::Http<'js>) -> Result<Function<'js>> {
  let prototype = &http.agent;
  methods(prototype, true, METHODS)?;
  prototype.write("getName", http.get_name.clone())?;
  let agent = class(ctx, "Agent", 1, prototype, &[], AGENT)?;
  agent.set_prototype(http.emitter.as_object())?;
  agent.write("defaultMaxSockets", f64::INFINITY)?;
  Ok(agent)
}
