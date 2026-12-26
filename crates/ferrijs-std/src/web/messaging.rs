//! `MessageChannel` and `BroadcastChannel`, the events a host or a library constructs by
//! name, and `reportError`.
//!
//! An end of a channel may be in another realm, on another thread; `post` is what goes
//! over. A port hears both ways that Node has: `addEventListener` with an event, and
//! `on` with what was posted.

use std::cell::Cell;
use std::rc::Rc;

use rquickjs::atom::PredefinedAtom;
use rquickjs::class::{Trace, Tracer};
use rquickjs::function::Constructor;
use rquickjs::object::{Accessor, Property};
use rquickjs::{Class, Ctx, Function, JsLifetime, Object, Result, Value};
use tokio::sync::Notify;

use super::clone::{data_clone, unsupported};
use super::post::{self, End, Given, Message};
use crate::events::event_target::{self, Wanted};
use crate::events::extended::{define, tag};
use crate::events::{Event, Listeners};
use crate::node::render::text_of;
use crate::node::util::types::{Class as Kind, class_of};
use crate::node::worker_threads::{Mark, Marked, not_a_port};
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, apply, class, getter, methods, native};

pub(crate) const NAMES: &[&str] = &[
  "BroadcastChannel",
  "CloseEvent",
  "ErrorEvent",
  "MessageChannel",
  "MessageEvent",
  "MessagePort",
  "PromiseRejectionEvent",
];

/// What a port is at, or a worker, for the futures that go by it.
#[derive(Default)]
pub(crate) struct State {
  /// Messages are read as they come.
  listening: Cell<bool>,
  /// The realm waits for it.
  referenced: Cell<bool>,
  over: Cell<bool>,
  /// Whether a future reads for it, and one holds the realm.
  reading: Cell<bool>,
  holding: Cell<bool>,
  changed: Notify,
}

impl State {
  fn set(&self, cell: &Cell<bool>, to: bool) {
    if cell.replace(to) != to {
      self.changed.notify_waiters();
    }
  }

  pub fn listen(&self, on: bool) {
    self.set(&self.listening, on);
  }

  pub fn listens(&self) -> bool {
    self.listening.get()
  }

  /// Until any of it is something else.
  pub fn changed(&self) -> tokio::sync::futures::Notified<'_> {
    self.changed.notified()
  }

  /// Nothing more is waited for.
  pub fn finish(&self) {
    self.set(&self.over, true);
  }

  fn holds(&self) -> bool {
    self.referenced.get() && !self.over.get()
  }

  pub fn refer(self: &Rc<Self>, ctx: &Ctx<'_>, on: bool) {
    self.set(&self.referenced, on);
    if !self.holds() || self.holding.replace(true) {
      return;
    }
    let own = Rc::clone(self);
    ctx.spawn(async move {
      loop {
        let changed = own.changed.notified();
        if !own.holds() {
          break;
        }
        changed.await;
      }
      own.holding.set(false);
    });
  }
}

/// A listener that was added with `on`, and what stands for it among the others.
#[derive(JsLifetime)]
struct Direct<'js> {
  kind: String,
  callback: Value<'js>,
  stands: Value<'js>,
}

/// A `MessagePort`, or a `BroadcastChannel`.
#[rquickjs::class]
#[derive(JsLifetime)]
pub struct Port<'js> {
  listeners: Listeners<'js>,
  directs: Vec<Direct<'js>>,
  /// Until it is closed, or given away.
  end: Option<End>,
  state: Rc<State>,
  /// The name of a `BroadcastChannel`.
  room: Option<String>,
  /// Whether it listens because somebody does, and stops when nobody does.
  follows: bool,
}

impl<'js> Trace<'js> for Port<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    self.listeners.trace(tracer);
    for direct in &self.directs {
      direct.callback.trace(tracer);
      direct.stands.trace(tracer);
    }
  }
}

impl<'js> Port<'js> {
  pub(crate) fn listeners(&self) -> Listeners<'js> {
    self.listeners.clone()
  }
}

type Own<'js> = Class<'js, Port<'js>>;

/// The prototypes of both kinds.
#[derive(JsLifetime)]
struct Prototypes<'js> {
  port: Object<'js>,
  room: Object<'js>,
}

fn over<'js>(ctx: &Ctx<'js>, end: End, room: Option<String>) -> Result<Own<'js>> {
  crate::lazy::ensure(ctx, "MessagePort")?;
  let prototype = {
    let known = ctx.userdata::<Prototypes<'js>>().ok_or(rquickjs::Error::Unknown)?;
    if room.is_some() {
      known.room.clone()
    } else {
      known.port.clone()
    }
  };
  let port = Port {
    listeners: Listeners::default(),
    directs: Vec::new(),
    end: Some(end),
    state: Rc::default(),
    room,
    follows: false,
  };
  Class::instance_proto(port, prototype)
}

/// A `MessagePort` of this realm for one end of a channel.
pub(crate) fn port_over<'js>(ctx: &Ctx<'js>, end: End) -> Result<Object<'js>> {
  Ok(over(ctx, end, None)?.into_inner())
}

/// Whether `value` is a `MessagePort`.
pub(crate) fn is_port(value: &Value<'_>) -> Result<bool> {
  Ok(Class::<Port<'_>>::from_value(value).is_ok_and(|port| port.borrow().room.is_none()))
}

/// Take a port's end away, to be given to another realm. It hears nothing more, not even
/// that it was closed.
pub(crate) fn detach(port: &Object<'_>) -> Result<Option<End>> {
  let port = Class::<Port<'_>>::from_object(port).ok_or(rquickjs::Error::Unknown)?;
  let end = port.borrow_mut().end.take();
  let state = Rc::clone(&port.borrow().state);
  state.set(&state.over, true);
  Ok(end)
}

fn instance<'js>(call: &Call<'_, 'js>, name: &str) -> Result<Own<'js>> {
  let own = Class::<Port<'js>>::from_value(&call.this()).ok();
  let own = own.filter(|own| own.borrow().room.is_some() == (name == "BroadcastChannel"));
  own.ok_or_else(|| {
    let message = format!("Value of \"this\" must be of type {name}");
    coded(call.ctx(), "TypeError", "ERR_INVALID_THIS", &message)
  })
}

fn port<'js>(call: &Call<'_, 'js>) -> Result<Own<'js>> {
  instance(call, "MessagePort")
}

fn room<'js>(call: &Call<'_, 'js>) -> Result<Own<'js>> {
  instance(call, "BroadcastChannel")
}

/// What is given away with a message: a list, or the `transfer` of some options. Each is
/// one that may go, and is there once.
pub(crate) fn given<'js>(ctx: &Ctx<'js>, options: &Value<'js>) -> Result<Given<'js>> {
  let mut given = Given::default();
  if options.is_undefined() || options.is_null() {
    return Ok(given);
  }
  let symbols: Object<'js> = ctx.globals().get("Symbol")?;
  let iterator: Value<'js> = symbols.get("iterator")?;
  let iterator = rquickjs::Atom::from_value(ctx.clone(), &iterator)?;
  let refuse = |name: &str| {
    let message = format!("Optional {name} argument must be an iterable");
    coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message)
  };
  let can_iterate = |value: &Value<'js>| match value.as_object() {
    Some(object) => Ok(object.get::<_, Value<'js>>(iterator.clone())?.is_function()),
    None => Ok::<_, rquickjs::Error>(false),
  };
  let mut list = options.clone();
  if !can_iterate(options)? {
    let Some(options) = options.as_object() else {
      return Err(refuse("transferList"));
    };
    list = options.get("transfer")?;
    if list.is_undefined() || list.is_null() {
      return Ok(given);
    }
    if !can_iterate(&list)? {
      return Err(refuse("options.transfer"));
    }
  }
  let from: Function<'js> = ctx.globals().get::<_, Object<'js>>("Array")?.get("from")?;
  let kept = Marked::of(ctx, Mark::Untransferable);
  for item in from.call::<_, Vec<Value<'js>>>((list,))? {
    let is_buffer = class_of(ctx, item.as_raw()) == Kind::ArrayBuffer;
    if !is_buffer && !is_port(&item)? {
      return Err(data_clone(ctx, "Found invalid value in transferList.".to_owned()));
    }
    let is_kept = match &kept {
      Some(kept) => kept.has(&item)?,
      None => false,
    };
    let item: Object<'js> = item.get()?;
    let is_gone = if is_buffer {
      item.get("detached")?
    } else {
      Class::<Port<'js>>::from_object(&item).is_none_or(|port| port.borrow().end.is_none())
    };
    if is_kept || is_gone || given.buffers.contains(&item) || given.ports.contains(&item) {
      return Err(unsupported(ctx, "transfer"));
    }
    if is_buffer {
      given.buffers.push(item);
    } else {
      given.ports.push(item);
    }
  }
  Ok(given)
}

/// Leave a buffer that was transferred without its memory.
pub(crate) fn give_up(buffer: &Object<'_>) -> Result<()> {
  apply(&buffer.get("transfer")?, buffer.as_value(), &[])?;
  Ok(())
}

/// How long one port may go on before timers and other ports are looked at, and how many
/// messages go by between two looks at the clock.
const TURN: std::time::Duration = std::time::Duration::from_millis(2);
const LOOKS: u32 = 16;

/// Read what comes, in a future that does not hold the realm by itself.
fn read<'js>(ctx: &Ctx<'js>, own: &Own<'js>) {
  let state = Rc::clone(&own.borrow().state);
  if state.reading.replace(true) {
    return;
  }
  let (ctx, own) = (ctx.clone(), own.clone());
  crate::background::spawn(&ctx.clone(), async move {
    let mut run = 0_u32;
    let mut since = std::time::Instant::now();
    loop {
      {
        let changed = state.changed.notified();
        let mut changed = std::pin::pin!(changed);
        let come = std::future::poll_fn(|cx| {
          let own = own.borrow();
          let Some(end) = &own.end else {
            return std::task::Poll::Ready(false);
          };
          if end.poll(cx, state.listening.get()).is_ready() {
            return std::task::Poll::Ready(true);
          }
          // Not listening any more, or closed: look again.
          changed.as_mut().poll(cx).map(|()| true)
        });
        if !come.await {
          break;
        }
      }
      if run == 0 {
        since = std::time::Instant::now();
      }
      crate::background::turn(&ctx).await;
      match step(&ctx, &own, &state) {
        Ok(true) => {},
        Ok(false) => break,
        Err(error) => crate::uncaught::report_error(&ctx, &error),
      }
      crate::uncaught::drain(&ctx);
      run += 1;
      // Others of this thread have their turn, however much is posted. A listener may take
      // long or no time at all, so that a number of messages says little.
      if run.is_multiple_of(LOOKS) && since.elapsed() >= TURN {
        run = 0;
        tokio::task::yield_now().await;
      }
    }
    state.reading.set(false);
  });
}

/// Tell of one message, or of the end. The answer is whether there may be more.
fn step<'js>(ctx: &Ctx<'js>, own: &Own<'js>, state: &Rc<State>) -> Result<bool> {
  let (message, is_over) = {
    let own = own.borrow();
    let Some(end) = &own.end else {
      return Ok(false);
    };
    let message = if state.listening.get() { end.take() } else { None };
    (message, end.is_over())
  };
  if let Some(message) = message {
    let told = hear(ctx, own, message);
    follow(ctx, own);
    return told.map(|()| true);
  }
  if is_over {
    close(ctx, own)?;
    tell_closed(ctx, own)?;
    return Ok(false);
  }
  Ok(true)
}

fn hear<'js>(ctx: &Ctx<'js>, own: &Own<'js>, message: Message) -> Result<()> {
  let (kind, data, ports) = match message.open(ctx) {
    Ok((data, ports)) => ("message", data, ports),
    Err(error) => ("messageerror", crate::utils::native::caught(ctx, error)?, Vec::new()),
  };
  let listeners = own.borrow().listeners();
  let heard = listeners.callbacks(kind);
  let directs: Vec<Value<'js>> = {
    let own = own.borrow();
    let directs = own.directs.iter().filter(|direct| direct.kind == kind);
    directs.map(|direct| direct.stands.clone()).collect()
  };
  // Where nobody asked for an event there is none to make.
  if !heard.is_empty() && heard == directs {
    for stands in directs {
      let known = own.borrow().directs.iter().position(|direct| direct.stands == stands);
      let Some(at) = known else { continue };
      let callback = own.borrow().directs[at].callback.clone();
      if listeners.is_once(kind, &stands) {
        listeners.remove(kind, &stands, false)?;
        own.borrow_mut().directs.remove(at);
      }
      if let Err(error) = apply(&callback, own.as_value(), std::slice::from_ref(&data)) {
        crate::uncaught::report_error(ctx, &error);
      }
    }
    return Ok(());
  }
  let init = Object::new(ctx.clone())?;
  init.set("data", data)?;
  init.set("ports", ports)?;
  let class: Constructor<'js> = ctx.globals().get("MessageEvent")?;
  let event: Object<'js> = class.construct((kind, init))?;
  tell(own, &event)
}

fn tell<'js>(own: &Own<'js>, event: &Object<'js>) -> Result<()> {
  if let Some(event) = Class::<Event<'js>>::from_object(event) {
    let listeners = own.borrow().listeners();
    listeners.dispatch(own.ctx(), own.as_value(), &event)?;
    // One that wanted to be told once was.
    let mut own = own.borrow_mut();
    let heard = |direct: &Direct<'js>| listeners.callbacks(&direct.kind).contains(&direct.stands);
    own.directs.retain(heard);
  }
  Ok(())
}

fn close(ctx: &Ctx<'_>, own: &Own<'_>) -> Result<()> {
  let (end, state) = {
    let mut own = own.borrow_mut();
    (own.end.take(), Rc::clone(&own.state))
  };
  state.set(&state.over, true);
  state.changed.notify_waiters();
  // What it had not read yet goes, with whatever that holds.
  drop(end);
  let _ = ctx;
  Ok(())
}

fn tell_closed<'js>(ctx: &Ctx<'js>, own: &Own<'js>) -> Result<()> {
  let event = Class::instance(ctx.clone(), Event::trusted("close"))?;
  tell(own, event.as_inner())
}

/// Listen for as long as somebody does.
fn follow<'js>(ctx: &Ctx<'js>, own: &Own<'js>) {
  let (listeners, state, follows) = {
    let own = own.borrow();
    if own.room.is_some() || own.end.is_none() {
      return;
    }
    (own.listeners(), Rc::clone(&own.state), own.follows)
  };
  let is_heard = !listeners.callbacks("message").is_empty();
  if is_heard != follows {
    own.borrow_mut().follows = is_heard;
    state.set(&state.listening, is_heard);
    state.refer(ctx, is_heard);
  }
  if is_heard || !listeners.callbacks("close").is_empty() {
    read(ctx, own);
  }
}

fn post<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let (ctx, own) = (call.ctx(), port(&call)?);
  if call.count() == 0 {
    let message = "Not enough arguments to MessagePort.postMessage";
    return Err(coded(ctx, "TypeError", "ERR_MISSING_ARGS", message));
  }
  let given = given(ctx, &call.arg(1))?;
  if given.ports.contains(own.as_inner()) {
    return Err(data_clone(ctx, "Transfer list contains source port".to_owned()));
  }
  let message = post::message(ctx, &call.arg(0), &given)?;
  // Reading the value may have closed it.
  let own = own.borrow();
  let Some(end) = &own.end else {
    return call.undefined();
  };
  end.post(message);
  call.answer(true)
}

/// The next message that waits at `target`, without an event.
pub(crate) fn take<'js>(target: &Value<'js>) -> Result<Option<Value<'js>>> {
  let ctx = target.ctx();
  let own = Class::<Port<'js>>::from_value(target).map_err(|_| not_a_port(ctx))?;
  let message = own.borrow().end.as_ref().and_then(End::take);
  message
    .map(|message| message.open(ctx).map(|(value, _)| value))
    .transpose()
}

/// `on` and its like: `callback` is told what was posted, and of anything else the event.
fn listen<'js>(call: &Call<'_, 'js>, once: bool) -> Result<Value<'js>> {
  let (ctx, own) = (call.ctx(), port(call)?);
  let (kind, callback) = (text_of(&call.arg(0))?, call.arg(1));
  check::function(ctx, &callback, "listener")?;
  let known = |direct: &Direct<'js>| direct.kind == kind && direct.callback == callback;
  if own.borrow().directs.iter().any(known) {
    return Ok(call.this());
  }
  let stands = native(ctx, "", 1, std::slice::from_ref(&callback), |call| {
    let event = call.arg(0);
    let of_message = event
      .as_object()
      .map(|event| event.get::<_, String>("type"))
      .transpose()?;
    let told = match event.as_object() {
      Some(event) if matches!(of_message.as_deref(), Some("message" | "messageerror")) => event.get("data")?,
      _ => event,
    };
    apply(&call.held(0), &call.this(), &[told])
  })?;
  let stands = stands.into_value();
  let wanted = Wanted {
    once,
    ..Wanted::default()
  };
  own.borrow().listeners().add(&kind, stands.clone(), wanted);
  own.borrow_mut().directs.push(Direct { kind, callback, stands });
  follow(ctx, &own);
  Ok(call.this())
}

fn unlisten<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let (own, kind, callback) = (port(&call)?, text_of(&call.arg(0))?, call.arg(1));
  let at = {
    let own = own.borrow();
    let known = |direct: &Direct<'js>| direct.kind == kind && direct.callback == callback;
    own.directs.iter().position(known)
  };
  if let Some(at) = at {
    let direct = own.borrow_mut().directs.remove(at);
    own.borrow().listeners().remove(&kind, &direct.stands, false)?;
  } else {
    own.borrow().listeners().remove(&kind, &callback, false)?;
  }
  follow(call.ctx(), &own);
  Ok(call.this())
}

const METHODS: &[(&str, i32, Native)] = &[
  ("postMessage", 1, post),
  ("start", 0, |call| {
    let own = port(&call)?;
    let state = Rc::clone(&own.borrow().state);
    state.set(&state.listening, true);
    read(call.ctx(), &own);
    call.undefined()
  }),
  ("close", 0, |call| {
    let own = port(&call)?;
    let ctx = call.ctx();
    if call.arg_ref(0).is_function() {
      own.borrow().listeners().add(
        "close",
        call.arg(0),
        Wanted {
          once: true,
          ..Wanted::default()
        },
      );
    }
    if own.borrow().end.is_none() {
      return call.undefined();
    }
    close(ctx, &own)?;
    let own_ctx = ctx.clone();
    ctx.spawn(async move {
      crate::background::turn(&own_ctx).await;
      if let Err(error) = tell_closed(&own_ctx, &own) {
        crate::uncaught::report_error(&own_ctx, &error);
      }
      crate::uncaught::drain(&own_ctx);
    });
    call.undefined()
  }),
  ("ref", 0, |call| {
    let state = Rc::clone(&port(&call)?.borrow().state);
    state.refer(call.ctx(), true);
    call.undefined()
  }),
  ("unref", 0, |call| {
    let state = Rc::clone(&port(&call)?.borrow().state);
    state.refer(call.ctx(), false);
    call.undefined()
  }),
  ("hasRef", 0, |call| {
    let holds = port(&call)?.borrow().state.holds();
    call.answer(holds)
  }),
  ("addEventListener", 2, |call| {
    let own = port(&call)?;
    let ctx = call.ctx().clone();
    let answer = event_target::add(call);
    follow(&ctx, &own);
    answer
  }),
  ("removeEventListener", 2, |call| {
    let own = port(&call)?;
    let ctx = call.ctx().clone();
    let answer = event_target::remove(call);
    follow(&ctx, &own);
    answer
  }),
];

/// What a port has of an `EventEmitter`.
const EMITTER: &[(&str, i32, Native)] = &[
  ("on", 2, |call| listen(&call, false)),
  ("addListener", 2, |call| listen(&call, false)),
  ("once", 2, |call| listen(&call, true)),
  ("off", 2, unlisten),
  ("removeListener", 2, unlisten),
  ("removeAllListeners", 1, |call| {
    let own = port(&call)?;
    let kinds = if call.count() == 0 {
      own.borrow().listeners().kinds()
    } else {
      vec![text_of(&call.arg(0))?]
    };
    for kind in kinds {
      let listeners = own.borrow().listeners();
      for callback in listeners.callbacks(&kind) {
        listeners.remove(&kind, &callback, false)?;
      }
      listeners.set_handler(&kind, call.undefined()?);
      own.borrow_mut().directs.retain(|direct| direct.kind != kind);
    }
    follow(call.ctx(), &own);
    Ok(call.this())
  }),
  ("emit", 2, |call| {
    let (own, kind) = (port(&call)?, text_of(&call.arg(0))?);
    let told: Vec<Value<'_>> = {
      let own = own.borrow();
      let directs = own.directs.iter().filter(|direct| direct.kind == kind);
      directs.map(|direct| direct.callback.clone()).collect()
    };
    for callback in &told {
      apply(callback, own.as_value(), &call.args(1))?;
    }
    call.answer(!told.is_empty())
  }),
  ("eventNames", 0, |call| {
    let kinds = port(&call)?.borrow().listeners().kinds();
    call.answer(kinds)
  }),
  ("listenerCount", 1, |call| {
    let kind = text_of(&call.arg(0))?;
    let count = port(&call)?.borrow().listeners().callbacks(&kind).len();
    call.answer(count)
  }),
  ("setMaxListeners", 1, |call| Ok(call.this())),
  ("getMaxListeners", 0, |call| call.answer(10)),
];

const ROOM: &[(&str, i32, Native)] = &[
  ("close", 0, |call| {
    close(call.ctx(), &room(&call)?)?;
    call.undefined()
  }),
  ("postMessage", 1, |call| {
    let (ctx, own) = (call.ctx(), room(&call)?);
    if call.count() == 0 {
      return Err(check::missing(ctx, &["message"]));
    }
    let closed = || {
      let made = (|| {
        let class: Constructor<'_> = ctx.globals().get("DOMException")?;
        class.construct::<_, Value<'_>>(("BroadcastChannel is closed.", "InvalidStateError"))
      })();
      made.map_or_else(|error| error, |error| ctx.throw(error))
    };
    if own.borrow().end.is_none() {
      return Err(closed());
    }
    let message = post::message(ctx, &call.arg(0), &Given::default())?;
    let own = own.borrow();
    own.end.as_ref().ok_or_else(closed)?.post(message);
    call.undefined()
  }),
  ("ref", 0, |call| {
    let state = Rc::clone(&room(&call)?.borrow().state);
    state.refer(call.ctx(), true);
    Ok(call.this())
  }),
  ("unref", 0, |call| {
    let state = Rc::clone(&room(&call)?.borrow().state);
    state.refer(call.ctx(), false);
    Ok(call.this())
  }),
];

/// `onmessage` and its like.
fn handlers<'js>(prototype: &Object<'js>, kinds: &[&'static str]) -> Result<()> {
  for kind in kinds.iter().copied() {
    let own = |target: &Object<'js>| {
      Class::<Port<'js>>::from_object(target)
        .ok_or_else(|| rquickjs::Exception::throw_type(target.ctx(), "Illegal invocation"))
    };
    prototype.prop(
      format!("on{kind}"),
      Accessor::new(
        move |ctx: Ctx<'js>, this: rquickjs::function::This<Object<'js>>| -> Result<Value<'js>> {
          let handler = own(&this)?.borrow().listeners().handler(kind);
          Ok(handler.unwrap_or_else(|| Value::new_null(ctx)))
        },
        move |ctx: Ctx<'js>, this: rquickjs::function::This<Object<'js>>, value: Value<'js>| -> Result<()> {
          let own = own(&this)?;
          own.borrow().listeners().set_handler(kind, value);
          follow(&ctx, &own);
          Ok(())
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
  if !call.is_new()? {
    let message = "Class constructor MessageChannel cannot be invoked without `new`";
    return Err(coded(ctx, "TypeError", "ERR_CONSTRUCT_CALL_REQUIRED", message));
  }
  let Some(made) = call.made(&call.held_as(0)?)? else {
    return call.undefined();
  };
  let (one, other) = End::pair(&post::family(ctx));
  let shown = |end| {
    Ok::<_, rquickjs::Error>(
      Property::from(port_over(ctx, end)?)
        .enumerable()
        .writable()
        .configurable(),
    )
  };
  made.prop("port1", shown(one)?)?;
  made.prop("port2", shown(other)?)?;
  call.answer(made)
}

fn make_room<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  call.needs_new("BroadcastChannel")?;
  if call.count() == 0 {
    return Err(check::missing(ctx, &["name"]));
  }
  let name = text_of(&call.arg(0))?;
  let end = post::family(ctx).join(&name);
  let own = over(ctx, end, Some(name))?;
  let asked: Object<'js> = call.this().get::<Object<'js>>()?.get(PredefinedAtom::Prototype)?;
  own.set_prototype(Some(&asked))?;
  let state = Rc::clone(&own.borrow().state);
  state.set(&state.listening, true);
  state.refer(ctx, true);
  read(ctx, &own);
  Ok(own.into_value())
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
  let base: Object<'_> = target.get("prototype")?;
  let prototype = Object::new_proto(ctx.clone(), Some(&base))?;
  methods(&prototype, true, METHODS)?;
  methods(&prototype, false, EMITTER)?;
  handlers(&prototype, &["message", "messageerror", "close"])?;
  tag(&prototype, "MessagePort")?;
  let ports = class(ctx, "MessagePort", 0, &prototype, &[], |call| {
    let message = "Constructor cannot be called";
    Err(coded(call.ctx(), "TypeError", "ERR_CONSTRUCT_CALL_INVALID", message))
  })?;
  ports.set_prototype(Some(&target))?;

  let channels = Object::new(ctx.clone())?;
  tag(&channels, "MessageChannel")?;
  let channel = class(ctx, "MessageChannel", 0, &channels, &[], make_channel)?;

  let rooms = Object::new_proto(ctx.clone(), Some(&base))?;
  methods(&rooms, true, ROOM)?;
  getter(&rooms, true, "name", |call| {
    let name = room(&call)?.borrow().room.clone();
    call.answer(name)
  })?;
  handlers(&rooms, &["message", "messageerror"])?;
  tag(&rooms, "BroadcastChannel")?;
  let broadcast = class(ctx, "BroadcastChannel", 1, &rooms, &[], make_room)?;
  broadcast.set_prototype(Some(&target))?;
  crate::utils::userdata::keep(
    ctx,
    Prototypes {
      port: prototype,
      room: rooms,
    },
  );
  for (name, class) in [
    ("MessagePort", ports),
    ("MessageChannel", channel),
    ("BroadcastChannel", broadcast),
  ] {
    globals.prop(name, Property::from(class).writable().configurable())?;
  }
  Ok(())
}

/// `reportError(value)`: what a throw nothing caught does, without the throw.
pub(crate) fn report_error<'js>(ctx: Ctx<'js>, error: Value<'js>) {
  crate::uncaught::report(&ctx, error);
}
