//! `http.Server`, and the connections of one that are not ordinary, after Node
//! 27's `lib/internal/http/server.js`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rquickjs::class::{Trace, Tracer};
use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Array, Class, Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};

use super::link::HttpLink;
use super::outgoing::{self, has_word};
use super::wire::{Fault, Flow, Head, Reading, Sink};
use super::{Http, http, incoming};
use crate::buffer::Buffer;
use crate::node::net::args::{emit, flag, invoke, is, number, once, spread, this};
use crate::node::net::{Handle, time};
use crate::node::render::text_of;
use crate::node::{check, make_error};
use crate::uncaught::{report_error, tick};
use crate::utils::instance::instance;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Native, apply, methods, native};
use crate::utils::raw::Ref;

/// The most a head may come to, where the server does not say.
pub(super) const MAX_HEADER: usize = 16 * 1024;

/// The longest a timer waits.
const LONGEST: f64 = 2_147_483_647.0;

pub(super) fn max_header(options: &Object<'_>) -> Result<usize> {
  let most: Value<'_> = options.read("maxHeaderSize")?;
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It saturates.
  let most = most.as_number().map_or(0, |most| most as usize);
  Ok(if most == 0 { MAX_HEADER } else { most })
}

/// Read as a server or a request says: `maxHeadersCount`, and how strictly.
pub(super) fn allow_fields(of: &Object<'_>, reading: &mut Reading) -> Result<()> {
  let how: Value<'_> = of.read("httpValidation")?;
  if is(of, "insecureHTTPParser")? || (how.is_string() && text_of(&how)? != "strict") {
    reading.is_lenient();
  }
  let most: Value<'_> = of.read("maxHeadersCount")?;
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It saturates.
  match most.as_number() {
    // Which is how a program says that it wants no limit.
    Some(most) if most <= 0.0 => reading.allow(usize::MAX),
    Some(most) => reading.allow(most as usize),
    None => {},
  }
  Ok(())
}

// ---- the connections of a server

/// The connections a server has, each a [`Conversation`] or an [`HttpLink`].
#[derive(JsLifetime)]
#[rquickjs::class]
pub struct Connections<'js> {
  list: RefCell<Vec<Value<'js>>>,
}

impl<'js> Trace<'js> for Connections<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    for one in self.list.borrow().iter() {
      one.trace(tracer);
    }
  }
}

impl<'js> Connections<'js> {
  pub(super) fn add(&self, one: &Value<'js>) {
    self.list.borrow_mut().push(one.clone());
  }

  pub(super) fn remove(&self, one: &Value<'js>) {
    let mut list = self.list.borrow_mut();
    if let Some(at) = list.iter().position(|known| known == one) {
      list.swap_remove(at);
    }
  }

  fn all(&self) -> Vec<Value<'js>> {
    self.list.borrow().clone()
  }
}

pub(super) fn connections<'js>(server: &Object<'js>) -> Result<Class<'js, Connections<'js>>> {
  let known: Value<'js> = server.read("_http")?;
  if let Ok(known) = Class::from_value(&known) {
    return Ok(known);
  }
  let made = Class::instance(
    server.ctx().clone(),
    Connections {
      list: RefCell::default(),
    },
  )?;
  server.prop("_http", Property::from(made.clone()).writable().configurable())?;
  Ok(made)
}

const CLOSE_ALL: Native = |call| {
  for one in connections(&this(&call)?)?.borrow().all() {
    if let Some(link) = instance::<HttpLink<'_>>(&one) {
      link.borrow().destroy()?;
    } else if let Some(conversation) = instance::<Conversation<'_>>(&one) {
      let socket = conversation.borrow().socket.clone();
      invoke(&socket, "destroy", &[])?;
    }
  }
  call.undefined()
};

const CLOSE_IDLE: Native = |call| {
  let http = http(call.ctx())?;
  for one in connections(&this(&call)?)?.borrow().all() {
    if let Some(link) = instance::<HttpLink<'_>>(&one) {
      if link.borrow().is_idle() {
        link.borrow().destroy()?;
      }
    } else if let Some(conversation) = instance::<Conversation<'_>>(&one) {
      let (socket, begun) = {
        let conversation = conversation.borrow();
        let begun = conversation.has_begun.get() && conversation.since.get().is_some();
        (conversation.socket.clone(), begun)
      };
      let answer: Value<'_> = socket.get(http.n.message.atom())?;
      let answers = match answer.as_object() {
        Some(answer) => !is(answer, "writableFinished")?,
        None => false,
      };
      if !begun && !answers {
        invoke(&socket, "destroy", &[])?;
      }
    }
  }
  call.undefined()
};

/// Give up on the requests that take too long to arrive.
fn check_late<'js>(server: &Object<'js>) -> Result<()> {
  let limit = |name: &str| -> Result<f64> {
    let limit: Value<'js> = server.get(name)?;
    Ok(
      limit
        .as_number()
        .filter(|ms| ms.is_finite() && *ms >= 0.0)
        .unwrap_or(0.0),
    )
  };
  let (heads, requests) = (limit("headersTimeout")?, limit("requestTimeout")?);
  let now = time();
  for one in connections(server)?.borrow().all() {
    let Some(conversation) = instance::<Conversation<'js>>(&one) else {
      continue;
    };
    let is_late = {
      let conversation = conversation.borrow();
      conversation.since.get().is_some_and(|since| {
        let took = now - since;
        (!conversation.has_head.get() && heads > 0.0 && took > heads) || (requests > 0.0 && took > requests)
      })
    };
    if is_late {
      conversation.borrow().since.set(None);
      let error = late(server.ctx())?;
      fail(server.ctx(), &conversation, &error)?;
    }
  }
  Ok(())
}

/// Look for such requests from time to time, which an ordinary connection does
/// for itself.
fn keep_checking<'js>(server: &Object<'js>) -> Result<()> {
  let ctx = server.ctx();
  let known: Value<'js> = server.read("_checking")?;
  if known.is_object() || !is(server, "listening")? {
    return Ok(());
  }
  let look = native(ctx, "", 0, &[server.clone().into_value()], |call| {
    check_late(&call.held_as(0)?)?;
    call.undefined()
  })?;
  let set: Function<'js> = ctx.globals().read("setInterval")?;
  let every: Value<'js> = server.read("connectionsCheckingInterval")?;
  let timer: Object<'js> = set.call((look, every))?;
  invoke(&timer, "unref", &[])?;
  server.prop("_checking", Property::from(timer).writable().configurable())
}

fn stop_checking(server: &Object<'_>) -> Result<()> {
  let known: Value<'_> = server.read("_checking")?;
  if known.is_object() {
    clear(server.ctx(), "clearInterval", known)?;
    server.remove("_checking")?;
  }
  Ok(())
}

fn clear<'js>(ctx: &Ctx<'js>, how: &str, timer: Value<'js>) -> Result<()> {
  let clear: Function<'js> = ctx.globals().get(how)?;
  clear.call::<_, Value<'js>>((timer,)).map(drop)
}

// ---- what is wrong

pub(super) fn late<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  make_error(ctx, "Error", Some("ERR_HTTP_REQUEST_TIMEOUT"), "Request timeout")
}

/// The error for bytes that are not HTTP.
pub(super) fn faulty<'js>(ctx: &Ctx<'js>, (code, reason): Fault, raw: &[u8], parsed: usize) -> Result<Value<'js>> {
  let error = make_error(ctx, "Error", Some(code), &format!("Parse Error: {reason}"))?;
  let object: Object<'js> = error.get()?;
  object.write("reason", reason)?;
  #[allow(clippy::cast_precision_loss)] // The length of something in memory.
  object.write("bytesParsed", parsed as f64)?;
  object.write("rawPacket", Buffer(raw.to_vec()))?;
  Ok(error)
}

pub(super) fn reset<'js>(ctx: &Ctx<'js>, message: &str) -> Result<Value<'js>> {
  make_error(ctx, "Error", Some("ECONNRESET"), message)
}

/// Say that a socket has been quiet for too long. Answers whether it was heard.
pub(super) fn tell_late<'js>(ctx: &Ctx<'js>, whom: &Object<'js>, socket: &Value<'js>) -> Result<bool> {
  if whom.read::<Value<'js>>("_events")?.is_undefined() {
    return Ok(false);
  }
  check::truthy(&invoke(whom, "emit", &["timeout".into_js(ctx)?, socket.clone()])?)
}

/// `clientError`, or the answer that a client gets where nobody listens for it.
pub(super) fn refuse<'js>(
  ctx: &Ctx<'js>,
  server: &Object<'js>,
  socket: &Object<'js>,
  error: &Value<'js>,
  begun: bool,
) -> Result<()> {
  let args = ["clientError".into_js(ctx)?, error.clone(), socket.clone().into_value()];
  if check::truthy(&invoke(server, "emit", &args)?)? {
    return Ok(());
  }
  // To put anything behind an answer that has begun would garble it.
  if !begun && is(socket, "writable")? {
    let code: Value<'js> = error
      .as_object()
      .map_or_else(|| call_undefined(ctx), |error| error.read("code"))?;
    let status = match text_of(&code)?.as_str() {
      "HPE_HEADER_OVERFLOW" => "431 Request Header Fields Too Large",
      "HPE_CHUNK_EXTENSIONS_OVERFLOW" => "413 Payload Too Large",
      "ERR_HTTP_REQUEST_TIMEOUT" => "408 Request Timeout",
      _ => "400 Bad Request",
    };
    let answer = format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n");
    invoke(socket, "write", &[answer.into_js(ctx)?])?;
  }
  invoke(socket, "destroy", std::slice::from_ref(error)).map(drop)
}

fn call_undefined<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  Ok(Value::new_undefined(ctx.clone()))
}

/// The client is gone, and with it whoever was to have the answer.
pub(super) fn abort<'js>(
  ctx: &Ctx<'js>,
  http: &Http<'js>,
  request: &Object<'js>,
  response: &Object<'js>,
) -> Result<()> {
  invoke(request, "destroy", &[reset(ctx, "aborted")?])?;
  if !check::truthy(&response.get(http.n.done.atom())?)? {
    outgoing::close(ctx, response)?;
  }
  Ok(())
}

// ---- a connection that is not ordinary

/// A connection and the requests that came on it, read off its socket.
#[derive(JsLifetime)]
#[rquickjs::class]
pub struct Conversation<'js> {
  server: Object<'js>,
  socket: Object<'js>,
  reading: RefCell<Reading>,
  /// What came of a line or a head that is not all there.
  unread: RefCell<Vec<u8>>,
  /// Whether something is being read now, and what came meanwhile.
  busy: Cell<bool>,
  /// Whether nothing more is to be read.
  over: Cell<bool>,
  /// Whether anything has come.
  has_begun: Cell<bool>,
  has_failed: Cell<bool>,
  /// What was wrong with it, which is then wrong with whatever follows.
  fault: Cell<Option<Fault>>,
  /// The request that is arriving, or arrived last.
  incoming: RefCell<Option<Object<'js>>>,
  /// Those not answered yet, and the answers that wait for their turn.
  requests: RefCell<Vec<Object<'js>>>,
  waiting: RefCell<Vec<Object<'js>>>,
  /// About how much those answers hold.
  held: Cell<f64>,
  count: Cell<f64>,
  /// Whether the socket's timer is that of an idle connection.
  idles: Cell<bool>,
  /// When the request in progress began; from the start for the first, so that
  /// a connection nothing comes on is not kept for good.
  since: Cell<Option<f64>>,
  has_head: Cell<bool>,
  /// Its listeners on the socket, in the order of [`LISTENERS`].
  listeners: RefCell<Vec<Value<'js>>>,
  data: RefCell<Option<Value<'js>>>,
  on_pending: RefCell<Option<Value<'js>>>,
}

impl Conversation<'_> {
  /// Read on where somebody else stopped.
  pub(super) fn go_on_from(&self, reading: Reading) {
    let begun = reading.is_within();
    self.reading.replace(reading);
    if begun {
      self.has_head.set(true);
      self.since.set(Some(time()));
    }
  }
}

impl<'js> Trace<'js> for Conversation<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    self.server.trace(tracer);
    self.socket.trace(tracer);
    if let Some(incoming) = &*self.incoming.borrow() {
      incoming.trace(tracer);
    }
    for message in self.requests.borrow().iter().chain(self.waiting.borrow().iter()) {
      message.trace(tracer);
    }
    for listener in self.listeners.borrow().iter() {
      listener.trace(tracer);
    }
    for function in [&self.data, &self.on_pending] {
      if let Some(function) = &*function.borrow() {
        function.trace(tracer);
      }
    }
  }
}

type Held<'js> = Class<'js, Conversation<'js>>;

const LISTENERS: [(&str, Native); 5] = [
  ("error", |call| {
    let conversation: Held<'_> = call.held_as(0)?;
    fail(call.ctx(), &conversation, &call.arg(0))?;
    call.undefined()
  }),
  ("end", |call| {
    ended(call.ctx(), &call.held_as(0)?)?;
    call.undefined()
  }),
  ("close", |call| {
    let conversation: Held<'_> = call.held_as(0)?;
    release(&conversation)?;
    let (requests, waiting) = {
      let conversation = conversation.borrow();
      (conversation.requests.take(), conversation.waiting.take())
    };
    for message in requests.iter().chain(&waiting) {
      invoke(message, "destroy", &[reset(call.ctx(), "aborted")?])?;
    }
    call.undefined()
  }),
  ("drain", |call| {
    drained(call.ctx(), &call.held_as(0)?)?;
    call.undefined()
  }),
  ("timeout", |call| {
    let ctx = call.ctx();
    let conversation: Held<'_> = call.held_as(0)?;
    let http = http(ctx)?;
    let (server, socket, request) = {
      let conversation = conversation.borrow();
      let request = conversation.incoming.borrow().clone();
      (conversation.server.clone(), conversation.socket.clone(), request)
    };
    let mut heard = false;
    if let Some(request) = request
      && !is(&request, "complete")?
    {
      heard |= tell_late(ctx, &request, socket.as_value())?;
    }
    let answer: Value<'_> = socket.get(http.n.message.atom())?;
    if let Some(answer) = answer.as_object() {
      heard |= tell_late(ctx, answer, socket.as_value())?;
    }
    heard |= tell_late(ctx, &server, socket.as_value())?;
    if !heard {
      invoke(&socket, "destroy", &[])?;
    }
    call.undefined()
  }),
];

/// Begin to read requests off a socket, on which one may be being answered.
pub(super) fn converse<'js>(
  ctx: &Ctx<'js>,
  server: &Object<'js>,
  socket: &Object<'js>,
  begun: Option<(Object<'js>, Object<'js>)>,
) -> Result<Held<'js>> {
  let mut reading = Reading::new(true, max_header(server)?);
  allow_fields(server, &mut reading)?;
  let conversation = Class::instance(
    ctx.clone(),
    Conversation {
      server: server.clone(),
      socket: socket.clone(),
      reading: RefCell::new(reading),
      unread: RefCell::default(),
      busy: Cell::new(false),
      over: Cell::new(false),
      has_begun: Cell::new(false),
      has_failed: Cell::new(false),
      fault: Cell::new(None),
      incoming: RefCell::default(),
      requests: RefCell::default(),
      waiting: RefCell::default(),
      held: Cell::new(0.0),
      count: Cell::new(0.0),
      idles: Cell::new(false),
      since: Cell::new(Some(time())),
      has_head: Cell::new(false),
      listeners: RefCell::default(),
      data: RefCell::default(),
      on_pending: RefCell::default(),
    },
  )?;
  socket.write("server", server.clone())?;
  let limit: Value<'js> = server.read("timeout")?;
  if check::truthy(&limit)? && socket.read::<Value<'js>>("setTimeout")?.is_function() {
    invoke(socket, "setTimeout", &[limit])?;
  }
  socket.write("parser", conversation.clone())?;
  socket.prop(
    "setEncoding",
    Property::from(http(ctx)?.no_encoding.clone()).writable().configurable(),
  )?;
  connections(server)?.borrow().add(conversation.as_value());
  keep_checking(server)?;
  let held = [conversation.clone().into_value()];
  for (event, body) in LISTENERS {
    let listener = native(ctx, "", 1, &held, body)?.into_value();
    invoke(socket, "on", &[event.into_js(ctx)?, listener.clone()])?;
    conversation.borrow().listeners.borrow_mut().push(listener);
  }
  let data = native(ctx, "socketOnData", 1, &held, |call| {
    let conversation: Held<'_> = call.held_as(0)?;
    let chunk = call.arg_ref(0).bytes().unwrap_or_default().to_vec();
    feed(call.ctx(), &conversation, chunk)?;
    call.undefined()
  })?
  .into_value();
  conversation.borrow().data.replace(Some(data.clone()));
  if let Some((request, response)) = begun {
    // Its answer was to go out the short way, and has not all gone.
    let http = http(ctx)?;
    for message in [&request, &response] {
      message.set(http.n.socket.atom(), socket.clone())?;
    }
    conversation.borrow().since.set(None);
    conversation.borrow().incoming.replace(Some(request.clone()));
    conversation.borrow().requests.borrow_mut().push(request);
    adopt(&http, &conversation, server, &response)?;
    socket.set(http.n.message.atom(), response.clone())?;
    invoke(socket, "on", &["close".into_js(ctx)?, http.lost.clone()])?;
    // Before whoever listens already: the socket is ended when they hear of it.
    invoke(
      &response,
      "prependListener",
      &["finish".into_js(ctx)?, http.answered.clone()],
    )?;
  }
  hear(ctx, socket, &data)?;
  Ok(conversation)
}

/// Have `listener` told what comes on a socket: past what a stream does for
/// others, where the socket is one of ours and nobody else listens.
pub(super) fn hear<'js>(ctx: &Ctx<'js>, socket: &Object<'js>, listener: &Value<'js>) -> Result<()> {
  if taps(socket)? {
    let held = [socket.clone().into_value(), listener.clone()];
    let tap = native(ctx, "", 1, &held, |call| {
      let socket: Object<'_> = call.held_as(0)?;
      let events: Value<'_> = socket.read("_events")?;
      let alone = match events.as_object() {
        Some(events) => events.read::<Value<'_>>("data")? == call.held(1),
        None => false,
      };
      if alone {
        return apply(&call.held(1), &call.held(0), &[call.arg(0)]);
      }
      invoke(&socket, "push", &[call.arg(0)])
    })?;
    socket.write("_tap", tap)?;
  }
  invoke(socket, "on", &["data".into_js(ctx)?, listener.clone()]).map(drop)
}

/// Stop telling it.
pub(super) fn unhear<'js>(ctx: &Ctx<'js>, socket: &Object<'js>, listener: &Value<'js>) -> Result<()> {
  if taps(socket)? {
    socket.write("_tap", Value::new_null(ctx.clone()))?;
  }
  invoke(socket, "removeListener", &["data".into_js(ctx)?, listener.clone()]).map(drop)
}

fn taps<'js>(socket: &Object<'js>) -> Result<bool> {
  if !socket.read::<Value<'js>>("_tap")?.is_undefined() {
    return Ok(true);
  }
  let handle: Value<'js> = socket.read("_handle")?;
  Ok(Class::<Handle<'js>>::from_value(&handle).is_ok())
}

/// Leave the socket to somebody else.
fn release(conversation: &Held<'_>) -> Result<()> {
  let (server, socket, listeners) = {
    let conversation = conversation.borrow();
    if conversation.over.replace(true) && conversation.listeners.borrow().is_empty() {
      return Ok(());
    }
    let listeners = conversation.listeners.take();
    (conversation.server.clone(), conversation.socket.clone(), listeners)
  };
  let ctx = server.ctx();
  connections(&server)?.borrow().remove(conversation.as_value());
  for ((event, _), listener) in LISTENERS.iter().zip(listeners) {
    invoke(&socket, "removeListener", &[event.into_js(ctx)?, listener])?;
  }
  let data = conversation.borrow().data.take();
  if let Some(data) = data {
    unhear(ctx, &socket, &data)?;
  }
  socket.write("parser", Value::new_null(ctx.clone()))
}

fn fail<'js>(ctx: &Ctx<'js>, conversation: &Held<'js>, error: &Value<'js>) -> Result<()> {
  let (server, socket) = {
    let conversation = conversation.borrow();
    (conversation.server.clone(), conversation.socket.clone())
  };
  // Only the first is of interest, and the rest are not to end the program.
  if !conversation.borrow().has_failed.replace(true) {
    let listener = conversation.borrow().listeners.borrow().first().cloned();
    if let Some(listener) = listener {
      invoke(&socket, "removeListener", &["error".into_js(ctx)?, listener])?;
    }
    let quiet = native(ctx, "", 1, &[], |call| call.undefined())?;
    invoke(&socket, "on", &["error".into_js(ctx)?, quiet.into_value()])?;
  }
  let http = http(ctx)?;
  let answer: Value<'js> = socket.get(http.n.message.atom())?;
  let begun = match answer.as_object() {
    Some(answer) => check::truthy(&answer.get(http.n.header_sent.atom())?)?,
    None => false,
  };
  refuse(ctx, &server, &socket, error, begun)
}

fn ended<'js>(ctx: &Ctx<'js>, conversation: &Held<'js>) -> Result<()> {
  let (server, socket, cut) = {
    let conversation = conversation.borrow();
    let cut = conversation.fault.get().is_none()
      && (!conversation.unread.borrow().is_empty()
        || conversation
          .reading
          .try_borrow()
          .is_ok_and(|reading| reading.is_within()));
    (conversation.server.clone(), conversation.socket.clone(), cut)
  };
  if cut {
    let error = faulty(ctx, ("HPE_INVALID_EOF_STATE", "Invalid EOF state"), &[], 0)?;
    return fail(ctx, conversation, &error);
  }
  if is(&server, "httpAllowHalfOpen")? {
    let http = http(ctx)?;
    let last = conversation.borrow().waiting.borrow().last().cloned();
    let last = match last {
      Some(last) => Some(last),
      None => socket.get::<_, Value<'js>>(http.n.message.atom())?.into_object(),
    };
    if let Some(last) = last {
      return last.set(http.n.last.atom(), true);
    }
  }
  invoke(&socket, "end", &[]).map(drop)
}

fn drained<'js>(ctx: &Ctx<'js>, conversation: &Held<'js>) -> Result<()> {
  let http = http(ctx)?;
  let (socket, held) = {
    let conversation = conversation.borrow();
    (conversation.socket.clone(), conversation.held.get())
  };
  let most: Value<'js> = socket.read("writableHighWaterMark")?;
  if is(&socket, "_paused")? && held <= most.as_number().unwrap_or(0.0) {
    socket.write("_paused", false)?;
    incoming::read_on(&socket, true)?;
  }
  let answer: Value<'js> = socket.get(http.n.message.atom())?;
  if let Some(answer) = answer.as_object() {
    outgoing::drained(&outgoing::Message {
      ctx,
      http: &http,
      object: answer,
    })?;
  }
  Ok(())
}

struct Turn<'a, 'js> {
  ctx: &'a Ctx<'js>,
  http: Rc<Http<'js>>,
  conversation: &'a Held<'js>,
  /// The request that takes the connection over.
  upgrade: Option<Object<'js>>,
}

fn feed<'js>(ctx: &Ctx<'js>, conversation: &Held<'js>, chunk: Vec<u8>) -> Result<()> {
  let known = conversation.borrow().fault.get();
  if let Some(fault) = known {
    let socket = conversation.borrow().socket.clone();
    if is(&socket, "destroyed")? {
      return Ok(());
    }
    return fail(ctx, conversation, &faulty(ctx, fault, &chunk, 0)?);
  }
  {
    let conversation = conversation.borrow();
    conversation.has_begun.set(true);
    if conversation.over.get() {
      return Ok(());
    }
    conversation.unread.borrow_mut().extend_from_slice(&chunk);
    if conversation.busy.replace(true) {
      return Ok(());
    }
  }
  let read = go_through(ctx, conversation, &chunk);
  conversation.borrow().busy.set(false);
  read
}

fn go_through<'js>(ctx: &Ctx<'js>, conversation: &Held<'js>, chunk: &[u8]) -> Result<()> {
  loop {
    let (bytes, socket) = {
      let conversation = conversation.borrow();
      let bytes = conversation.unread.take();
      if conversation.since.get().is_none() {
        conversation.since.set(Some(time()));
        conversation.has_head.set(false);
      }
      (bytes, conversation.socket.clone())
    };
    let mut turn = Turn {
      ctx,
      http: http(ctx)?,
      conversation,
      upgrade: None,
    };
    let outcome = conversation.borrow().reading.borrow_mut().read(&bytes, &mut turn)?;
    let upgrade = turn.upgrade.take();
    if is(&socket, "destroyed")? {
      return Ok(());
    }
    let (read, flow) = match outcome {
      Ok(outcome) => outcome,
      Err(fault) => {
        conversation.borrow().fault.set(Some(fault));
        let parsed = conversation.borrow().reading.borrow().parsed();
        // Of what came last, and not of what it was put behind.
        let parsed = parsed.saturating_sub(bytes.len().saturating_sub(chunk.len()));
        return fail(ctx, conversation, &faulty(ctx, fault, chunk, parsed)?);
      },
    };
    if let Some(request) = upgrade {
      return hand_over(ctx, conversation, &request, &bytes[read..]);
    }
    if flow == Flow::Stop {
      return Ok(());
    }
    // More may have come while the script ran, and goes behind what is left.
    let conversation = conversation.borrow();
    let more = conversation.unread.replace(bytes[read..].to_vec());
    if more.is_empty() {
      return Ok(());
    }
    conversation.unread.borrow_mut().extend_from_slice(&more);
  }
}

/// The connection is no longer HTTP.
fn hand_over<'js>(ctx: &Ctx<'js>, conversation: &Held<'js>, request: &Object<'js>, rest: &[u8]) -> Result<()> {
  let (server, socket) = {
    let conversation = conversation.borrow();
    (conversation.server.clone(), conversation.socket.clone())
  };
  let method: String = request.read("method")?;
  let event = if method == "CONNECT" { "connect" } else { "upgrade" };
  let count = invoke(&server, "listenerCount", &[event.into_js(ctx)?])?;
  if !check::truthy(&count)? {
    return invoke(&socket, "destroy", &[]).map(drop);
  }
  release(conversation)?;
  invoke(&socket, "pause", &[])?;
  if let Some(state) = socket.read::<Value<'js>>("_readableState")?.as_object() {
    // Neither asked for nor held back: it flows once there is a listener.
    state.write("flowing", Value::new_null(ctx.clone()))?;
  }
  emit(&server, (event, request.clone(), socket, Buffer(rest.to_vec())))
}

/// Make an answer one of a conversation's.
fn adopt<'js>(http: &Http<'js>, conversation: &Held<'js>, server: &Object<'js>, response: &Object<'js>) -> Result<()> {
  let n = &http.n;
  for (name, of) in [
    (&n.keep_alive_timeout, "keepAliveTimeout"),
    (&n.most_requests, "maxRequestsPerSocket"),
    (&n.unique, "_uniqueHeaders"),
  ] {
    response.set(name.atom(), server.get::<_, Value<'js>>(of)?)?;
  }
  response.set(n.on_pending.atom(), on_pending(response.ctx(), conversation)?)?;
  let own = Property::from(conversation.clone()).writable().configurable();
  response.prop("_conversation", own)
}

/// What an answer that waits for its turn tells how much it holds.
fn on_pending<'js>(ctx: &Ctx<'js>, conversation: &Held<'js>) -> Result<Value<'js>> {
  if let Some(known) = conversation.borrow().on_pending.borrow().clone() {
    return Ok(known);
  }
  let made = native(ctx, "", 1, &[conversation.clone().into_value()], |call| {
    let conversation: Held<'_> = call.held_as(0)?;
    let more = call.arg(0).as_number().unwrap_or(0.0);
    conversation.borrow().held.update(|held| held + more);
    drained(call.ctx(), &conversation)?;
    call.undefined()
  })?
  .into_value();
  conversation.borrow().on_pending.replace(Some(made.clone()));
  Ok(made)
}

impl<'js> Turn<'_, 'js> {
  fn begin(&mut self, head: &Head<'_>) -> Result<Flow> {
    let (ctx, n) = (self.ctx, &self.http.n);
    let (server, socket) = {
      let conversation = self.conversation.borrow();
      conversation.has_head.set(true);
      (conversation.server.clone(), conversation.socket.clone())
    };
    if is(&socket, "destroyed")? {
      return Ok(Flow::Stop);
    }
    let class: Constructor<'js> = server.read("_IncomingMessage")?;
    let request: Object<'js> = class.construct((socket.clone(),))?;
    if is(&server, "joinDuplicateHeaders")? {
      request.write("joinDuplicateHeaders", true)?;
    }
    incoming::describe(&request, head)?;
    self.conversation.borrow().incoming.replace(Some(request.clone()));
    if self.conversation.borrow().idles.replace(false) {
      let limit: Value<'js> = server.read("timeout")?;
      invoke(&socket, "setTimeout", &[number(ctx, limit.as_number().unwrap_or(0.0))])?;
    }
    if head.upgrade {
      let takes = head.method == "CONNECT"
        || check::truthy(&invoke(
          &server,
          "shouldUpgradeCallback",
          &[request.clone().into_value()],
        )?)?;
      request.write("upgrade", takes)?;
      if takes {
        self.upgrade = Some(request);
        return Ok(Flow::Stop);
      }
    }
    self.conversation.borrow().requests.borrow_mut().push(request.clone());
    let mark: Value<'js> = socket.read("writableHighWaterMark")?;
    if !is(&socket, "_paused")? {
      let full = self.conversation.borrow().held.get() >= mark.as_number().unwrap_or(f64::INFINITY);
      if full || is(&socket, "writableNeedDrain")? {
        socket.write("_paused", true)?;
        incoming::read_on(&socket, false)?;
      }
    }

    let options = Object::new(ctx.clone())?;
    options.write("highWaterMark", mark)?;
    let rejects: Value<'js> = server.read("rejectNonStandardBodyWrites")?;
    options.write("rejectNonStandardBodyWrites", rejects)?;
    let class: Constructor<'js> = server.read("_ServerResponse")?;
    let response: Object<'js> = class.construct((request.clone(), options))?;
    if is(&server, "strictContentLength")? {
      response.set(n.strict.atom(), true)?;
    }
    adopt(&self.http, self.conversation, &server, &response)?;
    response.set(n.keep_alive.atom(), head.keep_alive)?;
    if is(&server, "_optimizesEmpty")? && head.whole {
      invoke(&request, "_dumpAndCloseReadable", &[])?;
    }
    let busy: Value<'js> = socket.get(n.message.atom())?;
    if busy.is_object() {
      self.conversation.borrow().waiting.borrow_mut().push(response.clone());
    } else {
      invoke(&response, "assignSocket", &[socket.clone().into_value()])?;
    }
    invoke(&response, "on", &["finish".into_js(ctx)?, self.http.answered.clone()])?;
    self.dispatch(head, &server, &socket, request, response)?;
    Ok(if is(&socket, "destroyed")? {
      Flow::Stop
    } else {
      Flow::Go
    })
  }

  /// Let the server hear of a request, or answer for it.
  fn dispatch(
    &self,
    head: &Head<'_>,
    server: &Object<'js>,
    socket: &Object<'js>,
    request: Object<'js>,
    response: Object<'js>,
  ) -> Result<()> {
    let ctx = self.ctx;
    let answer = |status: i32, headers: Option<Vec<&str>>| {
      let mut args = vec![status.into_js(ctx)?];
      if let Some(headers) = headers {
        args.push(headers.into_js(ctx)?);
      }
      invoke(&response, "writeHead", &args)?;
      invoke(&response, "end", &[]).map(drop)
    };
    let hears = |event: &str| {
      let count = invoke(server, "listenerCount", &[event.into_js(ctx)?])?;
      check::truthy(&count)
    };
    if head.minor == 1 {
      if !head.host && is(server, "requireHostHeader")? {
        return answer(400, Some(vec!["Connection", "close"]));
      }
      let most: Value<'js> = server.read("maxRequestsPerSocket")?;
      if let Some(most) = most.as_number().filter(|most| *most > 0.0) {
        let count = self.conversation.borrow().count.get() + 1.0;
        self.conversation.borrow().count.set(count);
        response.set(self.http.n.is_last_allowed.atom(), most <= count)?;
        if most < count {
          emit(server, ("dropRequest", request, socket.clone()))?;
          return answer(503, None);
        }
      }
      if let Some(expect) = head.expect {
        if has_word(&String::from_utf8_lossy(expect), "100-continue") {
          response.write("_expect_continue", true)?;
          if hears("checkContinue")? {
            return emit(server, ("checkContinue", request, response));
          }
          invoke(&response, "writeContinue", &[])?;
        } else if hears("checkExpectation")? {
          return emit(server, ("checkExpectation", request, response));
        } else {
          return answer(417, None);
        }
      }
    }
    emit(server, ("request", request, response))
  }

  fn current(&self) -> Option<Object<'js>> {
    self.conversation.borrow().incoming.borrow().clone()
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
    if let Some(request) = self.current()
      && let Err(error) = incoming::take(&self.http, &request, bytes)
    {
      report_error(self.ctx, &error);
    }
    Ok(())
  }

  fn end(&mut self, trailers: &[(&[u8], &[u8])]) -> Result<Flow> {
    self.conversation.borrow().since.set(None);
    if let Some(request) = self.current()
      && let Err(error) = incoming::finish(&self.http, &request, trailers)
    {
      report_error(self.ctx, &error);
    }
    Ok(Flow::Go)
  }
}

/// `response.on("finish")`: the next may have the socket.
pub(super) const ANSWERED: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let response = this(&call)?;
  let conversation: Held<'_> = response.read("_conversation")?;
  let (server, socket) = {
    let conversation = conversation.borrow();
    (conversation.server.clone(), conversation.socket.clone())
  };
  let request: Object<'_> = response.get(http.n.req.atom())?;
  incoming::drop_signal(&request)?;
  {
    let conversation = conversation.borrow();
    let mut requests = conversation.requests.borrow_mut();
    if !requests.is_empty() {
      requests.remove(0);
    }
  }
  if incoming::is_unread(&http, &request)? {
    invoke(&request, "_dump", &[])?;
  }
  invoke(&response, "detachSocket", &[socket.clone().into_value()])?;
  tick(
    ctx,
    |ctx, args| outgoing::close(ctx, &args[0].to_value(ctx).get()?),
    &[Ref::of(response.as_value())],
  )?;
  let next = {
    let conversation = conversation.borrow();
    let mut waiting = conversation.waiting.borrow_mut();
    (!waiting.is_empty()).then(|| waiting.remove(0))
  };
  if check::truthy(&response.get(http.n.last.atom())?)? {
    let soon = socket.read::<Value<'_>>("destroySoon")?.is_function();
    invoke(&socket, if soon { "destroySoon" } else { "end" }, &[])?;
  } else if let Some(next) = next {
    invoke(&next, "assignSocket", &[socket.into_value()])?;
  } else {
    let limit = |name: &str, usual: f64| -> Result<f64> {
      let limit: Value<'_> = server.get(name)?;
      Ok(
        limit
          .as_number()
          .filter(|ms| ms.is_finite() && *ms >= 0.0)
          .unwrap_or(usual),
      )
    };
    let idle = limit("keepAliveTimeout", 0.0)?;
    if idle > 0.0 && socket.read::<Value<'_>>("setTimeout")?.is_function() {
      let all = idle + limit("keepAliveTimeoutBuffer", 1000.0)?;
      invoke(&socket, "setTimeout", &[number(ctx, all)])?;
      conversation.borrow().idles.set(true);
    }
  }
  call.undefined()
};

// ---- the server

/// What `http.Server` and `https.Server` are told alike.
pub(super) fn configure<'js>(ctx: &Ctx<'js>, server: &Object<'js>, options: &Object<'js>) -> Result<()> {
  let http = http(ctx)?;
  let class = |name: &str, usual: &Object<'js>| -> Result<Value<'js>> {
    let given: Value<'js> = options.get(name)?;
    if check::truthy(&given)? {
      Ok(given)
    } else {
      usual.read("constructor")
    }
  };
  let hide = |name: &str, value: Value<'js>| server.prop(name, Property::from(value).writable().configurable());
  hide("_IncomingMessage", class("IncomingMessage", &http.incoming)?)?;
  hide("_ServerResponse", class("ServerResponse", &http.response)?)?;
  let get = |name: &str| options.get::<_, Value<'js>>(name);
  let count = |name: &str, usual: f64| -> Result<f64> {
    let given = get(name)?;
    if given.is_undefined() {
      Ok(usual)
    } else {
      check::integer(ctx, &given, name, 0.0)
    }
  };
  let on = |name: &str, usual: bool| -> Result<bool> {
    let given = get(name)?;
    if given.is_undefined() {
      return Ok(usual);
    }
    check::boolean(ctx, &given, &format!("options.{name}"))
  };
  let most = get("maxHeaderSize")?;
  if !most.is_undefined() {
    check::integer(ctx, &most, "maxHeaderSize", 0.0)?;
  }
  server.write("maxHeaderSize", most)?;
  hide("_optimizesEmpty", flag(ctx, on("optimizeEmptyRequests", false)?))?;
  parser_options(ctx, server, options)?;
  let requests = count("requestTimeout", 300_000.0)?;
  server.write("requestTimeout", requests)?;
  let heads = count("headersTimeout", requests.min(60_000.0))?;
  server.write("headersTimeout", heads)?;
  if requests > 0.0 && heads > requests {
    return Err(check::out_of_range(
      ctx,
      "headersTimeout",
      "<= requestTimeout",
      &get("headersTimeout")?,
    ));
  }
  server.write("keepAliveTimeout", count("keepAliveTimeout", 65_000.0)?)?;
  server.write("keepAliveTimeoutBuffer", count("keepAliveTimeoutBuffer", 1000.0)?)?;
  server.write(
    "connectionsCheckingInterval",
    count("connectionsCheckingInterval", 30_000.0)?,
  )?;
  server.write("requireHostHeader", on("requireHostHeader", true)?)?;
  let join = get("joinDuplicateHeaders")?;
  if !join.is_undefined() {
    on("joinDuplicateHeaders", false)?;
  }
  server.write("joinDuplicateHeaders", join)?;
  server.write("rejectNonStandardBodyWrites", on("rejectNonStandardBodyWrites", false)?)?;
  if is(options, "strictContentLength")? {
    server.write("strictContentLength", true)?;
  }
  let upgrades = get("shouldUpgradeCallback")?;
  if upgrades.is_undefined() {
    let usual = native(ctx, "", 1, &[], |call| {
      let count = invoke(&this(&call)?, "listenerCount", &["upgrade".into_js(call.ctx())?])?;
      Ok(flag(call.ctx(), check::truthy(&count)?))
    })?;
    server.write("shouldUpgradeCallback", usual)?;
  } else {
    check::function(ctx, &upgrades, "options.shouldUpgradeCallback")?;
    server.write("shouldUpgradeCallback", upgrades)?;
  }
  server.write("httpAllowHalfOpen", false)?;
  server.write("timeout", 0)?;
  server.write("maxHeadersCount", Value::new_null(ctx.clone()))?;
  server.write("maxRequestsPerSocket", 0)?;
  hide("_uniqueHeaders", outgoing::unique_of(options)?)
}

/// `insecureHTTPParser` and `httpValidation`, of a server or of a request.
pub(super) fn parser_options<'js>(ctx: &Ctx<'js>, of: &Object<'js>, options: &Object<'js>) -> Result<()> {
  let insecure: Value<'js> = options.read("insecureHTTPParser")?;
  if !insecure.is_undefined() {
    check::boolean(ctx, &insecure, "options.insecureHTTPParser")?;
    of.write("insecureHTTPParser", insecure.clone())?;
  }
  let how: Value<'js> = options.read("httpValidation")?;
  if how.is_undefined() {
    return Ok(());
  }
  let known = how.is_string() && matches!(text_of(&how)?.as_str(), "strict" | "relaxed" | "insecure");
  let name = "options.httpValidation";
  if !known {
    let reason = "must be one of: 'strict', 'relaxed', 'insecure'";
    return Err(check::invalid_value(ctx, "TypeError", name, &how, reason));
  }
  if !insecure.is_undefined() {
    let reason = "cannot be used together with options.insecureHTTPParser";
    return Err(check::invalid_value(ctx, "TypeError", name, &how, reason));
  }
  of.write("httpValidation", how)
}

const SERVER: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let (mut given, mut listener) = (call.arg(0), call.arg(1));
  let Some(server) = crate::node::net::args::made(&call, &http.server)? else {
    super::instance_warning(ctx, "Server")?;
    let class: Constructor<'_> = http.server.read("constructor")?;
    return class.construct((given, listener));
  };
  if given.is_function() {
    listener = std::mem::replace(&mut given, call.undefined()?);
  } else if !given.is_undefined() && !given.is_null() {
    check::object(ctx, &given, "options")?;
  }
  let options = spread(ctx, &given)?;
  configure(ctx, &server, &options)?;
  let under = Object::new(ctx.clone())?;
  under.write("allowHalfOpen", true)?;
  let delay: Value<'_> = options.read("noDelay")?;
  under.write(
    "noDelay",
    if delay.is_undefined() || delay.is_null() {
      flag(ctx, true)
    } else {
      delay
    },
  )?;
  for name in ["keepAlive", "keepAliveInitialDelay", "highWaterMark"] {
    under.set(name, options.get::<_, Value<'_>>(name)?)?;
  }
  let base: Value<'_> = http.net.read("Server")?;
  apply(&base, server.as_value(), &[under.into_value()])?;
  if check::truthy(&listener)? {
    invoke(&server, "on", &["request".into_js(ctx)?, listener])?;
  }
  invoke(&server, "on", &["connection".into_js(ctx)?, http.connected.clone()])?;
  invoke(&server, "on", &["listening".into_js(ctx)?, http.listens.clone()])?;
  Ok(server.into_value())
};

/// `socket.setEncoding`, which would have it read as text.
pub(super) const NO_ENCODING: Native = |call| {
  let message = "Changing the socket encoding is not allowed per RFC7230 Section 3.";
  Err(crate::node::coded(
    call.ctx(),
    "Error",
    "ERR_HTTP_SOCKET_ENCODING",
    message,
  ))
};

/// `connectionListener`, called on a server.
pub(super) const CONNECTED: Native = |call| {
  converse(call.ctx(), &this(&call)?, &call.arg(0).get()?, None)?;
  call.undefined()
};

/// Whether the connections of a server need nothing that [`HttpLink`] has not.
fn is_usual<'js>(http: &Http<'js>, server: &Object<'js>) -> Result<bool> {
  let ctx = server.ctx();
  let has = |name: &'static str| is(server, name);
  let count = |event: &str| -> Result<f64> {
    let count = invoke(server, "listenerCount", &[event.into_js(ctx)?])?;
    Ok(count.as_number().unwrap_or(0.0))
  };
  let class = |name: &str, usual: &Object<'js>| -> Result<bool> {
    Ok(server.get::<_, Value<'js>>(name)? == usual.read::<Value<'js>>("constructor")?)
  };
  #[allow(clippy::float_cmp)] // A count.
  let one = count("connection")? == 1.0;
  Ok(
    one
      && !has("timeout")?
      && !has("maxRequestsPerSocket")?
      && server.read::<Value<'js>>("maxConnections")?.is_undefined()
      && class("_IncomingMessage", &http.incoming)?
      && class("_ServerResponse", &http.response)?
      && has("requireHostHeader")?
      && !has("joinDuplicateHeaders")?
      && !has("strictContentLength")?
      && !has("rejectNonStandardBodyWrites")?
      && !has("maxHeadersCount")?
      && !has("insecureHTTPParser")?
      && !has("httpValidation")?
      && !has("_uniqueHeaders")?
      && !has("_optimizesEmpty")?
      && !has("httpAllowHalfOpen")?
      && !has("blockList")?
      && !has("pauseOnConnect")?
      && server.read::<Value<'js>>("highWaterMark")?.is_undefined()
      && count("timeout")? == 0.0,
  )
}

/// Forget how long a server had to close.
fn keep_open(server: &Object<'_>) -> Result<()> {
  if let Some(known) = server.read::<Value<'_>>("_closing")?.as_array() {
    clear(server.ctx(), "clearTimeout", known.get(0)?)?;
    invoke(
      server,
      "removeListener",
      &["close".into_js(server.ctx())?, known.get(2)?],
    )?;
    server.remove("_closing")?;
  }
  Ok(())
}

/// `server.on("listening")`
pub(super) const LISTENING: Native = |call| {
  let server = this(&call)?;
  if is(&server, "listening")? {
    keep_open(&server)?;
  }
  call.undefined()
};

/// `close([options][, callback])`, over the `close` of what the server extends.
pub(super) fn close<'js>(
  server: &Object<'js>,
  base: &Object<'js>,
  mut options: Value<'js>,
  mut callback: Value<'js>,
) -> Result<()> {
  let ctx = server.ctx();
  let mut limit = None;
  if is(server, "listening")? {
    // It listens again since it was last told to close, which was another time.
    keep_open(server)?;
  }
  if options.is_function() {
    callback = std::mem::replace(&mut options, Value::new_undefined(ctx.clone()));
  } else if let Some(options) = options.as_object() {
    let given: Value<'js> = options.read("timeout")?;
    if !given.is_undefined() {
      limit = Some(check::between(ctx, &given, "options.timeout", 1.0, LONGEST)?);
    }
  }
  invoke(server, "closeIdleConnections", &[])?;
  stop_checking(server)?;
  apply(&base.read("close")?, server.as_value(), &[callback])?;
  let Some(limit) = limit else { return Ok(()) };
  let until = time() + limit;
  let known: Value<'js> = server.read("_closing")?;
  let listener: Value<'js>;
  if let Some(known) = known.as_array() {
    // The earliest wins.
    if until >= known.get::<f64>(1)? {
      return Ok(());
    }
    clear(ctx, "clearTimeout", known.get(0)?)?;
    listener = known.get(2)?;
  } else {
    let closed = native(ctx, "", 0, &[server.clone().into_value()], |call| {
      let server: Object<'_> = call.held_as(0)?;
      if let Some(known) = server.read::<Value<'_>>("_closing")?.as_array() {
        clear(call.ctx(), "clearTimeout", known.get(0)?)?;
        server.remove("_closing")?;
      }
      call.undefined()
    })?;
    listener = closed.clone().into_value();
    once(server, "close", closed)?;
  }
  let late = native(ctx, "", 0, &[server.clone().into_value()], |call| {
    let server: Object<'_> = call.held_as(0)?;
    keep_open(&server)?;
    invoke(&server, "closeAllConnections", &[])
  })?;
  let set: Function<'js> = ctx.globals().read("setTimeout")?;
  let timer: Object<'js> = set.call((late, limit))?;
  invoke(&timer, "unref", &[])?;
  let kept = Array::new(ctx.clone())?;
  kept.set(0, timer)?;
  kept.set(1, until)?;
  kept.set(2, listener)?;
  server.prop("_closing", Property::from(kept).writable().configurable())
}

/// The methods `https.Server` has as well.
pub(super) const SHARED: &[(&str, i32, Native)] = &[
  ("closeAllConnections", 0, CLOSE_ALL),
  ("closeIdleConnections", 0, CLOSE_IDLE),
  ("setTimeout", 2, |call| {
    let server = this(&call)?;
    server.write("timeout", call.arg(0))?;
    if check::truthy(&call.arg(1))? {
      invoke(&server, "on", &["timeout".into_js(call.ctx())?, call.arg(1)])?;
    }
    Ok(call.this())
  }),
];

const METHODS: &[(&str, i32, Native)] = &[
  ("close", 2, |call| {
    let http = http(call.ctx())?;
    let base: Object<'_> = http.net.read::<Object<'_>>("Server")?.read("prototype")?;
    close(&this(&call)?, &base, call.arg(0), call.arg(1))?;
    Ok(call.this())
  }),
  ("_accept", 1, |call| {
    let ctx = call.ctx();
    let http = http(ctx)?;
    let server = this(&call)?;
    if !is_usual(&http, &server)? {
      let base: Object<'_> = http.net.read::<Object<'_>>("Server")?.read("prototype")?;
      return apply(&base.read("_accept")?, &call.this(), &[call.arg(0)]);
    }
    let open: f64 = server.read("_connections")?;
    server.write("_connections", open + 1.0)?;
    let handle: Object<'_> = call.arg(0).get()?;
    if is(&server, "noDelay")? {
      invoke(&handle, "setNoDelay", &[flag(ctx, true)])?;
    }
    if is(&server, "keepAlive")? {
      let delay: Value<'_> = server.read("keepAliveInitialDelay")?;
      let ms = number(ctx, delay.as_number().unwrap_or(0.0) * 1000.0);
      invoke(&handle, "setKeepAlive", &[flag(ctx, true), ms])?;
    }
    // Not a function that hears for a socket: `Talk` has it to itself.
    Ok(call.this())
  }),
];

/// A listener that is rejected ends the answer it was making.
const REJECTED: Native = |call| {
  let ctx = call.ctx();
  let server = this(&call)?;
  if !call.arg_ref(1).is_string() || text_of(&call.arg(1))? != "request" {
    let base = http(ctx)?
      .net
      .read::<Object<'_>>("Server")?
      .read::<Object<'_>>("prototype")?;
    let symbol = rquickjs::Symbol::new_global(ctx.clone(), "nodejs.rejection")?;
    return apply(&base.get(symbol)?, server.as_value(), &call.args(0));
  }
  let response: Object<'_> = call.arg(3).get()?;
  if is(&response, "headersSent")? || is(&response, "writableEnded")? {
    return invoke(&response, "destroy", &[]);
  }
  // What was set was meant for another answer.
  let names: Vec<Value<'_>> = invoke(&response, "getHeaderNames", &[])?.get()?;
  for name in names {
    invoke(&response, "removeHeader", &[name])?;
  }
  response.write("statusCode", 500)?;
  invoke(&response, "end", &["Internal Server Error".into_js(ctx)?])
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, http: &Http<'js>) -> Result<Function<'js>> {
  let prototype = &http.server;
  methods(prototype, true, METHODS)?;
  methods(prototype, true, SHARED)?;
  let rejection = rquickjs::Symbol::new_global(ctx.clone(), "nodejs.rejection")?;
  let rejected = native(ctx, "", 2, &[], REJECTED)?;
  prototype.prop(rejection, Property::from(rejected).writable().configurable())?;
  let server = crate::utils::native::class(ctx, "Server", 2, prototype, &[], SERVER)?;
  server.set_prototype(Some(&http.net.read::<Object<'js>>("Server")?))?;
  Ok(server)
}
