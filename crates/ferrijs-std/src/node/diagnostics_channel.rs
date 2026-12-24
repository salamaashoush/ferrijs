//! `node:diagnostics_channel`.
//!
//! Loggers and HTTP clients publish to it and APM agents subscribe, so a
//! library like pino imports it at load. Every specifier and `require`
//! in a realm share one instance: a channel subscribed to through one is
//! the channel published to through the other.

use std::rc::Rc;

use rquickjs::atom::PredefinedAtom;
use rquickjs::function::{Constructor, This};
use rquickjs::object::Property;
use rquickjs::{Array, Ctx, Function, JsLifetime, Object, Result, Value};

use super::bundled::bundled_module;
use super::{coded, path::received};
use crate::utils::native::{Call, Native, apply, caught, class, finally, getter, methods, native};

/// The channels of a realm, and the built-ins they need, taken as the module
/// loads: a script may have replaced them by the time they are called.
#[derive(JsLifetime)]
struct Realm<'js> {
  /// Each name's channel, weakly: a channel lives while something holds it or
  /// subscribes to it.
  names: Object<'js>,
  /// The channels with a subscriber or a store, which keeps them.
  kept: Object<'js>,
  map: Constructor<'js>,
  get: Function<'js>,
  set: Function<'js>,
  delete: Function<'js>,
  each: Function<'js>,
  weak: Constructor<'js>,
  deref: Function<'js>,
  registry: Object<'js>,
  register: Function<'js>,
  queue: Function<'js>,
  promise: Object<'js>,
  dispose: Value<'js>,
  windows: Value<'js>,
  /// What a channel inherits from while nothing listens, and while something
  /// does.
  idle: Object<'js>,
  active: Object<'js>,
  channel: Function<'js>,
}

#[derive(JsLifetime)]
struct Loaded<'js>(Rc<Realm<'js>>);

fn loaded<'js>(ctx: &Ctx<'js>) -> Result<Rc<Realm<'js>>> {
  ctx
    .userdata::<Loaded<'js>>()
    .map(|realm| Rc::clone(&realm.0))
    .ok_or_else(|| rquickjs::Exception::throw_internal(ctx, "diagnostics_channel is not loaded"))
}

impl<'js> Realm<'js> {
  fn known(&self, name: &Value<'js>) -> Result<Option<Object<'js>>> {
    let weak: Value<'js> = self.get.call((This(self.names.clone()), name.clone()))?;
    if weak.is_undefined() {
      return Ok(None);
    }
    self.deref.call((This(weak),))
  }

  fn is_active(&self, channel: &Object<'js>) -> bool {
    channel
      .get_prototype()
      .is_some_and(|prototype| prototype == self.active)
  }

  fn is_channel(&self, value: &Value<'js>) -> bool {
    value
      .as_object()
      .and_then(Object::get_prototype)
      .is_some_and(|prototype| prototype == self.active || prototype == self.idle)
  }

  fn activate(&self, channel: &Object<'js>) -> Result<()> {
    if self.is_active(channel) {
      return Ok(());
    }
    channel.set_prototype(Some(&self.active))?;
    channel.set("_subscribers", Array::new(channel.ctx().clone())?)?;
    channel.set("_stores", self.map.construct::<_, Object<'js>>(())?)?;
    self
      .set
      .call::<_, Value<'js>>((This(self.kept.clone()), channel.clone(), true))?;
    Ok(())
  }

  fn settle(&self, channel: &Object<'js>) -> Result<()> {
    if !channel.get::<_, Array<'js>>("_subscribers")?.is_empty() || !self.stores(channel)?.is_empty() {
      return Ok(());
    }
    channel.set_prototype(Some(&self.idle))?;
    channel.set("_subscribers", rquickjs::Undefined)?;
    channel.set("_stores", rquickjs::Undefined)?;
    self
      .delete
      .call::<_, Value<'js>>((This(self.kept.clone()), channel.clone()))?;
    Ok(())
  }

  /// Each store, with what makes its value from the data.
  fn stores(&self, channel: &Object<'js>) -> Result<Vec<(Value<'js>, Value<'js>)>> {
    let stores: Value<'js> = channel.get("_stores")?;
    if !stores.is_object() {
      return Ok(Vec::new());
    }
    let list = Array::new(channel.ctx().clone())?;
    let push = native(channel.ctx(), "", 2, &[list.clone().into_value()], |call| {
      let list: Array<'_> = call.held_as(0)?;
      let end = list.len();
      list.set(end, call.arg(1))?;
      list.set(end + 1, call.arg(0))?;
      call.undefined()
    })?;
    self.each.call::<_, ()>((This(stores), push))?;
    (0..list.len())
      .step_by(2)
      .map(|at| Ok((list.get(at)?, list.get(at + 1)?)))
      .collect()
  }

  /// A subscriber that throws neither stops the others nor reaches the
  /// publisher: its error is reported as uncaught once this is over.
  fn report(&self, ctx: &Ctx<'js>, error: rquickjs::Error) -> Result<()> {
    let thrown = caught(ctx, error)?;
    let throw = native(ctx, "", 0, &[thrown], |call| Err(call.ctx().throw(call.held(0))))?;
    self.queue.call((throw,))
  }

  fn publish(&self, channel: &Object<'js>, data: &Value<'js>) -> Result<()> {
    // Changing who listens makes a new list, so this one stands still.
    let Some(list) = channel.get::<_, Value<'js>>("_subscribers")?.into_array() else {
      return Ok(());
    };
    let ctx = channel.ctx();
    let nothing = Value::new_undefined(ctx.clone());
    for at in 0..list.len() {
      let told = list
        .get::<Value<'js>>(at)
        .and_then(|listener| apply(&listener, &nothing, &[data.clone(), channel.get("name")?]));
      if let Err(error) = told {
        self.report(ctx, error)?;
      }
    }
    Ok(())
  }

  /// Give every store its value, then publish. Answers what [`Self::leave`]
  /// takes back.
  fn enter(&self, channel: &Object<'js>, data: &Value<'js>) -> Result<Vec<Value<'js>>> {
    let ctx = channel.ctx();
    let mut entered = Vec::new();
    let done = (|| {
      for (store, transform) in self.stores(channel)? {
        let mut value = data.clone();
        if transform.get::<rquickjs::Coerced<bool>>()?.0 {
          match apply(
            &transform,
            &Value::new_undefined(ctx.clone()),
            std::slice::from_ref(data),
          ) {
            Ok(made) => value = made,
            Err(error) => {
              self.report(ctx, error)?;
              continue;
            },
          }
        }
        let enter: Value<'js> = match store.as_object() {
          Some(store) => store.get("withScope")?,
          None => Value::new_undefined(ctx.clone()),
        };
        entered.push(apply(&enter, &store, &[value])?);
      }
      self.publish(channel, data)
    })();
    match done {
      Ok(()) => Ok(entered),
      Err(error) => finally(ctx, Err(error), || self.leave(ctx, &entered)),
    }
  }

  fn leave(&self, ctx: &Ctx<'js>, entered: &[Value<'js>]) -> Result<()> {
    let mut answer = Ok(());
    for scope in entered.iter().rev() {
      let last = || {
        let Some(object) = scope.as_object() else {
          return Ok(());
        };
        apply(&object.get(self.dispose.clone())?, scope, &[]).map(|_| ())
      };
      answer = finally(ctx, answer, last);
    }
    answer
  }

  fn part(&self, given: &Value<'js>, name: &str, kind: &str) -> Result<Object<'js>> {
    let ctx = given.ctx();
    if given.is_string() {
      let name = format!("tracing:{}:{name}", super::render::text_of(given)?);
      return channel(self, &rquickjs::String::from_str(ctx.clone(), &name)?.into_value());
    }
    if let Some(object) = given.as_object().filter(|_| !given.is_function()) {
      let value: Value<'js> = object.get(name)?;
      if self.is_channel(&value) {
        return value.get();
      }
      let property = format!("nameOrChannels.{name}");
      return Err(invalid(ctx, &property, "an instance of Channel", &value));
    }
    let expected = format!("of type string or an instance of {kind} or Object");
    Err(invalid(ctx, "nameOrChannels", &expected, given))
  }
}

fn invalid(ctx: &Ctx<'_>, name: &str, expected: &str, value: &Value<'_>) -> rquickjs::Error {
  let kind = if name.contains('.') { "property" } else { "argument" };
  let message = format!(
    "The \"{name}\" {kind} must be {expected}. Received {}",
    received(ctx, value)
  );
  coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message)
}

fn must_call(ctx: &Ctx<'_>, name: &str, value: &Value<'_>) -> Result<()> {
  if value.is_function() {
    return Ok(());
  }
  Err(invalid(ctx, name, "of type function", value))
}

fn instance<'js>(call: &Call<'_, 'js>) -> Result<Object<'js>> {
  call
    .this()
    .into_object()
    .ok_or_else(|| rquickjs::Exception::throw_type(call.ctx(), "not an object"))
}

fn channel<'js>(realm: &Realm<'js>, name: &Value<'js>) -> Result<Object<'js>> {
  if let Some(known) = realm.known(name)? {
    return Ok(known);
  }
  if !name.is_string() && !name.is_symbol() {
    return Err(invalid(name.ctx(), "channel", "one of type string or symbol", name));
  }
  let class: Constructor<'js> = realm.channel.clone().into_value().get()?;
  class.construct((name.clone(),))
}

fn make_channel<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let Some(made) = call.made(&call.held_as(0)?)? else {
    return Err(plainly(call.ctx(), "Channel"));
  };
  let name = call.arg(0);
  made.set("_subscribers", rquickjs::Undefined)?;
  made.set("_stores", rquickjs::Undefined)?;
  made.set("name", name.clone())?;
  made.set("_index", rquickjs::Undefined)?;
  let realm = loaded(call.ctx())?;
  let weak: Value<'js> = realm.weak.construct((made.clone(),))?;
  realm
    .set
    .call::<_, Value<'js>>((This(realm.names.clone()), name.clone(), weak))?;
  realm
    .register
    .call::<_, ()>((This(realm.registry.clone()), made.clone(), name))?;
  call.answer(made)
}

fn plainly(ctx: &Ctx<'_>, name: &str) -> rquickjs::Error {
  rquickjs::Exception::throw_type(
    ctx,
    &format!("Class constructor {name} cannot be invoked without 'new'"),
  )
}

fn subscribe<'js>(realm: &Realm<'js>, channel: &Object<'js>, listener: Value<'js>) -> Result<()> {
  must_call(channel.ctx(), "subscription", &listener)?;
  realm.activate(channel)?;
  let list = copy(&channel.get("_subscribers")?, None)?;
  list.set(list.len(), listener)?;
  channel.set("_subscribers", list)
}

fn copy<'js>(from: &Array<'js>, without: Option<usize>) -> Result<Array<'js>> {
  let list = Array::new(from.ctx().clone())?;
  for at in (0..from.len()).filter(|at| Some(*at) != without) {
    list.set(list.len(), from.get::<Value<'js>>(at)?)?;
  }
  Ok(list)
}

fn unsubscribe<'js>(realm: &Realm<'js>, channel: &Object<'js>, listener: &Value<'js>) -> Result<bool> {
  if !realm.is_active(channel) {
    return Ok(false);
  }
  let list: Array<'js> = channel.get("_subscribers")?;
  for at in 0..list.len() {
    if list.get::<Value<'js>>(at)? == *listener {
      channel.set("_subscribers", copy(&list, Some(at))?)?;
      realm.settle(channel)?;
      return Ok(true);
    }
  }
  Ok(false)
}

/// What a channel does whether or not anything listens to it.
const CHANNEL: &[(&str, i32, Native)] = &[
  ("subscribe", 1, |call| {
    subscribe(&*loaded(call.ctx())?, &instance(&call)?, call.arg(0))?;
    call.undefined()
  }),
  ("unsubscribe", 1, |call| {
    call.answer(unsubscribe(&*loaded(call.ctx())?, &instance(&call)?, &call.arg(0))?)
  }),
  ("bindStore", 2, |call| {
    let (realm, channel) = (loaded(call.ctx())?, instance(&call)?);
    realm.activate(&channel)?;
    let stores: Object<'_> = channel.get("_stores")?;
    realm
      .set
      .call::<_, Value<'_>>((This(stores), call.arg(0), call.arg(1)))?;
    call.undefined()
  }),
  ("unbindStore", 1, |call| {
    let (realm, channel) = (loaded(call.ctx())?, instance(&call)?);
    if !realm.is_active(&channel) {
      return call.answer(false);
    }
    let stores: Object<'_> = channel.get("_stores")?;
    let had: bool = realm.delete.call((This(stores), call.arg(0)))?;
    if had {
      realm.settle(&channel)?;
    }
    call.answer(had)
  }),
];

const IDLE: &[(&str, i32, Native)] = &[
  ("publish", 0, |call| call.undefined()),
  ("runStores", 3, |call| apply(&call.arg(1), &call.arg(2), &call.args(3))),
  ("withStoreScope", 0, |call| scope(&call, vec![])),
];

const ACTIVE: &[(&str, i32, Native)] = &[
  ("publish", 1, |call| {
    loaded(call.ctx())?.publish(&instance(&call)?, &call.arg(0))?;
    call.undefined()
  }),
  ("runStores", 3, |call| {
    let realm = loaded(call.ctx())?;
    let entered = realm.enter(&instance(&call)?, &call.arg(0))?;
    let answer = apply(&call.arg(1), &call.arg(2), &call.args(3));
    finally(call.ctx(), answer, || realm.leave(call.ctx(), &entered))
  }),
  ("withStoreScope", 1, |call| {
    let entered = loaded(call.ctx())?.enter(&instance(&call)?, &call.arg(0))?;
    scope(&call, entered)
  }),
];

/// What `using` ends: publishes to a channel if there is one, then lets go of
/// what was entered.
fn disposable<'js>(
  ctx: &Ctx<'js>,
  entered: Vec<Value<'js>>,
  end: Option<(&Object<'js>, &Value<'js>)>,
) -> Result<Object<'js>> {
  let list = Array::new(ctx.clone())?;
  for (at, scope) in entered.into_iter().enumerate() {
    list.set(at, scope)?;
  }
  let state = Object::new(ctx.clone())?;
  state.set("entered", list)?;
  if let Some((channel, context)) = end {
    state.set("end", channel.clone())?;
    state.set("context", context.clone())?;
  }
  let dispose = native(ctx, "[Symbol.dispose]", 0, &[state.into_value()], |call| {
    let (realm, state) = (loaded(call.ctx())?, call.held_as::<Object<'_>>(0)?);
    let Some(entered) = state.get::<_, Option<Array<'_>>>("entered")? else {
      return call.undefined();
    };
    state.set("entered", rquickjs::Undefined)?;
    let entered = entered.iter().collect::<Result<Vec<Value<'_>>>>()?;
    let told = match state.get::<_, Option<Object<'_>>>("end")? {
      Some(end) => realm.publish(&end, &state.get("context")?),
      None => Ok(()),
    };
    finally(call.ctx(), told, || realm.leave(call.ctx(), &entered))?;
    call.undefined()
  })?;
  let scope = Object::new(ctx.clone())?;
  scope.prop(
    loaded(ctx)?.dispose.clone(),
    Property::from(dispose).configurable().writable(),
  )?;
  Ok(scope)
}

fn scope<'js>(call: &Call<'_, 'js>, entered: Vec<Value<'js>>) -> Result<Value<'js>> {
  call.answer(disposable(call.ctx(), entered, None)?)
}

/// The channels told of a stretch of work as it starts and as it ends.
#[derive(Clone)]
struct Window<'js> {
  start: Object<'js>,
  end: Object<'js>,
}

impl<'js> Window<'js> {
  fn is_heard(&self, realm: &Realm<'js>) -> bool {
    realm.is_active(&self.start) || realm.is_active(&self.end)
  }

  fn enter(&self, realm: &Realm<'js>, context: &Value<'js>) -> Result<Option<Vec<Value<'js>>>> {
    if !self.is_heard(realm) {
      return Ok(None);
    }
    realm.enter(&self.start, context).map(Some)
  }

  /// `body` between the two, whatever comes of it.
  fn around<T>(&self, realm: &Realm<'js>, context: &Value<'js>, body: impl FnOnce() -> Result<T>) -> Result<T> {
    let entered = self.enter(realm, context)?;
    let answer = body();
    let Some(entered) = entered else {
      return answer;
    };
    let ctx = self.start.ctx();
    finally(ctx, answer, || {
      let told = realm.publish(&self.end, context);
      finally(ctx, told, || realm.leave(ctx, &entered))
    })
  }

  fn held(&self) -> [Value<'js>; 2] {
    [self.start.clone().into_value(), self.end.clone().into_value()]
  }

  fn of(call: &Call<'_, 'js>, from: usize) -> Result<Self> {
    Ok(Self {
      start: call.held_as(from)?,
      end: call.held_as(from + 1)?,
    })
  }
}

/// Subscribe a channel to the handler of its name, where there is one.
fn listen<'js>(realm: &Realm<'js>, handlers: &Value<'js>, channels: &[(&str, &Object<'js>)], on: bool) -> Result<bool> {
  let Some(handlers) = handlers.as_object() else {
    return Err(rquickjs::Exception::throw_type(
      handlers.ctx(),
      "Cannot read the handlers of a value that is no object",
    ));
  };
  let mut all = true;
  for (name, channel) in channels {
    let handler: Value<'js> = handlers.get(*name)?;
    if !handler.get::<rquickjs::Coerced<bool>>()?.0 {
      continue;
    }
    if on {
      subscribe(realm, channel, handler)?;
    } else if !unsubscribe(realm, channel, &handler)? {
      all = false;
    }
  }
  Ok(all)
}

fn bounded<'js>(call: &Call<'_, 'js>) -> Result<Window<'js>> {
  let this = instance(call)?;
  Ok(Window {
    start: this.get("start")?,
    end: this.get("end")?,
  })
}

const BOUNDED: &[(&str, i32, Native)] = &[
  ("subscribe", 1, |call| {
    let window = bounded(&call)?;
    let channels = [("start", &window.start), ("end", &window.end)];
    listen(&*loaded(call.ctx())?, &call.arg(0), &channels, true)?;
    call.undefined()
  }),
  ("unsubscribe", 1, |call| {
    let window = bounded(&call)?;
    let channels = [("start", &window.start), ("end", &window.end)];
    call.answer(listen(&*loaded(call.ctx())?, &call.arg(0), &channels, false)?)
  }),
  ("withScope", 0, |call| {
    let ctx = call.ctx();
    let (realm, window) = (loaded(ctx)?, bounded(&call)?);
    let mut context = call.arg(0);
    if context.is_undefined() {
      context = Object::new_proto(ctx.clone(), None)?.into_value();
    }
    match window.enter(&realm, &context)? {
      Some(entered) => call.answer(disposable(ctx, entered, Some((&window.end, &context)))?),
      None => scope(&call, vec![]),
    }
  }),
  ("run", 3, |call| {
    let mut context = call.arg(0);
    if context.is_undefined() || context.is_null() {
      context = Object::new(call.ctx().clone())?.into_value();
    }
    bounded(&call)?.around(&*loaded(call.ctx())?, &context, || {
      apply(&call.arg(1), &call.arg(2), &call.args(3))
    })
  }),
];

fn make_bounded<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let Some(made) = call.made(&call.held_as(0)?)? else {
    return Err(plainly(call.ctx(), "BoundedChannel"));
  };
  let realm = loaded(call.ctx())?;
  for name in ["start", "end"] {
    made.prop(name, Property::from(realm.part(&call.arg(0), name, "BoundedChannel")?))?;
  }
  call.answer(made)
}

/// A tracing channel's parts, as it keeps them.
struct Traced<'js> {
  call: Window<'js>,
  after: Window<'js>,
  error: Object<'js>,
}

impl<'js> Traced<'js> {
  fn of(call: &Call<'_, 'js>, realm: &Realm<'js>) -> Result<Self> {
    let this = instance(call)?;
    let parts: Array<'js> = this.get(realm.windows.clone())?;
    Ok(Self {
      call: Window {
        start: parts.get(0)?,
        end: parts.get(1)?,
      },
      after: Window {
        start: parts.get(2)?,
        end: parts.get(3)?,
      },
      error: this.get("error")?,
    })
  }

  fn channels(&self) -> [(&'static str, &Object<'js>); 5] {
    [
      ("start", &self.call.start),
      ("end", &self.call.end),
      ("asyncStart", &self.after.start),
      ("asyncEnd", &self.after.end),
      ("error", &self.error),
    ]
  }

  fn is_heard(&self, realm: &Realm<'js>) -> bool {
    self.channels().iter().any(|(_, channel)| realm.is_active(channel))
  }

  /// `body` in the window of the call, with an error it throws told of.
  fn traced(
    &self,
    realm: &Realm<'js>,
    context: &Value<'js>,
    body: impl FnOnce() -> Result<Value<'js>>,
  ) -> Result<Value<'js>> {
    self.call.around(realm, context, || {
      body().or_else(|error| {
        let ctx = context.ctx();
        let thrown = caught(ctx, error)?;
        put(context, "error", thrown.clone())?;
        realm.publish(&self.error, context)?;
        Err(ctx.throw(thrown))
      })
    })
  }
}

fn put<'js>(context: &Value<'js>, name: &str, value: Value<'js>) -> Result<()> {
  match context.as_object() {
    Some(context) => context.set(name, value),
    None => Err(rquickjs::Exception::throw_type(
      context.ctx(),
      &format!("Cannot set the '{name}' of a context that is no object"),
    )),
  }
}

fn context_of<'js>(call: &Call<'_, 'js>, index: usize) -> Result<Value<'js>> {
  let given = call.arg(index);
  if given.is_undefined() {
    return Ok(Object::new_proto(call.ctx().clone(), None)?.into_value());
  }
  Ok(given)
}

fn trace_sync<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let realm = loaded(call.ctx())?;
  let traced = Traced::of(&call, &realm)?;
  let run = || apply(&call.arg(0), &call.arg(2), &call.args(3));
  if !traced.is_heard(&realm) {
    return run();
  }
  let context = context_of(&call, 1)?;
  traced.traced(&realm, &context, || {
    let answer = run()?;
    put(&context, "result", answer.clone())?;
    Ok(answer)
  })
}

fn then_of<'js>(value: &Value<'js>) -> Result<Option<Value<'js>>> {
  let Some(object) = value.as_object() else {
    return Ok(None);
  };
  let then: Value<'js> = object.get("then")?;
  Ok(then.is_function().then_some(then))
}

fn warn_of_plain<'js>(ctx: &Ctx<'js>, run: &Value<'js>) -> Result<()> {
  let name: String = match run.as_object() {
    Some(run) => super::render::text_of(&run.get("name")?)?,
    None => String::new(),
  };
  let name = if name.is_empty() { "<anonymous>" } else { &name };
  let Ok(process) = super::process::process_object(ctx) else {
    return Ok(());
  };
  let warn: Function<'js> = process.get("emitWarning")?;
  warn.call((format!(
    "tracePromise was called with the function '{name}', which returned a non-thenable."
  ),))
}

/// The listener for one way a promise can go. Held: the context, the error
/// channel, and the window after the call.
fn settled(call: &Call<'_, '_>, name: &str) -> Result<()> {
  let (realm, context) = (loaded(call.ctx())?, call.held(0));
  put(&context, name, call.arg(0))?;
  if name == "error" {
    realm.publish(&call.held_as(1)?, &context)?;
  }
  Window::of(call, 2)?.around(&realm, &context, || Ok(()))
}

fn trace_promise<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let realm = loaded(ctx)?;
  let traced = Traced::of(&call, &realm)?;
  let run = || apply(&call.arg(0), &call.arg(2), &call.args(3));
  if !traced.is_heard(&realm) {
    let answer = run()?;
    if then_of(&answer)?.is_none() {
      warn_of_plain(ctx, &call.arg(0))?;
    }
    return Ok(answer);
  }
  let context = context_of(&call, 1)?;
  traced.traced(&realm, &context, || {
    let answer = run()?;
    let Some(then) = then_of(&answer)? else {
      warn_of_plain(ctx, &call.arg(0))?;
      put(&context, "result", answer.clone())?;
      return Ok(answer);
    };
    let [start, end] = traced.after.held();
    let held = [context.clone(), traced.error.clone().into_value(), start, end];
    let kept = native(ctx, "onResolve", 1, &held, |call| {
      settled(&call, "result")?;
      Ok(call.arg(0))
    })?;
    let ours = answer
      .as_object()
      .is_some_and(|object| object.is_promise() && object.get_prototype().as_ref() == Some(&realm.promise));
    if ours {
      let refused = native(ctx, "onRejectWithRethrow", 1, &held, |call| {
        settled(&call, "error")?;
        Err(call.ctx().throw(call.arg(0)))
      })?;
      // Looked up now: it is what carries an `AsyncLocalStorage` on.
      let then: Value<'js> = realm.promise.get("then")?;
      return apply(&then, &answer, &[kept.into_value(), refused.into_value()]);
    }
    let refused = native(ctx, "onReject", 1, &held, |call| {
      settled(&call, "error")?;
      call.undefined()
    })?;
    apply(&then, &answer, &[kept.into_value(), refused.into_value()])?;
    Ok(answer)
  })
}

fn trace_callback<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let realm = loaded(ctx)?;
  let traced = Traced::of(&call, &realm)?;
  let mut args = call.args(4);
  if !traced.is_heard(&realm) {
    return apply(&call.arg(0), &call.arg(3), &args);
  }
  let given = call.arg(1);
  let position = if given.is_undefined() {
    -1.0
  } else {
    given.get::<rquickjs::Coerced<f64>>()?.0.trunc()
  };
  let count = args.len() as f64;
  let at = if position < 0.0 { position + count } else { position };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the list by the check.
  let at = (at >= 0.0 && at < count).then_some(at as usize);
  let context = context_of(&call, 2)?;
  let callback = at.map_or_else(|| Value::new_undefined(ctx.clone()), |at| args[at].clone());
  must_call(ctx, "callback", &callback)?;
  let [start, end] = traced.after.held();
  let held = [context.clone(), traced.error.clone().into_value(), start, end, callback];
  let wrapped = native(ctx, "wrappedCallback", 2, &held, |call| {
    let (realm, context, error) = (loaded(call.ctx())?, call.held(0), call.arg(0));
    if error.get::<rquickjs::Coerced<bool>>()?.0 {
      put(&context, "error", error)?;
      realm.publish(&call.held_as(1)?, &context)?;
    } else {
      put(&context, "result", call.arg(1))?;
    }
    Window::of(&call, 2)?.around(&realm, &context, || apply(&call.held(4), &call.this(), &call.args(0)))
  })?;
  if let Some(at) = at {
    args[at] = wrapped.into_value();
  }
  traced.traced(&realm, &context, || apply(&call.arg(0), &call.arg(3), &args))
}

const TRACING: &[(&str, i32, Native)] = &[
  ("subscribe", 1, |call| {
    let realm = loaded(call.ctx())?;
    listen(&realm, &call.arg(0), &Traced::of(&call, &realm)?.channels(), true)?;
    call.undefined()
  }),
  ("unsubscribe", 1, |call| {
    let realm = loaded(call.ctx())?;
    call.answer(listen(
      &realm,
      &call.arg(0),
      &Traced::of(&call, &realm)?.channels(),
      false,
    )?)
  }),
  ("traceSync", 1, trace_sync),
  ("tracePromise", 1, trace_promise),
  ("traceCallback", 1, trace_callback),
];

fn make_tracing<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let Some(made) = call.made(&call.held_as(0)?)? else {
    return Err(plainly(ctx, "TracingChannel"));
  };
  let (realm, given) = (loaded(ctx)?, call.arg(0));
  let parts = Array::new(ctx.clone())?;
  if given.is_null() {
    return Err(rquickjs::Exception::throw_type(
      ctx,
      "Cannot read properties of null (reading 'start')",
    ));
  }
  if given.is_string() || (given.is_object() && !given.is_function()) {
    for (at, name) in ["start", "end", "asyncStart", "asyncEnd"].into_iter().enumerate() {
      let part = match given.as_object() {
        // Looked at as the two halves are made, whose own names these are.
        Some(channels) => {
          let half = Object::new(ctx.clone())?;
          let own = if at % 2 == 0 { "start" } else { "end" };
          half.set(own, channels.get::<_, Value<'js>>(name)?)?;
          realm.part(half.as_value(), own, "BoundedChannel")?
        },
        None => realm.part(&given, name, "BoundedChannel")?,
      };
      parts.set(at, part)?;
    }
  }
  let error = realm.part(&given, "error", "TracingChannel")?;
  made.prop(realm.windows.clone(), Property::from(parts))?;
  made.prop("error", Property::from(error))?;
  call.answer(made)
}

/// Whether anything listens to a channel, and the parts of a tracing channel.
fn getters<'js>(bounds: &Object<'js>, tracing: &Object<'js>) -> Result<()> {
  getter(bounds, false, "hasSubscribers", |call| {
    call.answer(bounded(&call)?.is_heard(&*loaded(call.ctx())?))
  })?;
  getter(tracing, false, "start", |call| {
    call.answer(Traced::of(&call, &*loaded(call.ctx())?)?.call.start)
  })?;
  getter(tracing, false, "end", |call| {
    call.answer(Traced::of(&call, &*loaded(call.ctx())?)?.call.end)
  })?;
  getter(tracing, false, "asyncStart", |call| {
    call.answer(Traced::of(&call, &*loaded(call.ctx())?)?.after.start)
  })?;
  getter(tracing, false, "asyncEnd", |call| {
    call.answer(Traced::of(&call, &*loaded(call.ctx())?)?.after.end)
  })?;
  getter(tracing, false, "hasSubscribers", |call| {
    let realm = loaded(call.ctx())?;
    call.answer(Traced::of(&call, &realm)?.is_heard(&realm))
  })
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let globals = ctx.globals();
  let intrinsic = |name: &str| globals.get::<_, Object<'js>>(name)?.get::<_, Object<'js>>("prototype");
  let object = || Object::new(ctx.clone());
  let (map_part, idle, active) = (intrinsic("Map")?, object()?, object()?);
  let (bounds, tracing) = (object()?, object()?);
  let channel_class = class(ctx, "Channel", 1, &idle, &[], make_channel)?;
  class(ctx, "ActiveChannel", 0, &active, &[], |call| {
    match call.made(&call.held_as(0)?)? {
      Some(made) => call.answer(made),
      None => Err(plainly(call.ctx(), "ActiveChannel")),
    }
  })?;
  for (prototype, listening, own) in [(&idle, false, IDLE), (&active, true, ACTIVE)] {
    methods(prototype, false, CHANNEL)?;
    if listening {
      getter(prototype, false, "hasSubscribers", |call| call.answer(true))?;
    } else {
      getter(prototype, false, "hasSubscribers", |call| call.answer(false))?;
    }
    methods(prototype, false, own)?;
  }
  // By its prototype alone, which is one of two.
  let is_channel = native(ctx, "[Symbol.hasInstance]", 1, &[], |call| {
    call.answer(loaded(call.ctx())?.is_channel(&call.arg(0)))
  })?;
  channel_class.prop(
    PredefinedAtom::SymbolHasInstance,
    Property::from(is_channel).configurable().writable(),
  )?;
  let bounded_class = class(ctx, "BoundedChannel", 1, &bounds, &[], make_bounded)?;
  let tracing_class = class(ctx, "TracingChannel", 1, &tracing, &[], make_tracing)?;
  getters(&bounds, &tracing)?;
  methods(&bounds, false, BOUNDED)?;
  methods(&tracing, false, TRACING)?;

  let map: Constructor<'js> = globals.get("Map")?;
  let names: Object<'js> = map.construct(())?;
  // Only the collector drops a name, and not one that has a new channel.
  let drop_name = native(ctx, "", 1, &[], |call| {
    let realm = loaded(call.ctx())?;
    if realm.known(&call.arg(0))?.is_none() {
      realm
        .delete
        .call::<_, Value<'_>>((This(realm.names.clone()), call.arg(0)))?;
    }
    call.undefined()
  })?;
  let registry: Object<'js> = globals
    .get::<_, Constructor<'js>>("FinalizationRegistry")?
    .construct((drop_name,))?;
  let symbol: Function<'js> = globals.get("Symbol")?;
  let _ = ctx.store_userdata(Loaded(Rc::new(Realm {
    names,
    kept: map.construct(())?,
    map,
    get: map_part.get("get")?,
    set: map_part.get("set")?,
    delete: map_part.get("delete")?,
    each: map_part.get("forEach")?,
    weak: globals.get("WeakRef")?,
    deref: intrinsic("WeakRef")?.get("deref")?,
    register: registry.get("register")?,
    registry,
    queue: globals.get("queueMicrotask")?,
    promise: intrinsic("Promise")?,
    dispose: symbol.get("dispose")?,
    windows: symbol.call(("windows",))?,
    idle,
    active,
    channel: channel_class.clone(),
  })));

  let exports = object()?;
  let make: &[(&str, &Function<'js>)] = &[("tracingChannel", &tracing_class), ("boundedChannel", &bounded_class)];
  for (name, class) in make {
    let made = native(ctx, name, 1, &[(*class).clone().into_value()], |call| {
      call.held_as::<Constructor<'_>>(0)?.construct((call.arg(0),))
    })?;
    exports.set(*name, made)?;
  }
  methods(
    &exports,
    true,
    &[
      ("channel", 1, |call| {
        call.answer(channel(&*loaded(call.ctx())?, &call.arg(0))?)
      }),
      ("hasSubscribers", 1, |call| {
        let realm = loaded(call.ctx())?;
        let known = realm.known(&call.arg(0))?;
        call.answer(known.is_some_and(|channel| realm.is_active(&channel)))
      }),
      ("subscribe", 2, |call| {
        let realm = loaded(call.ctx())?;
        subscribe(&realm, &channel(&realm, &call.arg(0))?, call.arg(1))?;
        call.undefined()
      }),
      ("unsubscribe", 2, |call| {
        let realm = loaded(call.ctx())?;
        call.answer(unsubscribe(&realm, &channel(&realm, &call.arg(0))?, &call.arg(1))?)
      }),
    ],
  )?;
  exports.set("Channel", channel_class)?;
  exports.set("BoundedChannel", bounded_class)?;
  let ordered = object()?;
  for name in EXPORTS {
    ordered.set(*name, exports.get::<_, Value<'js>>(*name)?)?;
  }
  Ok(ordered)
}

bundled_module!(
  /// `import dc from 'node:diagnostics_channel'`.
  DiagnosticsChannelModule,
  build,
  [
    "channel",
    "hasSubscribers",
    "subscribe",
    "tracingChannel",
    "unsubscribe",
    "boundedChannel",
    "Channel",
    "BoundedChannel",
  ]
);
