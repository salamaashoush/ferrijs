use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rquickjs::atom::PredefinedAtom;
use rquickjs::class::{Trace, Tracer};
use rquickjs::{Class, Ctx, JsLifetime, Object, Result, Value};

use super::Event;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, apply, caught, native};

struct Listener<'js> {
  id: u64,
  callback: Value<'js>,
  wanted: Wanted,
  /// Set through a property such as `onabort`, and replaced through it.
  handler: bool,
  /// The signal that takes it away, and what listens to that.
  signal: Option<(Value<'js>, Value<'js>)>,
}

/// What listens to a target, by the name of the event.
#[derive(Default)]
struct Table<'js> {
  kinds: Vec<(Rc<str>, Vec<Listener<'js>>)>,
}

/// The listeners of anything that is an `EventTarget`.
pub struct Listeners<'js> {
  table: Rc<RefCell<Table<'js>>>,
  next: Rc<Cell<u64>>,
}

impl Clone for Listeners<'_> {
  fn clone(&self) -> Self {
    Self {
      table: Rc::clone(&self.table),
      next: Rc::clone(&self.next),
    }
  }
}

impl Default for Listeners<'_> {
  fn default() -> Self {
    Self {
      table: Rc::new(RefCell::new(Table { kinds: Vec::new() })),
      next: Rc::default(),
    }
  }
}

impl<'js> Trace<'js> for Listeners<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    for (_, list) in &self.table.borrow().kinds {
      for listener in list {
        listener.callback.trace(tracer);
        if let Some((signal, abort)) = &listener.signal {
          signal.trace(tracer);
          abort.trace(tracer);
        }
      }
    }
  }
}

// SAFETY: every value in it belongs to the context of the class it is in;
// `Changed` only renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Listeners<'js> {
  type Changed<'to> = Listeners<'to>;
}

/// How a listener wants to be called.
#[allow(clippy::struct_excessive_bools)] // Each is an option of `addEventListener`, but for the last.
#[derive(Clone, Copy, Default)]
pub struct Wanted {
  pub capture: bool,
  pub once: bool,
  pub passive: bool,
  /// Heard even after `stopImmediatePropagation`: the runtime's own, which wait
  /// for a signal and must not miss it.
  pub always: bool,
}

impl<'js> Listeners<'js> {
  /// Those of any object that is a target.
  #[must_use]
  pub fn of(target: &Object<'js>) -> Option<Self> {
    if let Some(target) = Class::<EventTarget<'js>>::from_object(target) {
      return Some(target.borrow().listeners.clone());
    }
    if let Some(port) = Class::<crate::web::messaging::Port<'js>>::from_object(target) {
      return Some(port.borrow().listeners());
    }
    let signal = Class::<crate::abort::AbortSignal<'js>>::from_object(target)?;
    Some(signal.borrow().listeners())
  }

  /// Add one, unless it is there.
  pub fn add(&self, kind: &str, callback: Value<'js>, wanted: Wanted) {
    self.insert(kind, callback, wanted, false, None);
  }

  /// How many there are now, or `None` when it was already there.
  fn insert(
    &self,
    kind: &str,
    callback: Value<'js>,
    wanted: Wanted,
    handler: bool,
    signal: Option<(Value<'js>, Value<'js>)>,
  ) -> Option<usize> {
    let mut table = self.table.borrow_mut();
    let known = table.kinds.iter().position(|(known, _)| **known == *kind);
    let place = known.unwrap_or(table.kinds.len());
    if known.is_none() {
      table.kinds.push((kind.into(), Vec::new()));
    }
    let list = &mut table.kinds[place].1;
    let same = |one: &Listener<'js>| !one.handler && one.callback == callback && one.wanted.capture == wanted.capture;
    if !handler && list.iter().any(same) {
      return None;
    }
    let id = self.next.get();
    self.next.set(id + 1);
    list.push(Listener {
      id,
      callback,
      wanted,
      handler,
      signal,
    });
    Some(list.len())
  }

  fn take(&self, kind: &str, which: impl Fn(&Listener<'js>) -> bool) -> Option<Listener<'js>> {
    let mut table = self.table.borrow_mut();
    let place = table.kinds.iter().position(|(known, _)| **known == *kind)?;
    let list = &mut table.kinds[place].1;
    let taken = list.remove(list.iter().position(which)?);
    if list.is_empty() {
      table.kinds.remove(place);
    }
    Some(taken)
  }

  pub fn remove(&self, kind: &str, callback: &Value<'js>, capture: bool) -> Result<()> {
    let taken = self.take(kind, |one| {
      !one.handler && one.callback == *callback && one.wanted.capture == capture
    });
    detach(taken)
  }

  /// The listener set through a property such as `onabort`.
  #[must_use]
  pub fn handler(&self, kind: &str) -> Option<Value<'js>> {
    let table = self.table.borrow();
    let (_, list) = table.kinds.iter().find(|(known, _)| **known == *kind)?;
    list.iter().find(|one| one.handler).map(|one| one.callback.clone())
  }

  /// Set it, in the place of the one before it. What is not callable is none.
  pub fn set_handler(&self, kind: &str, callback: Value<'js>) {
    if !callback.is_function() {
      self.take(kind, |one| one.handler);
      return;
    }
    {
      let mut table = self.table.borrow_mut();
      let known = table.kinds.iter_mut().find(|(known, _)| **known == *kind);
      if let Some(one) = known.and_then(|(_, list)| list.iter_mut().find(|one| one.handler)) {
        one.callback = callback;
        return;
      }
    }
    self.insert(kind, callback, Wanted::default(), true, None);
  }

  /// The names of the events that anybody listens to.
  pub(crate) fn kinds(&self) -> Vec<String> {
    let table = self.table.borrow();
    table.kinds.iter().map(|(kind, _)| kind.to_string()).collect()
  }

  /// Whether `callback` is to be told once.
  pub(crate) fn is_once(&self, kind: &str, callback: &Value<'js>) -> bool {
    let table = self.table.borrow();
    let known = table.kinds.iter().find(|(known, _)| **known == *kind);
    known.is_some_and(|(_, list)| list.iter().any(|one| one.callback == *callback && one.wanted.once))
  }

  pub fn callbacks(&self, kind: &str) -> Vec<Value<'js>> {
    let table = self.table.borrow();
    let known = table.kinds.iter().find(|(known, _)| **known == *kind);
    known.map_or_else(Vec::new, |(_, list)| {
      list.iter().map(|one| one.callback.clone()).collect()
    })
  }

  /// Tell every listener of an event. What one throws is uncaught and stops
  /// none of the others.
  pub fn dispatch(&self, ctx: &Ctx<'js>, target: &Value<'js>, event: &Class<'js, Event<'js>>) -> Result<()> {
    let kind = event.borrow_mut().begin(target.clone());
    let ids: Vec<(u64, bool)> = {
      let table = self.table.borrow();
      let known = table.kinds.iter().find(|(known, _)| *known == kind);
      known.map_or_else(Vec::new, |(_, list)| {
        list.iter().map(|one| (one.id, one.wanted.always)).collect()
      })
    };
    let argument = event.clone().into_value();
    for (id, always) in ids {
      if event.borrow().stopped_now && !always {
        continue;
      }
      let Some((callback, once, passive)) = self.find(&kind, id) else {
        continue;
      };
      if once {
        detach(self.take(&kind, |one| one.id == id))?;
      }
      event.borrow_mut().passive = passive;
      let answer = call_listener(&callback, target, &argument);
      event.borrow_mut().passive = false;
      if let Err(error) = answer.and_then(|answer| watch(ctx, &answer)) {
        crate::uncaught::report(ctx, caught(ctx, error)?);
      }
    }
    event.borrow_mut().dispatching = false;
    Ok(())
  }

  fn find(&self, kind: &Rc<str>, id: u64) -> Option<(Value<'js>, bool, bool)> {
    let table = self.table.borrow();
    let (_, list) = table.kinds.iter().find(|(known, _)| known == kind)?;
    let one = list.iter().find(|one| one.id == id)?;
    Some((one.callback.clone(), one.wanted.once, one.wanted.passive))
  }
}

/// Stop listening to the signal that would have taken a listener away.
fn detach(listener: Option<Listener<'_>>) -> Result<()> {
  if let Some((signal, abort)) = listener.and_then(|listener| listener.signal)
    && let Some(signal) = signal.as_object().and_then(Listeners::of)
  {
    signal.remove("abort", &abort, false)?;
  }
  Ok(())
}

fn call_listener<'js>(callback: &Value<'js>, target: &Value<'js>, event: &Value<'js>) -> Result<Value<'js>> {
  if callback.is_function() {
    return apply(callback, target, std::slice::from_ref(event));
  }
  let Some(object) = callback.as_object() else {
    return Ok(Value::new_undefined(callback.ctx().clone()));
  };
  // Looked up for each event, as the specification has it.
  apply(&object.get("handleEvent")?, callback, std::slice::from_ref(event))
}

/// The rejection of a listener that is an async function is uncaught too.
fn watch<'js>(ctx: &Ctx<'js>, answer: &Value<'js>) -> Result<()> {
  let Some(promise) = answer.as_object() else {
    return Ok(());
  };
  let then: Value<'js> = promise.get("then")?;
  if !then.is_function() {
    return Ok(());
  }
  let failed = native(ctx, "", 1, &[], |call| {
    crate::uncaught::report(call.ctx(), call.arg(0));
    call.undefined()
  })?;
  let nothing = Value::new_undefined(ctx.clone());
  apply(&then, answer, &[nothing, failed.into_value()])?;
  Ok(())
}

#[rquickjs::class]
#[derive(Trace, JsLifetime, Default)]
pub struct EventTarget<'js> {
  listeners: Listeners<'js>,
}

#[rquickjs::methods]
impl EventTarget<'_> {
  #[qjs(constructor)]
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
  #[must_use]
  pub fn to_string_tag() -> &'static str {
    "EventTarget"
  }
}

fn listeners<'js>(call: &Call<'_, 'js>) -> Result<Listeners<'js>> {
  call.this().as_object().and_then(Listeners::of).ok_or_else(|| {
    coded(
      call.ctx(),
      "TypeError",
      "ERR_INVALID_THIS",
      "Value of \"this\" must be of type EventTarget",
    )
  })
}

/// Whether `value` can listen: a function, or an object, whose `handleEvent` is
/// looked for when there is something to handle.
fn can_listen<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<bool> {
  if value.is_object() {
    return Ok(true);
  }
  if value.is_undefined() || value.is_null() {
    return Ok(false);
  }
  Err(check::invalid_type(
    ctx,
    "listener",
    "an instance of EventListener",
    value,
  ))
}

pub(crate) fn add<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let known = listeners(&call)?;
  if call.count() < 2 {
    return Err(check::missing(ctx, &["type", "listener"]));
  }
  let (kind, callback, options) = (call.arg(0), call.arg(1), call.arg(2));
  let mut wanted = Wanted::default();
  let mut signal = None;
  if let Some(capture) = options.as_bool() {
    wanted.capture = capture;
  } else if let Some(options) = options.as_object() {
    wanted.once = check::truthy(&options.get("once")?)?;
    wanted.capture = check::truthy(&options.get("capture")?)?;
    wanted.passive = check::truthy(&options.get("passive")?)?;
    signal = check::abort_signal(ctx, &options.get("signal")?, "options.signal")?;
  } else if !options.is_undefined() && !options.is_null() {
    return Err(check::invalid_type(ctx, "options", "of type object", &options));
  }
  if check::is_aborted(signal.as_ref())? || !can_listen(ctx, &callback)? {
    return call.undefined();
  }
  let kind = text_of(&kind)?;
  let signal = match signal {
    Some(signal) => {
      let held = [
        call.this(),
        rquickjs::String::from_str(ctx.clone(), &kind)?.into_value(),
        callback.clone(),
        Value::new_bool(ctx.clone(), wanted.capture),
      ];
      let abort = native(ctx, "", 0, &held, |call| {
        if let Some(known) = call.held(0).as_object().and_then(Listeners::of) {
          known.remove(
            &text_of(&call.held(1))?,
            &call.held(2),
            call.held(3).as_bool() == Some(true),
          )?;
        }
        call.undefined()
      })?
      .into_value();
      Some((signal, abort))
    },
    None => None,
  };
  let watched = signal
    .as_ref()
    .map(|(signal, abort)| (signal.clone().into_value(), abort.clone()));
  let Some(count) = known.insert(&kind, callback, wanted, false, watched) else {
    return call.undefined();
  };
  if let Some((signal, abort)) = signal {
    let once = Wanted {
      once: true,
      always: true,
      ..Wanted::default()
    };
    if let Some(listeners) = Listeners::of(&signal) {
      listeners.add("abort", abort, once);
    }
  }
  warn_of_leak(&call, &kind, count)?;
  call.undefined()
}

/// Node warns, once, of a target with more listeners than there should be. A
/// signal may have as many as like.
fn warn_of_leak(call: &Call<'_, '_>, kind: &str, count: usize) -> Result<()> {
  // The least any realm would warn of, unless it asked for fewer.
  let ctx = call.ctx();
  let Some(most) = crate::node::events::most_for_target(ctx, &call.this())? else {
    return Ok(());
  };
  if most <= 0.0 || count as f64 <= most {
    return Ok(());
  }
  crate::node::events::warn_for_target(ctx, &call.this(), kind, count, most)
}

pub(crate) fn remove<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let known = listeners(&call)?;
  if call.count() < 2 {
    return Err(check::missing(ctx, &["type", "listener"]));
  }
  let (kind, callback, options) = (call.arg(0), call.arg(1), call.arg(2));
  if !can_listen(ctx, &callback)? {
    return call.undefined();
  }
  let capture = match options.as_object() {
    Some(options) => options.get::<_, Value<'js>>("capture")?.as_bool(),
    None => options.as_bool(),
  };
  known.remove(&text_of(&kind)?, &callback, capture == Some(true))?;
  call.undefined()
}

fn dispatch<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let known = listeners(&call)?;
  if call.count() == 0 {
    return Err(check::missing(ctx, &["event"]));
  }
  let given = call.arg(0);
  let Some(event) = given.as_object().and_then(Class::<Event<'js>>::from_object) else {
    return Err(check::invalid_type(ctx, "event", "an instance of Event", &given));
  };
  if event.borrow().dispatching {
    let message = format!("The event \"{}\" is already being dispatched", event.borrow().kind());
    return Err(coded(ctx, "Error", "ERR_EVENT_RECURSION", &message));
  }
  known.dispatch(ctx, &call.this(), &event)?;
  let prevented = event.borrow().default_prevented();
  call.answer(!prevented)
}

pub(super) const METHODS: &[(&str, i32, Native)] = &[
  ("addEventListener", 2, add),
  ("removeEventListener", 2, remove),
  ("dispatchEvent", 1, dispatch),
];

/// Listen for the `abort` of a signal, on the runtime's behalf, or stop.
/// Whatever passes for a signal is asked the usual way.
pub(crate) fn follow_abort<'js>(signal: &Object<'js>, listener: &Value<'js>, on: bool) -> Result<()> {
  if let Some(listeners) = Listeners::of(signal) {
    let wanted = Wanted {
      once: true,
      always: true,
      ..Wanted::default()
    };
    if on {
      listeners.add("abort", listener.clone(), wanted);
      return Ok(());
    }
    return listeners.remove("abort", listener, false);
  }
  let method = if on { "addEventListener" } else { "removeEventListener" };
  let abort = rquickjs::String::from_str(signal.ctx().clone(), "abort")?.into_value();
  apply(&signal.get(method)?, signal.as_value(), &[abort, listener.clone()])?;
  Ok(())
}
