//! A server's connection, from the bytes of a request to those of its answer.
//!
//! For an ordinary request the only script that runs is the handler: reading,
//! keeping the connection alive, timing it out and writing are done here. What
//! is not ordinary (an upgrade, a tunnel, `Expect`, HTTP/1.0, a head that is
//! wrong) is left unread, and the connection goes with it to the server in
//! `http.js`, which knows about all of them.

use std::cell::Cell;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use rquickjs::class::Trace;
use rquickjs::function::{Rest, This};
use rquickjs::{Atom, Class, Ctx, Function, JsLifetime, Object, Result, Value};
use tokio::io::ReadBuf;
use tokio::time::Instant;

use super::http_wire::{
  self, Fault, Flow, Head, HttpHeaders, Place, Reading, Sink, Wanted, latin1, trailers_of, with_content,
};
use super::net::{Order, Orders, Shared, keep_alive, relay};
use super::system_error;
use crate::buffer::Buffer;

/// As much as is read at once, and as much as is kept of what a client sends
/// ahead of an answer.
const CHUNK: usize = 64 * 1024;

/// The connection as its messages hold it, in the place of a socket.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct HttpLink {
  #[qjs(skip_trace)]
  shared: Rc<Shared>,
  /// Whether the answer in progress is all written.
  #[qjs(skip_trace)]
  done: Cell<bool>,
  /// Whether the connection outlives it.
  #[qjs(skip_trace)]
  keep: Cell<bool>,
  #[qjs(skip_trace)]
  idle: Cell<bool>,
  #[qjs(skip_trace)]
  requests: Cell<u32>,
  /// `keepAliveTimeout`, which a head announces.
  #[qjs(skip_trace)]
  idles: f64,
}

// SAFETY: held by the realm's own thread, under the engine lock, as every
// class instance is.
impl HttpLink {
  fn finish(&self, keep: bool) {
    self.keep.set(keep);
    self.done.set(true);
    self.shared.changed.notify_waiters();
  }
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

/// The names used on every request, looked up once a connection.
struct Names<'js> {
  method: Atom<'js>,
  url: Atom<'js>,
  complete: Atom<'js>,
  socket: Atom<'js>,
  req: Atom<'js>,
  events: Atom<'js>,
  request: Atom<'js>,
  handle: Atom<'js>,
}

/// What `http.js` gives a server's connections to go by.
struct Plan<'js> {
  server: Object<'js>,
  /// The prototypes of the two messages.
  message: Object<'js>,
  response: Object<'js>,
  /// `hand(link, late)`: the connection to `http.js`. Answers who hears it.
  hand: Function<'js>,
  /// `take(request, bytes)`, `finished(request, trailers)`, `dump(request)`.
  take: Function<'js>,
  finished: Function<'js>,
  dump: Function<'js>,
  /// `fault(link, [code, reason], request, response)`.
  fault: Function<'js>,
  /// `gone(link, request, response, error)`: the client is.
  gone: Function<'js>,
  /// `over(link)`: the connection is.
  over: Function<'js>,
}

pub(super) struct Talk<'js> {
  ctx: Ctx<'js>,
  plan: Plan<'js>,
  names: Names<'js>,
  link: Class<'js, HttpLink>,
  idles: Duration,
  heads: Duration,
  reading: Reading,
}

/// The request being answered.
struct Exchange<'js> {
  request: Object<'js>,
  response: Object<'js>,
}

struct Requests<'a, 'js> {
  ctx: &'a Ctx<'js>,
  plan: &'a Plan<'js>,
  names: &'a Names<'js>,
  link: &'a Class<'js, HttpLink>,
  current: &'a mut Option<Exchange<'js>>,
}

impl Sink for Requests<'_, '_> {
  fn head(&mut self, head: Head<'_>) -> Result<Flow> {
    if head.upgrade || head.minor == 0 || head.expect.is_some() || !head.host {
      return Ok(Flow::Refuse);
    }
    let (ctx, names) = (self.ctx, self.names);
    let link = self.link.as_value();
    let request = Class::instance_proto(
      HttpMessage {
        text: head.text.to_vec(),
        fields: head.fields,
      },
      self.plan.message.clone(),
    )?
    .into_inner();
    request.set(names.socket.clone(), link.clone())?;
    request.set(names.method.clone(), head.method)?;
    request.set(names.url.clone(), latin1(ctx, head.url)?)?;
    if head.whole {
      request.set(names.complete.clone(), true)?;
    }
    let response = Object::new_proto(ctx.clone(), Some(&self.plan.response))?;
    response.set(names.socket.clone(), link.clone())?;
    response.set(names.req.clone(), request.clone())?;
    if head.method == "HEAD" {
      response.set("_hasBody", false)?;
    }
    if !head.keep_alive {
      response.set("shouldKeepAlive", false)?;
    }
    {
      let link = self.link.borrow();
      link.done.set(false);
      link.idle.set(false);
      link.requests.set(link.requests.get() + 1);
    }

    // `server.emit("request", ...)`, without the emitter where there is one
    // listener to call, which is what it would do.
    let events: Value<'_> = self.plan.server.get(names.events.clone())?;
    let listener = events
      .as_object()
      .and_then(|events| events.get::<_, Value<'_>>(names.request.clone()).ok())
      .and_then(Value::into_function);
    let heard = match listener {
      Some(listener) => listener.call::<_, ()>((This(self.plan.server.clone()), request.clone(), response.clone())),
      None => self
        .plan
        .server
        .get::<_, Function<'_>>("emit")
        .and_then(|emit| {
          emit.call::<_, Value<'_>>((
            This(self.plan.server.clone()),
            "request",
            request.clone(),
            response.clone(),
          ))
        })
        .map(drop),
    };
    if let Err(error) = heard {
      crate::uncaught::report_error(ctx, &error);
    }
    let _ = ctx.drain_jobs();
    *self.current = Some(Exchange { request, response });
    // One at a time: what follows waits for this to be answered.
    Ok(if head.whole { Flow::Stop } else { Flow::Go })
  }

  fn body(&mut self, bytes: &[u8]) -> Result<()> {
    // Of a request answered without it, there is nobody to hear the rest.
    if let Some(exchange) = &self.current {
      let part = Buffer(bytes.to_vec());
      if let Err(error) = self.plan.take.call::<_, ()>((exchange.request.clone(), part)) {
        crate::uncaught::report_error(self.ctx, &error);
      }
      let _ = self.ctx.drain_jobs();
    }
    Ok(())
  }

  fn end(&mut self, trailers: &[(&[u8], &[u8])]) -> Result<Flow> {
    if let Some(exchange) = &self.current {
      let trailers = trailers_of(self.ctx, trailers)?;
      if let Err(error) = self.plan.finished.call::<_, ()>((exchange.request.clone(), trailers)) {
        crate::uncaught::report_error(self.ctx, &error);
      }
      let _ = self.ctx.drain_jobs();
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
  pub(super) fn open(ctx: &Ctx<'js>, plan: &Object<'js>, handle: Object<'js>, shared: &Rc<Shared>) -> Result<Self> {
    let atom = |name: &str| Atom::from_str(ctx.clone(), name);
    let millis = |name: &str| -> Result<Duration> {
      let millis = plan
        .get::<_, Object<'js>>("server")?
        .get::<_, Option<f64>>(name)?
        .unwrap_or(0.0);
      Ok(Duration::try_from_secs_f64(millis / 1000.0).unwrap_or(Duration::ZERO))
    };
    let idles = millis("keepAliveTimeout")?;
    let names = Names {
      method: atom("method")?,
      url: atom("url")?,
      complete: atom("complete")?,
      socket: atom("_socket")?,
      req: atom("req")?,
      events: atom("_events")?,
      request: atom("request")?,
      handle: atom("_handle")?,
    };
    let link = Class::instance_proto(
      HttpLink {
        shared: Rc::clone(shared),
        done: Cell::new(false),
        keep: Cell::new(true),
        idle: Cell::new(false),
        requests: Cell::new(0),
        idles: idles.as_secs_f64() * 1000.0,
      },
      plan.get("link")?,
    )?;
    link.set(names.handle.clone(), handle)?;
    plan.get::<_, Function<'js>>("open")?.call::<_, ()>((link.clone(),))?;
    Ok(Self {
      ctx: ctx.clone(),
      names,
      link,
      idles,
      heads: millis("headersTimeout")?,
      reading: Reading::new(true, plan.get("most")?),
      plan: Plan {
        server: plan.get("server")?,
        message: plan.get("message")?,
        response: plan.get("response")?,
        hand: plan.get("hand")?,
        take: plan.get("take")?,
        finished: plan.get("finished")?,
        dump: plan.get("dump")?,
        fault: plan.get("fault")?,
        gone: plan.get("gone")?,
        over: plan.get("over")?,
      },
    })
  }

  fn report(&self, told: Result<()>) {
    if let Err(error) = told {
      crate::uncaught::report_error(&self.ctx, &error);
    }
    let _ = self.ctx.drain_jobs();
  }

  fn is_done(&self) -> bool {
    self.link.borrow().done.get()
  }

  pub(super) async fn go_on(mut self, shared: Rc<Shared>, mut orders: Orders<'js>) {
    shared.reading.set(true);
    let mut current: Option<Exchange<'js>> = None;
    // What has been read, from `at` on not yet taken apart.
    let mut bytes: Vec<u8> = Vec::new();
    let mut at = 0;
    let mut since = Instant::now();
    let clock = tokio::time::sleep_until(since + self.heads.max(Duration::from_secs(1)));
    tokio::pin!(clock);
    loop {
      // An answer that is out makes way for the next request.
      if current.is_some() && self.is_done() {
        let Some(exchange) = current.take() else { break };
        let listens = |object: &Object<'js>| {
          object
            .get::<_, Value<'js>>(self.names.events.clone())
            .is_ok_and(|events| !events.is_undefined())
        };
        if self.reading.is_within() || listens(&exchange.request) {
          self.report(self.plan.dump.call((exchange.request,)));
        }
        let listening = self
          .plan
          .server
          .get::<_, Value<'js>>(self.names.handle.clone())
          .is_ok_and(|handle| handle.is_object());
        if !self.link.borrow().keep.get() || !listening {
          let _ = shared.stream(super::net::Stream::poll_shutdown).await;
          break;
        }
        since = Instant::now();
        self.link.borrow().idle.set(true);
        // Whatever held the reading back is over with.
        shared.reading.set(true);
      }
      if at < bytes.len() && (current.is_none() || self.reading.is_within()) {
        let mut sink = Requests {
          ctx: &self.ctx,
          plan: &self.plan,
          names: &self.names,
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
          // `http.js` finds the same wrong with it, and has the words.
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

      let waiting = current.is_some();
      let limit = if waiting {
        None
      } else if self.link.borrow().idle.get() && at == bytes.len() {
        Some(self.idles)
      } else {
        Some(self.heads)
      }
      .filter(|limit| !limit.is_zero());
      if at > 0 {
        bytes.drain(..at);
        at = 0;
      }
      let next = {
        let shared = &shared;
        let queue = &mut orders.queue;
        let changed = shared.until(|shared| shared.closed.get() || (waiting && self.is_done()));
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
            bytes.reserve(if old == 0 { 4096 } else { CHUNK - old });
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
          self.report(
            self
              .plan
              .hand
              .call::<_, Value<'js>>((self.link.clone(), true))
              .map(drop),
          );
          break;
        },
      }
    }
    shared.close();
    self.report(self.plan.over.call((self.link.clone(),)));
    drop(shared.stream.take());
  }

  /// Let `http.js` go on with the connection from its next message.
  async fn hand_over(self, shared: Rc<Shared>, orders: Orders<'js>, unread: Vec<u8>) {
    let heard = self
      .plan
      .hand
      .call::<_, Option<Function<'js>>>((self.link.clone(), false));
    match heard {
      Ok(Some(listener)) => {
        drop(self);
        relay(shared, orders, listener, unread).await;
      },
      Ok(None) => shared.close(),
      Err(error) => {
        shared.close();
        self.report(Err(error));
      },
    }
  }

  fn fault(&self, (code, reason): Fault, exchange: Option<Exchange<'js>>) {
    let (request, response) = exchange.map(|exchange| (exchange.request, exchange.response)).unzip();
    self.report(
      self
        .plan
        .fault
        .call((self.link.clone(), vec![code, reason], request, response)),
    );
  }

  fn lost(&self, exchange: Option<Exchange<'js>>, error: Option<Value<'js>>) {
    if exchange.is_none() && error.is_none() {
      return;
    }
    let (request, response) = exchange.map(|exchange| (exchange.request, exchange.response)).unzip();
    self.report(self.plan.gone.call((self.link.clone(), request, response, error)));
  }

  /// `false` when the connection is over by it.
  async fn carry_out(&self, shared: &Rc<Shared>, order: Order<'js>) -> bool {
    let (outcome, done) = match order {
      Order::Write(bytes, done) => (shared.write_all(&bytes).await, Some(done)),
      Order::Finish(done) => {
        let _ = shared.stream(super::net::Stream::poll_shutdown).await;
        let _ = done.call::<_, ()>((Value::new_null(self.ctx.clone()),));
        return false;
      },
      Order::NoDelay(on) => {
        if let Some(stream) = &*shared.stream.borrow() {
          let _ = stream.tcp().set_nodelay(on);
        }
        (Ok(()), None)
      },
      Order::KeepAlive(on, delay) => {
        if let Some(stream) = &*shared.stream.borrow() {
          keep_alive(stream.tcp(), on, delay);
        }
        (Ok(()), None)
      },
      #[allow(unreachable_patterns)] // Those of TLS, where there is any.
      _ => (Ok(()), None),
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

/// `response.setHeader(name, value)`.
fn set_header<'js>(this: This<Object<'js>>, ctx: Ctx<'js>, name: Value<'js>, value: Value<'js>) -> Result<Object<'js>> {
  let object = this.0;
  if !object.get::<_, Value<'js>>("_header")?.is_null() {
    return Err(crate::node::coded(
      &ctx,
      "Error",
      "ERR_HTTP_HEADERS_SENT",
      "Cannot set headers after they are sent to the client",
    ));
  }
  let own: Value<'js> = object.get("_own")?;
  let known = own.as_object().and_then(Class::<HttpHeaders<'js>>::from_object);
  let fields = if let Some(fields) = known {
    fields
  } else {
    let fields = Class::instance(ctx.clone(), HttpHeaders::empty())?;
    object.set("_own", fields.clone())?;
    fields
  };
  fields.borrow().put(&ctx, &name, value)?;
  Ok(object)
}

/// `response.end(content)`. Where that is the whole of an ordinary answer, the
/// head and the content go in one write from here. Anything else about it, and
/// it is `_end`'s.
fn end<'js>(this: This<Object<'js>>, ctx: Ctx<'js>, args: Rest<Value<'js>>) -> Result<Value<'js>> {
  let response = this.0;
  let rest = match args.0.as_slice() {
    [] => whole(&ctx, &response, None)?,
    [content] if content.is_undefined() || content.is_null() => whole(&ctx, &response, None)?,
    [content] if content.is_string() || rquickjs::TypedArray::<u8>::from_value(content.clone()).is_ok() => {
      whole(&ctx, &response, Some(content))?
    },
    _ => Answered::Not,
  };
  match rest {
    Answered::All => {},
    Answered::Part(rest) => {
      let link: Object<'js> = response.get("_socket")?;
      let done: Function<'js> = response.get("_done")?;
      let done: Function<'js> = done
        .get::<_, Function<'js>>("bind")?
        .call((This(done.clone()), response.clone()))?;
      let handle: Object<'js> = link.get("_handle")?;
      handle.get::<_, Function<'js>>("write")?.call::<_, ()>((rest, done))?;
    },
    Answered::Not => {
      let slow: Function<'js> = response.get("_end")?;
      let mut call = rquickjs::function::Args::new(ctx, args.0.len());
      call.this(response)?;
      call.push_args(args.0)?;
      return slow.call_arg(call);
    },
  }
  Ok(response.into_value())
}

enum Answered {
  All,
  /// What the system would not take at once.
  Part(Buffer),
  Not,
}

fn whole<'js>(ctx: &Ctx<'js>, response: &Object<'js>, content: Option<&Value<'js>>) -> Result<Answered> {
  let Ok(link) = Class::<HttpLink>::from_value(&response.get::<_, Value<'js>>("_socket")?) else {
    return Ok(Answered::Not);
  };
  let own_head = ctx.userdata::<OwnHead<'js>>().map(|own| own.0.clone());
  let usual = response.get::<_, Value<'js>>("_header")?.is_null()
    && Some(response.get::<_, Value<'js>>("writeHead")?) == own_head
    && response.get::<_, Value<'js>>("_contentLength")?.is_undefined()
    && response.get::<_, String>("_trailer")?.is_empty()
    && !response.get::<_, bool>("strictContentLength")?
    && response.get::<_, Value<'js>>("statusMessage")?.is_undefined();
  let status: Value<'js> = response.get("statusCode")?;
  let Some((status, reason)) = status
    .as_int()
    .filter(|status| usual && *status >= 200)
    .and_then(|status| Some((status, http_wire::reason(status)?)))
  else {
    return Ok(Answered::Not);
  };

  let link = link.borrow();
  let own: Value<'js> = response.get("_own")?;
  let fields = own.as_object().and_then(Class::<HttpHeaders<'js>>::from_object);
  let nothing = matches!(status, 204 | 304);
  let mut wanted = Wanted {
    body: !nothing && response.get::<_, bool>("_hasBody")?,
    length: None,
    chunks: true,
    date: response.get("sendDate")?,
    keep_alive: response.get("shouldKeepAlive")?,
    idle: link.idles,
    closes: true,
  };
  let first = format!("HTTP/1.1 {status} {reason}\r\n");
  let mut bytes = Vec::with_capacity(512);
  let mut compose = |content: &[u8]| {
    wanted.length = wanted.body.then_some(content.len() as u64);
    let write =
      |fields: &HttpHeaders<'js>, bytes: &mut Vec<u8>| fields.compose(ctx, &first, &wanted, Some(content), bytes);
    match &fields {
      Some(fields) => write(&fields.borrow(), &mut bytes),
      None => write(&HttpHeaders::empty(), &mut bytes),
    }
  };
  let done = match content {
    None => compose(&[])?,
    Some(content) => with_content(ctx, content, compose)??,
  };
  response.set("_header", true)?;
  response.set("_headerSent", true)?;
  response.set("finished", true)?;
  if !done.keep_alive {
    response.set("shouldKeepAlive", false)?;
  }
  let (sent, _) = link.shared.try_write(&bytes);
  if sent < bytes.len() && !link.shared.closed.get() {
    return Ok(Answered::Part(Buffer(bytes.split_off(sent))));
  }
  if response.get::<_, Value<'js>>("_events")?.is_undefined() {
    response.set("writableFinished", true)?;
    response.set("destroyed", true)?;
    link.finish(done.keep_alive);
  } else {
    // `finish` has listeners, and comes before the connection moves on.
    response
      .get::<_, Function<'js>>("_done")?
      .call::<_, ()>((This(response.clone()),))?;
  }
  Ok(Answered::All)
}

/// The `writeHead` a response has when nobody has put another in its place.
#[derive(JsLifetime)]
struct OwnHead<'js>(Value<'js>);

/// What `http.js` calls about the messages of a connection held here.
pub(super) fn natives<'js>(ctx: &Ctx<'js>, native: &Object<'js>) -> Result<()> {
  use rquickjs::function::Func;

  native.set(
    "setHeader",
    Function::new(ctx.clone(), set_header)?.with_name("setHeader")?,
  )?;
  native.set("end", Function::new(ctx.clone(), end)?.with_name("end")?)?;
  native.set(
    "ownHead",
    Func::from(|ctx: Ctx<'js>, own: Value<'js>| {
      let _ = ctx.store_userdata(OwnHead(own));
    }),
  )?;
  native.set(
    "rawHeaders",
    Func::from(|ctx: Ctx<'js>, message: Class<'js, HttpMessage>| {
      let message = message.borrow();
      http_wire::raw_fields(&ctx, &message.text, &message.fields)
    }),
  )?;
  native.set(
    "headers",
    Func::from(|ctx: Ctx<'js>, message: Class<'js, HttpMessage>| {
      let message = message.borrow();
      http_wire::gather_fields(&ctx, &message.text, &message.fields)
    }),
  )?;
  native.set(
    "isNative",
    Func::from(|message: Value<'js>| Class::<HttpMessage>::from_value(&message).is_ok()),
  )?;
  native.set(
    "settle",
    Func::from(|link: Class<'js, HttpLink>, keep: bool| link.borrow().finish(keep)),
  )?;
  native.set(
    "standing",
    Func::from(|link: Class<'js, HttpLink>| {
      let link = link.borrow();
      vec![link.idle.get(), link.requests.get() > 0, link.shared.closed.get()]
    }),
  )
}
