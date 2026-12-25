//! `node:http`: HTTP/1.1 both ways over [`node:net`](super::net), after Node
//! 27's `lib/internal/http`. What a socket may reach is decided there, for a
//! request as for any other connection.
//!
//! A server's ordinary requests are read and answered by `link`, with no script
//! run but the handler. `server` has the connections that are not ordinary.

mod agent;
mod client;
#[cfg(feature = "tls")]
mod https;
mod incoming;
mod link;
mod outgoing;
mod response;
mod server;
mod wire;

#[cfg(feature = "tls")]
use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;

use rquickjs::function::Constructor;
use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

use super::bundled::bundled_module;
use super::check;
use super::render::text_of;
use crate::node::net::args::{invoke, number};
use crate::utils::literal::Literal as _;
use crate::utils::native::{Native, accessor, assign, getter, methods, native};
use crate::utils::raw::{Name, Ref};

pub(super) use link::Talk;

macro_rules! names {
  ($($field:ident: $text:literal),+ $(,)?) => {
    /// The names messages use, made into atoms once.
    struct Names<'js> {
      $($field: Name<'js>,)+
    }

    impl<'js> Names<'js> {
      fn new(ctx: &Ctx<'js>) -> Result<Self> {
        Ok(Self { $($field: Name::new(ctx, $text)?,)+ })
      }
    }
  };
}

names! {
  agent: "agent", by_default: "useChunkedEncodingByDefault", chunked: "chunkedEncoding", closed: "_closed",
  complete: "complete", content_length: "_contentLength", corked: "_corked", destroyed: "destroyed", done: "_done",
  dumped: "_dumped", early: "_early", early_size: "_earlySize", end_callbacks: "_endCallbacks", errored: "_errored",
  events: "_events", finished: "finished", flush_error: "_flushError", has_body: "_hasBody", header: "_header",
  header_sent: "_headerSent", is_last_allowed: "maxRequestsOnConnectionReached", keep_alive: "shouldKeepAlive",
  keep_alive_timeout: "_keepAliveTimeout", last: "_last", lenient: "_lenient", mark: "_highWaterMark",
  message: "_httpMessage", method: "method", most_requests: "_maxRequestsPerSocket", need_drain: "_needDrain",
  no_coding: "_removedTE", no_connection: "_removedConnection", no_length: "_removedContLen",
  on_body_chunk: "_onBodyChunk", on_body_sent: "_onBodySent", on_pending: "_onPendingData", output: "_output",
  output_size: "outputSize", own: "_own", own_keep_alive: "_ownKeepAlive", parts: "_parts",
  parts_size: "_partsSize", reason: "statusMessage", rejects: "_rejectNonStandardBodyWrites", req: "req",
  request: "request", send_date: "sendDate", socket: "_socket", started: "_started", status: "statusCode",
  strict: "strictContentLength", trailer: "_trailer", unique: "_uniqueHeaders", url: "url", writable: "writable",
  write_head: "writeHead", written: "_written", on: "on", remove_listener: "removeListener",
  on_close: "close", on_drain: "drain", on_end: "end", on_error: "error",
  on_finish: "finish", on_free: "free", on_prefinish: "prefinish", on_response: "response", on_socket: "socket", on_timeout: "timeout",
}

/// What a realm that loaded the module keeps.
struct Http<'js> {
  n: Names<'js>,
  net: Object<'js>,
  emitter: Value<'js>,
  readable: Value<'js>,
  /// The prototypes of the classes.
  agent: Object<'js>,
  incoming: Object<'js>,
  outgoing: Object<'js>,
  response: Object<'js>,
  request: Object<'js>,
  server: Object<'js>,
  link: Object<'js>,
  /// Of sockets: the one they have, and the one while there is a link under them.
  plain_socket: Object<'js>,
  linked: Object<'js>,
  #[cfg(feature = "tls")]
  secure_agent: Object<'js>,
  #[cfg(feature = "tls")]
  secure_server: Object<'js>,
  /// Listeners that are the same for every object of theirs.
  freed: Value<'js>,
  /// `on` and `removeListener` of emitters, and of streams.
  own_on: [Value<'js>; 2],
  own_off: [Value<'js>; 2],
  emitters: Rc<super::events::emitter::Emitters<'js>>,
  agent_listened: Value<'js>,
  free_failed: Value<'js>,
  client: client::Listeners<'js>,
  answered: Value<'js>,
  lost: Value<'js>,
  connected: Value<'js>,
  listens: Value<'js>,
  no_encoding: Value<'js>,
  /// Methods that are looked for before they are called.
  add_line: Value<'js>,
  get_name: Value<'js>,
  /// `undefined` until there is `node:https`.
  secure_get_name: RefCell<Value<'js>>,
  write_head: Value<'js>,
  /// What option objects inherit: nothing, so that nobody can add to them all.
  nothing: Object<'js>,
  global: RefCell<Value<'js>>,
  #[cfg(feature = "tls")]
  secure_global: RefCell<Value<'js>>,
  /// The numbers that objects are told apart by, in a `WeakMap`.
  #[cfg(feature = "tls")]
  numbered: Object<'js>,
  #[cfg(feature = "tls")]
  last_number: Cell<f64>,
}

struct Loaded<'js>(Rc<Http<'js>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

fn http<'js>(ctx: &Ctx<'js>) -> Result<Rc<Http<'js>>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(Rc::clone(&loaded.0));
  }
  Err(rquickjs::Exception::throw_internal(ctx, "node:http is not loaded"))
}

/// Say that a class was called as a function, which Node means to stop allowing.
fn instance_warning(ctx: &Ctx<'_>, class: &str) -> Result<()> {
  let message = format!("Instantiating {class} without the 'new' keyword has been deprecated.");
  super::util::warn_once(ctx, "DEP0195", &message)
}

/// `Object.freeze({ __proto__: null })`
fn nothing<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let freeze: rquickjs::Function<'js> = ctx.globals().read::<Object<'js>>("Object")?.read("freeze")?;
  freeze.call((Object::new_proto(ctx.clone(), None)?,))
}

impl<'js> Http<'js> {
  /// `object.on(event, listener)`, or `removeListener`: without the call where the
  /// method is the emitter's own, which for these events does nothing else.
  fn listen(&self, object: &Object<'js>, on: bool, event: &Name<'js>, listener: &Value<'js>) -> Result<()> {
    let (how, own) = if on {
      (&self.n.on, &self.own_on)
    } else {
      (&self.n.remove_listener, &self.own_off)
    };
    let object = Ref::of(object.as_value());
    let method = object.get(how.id())?;
    let args = [Ref::of(event.value()), Ref::of(listener)];
    if !own.iter().any(|own| method.by_ref().is_same(Ref::of(own))) {
      return method.by_ref().call(object, &args).map(drop);
    }
    let ctx = listener.ctx();
    if on {
      self.emitters.add(ctx, object, args[0], args[1], false)
    } else {
      self.emitters.remove(ctx, object, args[0], args[1])
    }
  }

  /// `object.emit(event, ...args)`, in the same way. Answers whether it was heard.
  fn say(&self, object: &Object<'js>, event: &Name<'js>, args: &[Ref<'_, '_>]) -> Result<bool> {
    let ctx = object.ctx();
    let streams = super::streams::streams(ctx)?;
    let k = super::streams::K { ctx, s: &streams };
    k.emit(Ref::of(object.as_value()), event, args)
  }

  /// A copy of `options` that has what is its own and nothing else.
  fn bare(&self, options: &Value<'js>) -> Result<Object<'js>> {
    let copy = Object::new_proto(self.nothing.ctx().clone(), Some(&self.nothing))?;
    assign(&copy, options)?;
    Ok(copy)
  }
}

/// The agent of requests that name none.
fn usual_agent<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>) -> Result<Value<'js>> {
  let options = Object::new(ctx.clone())?;
  options.write("keepAlive", true)?;
  options.write("scheduling", "lifo")?;
  options.write("timeout", 5000)?;
  let class: Constructor<'js> = prototype.read("constructor")?;
  class.construct((options,))
}

fn is_name(value: &Value<'_>) -> Result<bool> {
  Ok(value.is_string() && wire::is_token(text_of(value)?.as_bytes()))
}

/// The memory of a view: where it begins and how long it is.
fn view<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<(*mut u8, usize)> {
  let expected = "an instance of Buffer, TypedArray, or DataView";
  let refuse = || check::invalid_type(ctx, name, expected, value);
  if value.as_object().is_none_or(rquickjs::Object::is_array_buffer) {
    return Err(refuse());
  }
  let bytes = crate::utils::bytes::ObjectBytes::from(ctx, value).map_err(|_| {
    let _ = ctx.catch();
    refuse()
  })?;
  let bytes = bytes.as_bytes(ctx)?;
  Ok((bytes.as_ptr().cast_mut(), bytes.len()))
}

/// Refuse to write to the memory of an immutable `ArrayBuffer`.
fn may_write<'js>(ctx: &Ctx<'js>, view: &Value<'js>, name: &str) -> Result<()> {
  let under: Object<'js> = view.get::<Object<'js>>()?.read("buffer")?;
  if check::truthy(&under.read("immutable")?)? {
    let reason = "must not be backed by an immutable ArrayBuffer";
    return Err(check::invalid_value(ctx, "TypeError", name, view, reason));
  }
  Ok(())
}

fn mask_of<'js>(ctx: &Ctx<'js>, key: &Value<'js>) -> Result<[u8; 4]> {
  let (at, length) = view(ctx, key, "mask")?;
  if length != 4 {
    return Err(check::invalid_value(
      ctx,
      "TypeError",
      "mask",
      key,
      "must be 4 bytes long",
    ));
  }
  // SAFETY: four bytes of a live view.
  #[allow(unsafe_code)]
  Ok(unsafe { at.cast::<[u8; 4]>().read_unaligned() })
}

/// `to[i] = from[i] ^ mask[i % 4]`. The two may be the same memory, or overlap as
/// two views of one buffer do, so it is only ever reached through the pointers.
#[allow(unsafe_code)]
fn mask_into(from: *const u8, to: *mut u8, length: usize, mask: [u8; 4]) {
  let wide = u64::from_ne_bytes([mask[0], mask[1], mask[2], mask[3], mask[0], mask[1], mask[2], mask[3]]);
  let whole = length - length % 8;
  // SAFETY: both are `length` bytes of live views, and nothing runs meanwhile that
  // could take them away.
  unsafe {
    if (to as usize) > from as usize && (to as usize) < from as usize + length {
      // From the end, where the one would be written over before it was read.
      for at in (0..length).rev() {
        *to.add(at) = *from.add(at) ^ mask[at % 4];
      }
      return;
    }
    for at in (0..whole).step_by(8) {
      let part = from.add(at).cast::<u64>().read_unaligned();
      to.add(at).cast::<u64>().write_unaligned(part ^ wide);
    }
    for at in whole..length {
      *to.add(at) = *from.add(at) ^ mask[at % 4];
    }
  }
}

const FUNCTIONS: &[(&str, i32, Native)] = &[
  ("_connectionListener", 1, server::CONNECTED),
  ("createServer", 2, |call| {
    let class: Constructor<'_> = http(call.ctx())?.server.read("constructor")?;
    class.construct((call.arg(0), call.arg(1)))
  }),
  ("get", 3, |call| {
    let class: Constructor<'_> = http(call.ctx())?.request.read("constructor")?;
    let request: Object<'_> = class.construct((call.arg(0), call.arg(1), call.arg(2)))?;
    invoke(&request, "end", &[])?;
    Ok(request.into_value())
  }),
  ("request", 3, |call| {
    let class: Constructor<'_> = http(call.ctx())?.request.read("constructor")?;
    class.construct((call.arg(0), call.arg(1), call.arg(2)))
  }),
  ("isValidHeaderName", 1, |call| call.answer(is_name(&call.arg(0))?)),
  ("isValidHeaderValue", 2, |call| {
    let ctx = call.ctx();
    let mut lenient = false;
    if let Some(options) = check::options(ctx, &call.arg(1), "options")? {
      let how: Value<'_> = options.read("httpValidation")?;
      if !how.is_undefined() {
        let said = if how.is_string() { text_of(&how)? } else { String::new() };
        if !matches!(said.as_str(), "strict" | "relaxed") {
          let reason = "must be one of: 'strict', 'relaxed'";
          return Err(check::invalid_value(
            ctx,
            "TypeError",
            "options.httpValidation",
            &how,
            reason,
          ));
        }
        lenient = said == "relaxed";
      }
    }
    let value = call.arg(0);
    let legal = !value.is_undefined() && !value.is_symbol() && wire::legal(&text_of(&value)?, lenient);
    call.answer(legal)
  }),
  ("setMaxIdleHTTPParsers", 1, |call| {
    // There are none: a parser here is a few words, made with its connection.
    check::integer(call.ctx(), &call.arg(0), "max", 1.0)?;
    call.undefined()
  }),
  ("websocketMask", 5, |call| {
    let ctx = call.ctx();
    let source = view(ctx, &call.arg(0), "source")?;
    let mask = mask_of(ctx, &call.arg(1))?;
    let output = view(ctx, &call.arg(2), "output")?;
    may_write(ctx, &call.arg(2), "output")?;
    #[allow(clippy::cast_precision_loss)] // The length of something in memory.
    let (room, most) = (output.1 as f64, source.1 as f64);
    let offset = check::between(ctx, &call.arg(3), "offset", 0.0, room)?;
    let length = check::between(ctx, &call.arg(4), "length", 0.0, most)?;
    if length > room - offset {
      let range = format!("<= {}", room - offset);
      return Err(check::out_of_range(ctx, "length", &range, &call.arg(4)));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the two.
    mask_into(source.0, output.0.wrapping_add(offset as usize), length as usize, mask);
    call.undefined()
  }),
  ("websocketUnmask", 2, |call| {
    let buffer = view(call.ctx(), &call.arg(0), "buffer")?;
    let mask = mask_of(call.ctx(), &call.arg(1))?;
    may_write(call.ctx(), &call.arg(0), "buffer")?;
    mask_into(buffer.0, buffer.0, buffer.1, mask);
    call.undefined()
  }),
  ("validateHeaderName", 2, |call| {
    let label = call.arg(1);
    let label = if check::truthy(&label)? {
      text_of(&label)?
    } else {
      "Header name".to_owned()
    };
    wire::check_name(call.ctx(), &call.arg(0), &label)?;
    call.undefined()
  }),
  ("validateHeaderValue", 3, |call| {
    let (name, value) = (text_of(&call.arg(0))?, call.arg(1));
    if value.is_undefined() {
      return Err(wire::no_value(call.ctx(), &name));
    }
    if !wire::legal(&text_of(&value)?, check::truthy(&call.arg(2))?) {
      let message = format!("Invalid character in header content [\"{name}\"]");
      return Err(super::coded(call.ctx(), "TypeError", "ERR_INVALID_CHAR", &message));
    }
    call.undefined()
  }),
];

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let net = super::net::namespace(ctx)?;
  let events = crate::modules::events_namespace(ctx)?;
  let emitter: Object<'js> = events.read("EventEmitter")?;
  let stream: Object<'js> = super::stream::stream_namespace(ctx)?.read("Stream")?;
  let readable = super::streams::streams(ctx)?.readable.clone();
  let under = |base: &Object<'js>| Object::new_proto(ctx.clone(), Some(base));
  let prototype = |class: &Object<'js>| class.read::<Object<'js>>("prototype");
  let undefined = || Value::new_undefined(ctx.clone());
  let own = |body: Native| native(ctx, "", 1, &[], body).map(rquickjs::Function::into_value);

  let [freed, agent_listened, free_failed] = agent::listeners(ctx)?;
  let agent = under(&prototype(&emitter)?)?;
  let outgoing = under(&prototype(&stream)?)?;
  let (response, request) = (under(&outgoing)?, under(&outgoing)?);
  let plain_socket = prototype(&net.read("Socket")?)?;
  let [link, linked] = link::define(ctx, &plain_socket)?;
  let mut http = Http {
    n: Names::new(ctx)?,
    #[cfg(feature = "tls")]
    secure_agent: under(&agent)?,
    #[cfg(feature = "tls")]
    secure_server: Object::new(ctx.clone())?,
    agent,
    incoming: under(&readable)?,
    outgoing,
    response,
    request,
    server: under(&prototype(&net.read("Server")?)?)?,
    link,
    linked,
    plain_socket,
    own_on: [prototype(&emitter)?.read("on")?, readable.read("on")?],
    own_off: [
      prototype(&emitter)?.read("removeListener")?,
      readable.read("removeListener")?,
    ],
    emitters: super::events::emitter::emitters(ctx)?,
    emitter: emitter.into_value(),
    readable: readable.read("constructor")?,
    freed,
    agent_listened,
    free_failed,
    client: client::listeners(ctx)?,
    answered: own(server::ANSWERED)?,
    lost: own(response::LOST)?,
    connected: own(server::CONNECTED)?,
    listens: own(server::LISTENING)?,
    no_encoding: own(server::NO_ENCODING)?,
    add_line: incoming::add_line(ctx)?,
    get_name: agent::get_name(ctx)?,
    secure_get_name: RefCell::new(undefined()),
    write_head: undefined(),
    nothing: nothing(ctx)?,
    global: RefCell::new(undefined()),
    #[cfg(feature = "tls")]
    secure_global: RefCell::new(undefined()),
    #[cfg(feature = "tls")]
    numbered: ctx.globals().read::<Constructor<'js>>("WeakMap")?.construct(())?,
    #[cfg(feature = "tls")]
    last_number: Cell::new(0.0),
    net: net.clone(),
  };

  let module = Object::new(ctx.clone())?;
  module.write("Agent", agent::define(ctx, &http)?)?;
  module.write("IncomingMessage", incoming::define(ctx, &http)?)?;
  module.write("OutgoingMessage", outgoing::define(ctx, &http, &stream)?)?;
  module.write("ServerResponse", response::define(ctx, &http)?)?;
  module.write("ClientRequest", client::define(ctx, &http)?)?;
  module.write("Server", server::define(ctx, &http)?)?;
  http.write_head = http.response.read("writeHead")?;
  let http = Rc::new(http);
  crate::utils::userdata::keep(ctx, Loaded(Rc::clone(&http)));
  http.global.replace(usual_agent(ctx, &http.agent)?);

  module.write("METHODS", wire::METHODS.to_vec())?;
  let codes = Object::new(ctx.clone())?;
  for (code, reason) in wire::REASONS {
    codes.set(*code, *reason)?;
  }
  module.write("STATUS_CODES", codes)?;
  methods(&module, true, FUNCTIONS)?;
  #[allow(clippy::cast_precision_loss)] // 16384.
  getter(&module, true, "maxHeaderSize", |call| {
    Ok(number(call.ctx(), server::MAX_HEADER as f64))
  })?;
  accessor(
    &module,
    true,
    "globalAgent",
    &[],
    |call| Ok(http_of(&call)?.global.borrow().clone()),
    Some(|call| {
      http_of(&call)?.global.replace(call.arg(0));
      call.undefined()
    }),
  )?;
  getter(&module, true, "WebSocket", |call| {
    call.ctx().globals().read("WebSocket")
  })?;
  getter(&module, true, "CloseEvent", |call| {
    call.ctx().globals().read("CloseEvent")
  })?;
  Ok(module)
}

fn http_of<'js>(call: &crate::utils::native::Call<'_, 'js>) -> Result<Rc<Http<'js>>> {
  http(call.ctx())
}

#[cfg(feature = "tls")]
pub(crate) mod secure {
  use super::super::bundled::bundled_module;
  use super::https::build;

  bundled_module!(
    /// `import https from 'node:https'`.
    HttpsModule,
    build,
    ["Agent", "Server", "createServer", "get", "globalAgent", "request"]
  );
}

bundled_module!(
  /// `import http from 'node:http'`.
  HttpModule,
  build,
  [
    "Agent",
    "ClientRequest",
    "CloseEvent",
    "IncomingMessage",
    "METHODS",
    "OutgoingMessage",
    "STATUS_CODES",
    "Server",
    "ServerResponse",
    "WebSocket",
    "_connectionListener",
    "createServer",
    "get",
    "globalAgent",
    "isValidHeaderName",
    "isValidHeaderValue",
    "maxHeaderSize",
    "request",
    "setMaxIdleHTTPParsers",
    "validateHeaderName",
    "validateHeaderValue",
    "websocketMask",
    "websocketUnmask"
  ]
);
