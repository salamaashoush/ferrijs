//! `http.IncomingMessage`, after Node 27's `lib/internal/http/incoming.js`.
//!
//! It is a stream only once something asks for what a stream does: most requests
//! have no body, and their handlers never look.

use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Array, Ctx, Function, IntoJs as _, Object, Result, Value};

use super::link::{HttpLink, HttpMessage};
use super::wire::{self, latin1};
use super::{Http, http, instance_warning};
use crate::buffer::Buffer;
use crate::node::check;
use crate::node::net::args::{emit, flag, invoke, made, number, once, this};
use crate::node::render::text_of;
use crate::node::streams::streams;
use crate::uncaught::tick;
use crate::utils::instance::instance;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, accessor, apply, class, methods, native};
use crate::utils::raw::{Name, Ref};

/// As much of a body as is kept for a message that nobody reads yet.
const AHEAD: f64 = 65536.0;

fn is(object: &Object<'_>, name: &Name<'_>) -> Result<bool> {
  let value = Ref::of(object.as_value()).get(name.id())?.into_value(object.ctx());
  check::truthy(&value)
}

fn get<'js>(object: &Object<'js>, name: &Name<'js>) -> Result<Value<'js>> {
  Ok(Ref::of(object.as_value()).get(name.id())?.into_value(object.ctx()))
}

/// Make a stream of it, with what has come of its body so far.
fn start<'js>(http: &Http<'js>, message: &Object<'js>) -> Result<()> {
  let (n, ctx) = (&http.n, message.ctx());
  if is(message, &n.started)? {
    return Ok(());
  }
  message.set(n.started.atom(), true)?;
  let (events, count) = (get(message, &n.events)?, message.read::<Value<'js>>("_eventsCount")?);
  let options = Object::new(ctx.clone())?;
  if let Some(socket) = get(message, &n.socket)?.as_object() {
    options.write("highWaterMark", socket.read::<Value<'js>>("readableHighWaterMark")?)?;
  }
  apply(&http.readable, message.as_value(), &[options.into_value()])?;
  if check::truthy(&count)? {
    message.write("_events", events)?;
    message.write("_eventsCount", count)?;
  }
  let early = get(message, &n.early)?;
  if let Some(early) = early.as_array() {
    message.set(n.early.atom(), Value::new_null(ctx.clone()))?;
    for part in early.iter::<Value<'js>>() {
      invoke(message, "push", &[part?])?;
    }
  }
  if is(message, &n.complete)? {
    invoke(message, "push", &[Value::new_null(ctx.clone())])?;
  }
  Ok(())
}

/// Let the connection be read on, or not.
pub(super) fn read_on<'js>(socket: &Object<'js>, on: bool) -> Result<()> {
  if let Some(link) = instance::<HttpLink<'js>>(socket.as_value()) {
    return link.borrow().read(on);
  }
  if on && (check::truthy(&socket.read("_paused")?)? || !check::truthy(&socket.read("readable")?)?) {
    return Ok(());
  }
  invoke(socket, if on { "resume" } else { "pause" }, &[])?;
  let handle: Value<'js> = socket.read("_handle")?;
  if let Some(handle) = handle.as_object()
    && handle.read::<Value<'js>>("read")?.is_function()
  {
    invoke(handle, "read", &[flag(socket.ctx(), on)])?;
  }
  Ok(())
}

fn socket_of<'js>(http: &Http<'js>, message: &Object<'js>) -> Result<Option<Object<'js>>> {
  Ok(get(message, &http.n.socket)?.into_object())
}

/// Some of its body came.
pub(super) fn take<'js>(http: &Http<'js>, message: &Object<'js>, bytes: &[u8]) -> Result<()> {
  let (n, ctx) = (&http.n, message.ctx());
  if is(message, &n.dumped)? {
    return Ok(());
  }
  let part = Buffer(bytes.to_vec()).into_js(ctx)?;
  let has_room = if is(message, &n.started)? {
    check::truthy(&invoke(message, "push", &[part])?)?
  } else {
    let early = if let Some(early) = get(message, &n.early)?.into_array() {
      early
    } else {
      let early = Array::new(ctx.clone())?;
      message.set(n.early.atom(), early.clone())?;
      early
    };
    early.set(early.len(), part)?;
    #[allow(clippy::cast_precision_loss)] // The length of something in memory.
    let size = get(message, &n.early_size)?.as_number().unwrap_or(0.0) + bytes.len() as f64;
    message.set(n.early_size.atom(), size)?;
    size < AHEAD
  };
  if !has_room && let Some(socket) = socket_of(http, message)? {
    read_on(&socket, false)?;
  }
  Ok(())
}

/// All of it is here.
pub(super) fn finish<'js>(http: &Http<'js>, message: &Object<'js>, trailers: &[(&[u8], &[u8])]) -> Result<()> {
  let (n, ctx) = (&http.n, message.ctx());
  message.set(n.complete.atom(), true)?;
  if !trailers.is_empty() {
    let list = wire::trailers_of(ctx, trailers)?;
    #[allow(clippy::cast_precision_loss)] // The lines of one block.
    let count = number(ctx, (trailers.len() * 2) as f64);
    invoke(message, "_addHeaderLines", &[list, count])?;
  }
  if is(message, &n.started)? {
    invoke(message, "push", &[Value::new_null(ctx.clone())])?;
  }
  match socket_of(http, message)? {
    Some(socket) => read_on(&socket, true),
    None => Ok(()),
  }
}

/// Let what nobody will read go by.
pub(super) fn dump<'js>(http: &Http<'js>, message: &Object<'js>) -> Result<()> {
  let n = &http.n;
  if is(message, &n.dumped)? {
    return Ok(());
  }
  message.set(n.dumped.atom(), true)?;
  if !is(message, &n.started)? {
    message.set(n.early.atom(), Value::new_null(message.ctx().clone()))?;
    // It was held back for the reader that will not come.
    return match socket_of(http, message)? {
      Some(socket) if !is(message, &n.complete)? => read_on(&socket, true),
      _ => Ok(()),
    };
  }
  let data = "data".into_js(message.ctx())?;
  invoke(message, "removeAllListeners", &[data])?;
  let left: Value<'js> = message.read("readableLength")?;
  if is(message, &n.complete)? && !is(message, &n.destroyed)? && left.as_number() == Some(0.0) {
    // There is only its end to be heard, and that is heard at once.
    return invoke(message, "read", &[number(message.ctx(), 0.0)]).map(drop);
  }
  invoke(message, "resume", &[]).map(drop)
}

/// Whether nobody has begun to read it.
pub(super) fn is_unread<'js>(http: &Http<'js>, message: &Object<'js>) -> Result<bool> {
  if !is(message, &http.n.started)? {
    return Ok(true);
  }
  // Neither flowing nor paused by anybody, and not read from.
  let flowing: Value<'js> = message.read("readableFlowing")?;
  Ok(flowing.is_null() && !check::truthy(&message.read("readableDidRead")?)?)
}

// ---- headers

/// One of `rawHeaders`, joined with others of its name. `name` is in lower case.
pub(super) fn raw_header<'js>(message: &Object<'js>, name: &str) -> Result<Option<String>> {
  let raw: Value<'js> = message.read("rawHeaders")?;
  let Some(raw) = raw.as_array() else { return Ok(None) };
  let mut found: Option<String> = None;
  for at in (0..raw.len()).step_by(2) {
    if !text_of(&raw.get(at)?)?.eq_ignore_ascii_case(name) {
      continue;
    }
    let value = text_of(&raw.get(at + 1)?)?;
    found = Some(match found {
      Some(before) => format!("{before}, {value}"),
      None => value,
    });
  }
  Ok(found)
}

fn first_of<'js>(raw: &Array<'js>, count: &Value<'js>) -> usize {
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It saturates.
  count
    .as_number()
    .map_or(raw.len(), |count| raw.len().min(count.max(0.0) as usize))
}

/// The four views of what came, made when they are first looked at.
#[derive(Clone, Copy)]
struct View {
  name: &'static str,
  kept: &'static str,
  raw: &'static str,
  count: &'static str,
  add: &'static str,
}

const VIEWS: [View; 4] = [
  View {
    name: "headers",
    kept: "_headersMade",
    raw: "rawHeaders",
    count: "_headersCount",
    add: "_addHeaderLine",
  },
  View {
    name: "headersDistinct",
    kept: "_distinct",
    raw: "rawHeaders",
    count: "_headersCount",
    add: "_addHeaderLineDistinct",
  },
  View {
    name: "trailers",
    kept: "_trailersMade",
    raw: "rawTrailers",
    count: "_trailersCount",
    add: "_addHeaderLine",
  },
  View {
    name: "trailersDistinct",
    kept: "_trailersDistinct",
    raw: "rawTrailers",
    count: "_trailersCount",
    add: "_addHeaderLineDistinct",
  },
];

fn view<'js>(call: &Call<'_, 'js>, view: View) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let message = this(call)?;
  let known: Value<'js> = message.get(view.kept)?;
  if known.is_object() {
    return Ok(known);
  }
  let http = http(ctx)?;
  // Unless a subclass adds them some other way.
  let ours = message.get::<_, Value<'js>>(view.add)? == http.add_line;
  let join = check::truthy(&message.read("joinDuplicateHeaders")?)?;
  let made = if let Some(held) = instance::<HttpMessage>(message.as_value()).filter(|_| ours && view.name == "headers")
  {
    held.borrow().headers(ctx, join)?
  } else {
    let raw: Value<'js> = message.get(view.raw)?;
    let raw = raw.into_array().map_or_else(|| Array::new(ctx.clone()), Ok)?;
    let most = first_of(&raw, &message.get(view.count)?);
    if ours {
      wire::gather(ctx, &raw, most, join)?
    } else {
      let made = Object::new_proto(ctx.clone(), None)?;
      for at in (0..most).step_by(2) {
        let line = [raw.get(at)?, raw.get(at + 1)?, made.clone().into_value()];
        invoke(&message, view.add, &line)?;
      }
      made
    }
  };
  message.prop(view.kept, Property::from(made.clone()).writable().configurable())?;
  Ok(made.into_value())
}

fn put_view<'js>(call: &Call<'_, 'js>, view: View) -> Result<Value<'js>> {
  this(call)?.prop(view.kept, Property::from(call.arg(0)).writable().configurable())?;
  call.undefined()
}

const ADD_LINE: Native = |call| {
  let (name, value) = (text_of(&call.arg(0))?.to_lowercase(), call.arg(1));
  let into: Object<'_> = call.arg(2).get()?;
  let known: Value<'_> = into.get(name.as_str())?;
  if name == "set-cookie" {
    match known.as_array() {
      Some(list) => list.set(list.len(), value)?,
      None => into.set(name, vec![value])?,
    }
  } else if known.is_undefined() {
    into.set(name, value)?;
  } else if !wire::is_single(&name) || check::truthy(&this(&call)?.read("joinDuplicateHeaders")?)? {
    let between = if name == "cookie" { "; " } else { ", " };
    let joined = format!("{}{between}{}", text_of(&known)?, text_of(&value)?);
    into.set(name, joined)?;
  }
  call.undefined()
};

const ADD_LINES: Native = |call| {
  let ctx = call.ctx();
  let message = this(&call)?;
  let (lines, count) = (call.arg(0), call.arg(1));
  let Some(raw) = lines.as_array().filter(|lines| !lines.is_empty()) else {
    return call.undefined();
  };
  let done = check::truthy(&message.read("complete")?)?;
  let of = VIEWS[if done { 2 } else { 0 }];
  message.set(of.raw, lines.clone())?;
  message.prop(of.count, Property::from(count.clone()).writable().configurable())?;
  let known: Value<'_> = message.get(of.kept)?;
  if known.is_object() {
    for at in (0..first_of(raw, &count)).step_by(2) {
      invoke(
        &message,
        "_addHeaderLine",
        &[raw.get(at)?, raw.get(at + 1)?, known.clone()],
      )?;
    }
  }
  Value::new_undefined(ctx.clone()).get()
};

/// Fill in a message made for a head that was read.
pub(super) fn describe(message: &Object<'_>, head: &wire::Head<'_>) -> Result<()> {
  let ctx = message.ctx();
  // What the prototype says already is left to it.
  if head.minor != 1 {
    message.write("httpVersionMinor", head.minor)?;
    message.write("httpVersion", "1.0")?;
  }
  if head.upgrade {
    message.write("upgrade", true)?;
  }
  if head.method.is_empty() {
    message.write("statusCode", head.status)?;
    message.write("statusMessage", latin1(ctx, head.reason)?)?;
  } else {
    message.write("method", head.method)?;
    message.write("url", latin1(ctx, head.url)?)?;
  }
  let raw = wire::raw_fields(ctx, head.text, &head.fields)?;
  #[allow(clippy::cast_precision_loss)] // The lines of one block.
  let count = number(ctx, raw.len() as f64);
  invoke(message, "_addHeaderLines", &[raw.into_value(), count]).map(drop)
}

// ---- its end

/// `error` where somebody listens for one: without a listener it would end the
/// program, over a body the script may have no interest in.
fn tell<'js>(ctx: &Ctx<'js>, message: &Object<'js>, error: &Value<'js>, done: &Value<'js>) -> Result<()> {
  let count = invoke(message, "listenerCount", &["error".into_js(ctx)?])?;
  let undefined = Value::new_undefined(ctx.clone());
  let args = if check::truthy(&count)? {
    vec![error.clone()]
  } else {
    Vec::new()
  };
  apply(done, &undefined, &args).map(drop)
}

fn tell_later<'js>(ctx: &Ctx<'js>, message: &Object<'js>, error: &Value<'js>, done: &Value<'js>) -> Result<()> {
  tick(
    ctx,
    |ctx, args| {
      let message: Object<'_> = args[0].to_value(ctx).get()?;
      tell(ctx, &message, &args[1].to_value(ctx), &args[2].to_value(ctx))
    },
    &[Ref::of(message.as_value()), Ref::of(error), Ref::of(done)],
  )
}

const DESTROY: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let message = this(&call)?;
  let (error, done) = (call.arg(0), call.arg(1));
  if !check::truthy(&message.read("readableEnded")?)? || !is(&message, &http.n.complete)? {
    message.write("aborted", true)?;
    emit(&message, ("aborted",))?;
    abort_signal(&message)?;
  }
  let aborted = check::truthy(&message.read("aborted")?)?;
  let socket = socket_of(&http, &message)?;
  if aborted
    && let Some(socket) = socket
    && !check::truthy(&socket.read("destroyed")?)?
  {
    invoke(&socket, "destroy", std::slice::from_ref(&error))?;
    let is_link = instance::<HttpLink<'_>>(socket.as_value()).is_some();
    if is_link || check::truthy(&socket.read("closed")?)? {
      tell_later(ctx, &message, &error, &done)?;
      return call.undefined();
    }
    // The socket's own error is the better one, where it has any.
    let closed = native(
      ctx,
      "",
      0,
      &[message.into_value(), error, done, socket.clone().into_value()],
      |call| {
        let socket: Object<'_> = call.held_as(3)?;
        let mut error: Value<'_> = socket.read("errored")?;
        if !check::truthy(&error)? {
          error = call.held(1);
        }
        tell_later(call.ctx(), &call.held_as(0)?, &error, &call.held(2))?;
        call.undefined()
      },
    )?;
    once(&socket, "close", closed)?;
  } else if !check::truthy(&error)? && !aborted {
    apply(&done, &call.undefined()?, &[])?;
  } else {
    tell_later(ctx, &message, &error, &done)?;
  }
  call.undefined()
};

// ---- `message.signal`

/// Stop following the connection: what happens to it is no longer this
/// message's business.
pub(super) fn drop_signal(message: &Object<'_>) -> Result<()> {
  let held: Value<'_> = message.read("_signalHeld")?;
  message.write("_signalDone", true)?;
  if let Some(held) = held.as_array() {
    let socket: Object<'_> = held.get(0)?;
    invoke(
      &socket,
      "removeListener",
      &["close".into_js(message.ctx())?, held.get(1)?],
    )?;
    message.remove("_signalHeld")?;
  }
  Ok(())
}

fn abort_signal(message: &Object<'_>) -> Result<()> {
  let controller: Value<'_> = message.read("_abortController")?;
  let Some(controller) = controller.as_object() else {
    return Ok(());
  };
  drop_signal(message)?;
  invoke(controller, "abort", &[]).map(drop)
}

const SIGNAL: Native = |call| {
  let ctx = call.ctx();
  let message = this(&call)?;
  let known: Value<'_> = message.read("_abortController")?;
  if let Some(controller) = known.as_object() {
    return controller.read("signal");
  }
  let class: Constructor<'_> = ctx.globals().read("AbortController")?;
  let controller: Object<'_> = class.construct(())?;
  message.prop(
    "_abortController",
    Property::from(controller.clone()).writable().configurable(),
  )?;
  let is = |name: &str| check::truthy(&message.get(name)?);
  if is("destroyed")? && !(is("readableEnded")? && is("complete")?) {
    invoke(&controller, "abort", &[])?;
  } else if !is("_signalDone")? {
    let socket: Value<'_> = message.read("socket")?;
    if let Some(socket) = socket.as_object() {
      if check::truthy(&socket.read("destroyed")?)? {
        abort_signal(&message)?;
      } else {
        let closed = native(ctx, "", 0, &[message.clone().into_value()], |call| {
          abort_signal(&call.held_as(0)?)?;
          call.undefined()
        })?;
        once(socket, "close", closed.clone())?;
        let held = vec![socket.clone().into_value(), closed.into_value()];
        message.prop("_signalHeld", Property::from(held).writable().configurable())?;
      }
    }
  }
  controller.read("signal")
};

// ---- the class

const INCOMING: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let Some(message) = made(&call, &http.incoming)? else {
    instance_warning(ctx, "IncomingMessage")?;
    let class: Constructor<'_> = http.incoming.read("constructor")?;
    return class.construct((call.arg(0),));
  };
  let socket = call.arg(0);
  message.set(http.n.socket.atom(), socket)?;
  message.write("url", "")?;
  message.write("method", Value::new_null(ctx.clone()))?;
  Ok(message.into_value())
};

const METHODS: &[(&str, i32, Native)] = &[
  ("_read", 0, |call| {
    let http = http(call.ctx())?;
    let message = this(&call)?;
    message.write("_consuming", true)?;
    if let Some(socket) = socket_of(&http, &message)? {
      read_on(&socket, true)?;
    }
    call.undefined()
  }),
  ("destroy", 1, |call| {
    let http = http(call.ctx())?;
    let message = this(&call)?;
    let error = call.arg(0);
    if !is(&message, &http.n.started)? {
      // Nobody has looked at it, so there is nobody to tell.
      if is(&message, &http.n.complete)? && !check::truthy(&error)? {
        return Ok(call.this());
      }
      start(&http, &message)?;
    }
    let destroy: Value<'_> = streams(call.ctx())?.readable.read("destroy")?;
    apply(&destroy, &call.this(), &[error])
  }),
  ("_destroy", 2, DESTROY),
  ("_dump", 0, |call| {
    dump(&*http(call.ctx())?, &this(&call)?)?;
    call.undefined()
  }),
  ("_dumpAndCloseReadable", 0, |call| {
    let http = http(call.ctx())?;
    let message = this(&call)?;
    message.set(http.n.dumped.atom(), true)?;
    start(&http, &message)?;
    let state: Object<'_> = message.read("_readableState")?;
    for name in ["ended", "endEmitted", "destroyed", "closed", "closeEmitted"] {
      state.set(name, true)?;
    }
    call.undefined()
  }),
  ("_addHeaderLines", 2, ADD_LINES),
  ("_addHeaderLineDistinct", 3, |call| {
    let name = text_of(&call.arg(0))?.to_lowercase();
    let into: Object<'_> = call.arg(2).get()?;
    let known: Value<'_> = into.get(name.as_str())?;
    match known.as_array() {
      Some(list) => list.set(list.len(), call.arg(1))?,
      None => into.set(name, vec![call.arg(1)])?,
    }
    call.undefined()
  }),
  ("setTimeout", 2, |call| {
    let message = this(&call)?;
    if check::truthy(&call.arg(1))? {
      invoke(&message, "on", &["timeout".into_js(call.ctx())?, call.arg(1)])?;
    }
    let socket: Object<'_> = message.read("socket")?;
    invoke(&socket, "setTimeout", &[call.arg(0)])?;
    Ok(call.this())
  }),
];

/// What makes a stream of a message, and then does what it did.
const STREAMED: &[&str] = &[
  "on",
  "addListener",
  "once",
  "prependListener",
  "prependOnceListener",
  "read",
  "pipe",
  "pause",
  "resume",
  "setEncoding",
  "unshift",
  "push",
  "wrap",
  "iterator",
  "map",
  "filter",
  "forEach",
  "toArray",
  "some",
  "find",
  "every",
  "flatMap",
  "drop",
  "take",
  "reduce",
  "compose",
  "isPaused",
  "unpipe",
];

const STREAMED_FIELDS: &[&str] = &[
  "_readableState",
  "readable",
  "readableEnded",
  "readableFlowing",
  "readableLength",
  "readableHighWaterMark",
  "readableObjectMode",
  "readableEncoding",
  "readableAborted",
  "readableDidRead",
  "destroyed",
  "closed",
  "errored",
];

fn stream_methods<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>, readable: &Object<'js>) -> Result<()> {
  let through: Native = |call| {
    start(&*http(call.ctx())?, &this(&call)?)?;
    let answer = call.pass_on(call.held_ref(0), call.this_ref(), 0)?;
    Ok(call.give(answer))
  };
  for name in STREAMED {
    let own: Value<'js> = readable.get(*name)?;
    if own.is_function() {
      let method = native(ctx, name, 0, &[own], through)?;
      prototype.prop(*name, Property::from(method).writable().configurable())?;
    }
  }
  let symbol = rquickjs::atom::PredefinedAtom::SymbolAsyncIterator;
  let own: Value<'js> = readable.get(symbol)?;
  let iterate = native(ctx, "[Symbol.asyncIterator]", 0, &[own], through)?;
  prototype.prop(symbol, Property::from(iterate).writable().configurable())?;

  let describe: Function<'js> = ctx
    .globals()
    .read::<Object<'js>>("Object")?
    .read("getOwnPropertyDescriptor")?;
  for name in STREAMED_FIELDS {
    let own: Value<'js> = describe.call((readable.clone(), *name))?;
    let part = |part: &str| match own.as_object() {
      Some(own) => own.get(part),
      None => Ok(Value::new_undefined(ctx.clone())),
    };
    let held = [part("get")?, part("set")?, name.into_js(ctx)?];
    accessor(
      prototype,
      false,
      name,
      &held,
      |call| {
        let message = this(&call)?;
        let is_ours = is(&message, &http(call.ctx())?.n.started)?;
        start(&*http(call.ctx())?, &message)?;
        let read = call.held(0);
        if read.is_function() {
          return apply(&read, &call.this(), &[]);
        }
        // The stream has put its own in the place of this one by now.
        if is_ours {
          call.undefined()
        } else {
          message.get(call.held(2))
        }
      },
      Some(|call| {
        let write = call.held(1);
        if write.is_function() {
          return apply(&write, &call.this(), &[call.arg(0)]);
        }
        let own = Property::from(call.arg(0)).writable().configurable().enumerable();
        this(&call)?.prop(rquickjs::Atom::from_value(call.ctx().clone(), &call.held(2))?, own)?;
        call.undefined()
      }),
    )?;
  }
  Ok(())
}

const SOCKET: Native = |call| {
  let http = http(call.ctx())?;
  super::link::real_socket(call.ctx(), get(&this(&call)?, &http.n.socket)?)
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, http: &Http<'js>) -> Result<Function<'js>> {
  let prototype = &http.incoming;
  let null = Value::new_null(ctx.clone());
  let none = Array::new(ctx.clone())?.into_value();
  // On the prototype, so that a message starts as few properties as it can.
  let start: [(&str, Value<'js>); 16] = [
    ("httpVersionMajor", number(ctx, 1.0)),
    ("httpVersionMinor", number(ctx, 1.0)),
    ("httpVersion", "1.1".into_js(ctx)?),
    ("joinDuplicateHeaders", flag(ctx, false)),
    ("aborted", flag(ctx, false)),
    ("complete", flag(ctx, false)),
    ("upgrade", flag(ctx, false)),
    ("statusCode", null.clone()),
    ("statusMessage", null.clone()),
    ("method", null.clone()),
    ("_consuming", flag(ctx, false)),
    ("_dumped", flag(ctx, false)),
    ("_socket", null.clone()),
    ("_early", null),
    ("_started", flag(ctx, false)),
    ("rawTrailers", none),
  ];
  for (name, value) in start {
    prototype.prop(name, Property::from(value).writable().configurable())?;
  }
  methods(prototype, true, METHODS)?;
  prototype.prop(
    "_addHeaderLine",
    Property::from(http.add_line.clone()).writable().configurable(),
  )?;
  stream_methods(ctx, prototype, &streams(ctx)?.readable)?;
  const READ: [Native; 4] = [
    |call| view(&call, VIEWS[0]),
    |call| view(&call, VIEWS[1]),
    |call| view(&call, VIEWS[2]),
    |call| view(&call, VIEWS[3]),
  ];
  const WRITE: [Native; 4] = [
    |call| put_view(&call, VIEWS[0]),
    |call| put_view(&call, VIEWS[1]),
    |call| put_view(&call, VIEWS[2]),
    |call| put_view(&call, VIEWS[3]),
  ];
  for (at, one) in VIEWS.iter().enumerate() {
    accessor(prototype, true, one.name, &[], READ[at], Some(WRITE[at]))?;
  }
  accessor(
    prototype,
    true,
    "rawHeaders",
    &[],
    |call| {
      let message = this(&call)?;
      let known: Value<'_> = message.read("_rawHeaders")?;
      if known.is_object() {
        return Ok(known);
      }
      let raw = match instance::<HttpMessage>(message.as_value()) {
        Some(held) => held.borrow().raw_headers(call.ctx())?,
        None => Array::new(call.ctx().clone())?,
      };
      message.prop("_rawHeaders", Property::from(raw.clone()).writable().configurable())?;
      Ok(raw.into_value())
    },
    Some(|call| {
      let own = Property::from(call.arg(0)).writable().configurable();
      this(&call)?.prop("_rawHeaders", own)?;
      call.undefined()
    }),
  )?;
  for name in ["socket", "connection", "client"] {
    accessor(
      prototype,
      true,
      name,
      &[],
      SOCKET,
      Some(|call| {
        this(&call)?.write("_socket", call.arg(0))?;
        call.undefined()
      }),
    )?;
  }
  accessor(prototype, false, "signal", &[], SIGNAL, None)?;
  let incoming = class(ctx, "IncomingMessage", 1, prototype, &[], INCOMING)?;
  incoming.set_prototype(http.readable.as_object())?;
  Ok(incoming)
}

/// `_addHeaderLine`, which is looked for before it is called.
pub(super) fn add_line<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  Ok(native(ctx, "_addHeaderLine", 3, &[], ADD_LINE)?.into_value())
}
