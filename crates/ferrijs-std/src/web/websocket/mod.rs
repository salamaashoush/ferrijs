//! `WebSocket`, after WHATWG's standard and as Node 27 has it.
//!
//! How a connection is made is the host's: a [`Dial`] sends the first request, so that
//! it goes through the same client, proxy and net policy as those of `fetch`, and hands
//! over what is beneath it. No extension is asked for, so nothing is compressed.

mod frames;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use rquickjs::class::Trace;
use rquickjs::function::Constructor;
use rquickjs::object::{Accessor, Property};
use rquickjs::{Class, Ctx, IntoJs as _, JsLifetime, Object, Result, Value};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;

use self::frames::{Incoming, Message};
use crate::buffer::Blob;
use crate::events::extended::{hidden, tag};
use crate::events::{Event, Listeners};
use crate::exceptions::{DOMException, DOMExceptionName};
use crate::utils::instance::instance;
use crate::utils::native::{Call, Native, class, getter, methods};
use crate::utils::weight::{self, Charge};

/// A connection, once it no longer speaks HTTP.
pub trait Connection: AsyncRead + AsyncWrite + Unpin {}

impl<T: AsyncRead + AsyncWrite + Unpin> Connection for T {}

/// What the server answered to the first request.
pub struct Answer {
  pub status: u16,
  pub headers: Vec<(String, String)>,
  /// What is there after a `101`.
  pub connection: Option<Box<dyn Connection>>,
}

pub type Answering = Pin<Box<dyn Future<Output = std::result::Result<Answer, String>>>>;

/// Sends the first request.
pub trait Dial: 'static {
  /// A `GET` of `url`, which is `http:` or `https:`, with these headers. No redirect is
  /// to be followed.
  ///
  /// # Errors
  ///
  /// When the script may not connect there, which the constructor throws.
  fn dial(&self, ctx: &Ctx<'_>, url: &url::Url, headers: Vec<(String, String)>) -> Result<Answering>;
}

const CONNECTING: u8 = 0;
const OPEN: u8 = 1;
const CLOSING: u8 = 2;
const CLOSED: u8 = 3;

/// How long the other side may take to agree to the end.
const PATIENCE: Duration = Duration::from_secs(5);

enum Order {
  /// A frame, how much of it the script counts, and its weight.
  Send(Vec<u8>, usize, Charge),
  /// The last one.
  Close(Vec<u8>),
}

/// What a socket keeps beside its listeners.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
struct Socket {
  #[qjs(skip_trace)]
  url: url::Url,
  #[qjs(skip_trace)]
  protocol: RefCell<String>,
  #[qjs(skip_trace)]
  state: Cell<u8>,
  #[qjs(skip_trace)]
  buffered: Cell<usize>,
  #[qjs(skip_trace)]
  wants_blobs: Cell<bool>,
  #[qjs(skip_trace)]
  orders: mpsc::UnboundedSender<Order>,
}

const SOCKET: &str = "ferrijs.webSocket";

fn socket<'js>(object: &Object<'js>) -> Result<Class<'js, Socket>> {
  let ctx = object.ctx();
  object
    .get::<_, Option<Class<'js, Socket>>>(hidden(ctx, SOCKET)?)?
    .ok_or_else(|| rquickjs::Exception::throw_type(ctx, "Illegal invocation"))
}

fn own<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, Socket>> {
  match call.this().as_object() {
    Some(object) => socket(object),
    None => Err(rquickjs::Exception::throw_type(call.ctx(), "Illegal invocation")),
  }
}

fn refused(ctx: &Ctx<'_>, name: DOMExceptionName, message: &str) -> rquickjs::Error {
  let error = DOMException::new_with_name(ctx, name, message.to_owned());
  match error.and_then(|error| Class::instance(ctx.clone(), error)) {
    Ok(error) => ctx.throw(error.into_value()),
    Err(error) => error,
  }
}

fn needs(call: &Call<'_, '_>, method: &str) -> Result<()> {
  if call.count() == 0 {
    let message = format!("{method}: 1 argument required, but 0 found.");
    return Err(rquickjs::Exception::throw_type(call.ctx(), &message));
  }
  Ok(())
}

/// Whether it can stand in a header without quotes.
fn is_token(text: &str) -> bool {
  let is_one = |byte: u8| byte.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?={}".contains(&byte);
  !text.is_empty() && text.bytes().all(is_one)
}

/// The address, as `ws:` or `wss:`.
fn address(ctx: &Ctx<'_>, text: &str) -> Result<url::Url> {
  let wrong = |message: &str| refused(ctx, DOMExceptionName::SyntaxError, message);
  let mut url = url::Url::parse(text).map_err(|_| wrong("Invalid URL"))?;
  let scheme = match url.scheme() {
    "http" => "ws",
    "https" => "wss",
    "ws" | "wss" => "",
    _ => return Err(wrong("expected a ws: or wss: url")),
  };
  if !scheme.is_empty() {
    // The other way round it cannot fail, both being special.
    let _ = url.set_scheme(scheme);
  }
  if url.fragment().is_some() {
    return Err(wrong("the url of a WebSocket has no hash"));
  }
  Ok(url)
}

/// The protocols that the script speaks, or the one.
fn protocols<'js>(ctx: &Ctx<'js>, given: Value<'js>) -> Result<Vec<String>> {
  if let Some(options) = given.as_object()
    && !is_iterable(options)?
  {
    // Node's own way to pass more: `{ protocols, headers }`.
    return protocols(ctx, options.get("protocols")?);
  }
  let list: Vec<String> = if given.is_undefined() {
    Vec::new()
  } else if let Some(list) = given.as_object() {
    let from: rquickjs::Function<'js> = ctx.globals().get::<_, Object<'js>>("Array")?.get("from")?;
    let list: Vec<rquickjs::Coerced<String>> = from.call((list.clone(),))?;
    list.into_iter().map(|one| one.0).collect()
  } else {
    vec![given.get::<rquickjs::Coerced<String>>()?.0]
  };
  let is_twice = |at: usize| list[..at].iter().any(|other| other.eq_ignore_ascii_case(&list[at]));
  if list.iter().any(|one| !is_token(one)) || (0..list.len()).any(is_twice) {
    let message = "Invalid Sec-WebSocket-Protocol value";
    return Err(refused(ctx, DOMExceptionName::SyntaxError, message));
  }
  Ok(list)
}

fn is_iterable(object: &Object<'_>) -> Result<bool> {
  let iterate: Value<'_> = object.get(rquickjs::atom::PredefinedAtom::SymbolIterator)?;
  Ok(iterate.is_function())
}

/// The headers that the script adds, which Node takes and a browser does not.
fn added<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<Vec<(String, String)>> {
  let headers: Value<'js> = match given.as_object() {
    Some(options) if !is_iterable(options)? => options.get("headers")?,
    _ => return Ok(Vec::new()),
  };
  if headers.is_undefined() || headers.is_null() {
    return Ok(Vec::new());
  }
  let class: Constructor<'js> = ctx.globals().get("Headers")?;
  let read: Object<'js> = class.construct((headers,))?;
  let from: rquickjs::Function<'js> = ctx.globals().get::<_, Object<'js>>("Array")?.get("from")?;
  let pairs: Vec<Vec<String>> = from.call((read,))?;
  let pairs = pairs.into_iter().filter_map(|pair| <[String; 2]>::try_from(pair).ok());
  Ok(pairs.map(|[name, value]| (name, value)).collect())
}

/// `new WebSocket(url, protocols)`. What it holds is its prototype and `EventTarget`.
fn make<'js>(call: Call<'_, 'js>, dial: &Rc<dyn Dial>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  if !call.is_new()? {
    let message = "Class constructor WebSocket cannot be invoked without 'new'";
    return Err(rquickjs::Exception::throw_type(ctx, message));
  }
  needs(&call, "WebSocket constructor")?;
  let Some(made) = call.made(&call.held_as(0)?)? else {
    return call.undefined();
  };
  let url = address(ctx, &call.arg(0).get::<rquickjs::Coerced<String>>()?.0)?;
  let offered = protocols(ctx, call.arg(1))?;
  let mut headers = added(ctx, &call.arg(1))?;
  let key = frames::key();
  headers.extend(
    [
      ("connection", "Upgrade"),
      ("upgrade", "websocket"),
      ("sec-websocket-key", key.as_str()),
      ("sec-websocket-version", "13"),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned())),
  );
  if !offered.is_empty() {
    headers.push(("sec-websocket-protocol".to_owned(), offered.join(", ")));
  }
  let mut plain = url.as_str().replacen("ws", "http", 1);
  if let Ok(whole) = url::Url::parse(&plain) {
    plain = whole.into();
  }
  let plain = url::Url::parse(&plain).map_err(|error| rquickjs::Exception::throw_type(ctx, &error.to_string()))?;
  let answering = dial.dial(ctx, &plain, headers)?;

  let target: Constructor<'js> = call.held_as(1)?;
  let object: Object<'js> = target.construct(())?;
  object.set_prototype(made.get_prototype().as_ref())?;
  let (orders, given) = mpsc::unbounded_channel();
  let socket = Class::instance(
    ctx.clone(),
    Socket {
      url,
      protocol: RefCell::default(),
      state: Cell::new(CONNECTING),
      buffered: Cell::new(0),
      wants_blobs: Cell::new(true),
      orders,
    },
  )?;
  object.prop(hidden(ctx, SOCKET)?, Property::from(socket.clone()))?;
  let talk = Talk {
    ctx: ctx.clone(),
    target: object.clone(),
    socket,
    given,
  };
  crate::background::start(ctx, talk.run(answering, key, offered));
  Ok(object.into_value())
}

/// One socket's side of the conversation, for as long as there is one.
struct Talk<'js> {
  ctx: Ctx<'js>,
  target: Object<'js>,
  socket: Class<'js, Socket>,
  given: mpsc::UnboundedReceiver<Order>,
}

/// How it ended: whether both agreed to, and what the script is told.
struct End {
  is_clean: bool,
  code: u16,
  reason: String,
  /// What went wrong, of which there is an `error` event.
  problem: Option<String>,
}

impl End {
  fn broken(problem: impl Into<String>) -> Self {
    Self {
      is_clean: false,
      code: 1006,
      reason: String::new(),
      problem: Some(problem.into()),
    }
  }
}

impl<'js> Talk<'js> {
  /// Tell the script, as a turn of the loop.
  async fn tell(&self, class: &str, kind: &str, fill: impl FnOnce(&Object<'js>) -> Result<()>) {
    crate::background::turn(&self.ctx).await;
    let told = || {
      let init = Object::new(self.ctx.clone())?;
      fill(&init)?;
      let class: Constructor<'js> = self.ctx.globals().get(class)?;
      let event: Object<'js> = class.construct((kind, init))?;
      if let (Some(listeners), Some(event)) = (Listeners::of(&self.target), Class::<Event<'js>>::from_object(&event)) {
        listeners.dispatch(&self.ctx, self.target.as_value(), &event)?;
      }
      Ok(())
    };
    if let Err(error) = told() {
      crate::uncaught::report_error(&self.ctx, &error);
    }
    crate::uncaught::drain(&self.ctx);
  }

  async fn run(mut self, answering: Answering, key: String, offered: Vec<String>) {
    let end = match self.open(answering, &key, &offered).await {
      Ok(connection) => {
        self.socket.borrow().state.set(OPEN);
        self.tell("Event", "open", |_| Ok(())).await;
        self.converse(connection).await
      },
      Err(problem) => End::broken(problem),
    };
    self.socket.borrow().state.set(CLOSED);
    if let Some(problem) = &end.problem {
      let fill = |init: &Object<'js>| {
        init.set("message", problem.as_str())?;
        init.set("error", rquickjs::Exception::from_message(self.ctx.clone(), problem)?)
      };
      self.tell("ErrorEvent", "error", fill).await;
    }
    let fill = |init: &Object<'js>| {
      init.set("wasClean", end.is_clean)?;
      init.set("code", end.code)?;
      init.set("reason", end.reason.as_str())
    };
    self.tell("CloseEvent", "close", fill).await;
  }

  async fn open(
    &mut self,
    answering: Answering,
    key: &str,
    offered: &[String],
  ) -> std::result::Result<Box<dyn Connection>, String> {
    let answer = tokio::select! {
      answer = answering => answer?,
      // There is nothing to send yet, so this is `close()`.
      _ = self.given.recv() => return Err("WebSocket was closed before the connection was established".to_owned()),
    };
    let header = |wanted: &str| {
      let mut found = answer
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(wanted));
      found.next().map(|(_, value)| value.trim())
    };
    let has = |name: &str, token: &str| {
      header(name).is_some_and(|value| value.split(',').any(|one| one.trim().eq_ignore_ascii_case(token)))
    };
    if answer.status != 101 {
      return Err(format!(
        "Received network error or non-101 status code: {}",
        answer.status
      ));
    }
    if !has("upgrade", "websocket") {
      return Err("Server did not set Upgrade header to \"websocket\".".to_owned());
    }
    if !has("connection", "upgrade") {
      return Err("Server did not set Connection header to \"upgrade\".".to_owned());
    }
    if header("sec-websocket-accept") != Some(frames::accepted(key).as_str()) {
      return Err("Incorrect hash received in Sec-WebSocket-Accept header.".to_owned());
    }
    if header("sec-websocket-extensions").is_some_and(|value| !value.is_empty()) {
      return Err("Server chose an extension that was not offered.".to_owned());
    }
    if let Some(protocol) = header("sec-websocket-protocol") {
      if !offered.iter().any(|one| one == protocol) {
        return Err("Protocol was not set in the opening handshake.".to_owned());
      }
      self.socket.borrow().protocol.replace(protocol.to_owned());
    }
    answer
      .connection
      .ok_or_else(|| "The connection cannot be taken over.".to_owned())
  }

  async fn converse(&mut self, connection: Box<dyn Connection>) -> End {
    let (mut reads, mut writes) = tokio::io::split(connection);
    let mut incoming = Incoming::default();
    let mut outgoing = Outgoing::default();
    let mut said_goodbye = false;
    let patience = tokio::time::sleep(PATIENCE);
    let mut patience = std::pin::pin!(patience);
    loop {
      // Whatever is understood is told first, a message at a time.
      loop {
        match incoming.next() {
          Ok(Some(message)) => match message {
            Message::Text(text) => {
              self
                .hear(|ctx| rquickjs::String::from_str(ctx.clone(), &text)?.into_js(ctx))
                .await;
            },
            Message::Binary(bytes) => {
              let wants_blobs = self.socket.borrow().wants_blobs.get();
              self
                .hear(|ctx| {
                  if wants_blobs {
                    Ok(Class::instance(ctx.clone(), Blob::from_bytes(ctx, bytes, None)?)?.into_value())
                  } else {
                    Ok(weight::buffer(ctx, bytes)?.into_value())
                  }
                })
                .await;
            },
            Message::Ping(payload) if !said_goodbye => outgoing.push(frames::pong(&payload)),
            Message::Ping(_) | Message::Pong => {},
            Message::Close(why) => {
              self.socket.borrow().state.set(CLOSING);
              if !said_goodbye {
                let answer = why.as_ref().map(|(code, reason)| (*code, reason.as_str()));
                outgoing.push(frames::close(answer));
              }
              let goodbye = outgoing.finish(&mut writes);
              let _ = tokio::time::timeout(PATIENCE, goodbye).await;
              let (code, reason) = why.unwrap_or((1005, String::new()));
              return End {
                is_clean: true,
                code,
                reason,
                problem: None,
              };
            },
          },
          Ok(None) => break,
          Err((code, problem)) => {
            outgoing.push(frames::close(Some((code, problem))));
            let _ = tokio::time::timeout(PATIENCE, outgoing.finish(&mut writes)).await;
            return End::broken(format!("The server sent {problem}."));
          },
        }
      }
      tokio::select! {
        read = reads.read_buf(&mut incoming.bytes) => match read {
          Ok(0) => return End::broken("The connection was closed without a word."),
          Ok(_) => {},
          Err(error) => return End::broken(error.to_string()),
        },
        wrote = outgoing.write(&mut writes), if !outgoing.is_empty() => match wrote {
          Ok(counted) => {
            let socket = self.socket.borrow();
            socket.buffered.set(socket.buffered.get().saturating_sub(counted));
          },
          Err(error) => return End::broken(error.to_string()),
        },
        Some(order) = self.given.recv(), if !said_goodbye => match order {
          Order::Send(frame, counted, charge) => outgoing.add(frame, counted, charge),
          Order::Close(frame) => {
            said_goodbye = true;
            outgoing.push(frame);
            patience.as_mut().reset(tokio::time::Instant::now() + PATIENCE);
          },
        },
        () = &mut patience, if said_goodbye => return End::broken("The server did not answer to the close."),
      }
    }
  }

  async fn hear(&self, data: impl FnOnce(&Ctx<'js>) -> Result<Value<'js>>) {
    if self.socket.borrow().state.get() != OPEN {
      return;
    }
    let origin = self.socket.borrow().url.origin().ascii_serialization();
    let fill = |init: &Object<'js>| {
      init.set("data", data(&self.ctx)?)?;
      init.set("origin", origin)
    };
    self.tell("MessageEvent", "message", fill).await;
  }
}

/// What is still to be written.
#[derive(Default)]
struct Outgoing {
  frames: std::collections::VecDeque<(Vec<u8>, usize, Charge)>,
  /// How much of the first is on its way.
  written: usize,
  is_flushed: bool,
}

impl Outgoing {
  fn is_empty(&self) -> bool {
    self.frames.is_empty() && self.is_flushed
  }

  fn add(&mut self, frame: Vec<u8>, counted: usize, charge: Charge) {
    self.is_flushed = false;
    self.frames.push_back((frame, counted, charge));
  }

  fn push(&mut self, frame: Vec<u8>) {
    self.add(frame, 0, Charge::default());
  }

  /// Write some of it, and tell how much of what the script counts is through. It can
  /// be dropped while it waits.
  async fn write(&mut self, to: &mut (impl AsyncWrite + Unpin)) -> std::io::Result<usize> {
    let Some((frame, counted, _)) = self.frames.front() else {
      to.flush().await?;
      self.is_flushed = true;
      return Ok(0);
    };
    let count = to.write(&frame[self.written..]).await?;
    if count == 0 {
      return Err(std::io::ErrorKind::WriteZero.into());
    }
    self.written += count;
    if self.written < frame.len() {
      return Ok(0);
    }
    let counted = *counted;
    self.written = 0;
    self.frames.pop_front();
    Ok(counted)
  }

  /// All of it, and then nothing more.
  async fn finish(&mut self, to: &mut (impl AsyncWrite + Unpin)) -> std::io::Result<()> {
    while !self.is_empty() {
      self.write(to).await?;
    }
    to.shutdown().await
  }
}

const SEND: Native = |call| {
  let ctx = call.ctx();
  let socket = own(&call)?;
  let socket = socket.borrow();
  needs(&call, "WebSocket.send")?;
  if socket.state.get() == CONNECTING {
    return Err(refused(
      ctx,
      DOMExceptionName::InvalidStateError,
      "Sent before connected.",
    ));
  }
  let data = call.arg(0);
  let payload = if let Some(blob) = instance::<Blob<'_>>(&data) {
    Payload::Bytes(blob.borrow().get_bytes())
  } else if crate::text::is_buffer_source(&data) {
    Payload::Bytes(crate::node::bytes::buffer_source_bytes(ctx, &data)?)
  } else {
    Payload::Text(crate::utils::webidl::text(ctx, &data)?)
  };
  let length = payload.len();
  // What is sent later goes nowhere.
  if socket.state.get() == OPEN {
    socket.buffered.set(socket.buffered.get() + length);
    let charge = Charge::of(ctx, length)?;
    let frame = match &payload {
      Payload::Bytes(bytes) => frames::binary(bytes),
      Payload::Text(text) => frames::text(text),
    };
    let _ = socket.orders.send(Order::Send(frame, length, charge));
  }
  call.undefined()
};

enum Payload {
  Text(String),
  Bytes(Vec<u8>),
}

impl Payload {
  fn len(&self) -> usize {
    match self {
      Self::Text(text) => text.len(),
      Self::Bytes(bytes) => bytes.len(),
    }
  }
}

const CLOSE: Native = |call| {
  let ctx = call.ctx();
  let socket = own(&call)?;
  let socket = socket.borrow();
  let (code, reason) = (call.arg(0), call.arg(1));
  let code = if code.is_undefined() {
    None
  } else {
    let number = code.get::<rquickjs::Coerced<f64>>()?.0;
    // `[Clamp] unsigned short`
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let code = number.clamp(0.0, 65_535.0).round_ties_even() as u16;
    if code != 1000 && !(3000..=4999).contains(&code) {
      return Err(refused(ctx, DOMExceptionName::InvalidAccessError, "invalid code"));
    }
    Some(code)
  };
  let reason = if reason.is_undefined() {
    None
  } else {
    let reason = reason.get::<rquickjs::Coerced<String>>()?.0;
    if reason.len() > 123 {
      let message = format!("Reason must be less than 123 bytes; received {}", reason.len());
      return Err(refused(ctx, DOMExceptionName::SyntaxError, &message));
    }
    Some(reason)
  };
  if socket.state.get() < CLOSING {
    socket.state.set(CLOSING);
    let reason = reason.unwrap_or_default();
    let code = code.or((!reason.is_empty()).then_some(1000));
    let _ = socket
      .orders
      .send(Order::Close(frames::close(code.map(|code| (code, reason.as_str())))));
  }
  call.undefined()
};

const GETTERS: &[(&str, Native)] = &[
  ("url", |call| {
    let url = own(&call)?.borrow().url.to_string();
    call.answer(url)
  }),
  ("readyState", |call| {
    let state = own(&call)?.borrow().state.get();
    call.answer(state)
  }),
  ("bufferedAmount", |call| {
    let buffered = own(&call)?.borrow().buffered.get();
    call.answer(buffered)
  }),
  ("extensions", |call| {
    own(&call)?;
    call.answer("")
  }),
  ("protocol", |call| {
    let protocol = own(&call)?.borrow().protocol.borrow().clone();
    call.answer(protocol)
  }),
];

fn accessors<'js>(prototype: &Object<'js>) -> Result<()> {
  type Itself<'js> = rquickjs::function::This<Object<'js>>;
  let listeners = |target: &Object<'js>| {
    socket(target)?;
    Listeners::of(target).ok_or_else(|| rquickjs::Exception::throw_type(target.ctx(), "Illegal invocation"))
  };
  for kind in ["open", "error", "close", "message"] {
    let accessor = Accessor::new(
      move |ctx: Ctx<'js>, this: Itself<'js>| -> Result<Value<'js>> {
        Ok(listeners(&this)?.handler(kind).unwrap_or_else(|| Value::new_null(ctx)))
      },
      move |this: Itself<'js>, value: Value<'js>| -> Result<()> {
        listeners(&this)?.set_handler(kind, value);
        Ok(())
      },
    );
    prototype.prop(format!("on{kind}"), accessor.configurable().enumerable())?;
  }
  let binary_type = Accessor::new(
    |this: Itself<'js>| -> Result<&'static str> {
      let is_blob = socket(&this)?.borrow().wants_blobs.get();
      Ok(if is_blob { "blob" } else { "arraybuffer" })
    },
    |this: Itself<'js>, value: rquickjs::Coerced<String>| -> Result<()> {
      // As in Node, which takes anything else for a blob.
      socket(&this)?.borrow().wants_blobs.set(value.0 != "arraybuffer");
      Ok(())
    },
  );
  prototype.prop("binaryType", binary_type.configurable().enumerable())
}

/// What the constructor dials with.
#[derive(Clone)]
struct Dialer(Rc<dyn Dial>);

// SAFETY: it holds nothing of a script's.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Dialer {
  type Changed<'to> = Dialer;
}

/// Put `WebSocket` on `globalThis`, connecting through `dial`.
///
/// # Errors
///
/// Propagates the global reads and writes.
pub fn install(ctx: &Ctx<'_>, dial: Rc<dyn Dial>) -> Result<()> {
  crate::utils::userdata::keep(ctx, Dialer(dial));
  let globals = ctx.globals();
  let target: Object<'_> = globals.get("EventTarget")?;
  let prototype = Object::new_proto(ctx.clone(), Some(&target.get::<_, Object<'_>>("prototype")?))?;
  methods(&prototype, true, &[("close", 0, CLOSE), ("send", 1, SEND)])?;
  for (name, body) in GETTERS {
    getter(&prototype, true, name, *body)?;
  }
  accessors(&prototype)?;
  tag(&prototype, "WebSocket")?;
  let held = [target.clone().into_value()];
  let made = class(ctx, "WebSocket", 1, &prototype, &held, |call| {
    let dial = call.ctx().userdata::<Dialer>().map(|dialer| dialer.0.clone());
    match dial {
      Some(dial) => make(call, &dial),
      None => Err(rquickjs::Exception::throw_internal(
        call.ctx(),
        "no connection can be made",
      )),
    }
  })?;
  made.set_prototype(Some(&target))?;
  for object in [&prototype, made.as_object().unwrap_or(&prototype)] {
    for (name, state) in [
      ("CONNECTING", CONNECTING),
      ("OPEN", OPEN),
      ("CLOSING", CLOSING),
      ("CLOSED", CLOSED),
    ] {
      object.prop(name, Property::from(state).enumerable())?;
    }
  }
  globals.prop("WebSocket", Property::from(made).writable().configurable())
}
