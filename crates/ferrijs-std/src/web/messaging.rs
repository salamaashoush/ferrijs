//! `MessageChannel`, the events a host or a library constructs by name, and
//! `reportError`.
//!
//! Both ends of a channel are in this realm: there is no worker to hand a
//! port to, so transferring one is a `DataCloneError`.

use std::collections::VecDeque;

use rquickjs::class::Trace;
use rquickjs::function::Constructor;
use rquickjs::object::{Accessor, Property};
use rquickjs::{ArrayBuffer, Class, Ctx, Function, JsLifetime, Object, Result, Value};

use crate::events::event_target::task;
use crate::events::extended::{define, hidden, tag};
use crate::events::{Event, Listeners};
use crate::node::worker_threads::{Mark, Marked, not_a_port};
use crate::utils::native::{Call, Native, apply, class, methods, native};

pub(crate) const NAMES: &[&str] = &[
  "CloseEvent",
  "ErrorEvent",
  "MessageChannel",
  "MessageEvent",
  "MessagePort",
  "PromiseRejectionEvent",
];

/// What a port keeps beside its listeners.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
struct Port<'js> {
  /// The other end, until either is closed.
  peer: Option<Object<'js>>,
  queue: VecDeque<Value<'js>>,
  started: bool,
}

const PORT: &str = "ferrijs.port";

fn port<'js>(object: &Object<'js>) -> Result<Class<'js, Port<'js>>> {
  let ctx = object.ctx();
  object
    .get::<_, Option<Class<'js, Port<'js>>>>(hidden(ctx, PORT)?)?
    .ok_or_else(|| rquickjs::Exception::throw_type(ctx, "Illegal invocation"))
}

fn instance<'js>(call: &Call<'_, 'js>) -> Result<Object<'js>> {
  call
    .this()
    .into_object()
    .ok_or_else(|| rquickjs::Exception::throw_type(call.ctx(), "Illegal invocation"))
}

fn uncloneable<'js>(ctx: &Ctx<'js>, what: &str) -> rquickjs::Error {
  let made = (|| {
    let class: Constructor<'js> = ctx.globals().get("DOMException")?;
    class.construct::<_, Value<'js>>((format!("{what} could not be transferred"), "DataCloneError"))
  })();
  match made {
    Ok(error) => ctx.throw(error),
    Err(error) => error,
  }
}

/// Every value to transfer, each once and each a buffer that is still there.
pub(super) fn transferred<'js>(ctx: &Ctx<'js>, options: &Value<'js>) -> Result<Vec<Object<'js>>> {
  let mut list = options.clone();
  if let Some(options) = options.as_object().filter(|_| !options.is_array()) {
    list = options.get("transfer")?;
  }
  if list.is_undefined() || list.is_null() {
    return Ok(Vec::new());
  }
  let from: Function<'js> = ctx.globals().get::<_, Object<'js>>("Array")?.get("from")?;
  let kept = Marked::of(ctx, Mark::Untransferable);
  let mut buffers: Vec<Object<'js>> = Vec::new();
  for item in from.call::<_, Vec<Value<'js>>>((list,))? {
    let buffer = item
      .as_object()
      .filter(|item| ArrayBuffer::from_object((*item).clone()).is_some());
    let Some(buffer) = buffer else {
      return Err(uncloneable(ctx, "a value that is not a live ArrayBuffer"));
    };
    if let Some(kept) = &kept
      && kept.has(buffer.as_value())?
    {
      return Err(super::clone::unsupported(ctx, "transfer"));
    }
    if buffer.get::<_, bool>("detached")? {
      return Err(uncloneable(ctx, "a value that is not a live ArrayBuffer"));
    }
    if buffers.contains(buffer) {
      return Err(uncloneable(ctx, "a value listed twice"));
    }
    buffers.push(buffer.clone());
  }
  Ok(buffers)
}

/// Leave the buffers that were transferred without their memory.
pub(super) fn give_up(buffers: &[Object<'_>]) -> Result<()> {
  for buffer in buffers {
    apply(&buffer.get("transfer")?, buffer.as_value(), &[])?;
  }
  Ok(())
}

/// The next message that waits at `target`, without an event.
pub(crate) fn take<'js>(target: &Value<'js>) -> Result<Option<Value<'js>>> {
  let ctx = target.ctx();
  let port = match target.as_object() {
    Some(object) => object.get::<_, Option<Class<'js, Port<'js>>>>(hidden(ctx, PORT)?)?,
    None => None,
  };
  let port = port.ok_or_else(|| not_a_port(ctx))?;
  let message = port.borrow_mut().queue.pop_front();
  Ok(message)
}

/// Deliver one message, as a task of its own.
fn schedule(target: &Object<'_>) -> Result<()> {
  let ctx = target.ctx();
  let deliver = native(ctx, "", 0, &[target.clone().into_value()], |call| {
    let target: Object<'_> = call.held_as(0)?;
    let message = port(&target)?.borrow_mut().queue.pop_front();
    if let Some(message) = message {
      let ctx = call.ctx();
      let init = Object::new(ctx.clone())?;
      init.set("data", message)?;
      let class: Constructor<'_> = ctx.globals().get("MessageEvent")?;
      tell(&target, class.construct(("message", init))?)?;
    }
    call.undefined()
  })?;
  task(ctx, deliver.into_value())
}

fn tell<'js>(target: &Object<'js>, event: Object<'js>) -> Result<()> {
  if let (Some(listeners), Some(event)) = (Listeners::of(target), Class::<Event<'js>>::from_object(&event)) {
    listeners.dispatch(target.ctx(), target.as_value(), &event)?;
  }
  Ok(())
}

fn post<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let own = port(&instance(&call)?)?;
  if call.count() == 0 {
    return Err(rquickjs::Exception::throw_type(ctx, "postMessage requires a message"));
  }
  let buffers = transferred(ctx, &call.arg(1))?;
  let message = super::clone::clone(ctx, &call.arg(0))?;
  give_up(&buffers)?;
  let peer = own.borrow().peer.clone();
  if let Some(peer) = peer {
    let other = port(&peer)?;
    other.borrow_mut().queue.push_back(message);
    if other.borrow().started {
      schedule(&peer)?;
    }
  }
  call.undefined()
}

fn start(target: &Object<'_>) -> Result<()> {
  let own = port(target)?;
  let waiting = {
    let mut own = own.borrow_mut();
    if own.started {
      return Ok(());
    }
    own.started = true;
    own.queue.len()
  };
  (0..waiting).try_for_each(|_| schedule(target))
}

fn close(target: &Object<'_>) -> Result<()> {
  let own = port(target)?;
  let peer = {
    let mut own = own.borrow_mut();
    own.queue.clear();
    own.peer.take()
  };
  let Some(peer) = peer else {
    return Ok(());
  };
  port(&peer)?.borrow_mut().peer = None;
  let tell_peer = native(peer.ctx(), "", 0, &[peer.clone().into_value()], |call| {
    let event = Class::instance(call.ctx().clone(), Event::trusted("close"))?;
    let target: Object<'_> = call.held_as(0)?;
    if let Some(listeners) = Listeners::of(&target) {
      listeners.dispatch(call.ctx(), target.as_value(), &event)?;
    }
    call.undefined()
  })?;
  task(peer.ctx(), tell_peer.into_value())
}

const METHODS: &[(&str, i32, Native)] = &[
  ("postMessage", 1, post),
  ("start", 0, |call| {
    start(&instance(&call)?)?;
    call.undefined()
  }),
  ("close", 0, |call| {
    close(&instance(&call)?)?;
    call.undefined()
  }),
];

/// `onmessage` and its like.
fn handlers<'js>(prototype: &Object<'js>) -> Result<()> {
  for kind in ["message", "messageerror", "close"] {
    let listeners = |target: &Object<'js>| {
      Listeners::of(target).ok_or_else(|| rquickjs::Exception::throw_type(target.ctx(), "Illegal invocation"))
    };
    prototype.prop(
      format!("on{kind}"),
      Accessor::new(
        move |ctx: Ctx<'js>, this: rquickjs::function::This<Object<'js>>| -> Result<Value<'js>> {
          Ok(listeners(&this)?.handler(kind).unwrap_or_else(|| Value::new_null(ctx)))
        },
        move |this: rquickjs::function::This<Object<'js>>, value: Value<'js>| -> Result<()> {
          listeners(&this)?.set_handler(kind, value);
          if kind == "message" { start(&this) } else { Ok(()) }
        },
      )
      .configurable()
      .enumerable(),
    )?;
  }
  Ok(())
}

fn make_channel<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  if !call.this_ref().is_function() {
    return Err(rquickjs::Exception::throw_type(
      ctx,
      "Class constructor MessageChannel cannot be invoked without 'new'",
    ));
  }
  let Some(made) = call.made(&call.held_as(0)?)? else {
    return call.undefined();
  };
  let (target, prototype): (Constructor<'js>, Object<'js>) = (call.held_as(1)?, call.held_as(2)?);
  let make = || -> Result<Object<'js>> {
    let object: Object<'js> = target.construct(())?;
    object.set_prototype(Some(&prototype))?;
    let port = Port {
      peer: None,
      queue: VecDeque::new(),
      started: false,
    };
    object.prop(hidden(ctx, PORT)?, Property::from(Class::instance(ctx.clone(), port)?))?;
    Ok(object)
  };
  let (one, other) = (make()?, make()?);
  port(&one)?.borrow_mut().peer = Some(other.clone());
  port(&other)?.borrow_mut().peer = Some(one.clone());
  made.prop("port1", Property::from(one).enumerable())?;
  made.prop("port2", Property::from(other).enumerable())?;
  call.answer(made)
}

/// # Errors
///
/// Propagates the global reads and writes.
pub fn install(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();
  define(
    ctx,
    &["CloseEvent", "ErrorEvent", "MessageEvent", "PromiseRejectionEvent"],
  )?;
  let target: Object<'_> = globals.get("EventTarget")?;
  let prototype = Object::new_proto(ctx.clone(), Some(&target.get::<_, Object<'_>>("prototype")?))?;
  methods(&prototype, true, METHODS)?;
  handlers(&prototype)?;
  tag(&prototype, "MessagePort")?;
  let ports = class(ctx, "MessagePort", 0, &prototype, &[], |call| {
    Err(rquickjs::Exception::throw_type(call.ctx(), "Illegal constructor"))
  })?;
  ports.set_prototype(Some(&target))?;
  let channels = Object::new(ctx.clone())?;
  tag(&channels, "MessageChannel")?;
  let held = [target.into_value(), prototype.into_value()];
  let channel = class(ctx, "MessageChannel", 0, &channels, &held, make_channel)?;
  for (name, class) in [("MessagePort", ports), ("MessageChannel", channel)] {
    globals.prop(name, Property::from(class).writable().configurable())?;
  }
  Ok(())
}

/// `reportError(value)`: what a throw nothing caught does, without the throw.
pub(crate) fn report_error<'js>(ctx: Ctx<'js>, error: Value<'js>) {
  crate::uncaught::report(&ctx, error);
}
