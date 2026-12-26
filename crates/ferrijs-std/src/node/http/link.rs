//! A server's connection, from the bytes of a request to those of its answer.
//!
//! For an ordinary request the only script that runs is the handler: reading,
//! keeping the connection alive, timing it out and writing are done here. What
//! is not ordinary (an upgrade, a tunnel, `Expect`, HTTP/1.0, a head that is
//! wrong) is left unread, and the connection goes with it to
//! [`Conversation`](super::server::Conversation), which knows about all of them.

use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use rquickjs::class::{Trace, Tracer};
use rquickjs::object::Property;
use rquickjs::{Array, Class, Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};
use tokio::io::ReadBuf;
use tokio::time::Instant;

use super::outgoing::{self, Message};
use super::server::{self, Conversation};
use super::wire::{self, Fault, Flow, Head, Place, Reading, Sink, latin1, with_content};
use super::{Http, http, incoming};
use crate::buffer::Buffer;
use crate::node::net::args::{emit, invoke};
use crate::node::net::{Handle, Order, Orders, Shared, hears, let_go, relay};
use crate::node::streams::{K, streams, writes_nothing};
use crate::node::{check, system_error};
use crate::uncaught::tick;
use crate::utils::instance::instance;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, getter, methods, native};
use crate::utils::raw::Ref;

/// As much as is read at once, and as much as is kept of what a client sends
/// ahead of an answer.
const CHUNK: usize = 64 * 1024;
/// How much is read where most requests are no longer than this.
const SMALL: usize = 4 * 1024;

/// The connection as its messages hold it, in the place of a socket: as much of
/// one as they use. The socket itself is made for whoever asks for it.
#[derive(JsLifetime)]
#[rquickjs::class]
pub struct HttpLink<'js> {
  shared: Rc<Shared>,
  handle: Class<'js, Handle<'js>>,
  server: Object<'js>,
  real: RefCell<Option<Object<'js>>>,
  /// What hears for that socket, once there is one.
  hears: RefCell<Option<Function<'js>>>,
  /// The request being answered, and its answer.
  exchange: RefCell<Option<Exchange<'js>>>,
  /// The listeners that socket has for as long as this has the connection.
  own: RefCell<Vec<Value<'js>>>,
  /// Who has it after this, once a script uses the socket for more than to ask
  /// what it is.
  next: RefCell<Option<Class<'js, Conversation<'js>>>>,
  /// Whether the answer in progress is all written.
  done: Cell<bool>,
  /// Whether the connection outlives it.
  keep: Cell<bool>,
  idle: Cell<bool>,
  /// Whether anything has come.
  has_begun: Cell<bool>,
  /// Whether nobody listened when the answer in progress ended.
  unheard: Cell<bool>,
  /// Whether nothing more comes of the connection.
  over: Cell<bool>,
  /// How much waits to be written.
  pending: Cell<usize>,
  /// `keepAliveTimeout`, which a head announces.
  idles: f64,
}

impl<'js> Trace<'js> for HttpLink<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    self.handle.trace(tracer);
    self.server.trace(tracer);
    if let Some(real) = &*self.real.borrow() {
      real.trace(tracer);
    }
    if let Some(hears) = &*self.hears.borrow() {
      hears.trace(tracer);
    }
    for listener in self.own.borrow().iter() {
      listener.trace(tracer);
    }
    if let Some(next) = &*self.next.borrow() {
      next.trace(tracer);
    }
    if let Some(exchange) = &*self.exchange.borrow() {
      exchange.request.trace(tracer);
      exchange.response.trace(tracer);
    }
  }
}

impl HttpLink<'_> {
  fn finish(&self, keep: bool) {
    self.keep.set(keep);
    self.done.set(true);
    self.shared.changed.notify_waiters();
  }

  pub(super) fn is_closed(&self) -> bool {
    self.shared.closed.get()
  }

  pub(super) fn is_idle(&self) -> bool {
    self.idle.get() || !self.has_begun.get()
  }

  pub(super) fn idles(&self) -> f64 {
    self.idles
  }

  /// Let the connection be read on, or not.
  pub(super) fn read(&self, on: bool) -> Result<()> {
    self.shared.reading.set(on);
    if on {
      self.shared.changed.notify_waiters();
    }
    Ok(())
  }

  pub(super) fn destroy(&self) -> Result<()> {
    let real = self.real.borrow().clone();
    if let Some(real) = real {
      invoke(&real, "destroy", &[]).map(drop)
    } else {
      self.handle.borrow().close();
      Ok(())
    }
  }
}

fn link_of<'js>(value: &Value<'js>) -> Option<Class<'js, HttpLink<'js>>> {
  instance(value)
}

/// What a script is given for `value`, which a message has for its socket.
pub(super) fn real_socket<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Value<'js>> {
  match link_of(&value) {
    Some(link) => Ok(real(ctx, &link)?.into_value()),
    None => Ok(value),
  }
}

fn real<'js>(ctx: &Ctx<'js>, link: &Class<'js, HttpLink<'js>>) -> Result<Object<'js>> {
  let known = link.borrow().real.borrow().clone();
  if let Some(real) = known {
    return Ok(real);
  }
  let (server, handle, over) = {
    let link = link.borrow();
    (link.server.clone(), link.handle.clone(), link.over.get())
  };
  let options = Object::new(ctx.clone())?;
  options.write("handle", handle)?;
  options.write("allowHalfOpen", true)?;
  // What it would read is read here.
  options.write("manualStart", true)?;
  let socket: Object<'js> = invoke(&server, "_socket", &[options.into_value()])?.get()?;
  let hearing = hears(ctx, &socket)?;
  {
    let link = link.borrow();
    link.real.replace(Some(socket.clone()));
    link.hears.replace(Some(hearing));
  }
  if over {
    invoke(&socket, "destroy", &[])?;
    return Ok(socket);
  }
  socket.write("server", server.clone())?;
  socket.write("_server", server)?;
  let deaf = Property::from(http(ctx)?.no_encoding.clone()).writable().configurable();
  socket.prop("setEncoding", deaf)?;
  let held = [link.clone().into_value(), socket.clone().into_value()];
  let quiet = native(ctx, "", 1, &[], |call| call.undefined())?;
  let late = native(ctx, "socketOnTimeout", 0, &held, |call| {
    let ctx = call.ctx();
    let link: Class<'_, HttpLink<'_>> = call.held_as(0)?;
    let exchange = link.borrow().exchange.borrow().clone();
    let server = link.borrow().server.clone();
    let mut heard = false;
    if let Some(exchange) = exchange {
      for message in [&exchange.request, &exchange.response] {
        heard |= server::tell_late(ctx, message, &call.held(1))?;
      }
    }
    heard |= server::tell_late(ctx, &server, &call.held(1))?;
    if !heard {
      invoke(&call.held_as(1)?, "destroy", &[])?;
    }
    call.undefined()
  })?;
  for (event, listener) in [("error", quiet.into_value()), ("timeout", late.into_value())] {
    invoke(&socket, "on", &[event.into_js(ctx)?, listener.clone()])?;
    link.borrow().own.borrow_mut().push(listener);
  }
  socket.prop("_link", Property::from(link.clone()).configurable())?;
  socket.set_prototype(Some(&http(ctx)?.linked))?;
  Ok(socket)
}

/// Let a [`Conversation`] have the connection from here on, and the request in
/// progress with it. [`Talk`] finds out when it has its turn.
fn take_over<'js>(ctx: &Ctx<'js>, link: &Class<'js, HttpLink<'js>>) -> Result<()> {
  if link.borrow().over.get() || link.borrow().next.borrow().is_some() {
    return Ok(());
  }
  let socket = real(ctx, link)?;
  let http = http(ctx)?;
  socket.set_prototype(Some(&http.plain_socket))?;
  let (server, own, exchange, done) = {
    let link = link.borrow();
    let exchange = link.exchange.take();
    (link.server.clone(), link.own.take(), exchange, link.done.get())
  };
  for (event, listener) in ["error", "timeout"].into_iter().zip(own) {
    invoke(&socket, "removeListener", &[event.into_js(ctx)?, listener])?;
  }
  server::connections(&server)?.borrow().remove(link.as_value());
  let begun = exchange
    .filter(|_| !done)
    .map(|Exchange { request, response }| (request, response));
  let next = server::converse(ctx, &server, &socket, begun)?;
  let link = link.borrow();
  link.next.replace(Some(next));
  link.shared.changed.notify_waiters();
  Ok(())
}

/// The link of a socket that a script was given, by the socket.
fn link_under<'js>(socket: &Value<'js>) -> Result<Option<Class<'js, HttpLink<'js>>>> {
  match socket.as_object() {
    Some(socket) => Ok(instance(&socket.read("_link")?)),
    None => Ok(None),
  }
}

/// What a script does with a socket that takes more than a link: the method it
/// calls is the socket's own, once the connection is a conversation's.
fn linked<'js>(ctx: &Ctx<'js>, plain: &Object<'js>) -> Result<Object<'js>> {
  const THROUGH: Native = |call| {
    // To hear that it is closed, or late, takes nothing that a link has not.
    let quiet = call.held_ref(1).is_true()
      && match call.arg(0).as_string() {
        Some(event) => matches!(event.to_string()?.as_str(), "close" | "error" | "finish" | "timeout"),
        None => false,
      };
    if !quiet && let Some(link) = link_under(&call.this())? {
      take_over(call.ctx(), &link)?;
    }
    Ok(call.give(call.pass_on(call.held_ref(0), call.this_ref(), 0)?))
  };
  let linked = Object::new_proto(ctx.clone(), Some(plain))?;
  for (name, listens) in [
    ("on", true),
    ("addListener", true),
    ("once", true),
    ("prependListener", true),
    ("prependOnceListener", true),
    ("cork", false),
    ("pause", false),
    ("resume", false),
    ("pipe", false),
    ("read", false),
    ("unshift", false),
  ] {
    let held = [plain.get(name)?, Value::new_bool(ctx.clone(), listens)];
    let through = native(ctx, name, 0, &held, THROUGH)?;
    linked.prop(name, Property::from(through).writable().configurable())?;
  }
  let emit = native(ctx, "emit", 1, &[plain.read("emit")?], |call| {
    // An error that a script makes up is dealt with as one of the connection's.
    let failed = match call.arg(0).as_string() {
      Some(event) => event.to_string()? == "error",
      None => false,
    };
    if failed && let Some(link) = link_under(&call.this())? {
      take_over(call.ctx(), &link)?;
    }
    Ok(call.give(call.pass_on(call.held_ref(0), call.this_ref(), 0)?))
  })?;
  linked.prop("emit", Property::from(emit).writable().configurable())?;
  getter(&linked, false, "parser", |call| {
    if let Some(link) = link_under(&call.this())? {
      take_over(call.ctx(), &link)?;
      return call.this().get::<Object<'_>>()?.read("parser");
    }
    call.undefined()
  })?;
  Ok(linked)
}

/// The socket of a link, where one was made.
fn known_of<'js>(value: &Value<'js>) -> Option<Object<'js>> {
  link_of(value).and_then(|link| link.borrow().real.borrow().clone())
}

/// The socket's own `method`, where there is a socket: not what a script calls,
/// which takes the connection over.
fn pass_on<'js>(call: &Call<'_, 'js>, method: &str) -> Result<Value<'js>> {
  match known_of(&call.this()) {
    Some(real) => {
      let own: Value<'js> = http(call.ctx())?.plain_socket.get(method)?;
      crate::utils::native::apply(&own, real.as_value(), &[])
    },
    None => call.undefined(),
  }
}

const LINK: &[(&str, i32, Native)] = &[
  // There is nothing to hold back unless a script has the socket.
  ("cork", 0, |call| pass_on(&call, "cork")),
  ("uncork", 0, |call| pass_on(&call, "uncork")),
  ("destroy", 1, |call| {
    if let Some(link) = link_of(&call.this()) {
      let known = link.borrow().real.borrow().clone();
      if let Some(real) = known {
        invoke(&real, "destroy", &[call.arg(0)])?
      } else {
        link.borrow().destroy()?;
        call.undefined()?
      };
    }
    Ok(call.this())
  }),
  ("setTimeout", 2, |call| {
    let socket: Object<'_> = real_socket(call.ctx(), call.this())?.get()?;
    invoke(&socket, "setTimeout", &call.args(0))
  }),
];

const LINK_READS: &[(&str, Native)] = &[
  ("destroyed", |call| {
    call.answer(link_of(&call.this()).is_none_or(|link| link.borrow().is_closed()))
  }),
  ("writable", |call| {
    call.answer(link_of(&call.this()).is_some_and(|link| !link.borrow().is_closed()))
  }),
  ("readable", |call| {
    call.answer(link_of(&call.this()).is_some_and(|link| !link.borrow().is_closed()))
  }),
  ("writableLength", |call| {
    #[allow(clippy::cast_precision_loss)] // The length of something in memory.
    let pending = link_of(&call.this()).map_or(0.0, |link| link.borrow().pending.get() as f64);
    call.answer(pending)
  }),
  ("writableCorked", |call| match known_of(&call.this()) {
    Some(real) => real.read("writableCorked"),
    None => call.answer(0),
  }),
  ("writableHighWaterMark", |call| call.answer(65536)),
  ("readableHighWaterMark", |call| call.answer(65536)),
  ("_server", |call| match link_of(&call.this()) {
    Some(link) => Ok(link.borrow().server.clone().into_value()),
    None => call.undefined(),
  }),
];

/// The prototypes of links, and of sockets that have one under them.
pub(super) fn define<'js>(ctx: &Ctx<'js>, plain: &Object<'js>) -> Result<[Object<'js>; 2]> {
  let prototype = Object::new(ctx.clone())?;
  methods(&prototype, false, LINK)?;
  for (name, read) in LINK_READS {
    getter(&prototype, false, name, *read)?;
  }
  Ok([prototype, linked(ctx, plain)?])
}

/// Send some of an answer. Answers whether there is room for more.
pub(super) fn write<'js>(
  m: &Message<'_, 'js>,
  link: &Class<'js, HttpLink<'js>>,
  mut bytes: Vec<u8>,
  callback: Value<'js>,
) -> Result<bool> {
  let null = Value::new_null(m.ctx.clone());
  // Whoever has the socket may hold it back, or have put a `write` of their own
  // in the place of its.
  if let Some(real) = known_of(link.as_value())
    && !writes_nothing(m.ctx, &real)?
  {
    let sent = invoke(&real, "write", &[Buffer(bytes).into_js(m.ctx)?, null, callback])?;
    return check::truthy(&sent);
  }
  let (sent, handle) = {
    let link = link.borrow();
    (link.shared.try_write(&bytes).0, link.handle.clone())
  };
  if sent == bytes.len() {
    outgoing::later(m.ctx, &callback, &null)?;
    return Ok(true);
  }
  let left = bytes.split_off(sent);
  let count = left.len();
  let pending = link.borrow().pending.get() + count;
  link.borrow().pending.set(pending);
  #[allow(clippy::cast_precision_loss)] // The length of something in memory.
  let count = Value::new_number(m.ctx.clone(), count as f64);
  let held = [
    link.clone().into_value(),
    m.object.clone().into_value(),
    callback,
    count,
  ];
  let done = native(m.ctx, "", 1, &held, |call| {
    let link: Class<'_, HttpLink<'_>> = call.held_as(0)?;
    let count: usize = call.held_as(3)?;
    link.borrow().pending.update(|pending| pending.saturating_sub(count));
    let callback = call.held(2);
    if callback.is_function() {
      crate::utils::native::apply(&callback, &call.undefined()?, &[call.arg(0)])?;
    }
    let http = http(call.ctx())?;
    outgoing::drained(&Message {
      ctx: call.ctx(),
      http: &http,
      object: &call.held_as(1)?,
    })?;
    call.undefined()
  })?;
  handle.borrow().send(left, done);
  Ok(pending < CHUNK)
}

/// The last answer of a connection is all written: whoever has the socket finds it
/// ended by the time they hear of that.
pub(super) fn end_socket(m: &Message<'_, '_>) -> Result<()> {
  let n = &m.http.n;
  if let Some(real) = known_of(&m.get(&n.socket)?)
    && m.is(&n.last)?
  {
    invoke(&real, "destroySoon", &[])?;
  }
  Ok(())
}

/// An answer is all written: the connection moves on, where it is held here.
pub(super) fn settle(m: &Message<'_, '_>) -> Result<()> {
  let n = &m.http.n;
  let Some(link) = link_of(&m.get(&n.socket)?) else {
    return Ok(());
  };
  let request: Value<'_> = m.get(&n.req)?;
  if let Some(request) = request.as_object()
    && check::truthy(&request.get(n.started.atom())?)?
    && incoming::is_unread(m.http, request)?
  {
    incoming::dump(m.http, request)?;
  }
  if m.is_heard()? {
    tick(
      m.ctx,
      |ctx, args| outgoing::close(ctx, &args[0].to_value(ctx).get()?),
      &[Ref::of(m.object.as_value())],
    )?;
  } else {
    // There may be somebody yet, before the script that ended it is done.
    link.borrow().unheard.set(true);
  }
  let keep = !m.is(&n.last)?;
  link.borrow().finish(keep);
  Ok(())
}

/// `response.end(content)`, where that is the whole of an ordinary answer: the
/// head and the content go in one write. `false` for anything else, of which
/// nothing has been done.
pub(super) fn answer<'js>(m: &Message<'_, 'js>, content: &Value<'js>) -> Result<bool> {
  let n = &m.http.n;
  let empty = content.is_undefined() || content.is_null();
  if !empty && !content.is_string() && Ref::of(content).bytes().is_none() {
    return Ok(false);
  }
  let Some(link) = link_of(&m.get(&n.socket)?) else {
    return Ok(false);
  };
  let usual = m.get(&n.header)?.is_null()
    && m.get(&n.write_head)? == m.http.write_head
    && m.get(&n.content_length)?.is_null()
    && m.get(&n.reason)?.is_undefined()
    && !m.is(&n.trailer)?
    && !m.is(&n.strict)?
    && !m.is(&n.destroyed)?
    && !m.is(&n.finished)?
    && !m.is(&n.no_connection)?
    && !m.is(&n.no_length)?
    && !m.is(&n.last)?
    && m.is(&n.by_default)?
    && m.number(&n.corked)? == 0.0
    && !link.borrow().is_closed()
    && match known_of(link.as_value()) {
      Some(real) => writes_nothing(m.ctx, &real)?,
      None => true,
    };
  if !usual
    || (m.is_heard()?
      && m
        .object
        .read::<Object<'js>>("_events")?
        .contains_key("sendingHeaders")?)
  {
    return Ok(false);
  }
  let status = m.get(&n.status)?;
  let Some((status, reason)) = status
    .as_int()
    .filter(|status| *status >= 200)
    .and_then(|status| Some((status, wire::reason(status)?)))
  else {
    return Ok(false);
  };
  let has_body = m.is(&n.has_body)?;
  let bodiless = !has_body || matches!(status, 204 | 304);
  if bodiless && !empty && m.is(&n.rejects)? {
    return Ok(false);
  }
  let (send_date, keep) = (m.is(&n.send_date)?, m.is(&n.keep_alive)?);
  let fields = outgoing::fields_of(m)?;
  let idles = link.borrow().idles;
  let compose = |content: &[u8]| -> Result<Option<Vec<u8>>> {
    use std::fmt::Write as _;

    let mut head = String::with_capacity(256);
    let _ = write!(head, "HTTP/1.1 {status} {reason}\r\n");
    let said = match &fields {
      Some(fields) => fields.borrow().plain(&mut head, content.len())?,
      None => Some(wire::Plain::default()),
    };
    let Some(said) = said else { return Ok(None) };
    if !said.date && send_date {
      wire::with_date(|now| {
        let _ = write!(head, "Date: {now}\r\n");
      });
    }
    if keep {
      head.push_str("Connection: keep-alive\r\n");
      if idles != 0.0 {
        let _ = write!(head, "Keep-Alive: timeout={}\r\n", (idles / 1000.0).floor());
      }
    } else {
      head.push_str("Connection: close\r\n");
    }
    if !bodiless && !said.length {
      let _ = write!(head, "Content-Length: {}\r\n", content.len());
    }
    head.push_str("\r\n");
    let body = if bodiless { &[][..] } else { content };
    let mut bytes = Vec::with_capacity(head.len() + body.len());
    if head.is_ascii() {
      bytes.extend_from_slice(head.as_bytes());
    } else {
      // Every character was checked to be one byte.
      bytes.extend(head.chars().map(|c| u8::try_from(c).unwrap_or(b'?')));
    }
    bytes.extend_from_slice(body);
    Ok(Some(bytes))
  };
  let bytes = if empty {
    compose(&[])?
  } else {
    with_content(m.ctx, content, compose)??
  };
  let Some(bytes) = bytes else { return Ok(false) };
  m.set(&n.header, true)?;
  m.set(&n.header_sent, true)?;
  m.set(&n.finished, true)?;
  if !keep {
    m.set(&n.last, true)?;
  }
  if !m.is_heard()? {
    let sent = link.borrow().shared.try_write(&bytes).0;
    if sent == bytes.len() {
      m.set(&n.done, true)?;
      settle(m)?;
      return Ok(true);
    }
    let left = bytes[sent..].to_vec();
    let done = outgoing::finisher(m)?;
    write(m, &link, left, done)?;
    return Ok(true);
  }
  let done = outgoing::finisher(m)?;
  write(m, &link, bytes, done)?;
  Ok(true)
}

/// A request whose head nothing has been made of yet.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct HttpMessage {
  #[qjs(skip_trace)]
  text: Vec<u8>,
  #[qjs(skip_trace)]
  fields: Vec<Place>,
}

impl HttpMessage {
  pub(super) fn headers<'js>(&self, ctx: &Ctx<'js>, join: bool) -> Result<Object<'js>> {
    wire::gather_fields(ctx, &self.text, &self.fields, join)
  }

  pub(super) fn raw_headers<'js>(&self, ctx: &Ctx<'js>) -> Result<Array<'js>> {
    wire::raw_fields(ctx, &self.text, &self.fields)
  }
}

pub(in crate::node) struct Talk<'js> {
  ctx: Ctx<'js>,
  http: Rc<Http<'js>>,
  server: Object<'js>,
  link: Class<'js, HttpLink<'js>>,
  idles: Duration,
  heads: Duration,
  requests: Duration,
  reading: Reading,
}

/// The request being answered.
#[derive(Clone, JsLifetime)]
struct Exchange<'js> {
  request: Object<'js>,
  response: Object<'js>,
}

struct Requests<'a, 'js> {
  ctx: &'a Ctx<'js>,
  http: &'a Rc<Http<'js>>,
  server: &'a Object<'js>,
  link: &'a Class<'js, HttpLink<'js>>,
  current: &'a mut Option<Exchange<'js>>,
}

impl Requests<'_, '_> {
  fn report(&self, told: Result<()>) {
    if let Err(error) = told {
      crate::uncaught::report_error(self.ctx, &error);
    }
    crate::uncaught::drain(self.ctx);
  }
}

impl Sink for Requests<'_, '_> {
  fn head(&mut self, head: Head<'_>) -> Result<Flow> {
    if head.upgrade || head.minor == 0 || head.expect.is_some() || !head.host {
      return Ok(Flow::Refuse);
    }
    let (ctx, n) = (self.ctx, &self.http.n);
    let link = self.link.as_value();
    let request = Class::instance_proto(
      HttpMessage {
        text: head.text.to_vec(),
        fields: head.fields,
      },
      self.http.incoming.clone(),
    )?
    .into_inner();
    request.set(n.socket.atom(), link.clone())?;
    request.set(n.method.atom(), head.method)?;
    request.set(n.url.atom(), latin1(ctx, head.url)?)?;
    if head.whole {
      request.set(n.complete.atom(), true)?;
    }
    let response = Object::new_proto(ctx.clone(), Some(&self.http.response))?;
    response.set(n.socket.atom(), link.clone())?;
    response.set(n.req.atom(), request.clone())?;
    if head.method == "HEAD" {
      response.set(n.has_body.atom(), false)?;
    }
    if !head.keep_alive {
      response.set(n.keep_alive.atom(), false)?;
    }
    let exchange = Exchange { request, response };
    {
      let link = self.link.borrow();
      link.done.set(false);
      link.idle.set(false);
      link.exchange.replace(Some(exchange.clone()));
    }
    *self.current = Some(exchange.clone());

    let streams = streams(ctx)?;
    let k = K { ctx, s: &streams };
    let args = [Ref::of(&exchange.request), Ref::of(&exchange.response)];
    let heard = k.emit(Ref::of(self.server.as_value()), &n.request, &args).map(drop);
    self.report(heard);
    // One at a time: what follows waits for this to be answered.
    Ok(if head.whole { Flow::Stop } else { Flow::Go })
  }

  fn body(&mut self, bytes: &[u8]) -> Result<()> {
    // Of a request answered without it, there is nobody to hear the rest.
    if let Some(exchange) = &self.current {
      self.report(incoming::take(self.http, &exchange.request, bytes));
    }
    Ok(())
  }

  fn end(&mut self, trailers: &[(&[u8], &[u8])]) -> Result<Flow> {
    if let Some(exchange) = &self.current {
      self.report(incoming::finish(self.http, &exchange.request, trailers));
    }
    Ok(Flow::Stop)
  }
}

/// What a connection waits for.
enum Next<'js> {
  Closed,
  Answered,
  Order(Order<'js>),
  Read(std::io::Result<usize>),
  Late,
}

impl<'js> Talk<'js> {
  pub(in crate::node) fn open(
    ctx: &Ctx<'js>,
    server: &Object<'js>,
    handle: Class<'js, Handle<'js>>,
    shared: &Rc<Shared>,
  ) -> Result<Self> {
    let http = http(ctx)?;
    let millis = |name: &str| -> Result<Duration> {
      let millis = server.get::<_, Value<'js>>(name)?.as_number().unwrap_or(0.0);
      Ok(Duration::try_from_secs_f64(millis / 1000.0).unwrap_or(Duration::ZERO))
    };
    let (idles, buffer) = (millis("keepAliveTimeout")?, millis("keepAliveTimeoutBuffer")?);
    let link = Class::instance_proto(
      HttpLink {
        shared: Rc::clone(shared),
        handle,
        server: server.clone(),
        real: RefCell::default(),
        hears: RefCell::default(),
        exchange: RefCell::default(),
        own: RefCell::default(),
        next: RefCell::default(),
        done: Cell::new(false),
        keep: Cell::new(true),
        idle: Cell::new(false),
        has_begun: Cell::new(false),
        unheard: Cell::new(false),
        over: Cell::new(false),
        pending: Cell::new(0),
        idles: idles.as_secs_f64() * 1000.0,
      },
      http.link.clone(),
    )?;
    server::connections(server)?.borrow().add(link.as_value());
    Ok(Self {
      ctx: ctx.clone(),
      link,
      // Later than it said, so that a request on its way then is still heard.
      idles: if idles.is_zero() { idles } else { idles + buffer },
      heads: millis("headersTimeout")?,
      requests: millis("requestTimeout")?,
      reading: Reading::new(true, server::max_header(server)?),
      server: server.clone(),
      http,
    })
  }

  fn report(&self, told: Result<()>) {
    if let Err(error) = told {
      crate::uncaught::report_error(&self.ctx, &error);
    }
    crate::uncaught::drain(&self.ctx);
  }

  fn is_done(&self) -> bool {
    self.link.borrow().done.get()
  }

  pub(in crate::node) async fn go_on(mut self, shared: Rc<Shared>, mut orders: Orders<'js>) {
    shared.reading.set(true);
    let mut current: Option<Exchange<'js>> = None;
    // What has been read, from `at` on not yet taken apart.
    let mut bytes: Vec<u8> = Vec::new();
    let mut at = 0;
    // Whether the last read had more to give than there was room.
    let mut is_full = false;
    let mut since = Instant::now();
    let clock = tokio::time::sleep_until(since + self.heads.max(Duration::from_secs(1)));
    tokio::pin!(clock);
    loop {
      if self.is_taken() {
        return Box::pin(self.hand_over(shared, orders, bytes.split_off(at))).await;
      }
      // An answer that is out makes way for the next request.
      if current.is_some() && self.is_done() {
        let Some(exchange) = current.take() else { break };
        if self.link.borrow().unheard.replace(false) {
          self.report(self.settle_late(&exchange));
          if self.is_taken() {
            continue;
          }
        }
        self.link.borrow().exchange.replace(None);
        let request = &exchange.request;
        if self.reading.is_within() {
          self.report(incoming::dump(&self.http, request));
        }
        let signal: Result<Value<'js>> = request.read("_abortController");
        if signal.is_ok_and(|signal| signal.is_object()) {
          self.report(incoming::drop_signal(request));
        }
        let listening = self
          .server
          .read::<Value<'js>>("_handle")
          .is_ok_and(|handle| handle.is_object());
        if !self.link.borrow().keep.get() || !listening {
          let _ = shared.stream(crate::node::net::Stream::poll_shutdown).await;
          break;
        }
        since = Instant::now();
        // Unless the next has begun already.
        self.link.borrow().idle.set(at == bytes.len());
        is_full = false;
        if bytes.is_empty() && bytes.capacity() > SMALL {
          bytes = Vec::new();
        }
        // Whatever held the reading back is over with.
        shared.reading.set(true);
      }
      if at < bytes.len() && (current.is_none() || self.reading.is_within()) {
        let mut sink = Requests {
          ctx: &self.ctx,
          http: &self.http,
          server: &self.server,
          link: &self.link,
          current: &mut current,
        };
        match self.reading.read(&bytes[at..], &mut sink) {
          Ok(Ok((_, Flow::Refuse))) => {
            return Box::pin(self.hand_over(shared, orders, bytes.split_off(at))).await;
          },
          Ok(Ok((read, flow))) => {
            at += read;
            if at == bytes.len() {
              bytes.clear();
              at = 0;
            }
            if read > 0 || flow == Flow::Stop {
              continue;
            }
          },
          // The conversation finds the same wrong with it, and has the words.
          Ok(Err(_)) if !self.reading.is_within() => {
            return Box::pin(self.hand_over(shared, orders, bytes.split_off(at))).await;
          },
          Ok(Err(fault)) => {
            self.fault(fault, current.take());
            break;
          },
          Err(error) => {
            self.report(Err(error));
            break;
          },
        }
      }

      // More is asked before that was answered, and Node's handlers hear of it
      // at once.
      if current.is_some()
        && !self.is_done()
        && !self.reading.is_within()
        && bytes[at..].iter().any(|byte| !matches!(byte, b'\r' | b'\n'))
      {
        return Box::pin(self.hand_over(shared, orders, bytes.split_off(at))).await;
      }

      let waiting = current.is_some();
      let limit = if waiting {
        self.reading.is_within().then_some(self.requests)
      } else if self.link.borrow().idle.get() && at == bytes.len() {
        Some(self.idles)
      } else {
        // A head is part of its request, and has to keep to both.
        let limits = [self.heads, self.requests];
        limits.into_iter().filter(|limit| !limit.is_zero()).min()
      }
      .filter(|limit| !limit.is_zero());
      if at > 0 {
        bytes.drain(..at);
        at = 0;
      }
      let next = {
        let shared = &shared;
        let queue = &mut orders.queue;
        let changed = shared.until(|shared| shared.closed.get() || self.is_taken() || (waiting && self.is_done()));
        tokio::pin!(changed);
        poll_fn(|cx| {
          if changed.as_mut().poll(cx).is_ready() {
            return Poll::Ready(if shared.closed.get() {
              Next::Closed
            } else {
              Next::Answered
            });
          }
          if let Poll::Ready(Some(order)) = queue.poll_recv(cx) {
            return Poll::Ready(Next::Order(order));
          }
          if shared.reading.get() && bytes.len() < CHUNK {
            let old = bytes.len();
            bytes.reserve(if old == 0 && !is_full { SMALL } else { CHUNK - old });
            let mut into = ReadBuf::uninit(bytes.spare_capacity_mut());
            let read = match &mut *shared.stream.borrow_mut() {
              Some(stream) => stream.poll_read(cx, &mut into),
              None => Poll::Pending,
            };
            let count = into.filled().len();
            if let Poll::Ready(read) = read {
              // SAFETY: `ReadBuf` answers for the first `count` being written.
              #[allow(unsafe_code)]
              unsafe {
                bytes.set_len(old + count);
              }
              // There is more of a large body than a small request has room for.
              is_full = bytes.len() == bytes.capacity();
              return Poll::Ready(Next::Read(read.map(|()| count)));
            }
          }
          // One clock for the connection, moved only when it goes off.
          if let Some(limit) = limit {
            while clock.as_mut().poll(cx).is_ready() {
              let due = since + limit;
              if Instant::now() >= due {
                return Poll::Ready(Next::Late);
              }
              clock.as_mut().reset(due);
            }
            if clock.deadline() > since + limit {
              clock.as_mut().reset(since + limit);
              if clock.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Next::Late);
              }
            }
          }
          Poll::Pending
        })
        .await
      };
      match next {
        Next::Answered => {},
        Next::Closed => {
          self.lost(current.take(), None);
          break;
        },
        Next::Order(order) => {
          if !self.carry_out(&shared, order).await {
            break;
          }
        },
        Next::Read(Ok(0)) => {
          // Node takes a client that has finished sending for one that left.
          let short = self.reading.is_within() || !bytes.is_empty();
          if short && current.is_none() {
            return Box::pin(self.hand_over(shared, orders, bytes)).await;
          }
          self.lost(current.take(), None);
          break;
        },
        Next::Read(Ok(_)) => {
          shared.tried(&self.ctx);
          self.link.borrow().has_begun.set(true);
          if self.link.borrow().idle.get() && !waiting {
            // The head's own clock starts with its first byte.
            self.link.borrow().idle.set(false);
            since = Instant::now();
          }
        },
        Next::Read(Err(error)) => {
          let error = system_error::call(&self.ctx, &error, "read").ok();
          self.lost(current.take(), error);
          break;
        },
        Next::Late if self.link.borrow().idle.get() => break,
        Next::Late => {
          let begun = self.link.borrow().exchange.borrow().clone();
          self.report(self.refuse(begun.as_ref(), server::late(&self.ctx)));
          break;
        },
      }
    }
    shared.close();
    self.report(self.over());
    let_go(&shared, &mut orders);
  }

  /// The connection is over: nobody is to find it among the server's.
  fn over(&self) -> Result<()> {
    self.link.borrow().over.set(true);
    server::connections(&self.server)?.borrow().remove(self.link.as_value());
    let real = self.link.borrow().real.borrow().clone();
    if let Some(real) = real {
      return invoke(&real, "destroy", &[]).map(drop);
    }
    let open: f64 = self.server.read("_connections")?;
    self.server.write("_connections", open - 1.0)?;
    invoke(&self.server, "_emitCloseIfDrained", &[]).map(drop)
  }

  /// An answer that nobody listened to as it ended is over. Whoever has come since
  /// hears of it as if they had been there.
  fn settle_late(&self, exchange: &Exchange<'js>) -> Result<()> {
    let m = Message {
      ctx: &self.ctx,
      http: &self.http,
      object: &exchange.response,
    };
    let n = &self.http.n;
    let request = &exchange.request;
    if check::truthy(&request.get(n.started.atom())?)? && incoming::is_unread(&self.http, request)? {
      incoming::dump(&self.http, request)?;
    }
    m.emit(&n.on_finish)?;
    outgoing::close(&self.ctx, &exchange.response)
  }

  fn is_taken(&self) -> bool {
    self.link.borrow().next.borrow().is_some()
  }

  /// Let a [`Conversation`] go on with the connection from where this is in it.
  async fn hand_over(self, shared: Rc<Shared>, orders: Orders<'js>, unread: Vec<u8>) {
    let taken = take_over(&self.ctx, &self.link);
    let (next, listener) = {
      let link = self.link.borrow();
      (link.next.borrow().clone(), link.hears.borrow().clone())
    };
    let (Ok(()), Some(next), Some(listener)) = (&taken, next, listener) else {
      shared.close();
      self.report(taken);
      return;
    };
    next.borrow().go_on_from(self.reading);
    // From here on it is a socket like any other, and waited for like one.
    shared.exclusive.set(false);
    shared.changed.notify_waiters();
    relay(shared, orders, listener, unread).await;
  }

  /// Answer what cannot be read, unless its answer has begun.
  fn refuse(&self, exchange: Option<&Exchange<'js>>, error: Result<Value<'js>>) -> Result<()> {
    let begun = match exchange {
      Some(exchange) => check::truthy(&exchange.response.get(self.http.n.header_sent.atom())?)?,
      None => false,
    };
    let socket = real(&self.ctx, &self.link)?;
    server::refuse(&self.ctx, &self.server, &socket, &error?, begun)
  }

  fn fault(&self, fault: Fault, exchange: Option<Exchange<'js>>) {
    let told = self.refuse(
      exchange.as_ref(),
      server::faulty(&self.ctx, fault, &[], self.reading.parsed()),
    );
    self.report(told);
    self.lost(exchange, None);
  }

  /// The client went, or what it sent made no sense: nobody will be answered.
  fn lost(&self, exchange: Option<Exchange<'js>>, error: Option<Value<'js>>) {
    self.link.borrow().exchange.replace(None);
    if let Some(error) = error {
      let told = real(&self.ctx, &self.link).and_then(|socket| emit(&self.server, ("clientError", error, socket)));
      self.report(told);
    }
    let Some(Exchange { request, response }) = exchange else {
      return;
    };
    self.report(server::abort(&self.ctx, &self.http, &request, &response));
  }

  /// `false` when the connection is over by it.
  async fn carry_out(&self, shared: &Rc<Shared>, order: Order<'js>) -> bool {
    let (outcome, done) = match order {
      Order::Write(bytes, done) => (shared.write_all(&bytes).await, Some(done)),
      Order::Finish(done) => {
        let _ = shared.stream(crate::node::net::Stream::poll_shutdown).await;
        let _ = done.call::<_, ()>((Value::new_null(self.ctx.clone()),));
        return false;
      },
      order => {
        shared.set_option(&order);
        (Ok(()), None)
      },
    };
    shared.carried_out();
    let error = outcome
      .as_ref()
      .err()
      .and_then(|error| system_error::call(&self.ctx, error, "write").ok());
    if let Some(done) = done {
      let error = error.unwrap_or_else(|| Value::new_null(self.ctx.clone()));
      self.report(done.call((error,)));
    }
    outcome.is_ok()
  }
}
