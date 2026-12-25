//! `http.ClientRequest`, after Node 27's `lib/internal/http/client.js`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rquickjs::class::{Trace, Tracer};
use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Class, Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};

use super::agent::has_pending_read;
use super::outgoing::{self, Message, message};
use super::server::{MAX_HEADER, allow_fields, faulty, hear, max_header, reset, unhear};
use super::wire::{Flow, Head, Reading, Sink, is_token};
use super::{Http, http, incoming, instance_warning};
use crate::buffer::Buffer;
use crate::node::net::args::{emit, flag, invoke, is, made, number, once, this};
use crate::node::render::text_of;
use crate::node::{async_context, check, coded};
use crate::uncaught::{report_error, tick};
use crate::utils::instance::instance;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Native, accessor, apply, assign, caught, class, methods, native};
use crate::utils::raw::Ref;

/// The longest a timer waits.
const LONGEST: f64 = 2_147_483_647.0;

// ---- what was asked for

/// The options that a `URL` comes to. Only of one that is the runtime's own is
/// what a script has added to it taken as well: whatever else looks like a URL
/// must not bring a `socketPath` along past whoever checked its host.
fn url_options<'js>(http: &Http<'js>, url: &Object<'js>) -> Result<Object<'js>> {
  let ctx = url.ctx();
  let part = |name: &str| -> Result<String> {
    let part: Value<'js> = url.get(name)?;
    if check::truthy(&part)? {
      text_of(&part)
    } else {
      Ok(String::new())
    }
  };
  let own = instance::<crate::url::url_class::URL<'js>>(url.as_value()).is_some();
  let options = http.bare(&if own {
    url.clone().into_value()
  } else {
    Value::new_undefined(ctx.clone())
  })?;
  let host = part("hostname")?;
  let bare = host.strip_prefix('[').and_then(|host| host.strip_suffix(']'));
  let (path, search) = (part("pathname")?, part("search")?);
  options.write("protocol", url.read::<Value<'js>>("protocol")?)?;
  options.write("hostname", bare.unwrap_or(&host))?;
  options.write("hash", url.read::<Value<'js>>("hash")?)?;
  options.write("path", format!("{path}{search}"))?;
  options.write("search", search)?;
  options.write("pathname", path)?;
  options.write("href", part("href")?)?;
  if let Ok(port) = part("port")?.parse::<u16>() {
    options.write("port", port)?;
  }
  let (user, password) = (part("username")?, part("password")?);
  if !user.is_empty() || !password.is_empty() {
    let decode: Function<'js> = ctx.globals().read("decodeURIComponent")?;
    let (user, password): (String, String) = (decode.call((user,))?, decode.call((password,))?);
    options.write("auth", format!("{user}:{password}"))?;
  }
  Ok(options)
}

fn is_url(value: &Value<'_>) -> Result<bool> {
  let Some(object) = value.as_object() else {
    return Ok(false);
  };
  Ok(
    is(object, "href")?
      && is(object, "protocol")?
      && object.read::<Value<'_>>("auth")?.is_undefined()
      && object.read::<Value<'_>>("path")?.is_undefined(),
  )
}

/// What `(url[, options][, callback])` or `(options[, callback])` ask for.
pub(super) struct Wanted<'js> {
  pub options: Object<'js>,
  pub callback: Value<'js>,
  /// Whether the path is the URL's, which begins with a slash whatever is asked.
  from_url: bool,
}

pub(super) fn wanted<'js>(ctx: &Ctx<'js>, args: [Value<'js>; 3]) -> Result<Wanted<'js>> {
  let http = http(ctx)?;
  let [input, mut options, mut callback] = args;
  let mut from = None;
  if input.is_string() {
    let class: Constructor<'js> = ctx.globals().read("URL")?;
    from = Some(url_options(&http, &class.construct::<_, Object<'js>>((input,))?)?);
  } else if is_url(&input)? {
    from = Some(url_options(&http, &input.get()?)?);
  } else {
    callback = std::mem::replace(&mut options, input);
  }
  let mut from_url = from.is_some();
  let all = match from {
    Some(from) => from,
    None => http.bare(&Value::new_undefined(ctx.clone()))?,
  };
  if options.is_function() {
    callback = options;
  } else if let Some(given) = options.as_object() {
    from_url = from_url && !own_path(given)?;
    assign(&all, &options)?;
  }
  Ok(Wanted {
    options: all,
    callback,
    from_url,
  })
}

fn own_path(options: &Object<'_>) -> Result<bool> {
  let path = crate::utils::raw::Engine::new(options.ctx()).key("path")?.id();
  Ok(Ref::of(options.as_value()).own(path)?.is_some())
}

/// The milliseconds of a timeout, where it is one.
fn duration(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> Result<f64> {
  let Some(ms) = value.as_number() else {
    return Err(check::invalid_type(ctx, name, "of type number", value));
  };
  if ms < 0.0 || !ms.is_finite() {
    return Err(check::out_of_range(ctx, name, "a non-negative finite number", value));
  }
  if ms > LONGEST {
    let message = format!(
      "{} does not fit into a 32-bit signed integer.\nTimer duration was truncated to {LONGEST}.",
      text_of(value)?
    );
    crate::node::util::warn_as(ctx, &message, "TimeoutOverflowWarning")?;
    return Ok(LONGEST);
  }
  Ok(ms)
}

fn path_of(ctx: &Ctx<'_>, value: &Value<'_>) -> Result<String> {
  let path = text_of(value)?;
  if path.chars().all(|c| matches!(c, '\u{21}'..='\u{ff}')) {
    return Ok(path);
  }
  let message = "Request path contains unescaped characters";
  Err(coded(ctx, "TypeError", "ERR_UNESCAPED_CHARACTERS", message))
}

fn host_of<'js>(ctx: &Ctx<'js>, options: &Object<'js>, name: &str) -> Result<Option<String>> {
  let host: Value<'js> = options.get(name)?;
  if host.is_undefined() || host.is_null() {
    return Ok(None);
  }
  if !host.is_string() {
    let expected = "of type string or one of undefined or null";
    return Err(check::invalid_type(ctx, &format!("options.{name}"), expected, &host));
  }
  Ok(Some(text_of(&host)?).filter(|host| !host.is_empty()))
}

/// The agent of a request, where it has one.
fn agent_of<'js>(ctx: &Ctx<'js>, options: &Object<'js>, usual: &Object<'js>) -> Result<Option<Object<'js>>> {
  let agent: Value<'js> = options.read("agent")?;
  if agent.as_bool() == Some(false) {
    let class: Constructor<'js> = usual.read("constructor")?;
    return class.construct(()).map(Some);
  }
  if agent.is_undefined() || agent.is_null() {
    let connect: Value<'js> = options.read("createConnection")?;
    return Ok((!connect.is_function()).then(|| usual.clone()));
  }
  if let Some(agent) = agent.as_object()
    && agent.read::<Value<'js>>("addRequest")?.is_function()
  {
    return Ok(Some(agent.clone()));
  }
  let expected = "one of Agent-like Object, undefined, or false";
  Err(check::invalid_type(ctx, "options.agent", expected, &agent))
}

const REQUEST: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let args = [call.arg(0), call.arg(1), call.arg(2)];
  let Some(object) = made(&call, &http.request)? else {
    instance_warning(ctx, "ClientRequest")?;
    let class: Constructor<'_> = http.request.read("constructor")?;
    let [input, options, callback] = args;
    return class.construct((input, options, callback));
  };
  let asked = wanted(ctx, args)?;
  outgoing::start(ctx, &http, &object, asked.options.as_value())?;
  let m = Message {
    ctx,
    http: &http,
    object: &object,
  };
  prepare(&m, asked)?;
  Ok(object.into_value())
};

#[allow(clippy::too_many_lines)] // One option after another, in the order they are looked at.
fn prepare<'js>(m: &Message<'_, 'js>, asked: Wanted<'js>) -> Result<()> {
  let (ctx, n) = (m.ctx, &m.http.n);
  let Wanted {
    options,
    callback,
    from_url,
  } = asked;
  let get = |name: &str| options.get::<_, Value<'js>>(name);
  let usual: Value<'js> = get("_defaultAgent")?;
  let usual: Object<'js> = if check::truthy(&usual)? {
    usual.get()?
  } else {
    m.http.global.borrow().clone().get()?
  };
  let agent = agent_of(ctx, &options, &usual)?;
  match &agent {
    Some(agent) => m.set(&n.agent, agent.clone())?,
    None => m.set(&n.agent, m.undefined())?,
  }

  let of_usual: Value<'js> = usual.read("protocol")?;
  let given = get("protocol")?;
  let protocol = if check::truthy(&given)? {
    given
  } else {
    of_usual.clone()
  };
  let mut expected = of_usual;
  if let Some(agent) = &agent {
    let own: Value<'js> = agent.read("protocol")?;
    if check::truthy(&own)? {
      expected = own;
    }
  }
  let path = get("path")?;
  let path = if check::truthy(&path)? {
    path_of(ctx, &path)?
  } else {
    String::new()
  };
  let (protocol, expected) = (text_of(&protocol)?, text_of(&expected)?);
  if protocol != expected {
    let message = format!("Protocol \"{protocol}\" not supported. Expected \"{expected}\"");
    return Err(coded(ctx, "TypeError", "ERR_INVALID_PROTOCOL", &message));
  }

  let mut usual_port = get("defaultPort")?;
  if !check::truthy(&usual_port)?
    && let Some(agent) = &agent
  {
    usual_port = agent.read("defaultPort")?;
  }
  let mut port = get("port")?;
  if !check::truthy(&port)? {
    port = if check::truthy(&usual_port)? {
      usual_port.clone()
    } else {
      80.into_js(ctx)?
    };
  }
  let hostname = host_of(ctx, &options, "hostname")?;
  let host = match (hostname, host_of(ctx, &options, "host")?) {
    (Some(host), _) | (None, Some(host)) => host,
    (None, None) => "localhost".to_owned(),
  };
  let adds = get("setDefaultHeaders")?.as_bool() != Some(false);
  let set_host = get("setHost")?;
  let set_host = if set_host.is_undefined() {
    adds
  } else {
    check::truthy(&set_host)?
  };
  if !adds {
    for name in [&n.no_connection, &n.no_length, &n.no_coding] {
      m.set(name, true)?;
    }
  }
  m.object.write("socketPath", get("socketPath")?)?;
  let timeout = get("timeout")?;
  if !timeout.is_undefined() {
    m.object.write("timeout", duration(ctx, &timeout, "timeout")?)?;
  }
  let signal = get("signal")?;
  if check::truthy(&signal)? {
    let add: Value<'js> = crate::node::stream::stream_namespace(ctx)?.read("addAbortSignal")?;
    apply(&add, &m.undefined(), &[signal, m.object.clone().into_value()])?;
    options.remove("signal")?;
  }
  options.write("port", port.clone())?;
  options.write("host", host.as_str())?;

  let method = get("method")?;
  if !method.is_undefined() && !method.is_null() {
    check::string(ctx, &method, "options.method")?;
  }
  let method = if check::truthy(&method)? {
    text_of(&method)?
  } else {
    "GET".to_owned()
  };
  if !is_token(method.as_bytes()) {
    return Err(super::wire::bad_name(ctx, &method, "Method"));
  }
  let method = method.to_uppercase();
  m.set(&n.method, method.as_str())?;
  let most = get("maxHeaderSize")?;
  if !most.is_undefined() {
    check::integer(ctx, &most, "maxHeaderSize", 0.0)?;
    m.object.write("maxHeaderSize", most)?;
  }
  super::server::parser_options(ctx, m.object, &options)?;
  let join = get("joinDuplicateHeaders")?;
  if !join.is_undefined() {
    check::boolean(ctx, &join, "options.joinDuplicateHeaders")?;
    m.object.write("joinDuplicateHeaders", join)?;
  }
  let has_path = !path.is_empty();
  let mut path = if has_path { path } else { "/".to_owned() };
  // A tunnel is asked for by an authority, which a URL takes for its path.
  if method == "CONNECT" && from_url && path.starts_with('/') {
    path.remove(0);
    if path.is_empty() {
      path.push('/');
    }
  }
  hide(m.object, "_path", path.as_str())?;
  if check::truthy(&callback)? {
    once(m.object, "response", callback)?;
  }
  if matches!(
    method.as_str(),
    "GET" | "HEAD" | "DELETE" | "OPTIONS" | "TRACE" | "CONNECT"
  ) {
    m.set(&n.by_default, false)?;
  }
  m.object.write("host", host.as_str())?;
  m.object.write("protocol", protocol)?;
  if let Some(agent) = &agent {
    let bounded = agent
      .read::<Value<'js>>("maxSockets")?
      .as_number()
      .is_some_and(f64::is_finite);
    if !is(agent, "keepAlive")? && !bounded {
      m.set(&n.last, true)?;
      m.set(&n.keep_alive, false)?;
    }
  }

  let mut authority = host.clone();
  if host.matches(':').count() > 1 && !host.starts_with('[') {
    authority = format!("[{host}]");
  }
  let same_port = text_of(&port)?.parse::<f64>().ok() == text_of(&usual_port)?.parse::<f64>().ok();
  if !same_port {
    authority = format!("{authority}:{}", text_of(&port)?);
  }
  let first = format!("{method} {path} HTTP/1.1\r\n");
  let headers = get("headers")?;
  if headers.is_array() {
    outgoing::store_head(m, &first, Some(&headers))?;
  } else {
    if let Some(headers) = headers.as_object() {
      for pair in headers.props::<Value<'js>, Value<'js>>() {
        let (name, value) = pair?;
        invoke(m.object, "setHeader", &[name, value])?;
      }
    }
    if set_host && !check::truthy(&outgoing::get_header(m, "host")?)? {
      let host = if method == "CONNECT" && has_path {
        &path
      } else {
        &authority
      };
      let args = ["Host".into_js(ctx)?, host.as_str().into_js(ctx)?];
      invoke(m.object, "setHeader", &args)?;
    }
    let auth = get("auth")?;
    if check::truthy(&auth)? && !check::truthy(&outgoing::get_header(m, "authorization")?)? {
      use base64::Engine as _;
      let auth = base64::engine::general_purpose::STANDARD.encode(text_of(&auth)?);
      let args = ["Authorization".into_js(ctx)?, format!("Basic {auth}").into_js(ctx)?];
      invoke(m.object, "setHeader", &args)?;
    }
    if check::truthy(&outgoing::get_header(m, "expect")?)? {
      outgoing::store_head(m, &first, None)?;
    }
  }
  m.set(&n.unique, outgoing::unique_of(&options)?)?;

  if let Some(agent) = agent {
    return invoke(
      &agent,
      "addRequest",
      &[m.object.clone().into_value(), options.into_value()],
    )
    .map(drop);
  }
  m.set(&n.last, true)?;
  m.set(&n.keep_alive, false)?;
  // The path of a socket, and not of the request.
  options.write("path", get("socketPath")?)?;
  connect(m, &options)
}

/// Without an agent, a request has a connection of its own.
fn connect<'js>(m: &Message<'_, 'js>, options: &Object<'js>) -> Result<()> {
  let ctx = m.ctx;
  let connect: Value<'js> = options.read("createConnection")?;
  if !connect.is_function() {
    let connect: Value<'js> = m.http.net.read("createConnection")?;
    let socket = apply(&connect, &m.undefined(), &[options.clone().into_value()])?;
    return invoke(m.object, "onSocket", &[socket]).map(drop);
  }
  let created = native(ctx, "", 2, &[m.object.clone().into_value()], |call| {
    let request = call.held(0);
    let Some(request) = request.as_object() else {
      return call.undefined();
    };
    // Whether by its answer or by its callback, a socket comes once.
    call.hold(0, call.undefined()?);
    let error = call.arg(0);
    if check::truthy(&error)? {
      return tick(
        call.ctx(),
        |ctx, args| emit(&args[0].to_value(ctx).get()?, ("error", args[1].to_value(ctx))),
        &[Ref::of(request.as_value()), Ref::of(&error)],
      )
      .and_then(|()| call.undefined());
    }
    invoke(request, "onSocket", &[call.arg(1)])
  })?;
  let args = [options.clone().into_value(), created.clone().into_value()];
  let null = Value::new_null(ctx.clone());
  let told = match apply(&connect, options.as_value(), &args) {
    Ok(socket) if check::truthy(&socket)? => [null, socket],
    Ok(_) => return Ok(()),
    Err(error) => [caught(ctx, error)?, null],
  };
  apply(created.as_value(), &m.undefined(), &told).map(drop)
}

fn hide<'js>(object: &Object<'js>, name: &str, value: impl rquickjs::IntoJs<'js>) -> Result<()> {
  let value = value.into_js(object.ctx())?;
  object.prop(name, Property::from(value).writable().configurable())
}

// ---- the answer

/// A socket's bytes as the answer to a request.
#[derive(JsLifetime)]
#[rquickjs::class]
pub struct Answering<'js> {
  request: Object<'js>,
  socket: Object<'js>,
  reading: RefCell<Reading>,
  unread: RefCell<Vec<u8>>,
  busy: Cell<bool>,
  over: Cell<bool>,
  incoming: RefCell<Option<Object<'js>>>,
  /// Whether what is being read only comes before the answer.
  interim: Cell<bool>,
  data: RefCell<Option<Value<'js>>>,
  /// That of the request: the socket may have been made for another.
  frame: Value<'js>,
}

impl<'js> Trace<'js> for Answering<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    self.frame.trace(tracer);
    self.request.trace(tracer);
    self.socket.trace(tracer);
    if let Some(incoming) = &*self.incoming.borrow() {
      incoming.trace(tracer);
    }
    if let Some(data) = &*self.data.borrow() {
      data.trace(tracer);
    }
  }
}

type Held<'js> = Class<'js, Answering<'js>>;

/// The listeners that every socket of a request has. `this` is the socket.
pub(super) struct Listeners<'js> {
  error: Value<'js>,
  end: Value<'js>,
  close: Value<'js>,
  drain: Value<'js>,
  late: Value<'js>,
  answer_late: Value<'js>,
  answer_ended: Value<'js>,
  finished: Value<'js>,
}

pub(super) fn listeners<'js>(ctx: &Ctx<'js>) -> Result<Listeners<'js>> {
  let make = |name: &str, body: Native| native(ctx, name, 0, &[], body).map(Function::into_value);
  Ok(Listeners {
    error: make("socketErrorListener", SOCKET_ERROR)?,
    end: make("socketOnEnd", SOCKET_END)?,
    close: make("socketCloseListener", SOCKET_CLOSE)?,
    drain: make("ondrain", |call| {
      let http = http(call.ctx())?;
      if let Some(request) = request_of(&http, &this(&call)?)? {
        outgoing::drained(&Message {
          ctx: call.ctx(),
          http: &http,
          object: &request,
        })?;
      }
      call.undefined()
    })?,
    late: make("emitRequestTimeout", |call| {
      let http = http(call.ctx())?;
      if let Some(request) = request_of(&http, &this(&call)?)? {
        emit(&request, ("timeout",))?;
      }
      call.undefined()
    })?,
    answer_late: make("responseOnTimeout", |call| {
      let http = http(call.ctx())?;
      if let Some(request) = request_of(&http, &this(&call)?)?
        && let Some(answer) = request.read::<Value<'_>>("res")?.as_object()
      {
        emit(answer, ("timeout",))?;
      }
      call.undefined()
    })?,
    answer_ended: make("responseOnEnd", ANSWER_ENDED)?,
    finished: make("requestOnFinish", |call| {
      let request = this(&call)?;
      if is(&request, "shouldKeepAlive")? && is(&request, "_ended")? && !is(&request, "destroyed")? {
        keep(call.ctx(), &request)?;
      }
      call.undefined()
    })?,
  })
}

fn request_of<'js>(http: &Http<'js>, socket: &Object<'js>) -> Result<Option<Object<'js>>> {
  Ok(socket.get::<_, Value<'js>>(http.n.message.atom())?.into_object())
}

fn answering<'js>(socket: &Object<'js>) -> Result<Option<Held<'js>>> {
  Ok(Class::from_value(&socket.read::<Value<'js>>("parser")?).ok())
}

/// Nothing more is read for this request.
fn free<'js>(ctx: &Ctx<'js>, answering: &Held<'js>) -> Result<()> {
  let (request, socket, data) = {
    let answering = answering.borrow();
    answering.over.set(true);
    (
      answering.request.clone(),
      answering.socket.clone(),
      answering.data.take(),
    )
  };
  if let Some(data) = data {
    unhear(ctx, &socket, &data)?;
  }
  let null = Value::new_null(ctx.clone());
  request.write("parser", null.clone())?;
  socket.write("parser", null)
}

/// The connection is done with sending, which is the end of some answers.
fn finish_reading<'js>(ctx: &Ctx<'js>, answering: &Held<'js>) -> Result<()> {
  let (ends, message) = {
    let answering = answering.borrow();
    let ends = answering
      .reading
      .try_borrow_mut()
      .is_ok_and(|mut reading| reading.ends());
    (ends, answering.incoming.borrow().clone())
  };
  match message {
    Some(message) if ends => incoming::finish(&*http(ctx)?, &message, &[]),
    _ => Ok(()),
  }
}

/// `error`, unless the request has had one.
fn hang_up<'js>(ctx: &Ctx<'js>, request: &Object<'js>, socket: &Object<'js>) -> Result<()> {
  if is(socket, "_hadError")? {
    return Ok(());
  }
  socket.write("_hadError", true)?;
  emit(request, ("error", reset(ctx, "socket hang up")?))
}

const SOCKET_ERROR: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let (socket, error) = (this(&call)?, call.arg(0));
  if let Some(request) = request_of(&http, &socket)? {
    socket.write("_hadError", true)?;
    emit(&request, ("error", error.clone()))?;
    if !is(&request, "_reason")? {
      hide(&request, "_reason", error)?;
    }
  }
  if let Some(answering) = answering(&socket)? {
    finish_reading(ctx, &answering)?;
    free(ctx, &answering)?;
  }
  http.listen(&socket, false, &http.n.on_end, &http.client.end)?;
  invoke(&socket, "destroy", &[])
};

const SOCKET_END: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let socket = this(&call)?;
  let Some(request) = request_of(&http, &socket)? else {
    return call.undefined();
  };
  if !is(&request, "res")? {
    hang_up(ctx, &request, &socket)?;
  }
  if let Some(answering) = answering(&socket)? {
    finish_reading(ctx, &answering)?;
    free(ctx, &answering)?;
  }
  invoke(&socket, "destroy", &[])
};

const SOCKET_CLOSE: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let socket = this(&call)?;
  let Some(request) = request_of(&http, &socket)? else {
    return call.undefined();
  };
  let n = &http.n;
  let reader = answering(&socket)?;
  request.set(n.destroyed.atom(), true)?;
  let answer: Value<'_> = request.read("res")?;
  if let Some(answer) = answer.as_object() {
    if !is(answer, "complete")? {
      let error = reset(ctx, "aborted")?;
      let reason: Value<'_> = request.read("_reason")?;
      if check::truthy(&reason)? {
        hide(&error.clone().get()?, "cause", reason)?;
      }
      invoke(answer, "destroy", &[error])?;
    }
    request.set(n.closed.atom(), true)?;
    emit(&request, ("close",))?;
    if !is(answer, "aborted")? && is(answer, "readable")? {
      invoke(answer, "push", &[Value::new_null(ctx.clone())])?;
    }
  } else {
    hang_up(ctx, &request, &socket)?;
    request.set(n.closed.atom(), true)?;
    emit(&request, ("close",))?;
  }
  request.set(n.output.atom(), call.undefined()?)?;
  if let Some(reader) = reader {
    finish_reading(ctx, &reader)?;
    free(ctx, &reader)?;
  }
  call.undefined()
};

const ANSWER_ENDED: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let answer = this(&call)?;
  let request: Object<'_> = answer.read("req")?;
  let socket: Value<'_> = request.read("socket")?;
  incoming::drop_signal(&answer)?;
  request.write("_ended", true)?;
  if let Some(socket) = socket.as_object() {
    if is(&request, "timeoutCb")? {
      http.listen(socket, false, &http.n.on_timeout, &http.client.late)?;
    }
    http.listen(socket, false, &http.n.on_timeout, &http.client.answer_late)?;
  }
  if !is(&request, "shouldKeepAlive")? {
    if let Some(socket) = socket.as_object()
      && is(socket, "writable")?
    {
      let soon = socket.read::<Value<'_>>("destroySoon")?.is_function();
      invoke(socket, if soon { "destroySoon" } else { "end" }, &[])?;
    }
  } else if is(&request, "writableFinished")? && !is(&answer, "aborted")? {
    keep(ctx, &request)?;
  }
  call.undefined()
};

/// The request is over, and its connection the agent's again.
fn let_go(ctx: &Ctx<'_>, args: &[Ref<'_, '_>]) -> Result<()> {
  let http = http(ctx)?;
  let request: Object<'_> = args[0].to_value(ctx).get()?;
  request.set(http.n.closed.atom(), true)?;
  http.say(&request, &http.n.on_close, &[])?;
  match request.get::<_, Value<'_>>(http.n.socket.atom())?.as_object() {
    Some(socket) => http.say(socket, &http.n.on_free, &[]).map(drop),
    None => Ok(()),
  }
}

/// Both halves are done: the connection can serve another request.
fn keep<'js>(ctx: &Ctx<'js>, request: &Object<'js>) -> Result<()> {
  let http = http(ctx)?;
  let socket: Object<'js> = request.read("socket")?;
  if is(request, "timeoutCb")? {
    invoke(&socket, "setTimeout", &[number(ctx, 0.0), http.client.late.clone()])?;
    request.write("timeoutCb", Value::new_null(ctx.clone()))?;
  }
  let own = &http.client;
  for (event, listener) in [
    (&http.n.on_close, &own.close),
    (&http.n.on_error, &own.error),
    (&http.n.on_end, &own.end),
    (&http.n.on_drain, &own.drain),
  ] {
    http.listen(&socket, false, event, listener)?;
  }
  tick(ctx, let_go, &[Ref::of(request.as_value())])?;
  request.set(http.n.destroyed.atom(), true)?;
  if let Some(answer) = request.read::<Value<'js>>("res")?.as_object() {
    // Whoever still has the answer is not to reach what comes next.
    answer.set(http.n.socket.atom(), Value::new_null(ctx.clone()))?;
  }
  Ok(())
}

struct Turn<'a, 'js> {
  ctx: &'a Ctx<'js>,
  http: Rc<Http<'js>>,
  answering: &'a Held<'js>,
  request: Object<'js>,
  socket: Object<'js>,
  upgrades: bool,
  complete: bool,
}

impl<'js> Turn<'_, 'js> {
  fn begin(&mut self, head: &Head<'_>) -> Result<Flow> {
    let (request, socket) = (&self.request, &self.socket);
    if is(socket, "destroyed")? {
      return Ok(Flow::Stop);
    }
    if is(request, "res")? {
      // Nothing was asked that this could be the answer to.
      invoke(socket, "destroy", &[])?;
      return Ok(Flow::Stop);
    }
    let class: Constructor<'js> = self.http.incoming.read("constructor")?;
    let answer: Object<'js> = class.construct((socket.clone(),))?;
    if is(request, "joinDuplicateHeaders")? {
      answer.write("joinDuplicateHeaders", true)?;
    }
    incoming::describe(&answer, head)?;
    let method = text_of(&request.get(self.http.n.method.atom())?)?;
    if head.upgrade || (method == "CONNECT" && head.status >= 200) {
      answer.write("upgrade", true)?;
      request.write("res", answer)?;
      self.upgrades = true;
      return Ok(Flow::Stop);
    }
    self.answering.borrow().interim.set(head.status < 200);
    if head.status < 200 {
      return self.inform(head, &answer);
    }
    if is(request, "shouldKeepAlive")? && (!head.keep_alive || head.closes) {
      request.set(self.http.n.keep_alive.atom(), false)?;
    }
    self.answering.borrow().incoming.replace(Some(answer.clone()));
    request.write("res", answer.clone())?;
    answer.write("req", request.clone())?;
    let own = &self.http.client;
    self
      .http
      .listen(&answer, true, &self.http.n.on_end, &own.answer_ended)?;
    self.http.listen(request, true, &self.http.n.on_finish, &own.finished)?;
    self
      .http
      .listen(socket, true, &self.http.n.on_timeout, &own.answer_late)?;
    let heard = !is(request, "aborted")?
      && self
        .http
        .say(request, &self.http.n.on_response, &[Ref::of(answer.as_value())])?;
    if !heard {
      invoke(&answer, "_dump", &[])?;
    }
    Ok(Flow::Go)
  }

  /// An answer that only says to go on, or what is to come.
  fn inform(&self, head: &Head<'_>, answer: &Object<'js>) -> Result<Flow> {
    if head.status == 100 {
      emit(&self.request, ("continue",))?;
    }
    if !is(&self.socket, "destroyed")? {
      let told = Object::new(self.ctx.clone())?;
      for name in [
        "statusCode",
        "statusMessage",
        "httpVersion",
        "httpVersionMajor",
        "httpVersionMinor",
        "headers",
        "rawHeaders",
      ] {
        told.set(name, answer.get::<_, Value<'js>>(name)?)?;
      }
      emit(&self.request, ("information", told))?;
    }
    Ok(if is(&self.socket, "destroyed")? {
      Flow::Stop
    } else {
      Flow::Go
    })
  }

  fn current(&self) -> Option<Object<'js>> {
    self.answering.borrow().incoming.borrow().clone()
  }
}

impl Sink for Turn<'_, '_> {
  fn head(&mut self, head: Head<'_>) -> Result<Flow> {
    match self.begin(&head) {
      Ok(flow) => Ok(flow),
      Err(error) => {
        // What a listener throws is not the connection's fault.
        report_error(self.ctx, &error);
        Ok(Flow::Go)
      },
    }
  }

  fn body(&mut self, bytes: &[u8]) -> Result<()> {
    if let Some(answer) = self.current()
      && let Err(error) = incoming::take(&self.http, &answer, bytes)
    {
      report_error(self.ctx, &error);
    }
    Ok(())
  }

  fn end(&mut self, trailers: &[(&[u8], &[u8])]) -> Result<Flow> {
    if self.answering.borrow().interim.replace(false) {
      return Ok(Flow::Go);
    }
    self.complete = true;
    if let Some(answer) = self.current()
      && let Err(error) = incoming::finish(&self.http, &answer, trailers)
    {
      report_error(self.ctx, &error);
    }
    Ok(Flow::Stop)
  }
}

fn feed<'js>(ctx: &Ctx<'js>, answering: &Held<'js>, chunk: &[u8]) -> Result<()> {
  {
    let answering = answering.borrow();
    if answering.over.get() {
      return Ok(());
    }
    answering.unread.borrow_mut().extend_from_slice(chunk);
    if answering.busy.replace(true) {
      return Ok(());
    }
  }
  let read = go_through(ctx, answering, chunk);
  answering.borrow().busy.set(false);
  read
}

fn go_through<'js>(ctx: &Ctx<'js>, answering: &Held<'js>, chunk: &[u8]) -> Result<()> {
  loop {
    let http = http(ctx)?;
    let (bytes, request, socket) = {
      let answering = answering.borrow();
      (
        answering.unread.take(),
        answering.request.clone(),
        answering.socket.clone(),
      )
    };
    let mut turn = Turn {
      ctx,
      http: Rc::clone(&http),
      answering,
      request: request.clone(),
      socket: socket.clone(),
      upgrades: false,
      complete: false,
    };
    let outcome = answering.borrow().reading.borrow_mut().read(&bytes, &mut turn)?;
    let (upgrades, complete) = (turn.upgrades, turn.complete);
    let own = &http.client;
    if is(&socket, "destroyed")? {
      return Ok(());
    }
    let (read, flow) = match outcome {
      Ok(outcome) => outcome,
      Err(fault) => {
        let parsed = answering.borrow().reading.borrow().parsed();
        let parsed = parsed.saturating_sub(bytes.len().saturating_sub(chunk.len()));
        free(ctx, answering)?;
        http.listen(&socket, false, &http.n.on_end, &own.end)?;
        invoke(&socket, "destroy", &[])?;
        socket.write("_hadError", true)?;
        return emit(&request, ("error", faulty(ctx, fault, chunk, parsed)?));
      },
    };
    if upgrades {
      return hand_over(ctx, &http, answering, &bytes[read..]);
    }
    if complete {
      http.listen(&socket, false, &http.n.on_end, &own.end)?;
      if is(&request, "finished")? {
        http.listen(&socket, false, &http.n.on_drain, &own.drain)?;
      }
      free(ctx, answering)?;
      if bytes[read..].iter().all(|byte| matches!(byte, b'\r' | b'\n')) {
        return Ok(());
      }
      // More than was asked for: whatever it is, the next request must not have
      // it for its answer.
      let lasts = is(&request, "shouldKeepAlive")?;
      request.set(http.n.keep_alive.atom(), false)?;
      // Another answer goes unheard, and with the connection.
      let rest = bytes[read..].trim_ascii_start();
      if rest.starts_with(b"HTTP/") || b"HTTP/".starts_with(rest) {
        return Ok(());
      }
      let fault = if lasts {
        ("HPE_INVALID_CONSTANT", "Expected HTTP/, RTSP/ or ICE/")
      } else {
        ("HPE_CLOSED_CONNECTION", "Data after `Connection: close`")
      };
      let parsed = read.saturating_sub(bytes.len().saturating_sub(chunk.len()));
      invoke(&socket, "destroy", &[])?;
      socket.write("_hadError", true)?;
      return emit(&request, ("error", faulty(ctx, fault, chunk, parsed)?));
    }
    if flow == Flow::Stop {
      return Ok(());
    }
    let answering = answering.borrow();
    let more = answering.unread.replace(bytes[read..].to_vec());
    if more.is_empty() {
      return Ok(());
    }
    answering.unread.borrow_mut().extend_from_slice(&more);
  }
}

/// The connection is no longer HTTP.
fn hand_over<'js>(ctx: &Ctx<'js>, http: &Http<'js>, answering: &Held<'js>, rest: &[u8]) -> Result<()> {
  let (request, socket) = {
    let answering = answering.borrow();
    (answering.request.clone(), answering.socket.clone())
  };
  let own = &http.client;
  http.listen(&socket, false, &http.n.on_end, &own.end)?;
  http.listen(&socket, false, &http.n.on_drain, &own.drain)?;
  if is(&request, "timeoutCb")? {
    http.listen(&socket, false, &http.n.on_timeout, &own.late)?;
  }
  free(ctx, answering)?;
  let is_tunnel = text_of(&request.get(http.n.method.atom())?)? == "CONNECT";
  let event = if is_tunnel { "connect" } else { "upgrade" };
  let count = invoke(&request, "listenerCount", &[event.into_js(ctx)?])?;
  if !check::truthy(&count)? {
    return invoke(&socket, "destroy", &[]).map(drop);
  }
  request.write("upgradeOrConnect", true)?;
  // The agent is not to have it back.
  emit(&socket, ("agentRemove",))?;
  http.listen(&socket, false, &http.n.on_close, &own.close)?;
  http.listen(&socket, false, &http.n.on_error, &own.error)?;
  socket.set(http.n.message.atom(), Value::new_null(ctx.clone()))?;
  invoke(&socket, "pause", &[])?;
  if let Some(state) = socket.read::<Value<'js>>("_readableState")?.as_object() {
    // Neither asked for nor held back: it flows once there is a listener.
    state.write("flowing", Value::new_null(ctx.clone()))?;
  }
  let answer: Object<'js> = request.read("res")?;
  answer.write("complete", true)?;
  emit(&request, (event, answer, socket, Buffer(rest.to_vec())))?;
  request.set(http.n.destroyed.atom(), true)?;
  request.set(http.n.closed.atom(), true)?;
  emit(&request, ("close",))
}

// ---- its socket

/// The request has its socket: read what comes for it, and send what waited.
fn begin<'js>(ctx: &Ctx<'js>, request: &Object<'js>, socket: &Object<'js>) -> Result<()> {
  let http = http(ctx)?;
  request.write("socket", socket.clone())?;
  let most = max_header(request).unwrap_or(MAX_HEADER);
  let mut reading = Reading::new(false, most);
  allow_fields(request, &mut reading)?;
  reading.expect(text_of(&request.get(http.n.method.atom())?)? == "HEAD");
  let answering = Class::instance(
    ctx.clone(),
    Answering {
      request: request.clone(),
      socket: socket.clone(),
      reading: RefCell::new(reading),
      unread: RefCell::default(),
      busy: Cell::new(false),
      over: Cell::new(false),
      incoming: RefCell::default(),
      interim: Cell::new(false),
      data: RefCell::default(),
      frame: async_context::frame(ctx),
    },
  )?;
  request.write("parser", answering.clone())?;
  socket.write("parser", answering.clone())?;
  socket.set(http.n.message.atom(), request.clone())?;
  let own = &http.client;
  let data = native(ctx, "socketOnData", 1, &[answering.clone().into_value()], |call| {
    let answering: Held<'_> = call.held_as(0)?;
    let chunk = call.arg_ref(0).bytes().unwrap_or_default().to_vec();
    let frame = answering.borrow().frame.clone();
    async_context::within(call.ctx(), frame, || feed(call.ctx(), &answering, &chunk))?;
    call.undefined()
  })?
  .into_value();
  answering.borrow().data.replace(Some(data.clone()));
  http.listen(socket, true, &http.n.on_end, &own.end)?;
  http.listen(socket, true, &http.n.on_close, &own.close)?;
  http.listen(socket, true, &http.n.on_drain, &own.drain)?;
  let limit: Value<'js> = request.read("timeout")?;
  let agent: Value<'js> = request.read("agent")?;
  let of_agent = match agent.as_object() {
    Some(agent) => match agent.read::<Value<'js>>("options")?.as_object() {
      Some(options) => is(options, "timeout")?,
      None => false,
    },
    None => false,
  };
  if !limit.is_undefined() || of_agent {
    follow_timeout(&http, request)?;
  }
  hear(ctx, socket, &data)?;
  http.say(request, &http.n.on_socket, &[Ref::of(socket.as_value())])?;
  invoke(request, "_flush", &[]).map(drop)
}

/// Pass on that the socket was quiet for too long.
fn follow_timeout<'js>(http: &Http<'js>, request: &Object<'js>) -> Result<()> {
  if is(request, "timeoutCb")? {
    return Ok(());
  }
  request.write("timeoutCb", http.client.late.clone())?;
  if let Some(socket) = request.read::<Value<'js>>("socket")?.as_object() {
    return once(socket, "timeout", http.client.late.clone());
  }
  let given = native(request.ctx(), "", 1, std::slice::from_ref(&http.client.late), |call| {
    once(&call.arg(0).get()?, "timeout", call.held(0))?;
    call.undefined()
  })?;
  once(request, "socket", given)
}

fn give_up<'js>(ctx: &Ctx<'js>, request: &Object<'js>, error: &Value<'js>, told: bool) -> Result<()> {
  let mut error = error.clone();
  if !check::truthy(&error)? && !is(request, "aborted")? {
    error = reset(ctx, "socket hang up")?;
  }
  if !told && check::truthy(&error)? {
    emit(request, ("error", error))?;
  }
  request.write("_closed", true)?;
  emit(request, ("close",))
}

fn on_socket<'js>(ctx: &Ctx<'js>, request: &Object<'js>, socket: &Value<'js>, error: &Value<'js>) -> Result<()> {
  let failed = check::truthy(error)?;
  if !failed && !is(request, "destroyed")? {
    let socket: Object<'js> = socket.get()?;
    if is(request, "reusedSocket")? && has_pending_read(&socket)? {
      let error = reset(ctx, "socket hang up")?;
      return on_socket(ctx, request, socket.as_value(), &error);
    }
    return begin(ctx, request, &socket);
  }
  request.write("destroyed", true)?;
  let reason: Value<'js> = if failed {
    error.clone()
  } else {
    request.read("_reason")?
  };
  let Some(socket) = socket.as_object() else {
    return give_up(ctx, request, &reason, false);
  };
  let http = http(ctx)?;
  if !failed && is(request, "agent")? && !is(socket, "destroyed")? {
    // Nothing was sent on it, so another request can have it.
    emit(socket, ("free",))?;
    http.listen(socket, false, &http.n.on_error, &http.client.error)?;
    return give_up(ctx, request, &reason, false);
  }
  invoke(socket, "destroy", std::slice::from_ref(&reason))?;
  let held = [request.clone().into_value(), reason, socket.clone().into_value()];
  let closed = native(ctx, "", 0, &held, |call| {
    let socket: Object<'_> = call.held_as(2)?;
    let mut error: Value<'_> = socket.read("errored")?;
    if !check::truthy(&error)? {
      error = call.held(1);
    }
    let told = is(&socket, "_hadError")?;
    give_up(call.ctx(), &call.held_as(0)?, &error, told)?;
    call.undefined()
  })?;
  if is(socket, "closed")? {
    // Its error, if it has one, is on its way.
    return outgoing::later(ctx, closed.as_value(), &Value::new_undefined(ctx.clone()));
  }
  once(socket, "close", closed)
}

/// `invoke` for a name that is no literal by now.
fn invoke_named<'js>(object: &Object<'js>, method: &str, args: &[Value<'js>]) -> Result<Value<'js>> {
  apply(&object.get(method)?, object.as_value(), args)
}

/// `method` on the socket, as soon as there is one that is connected.
fn when_connected<'js>(request: &Object<'js>, method: &str, args: Vec<Value<'js>>) -> Result<()> {
  let ctx = request.ctx();
  let held = [method.into_js(ctx)?, args.into_js(ctx)?];
  let given = native(ctx, "", 1, &held, |call| {
    let socket: Object<'_> = call.arg(0).get()?;
    let (method, args): (String, Vec<Value<'_>>) = (call.held_as(0)?, call.held_as(1)?);
    if is(&socket, "connecting")? {
      let held = [call.arg(0), call.held(0), call.held(1)];
      let later = native(call.ctx(), "", 0, &held, |call| {
        let args: Vec<Value<'_>> = call.held_as(2)?;
        invoke_named(&call.held_as(0)?, &call.held_as::<String>(1)?, &args)
      })?;
      once(&socket, "connect", later)?;
      return call.undefined();
    }
    invoke_named(&socket, &method, &args)
  })?;
  let socket: Value<'js> = request.read("socket")?;
  if socket.is_object() {
    return apply(given.as_value(), &Value::new_undefined(ctx.clone()), &[socket]).map(drop);
  }
  once(request, "socket", given)
}

const METHODS: &[(&str, i32, Native)] = &[
  ("_implicitHeader", 0, |call| {
    message!(call, m, {
      if m.is(&m.http.n.header)? {
        let message = "Cannot render headers after they are sent to the client";
        return Err(coded(m.ctx, "Error", "ERR_HTTP_HEADERS_SENT", message));
      }
      let method = text_of(&m.get(&m.http.n.method)?)?;
      let path = text_of(&m.object.read("path")?)?;
      outgoing::store_head(&m, &format!("{method} {path} HTTP/1.1\r\n"), None)?;
      call.undefined()
    })
  }),
  ("abort", 0, |call| {
    let request = this(&call)?;
    if is(&request, "aborted")? {
      return call.undefined();
    }
    request.write("aborted", true)?;
    tick(
      call.ctx(),
      |ctx, args| emit(&args[0].to_value(ctx).get()?, ("abort",)),
      &[Ref::of(request.as_value())],
    )?;
    invoke(&request, "destroy", &[])?;
    call.undefined()
  }),
  ("destroy", 1, |call| {
    let request = this(&call)?;
    if is(&request, "destroyed")? {
      return Ok(call.this());
    }
    request.write("destroyed", true)?;
    let answer: Value<'_> = request.read("res")?;
    if let Some(answer) = answer.as_object() {
      invoke(answer, "_dump", &[])?;
      if is(&request, "writableFinished")? && is(answer, "complete")? {
        return Ok(call.this());
      }
    }
    hide(&request, "_reason", call.arg(0))?;
    if let Some(socket) = request.read::<Value<'_>>("socket")?.as_object() {
      invoke(socket, "destroy", &[call.arg(0)])?;
    }
    Ok(call.this())
  }),
  ("onSocket", 2, |call| {
    let ctx = call.ctx();
    let http = http(ctx)?;
    let request = this(&call)?;
    let (socket, error) = (call.arg(0), call.arg(1));
    if let Some(socket) = socket.as_object()
      && !check::truthy(&error)?
    {
      socket.set(http.n.message.atom(), request.clone())?;
      http.listen(socket, true, &http.n.on_error, &http.client.error)?;
    }
    tick(
      ctx,
      |ctx, args| {
        let request: Object<'_> = args[0].to_value(ctx).get()?;
        on_socket(ctx, &request, &args[1].to_value(ctx), &args[2].to_value(ctx))
      },
      &[Ref::of(request.as_value()), Ref::of(&socket), Ref::of(&error)],
    )?;
    call.undefined()
  }),
  ("setTimeout", 2, |call| {
    let request = this(&call)?;
    if is(&request, "_ended")? {
      return Ok(call.this());
    }
    follow_timeout(&*http(call.ctx())?, &request)?;
    let ms = duration(call.ctx(), &call.arg(0), "msecs")?;
    if check::truthy(&call.arg(1))? {
      once(&request, "timeout", call.arg(1))?;
    }
    when_connected(&request, "setTimeout", vec![number(call.ctx(), ms)])?;
    Ok(call.this())
  }),
  ("clearTimeout", 1, |call| {
    invoke(&this(&call)?, "setTimeout", &[number(call.ctx(), 0.0), call.arg(0)])?;
    call.undefined()
  }),
  ("setNoDelay", 1, |call| {
    when_connected(&this(&call)?, "setNoDelay", vec![call.arg(0)])?;
    call.undefined()
  }),
  ("setSocketKeepAlive", 2, |call| {
    when_connected(&this(&call)?, "setKeepAlive", vec![call.arg(0), call.arg(1)])?;
    call.undefined()
  }),
];

pub(super) fn define<'js>(ctx: &Ctx<'js>, http: &Http<'js>) -> Result<Function<'js>> {
  let prototype = &http.request;
  let null = Value::new_null(ctx.clone());
  for (name, value) in [
    ("_ended", flag(ctx, false)),
    ("res", null.clone()),
    ("aborted", flag(ctx, false)),
    ("timeoutCb", null.clone()),
    ("upgradeOrConnect", flag(ctx, false)),
    ("parser", null.clone()),
    ("maxHeadersCount", null),
    ("reusedSocket", flag(ctx, false)),
  ] {
    prototype.prop(name, Property::from(value).writable().configurable())?;
  }
  methods(prototype, true, METHODS)?;
  accessor(
    prototype,
    true,
    "path",
    &[],
    |call| this(&call)?.read("_path"),
    Some(|call| {
      hide(&this(&call)?, "_path", path_of(call.ctx(), &call.arg(0))?)?;
      call.undefined()
    }),
  )?;
  let request = class(ctx, "ClientRequest", 3, prototype, &[], REQUEST)?;
  request.set_prototype(Some(&http.outgoing.read::<Object<'js>>("constructor")?))?;
  Ok(request)
}
