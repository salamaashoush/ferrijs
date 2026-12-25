use std::cell::Cell;
use std::rc::Rc;

use rquickjs::object::Property;
use rquickjs::{Array, Atom, Ctx, Function, JsLifetime, Object, Result, Value};

use crate::node::check;
use crate::node::process::process_object;
use crate::node::render::text_of;
use crate::node::util::inspect_function;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Args, Call, Native, apply, caught, class, finally, knowing_itself, methods, native};
use crate::utils::raw::{Id, Name, Own, Ref};

/// The names and symbols emitters keep their state under. `emit` runs for
/// everything that happens in a realm, so these are made into atoms once.
#[derive(JsLifetime)]
pub(crate) struct Emitters<'js> {
  events: Name<'js>,
  count: Name<'js>,
  most: Name<'js>,
  error: Name<'js>,
  new_listener: Name<'js>,
  remove_listener: Name<'js>,
  prepend_listener: Name<'js>,
  listener: Name<'js>,
  warned: Name<'js>,
  emit: Name<'js>,
  on: Name<'js>,
  pub(super) capture: Name<'js>,
  shape: Name<'js>,
  /// `EventEmitter.captureRejections`, for those made from now on. The prototype says
  /// `false` for all that have nothing else of their own.
  pub(super) captures: Cell<bool>,
  watched: Name<'js>,
  pub(super) monitor: Value<'js>,
  pub(crate) rejection: Value<'js>,
  /// Where an `EventTarget` keeps the most listeners it should have.
  pub(super) target_most: Name<'js>,
  pub(super) target_warned: Name<'js>,
  pub(super) default_most: Cell<f64>,
  pub(crate) prototype: Object<'js>,
}

#[derive(JsLifetime)]
struct Loaded<'js>(Rc<Emitters<'js>>);

pub(crate) fn loaded<'js>(ctx: &Ctx<'js>) -> Option<Rc<Emitters<'js>>> {
  ctx.userdata::<Loaded<'js>>().map(|loaded| Rc::clone(&loaded.0))
}

pub(crate) fn emitters<'js>(ctx: &Ctx<'js>) -> Result<Rc<Emitters<'js>>> {
  loaded(ctx).ok_or_else(|| rquickjs::Exception::throw_internal(ctx, "events is not loaded"))
}

fn instance<'js>(call: &Call<'_, 'js>) -> Result<Object<'js>> {
  call
    .this()
    .into_object()
    .ok_or_else(|| rquickjs::Exception::throw_type(call.ctx(), "not an EventEmitter"))
}

/// `target[name](...args)`.
pub(super) fn invoke<'js>(target: &Value<'js>, name: &str, args: &[Value<'js>]) -> Result<Value<'js>> {
  let Some(object) = target.as_object() else {
    return Err(rquickjs::Exception::throw_type(target.ctx(), "not an object"));
  };
  apply(&object.get(name)?, target, args)
}

impl<'js> Emitters<'js> {
  fn table(&self, target: &Object<'js>) -> Result<Option<Object<'js>>> {
    Ok(target.get::<_, Value<'js>>(self.events.atom())?.into_object())
  }

  fn empty(&self, target: &Object<'js>) -> Result<Object<'js>> {
    let table = Object::new_proto(target.ctx().clone(), None)?;
    target.set(self.events.atom(), table.clone())?;
    target.set(self.count.atom(), 0)?;
    Ok(table)
  }

  /// Whether what a listener of it is rejected with becomes an `error`.
  pub(crate) fn captures(&self, target: Ref<'_, '_>) -> Result<bool> {
    if target.own(self.capture.id())?.is_some() {
      return Ok(target.get(self.capture.id())?.by_ref().is_true());
    }
    // One that no constructor made goes by the setting as it is now. The others have a
    // limit of their own, and say nothing where it was off as they were made.
    Ok(self.captures.get() && target.own(self.most.id())?.is_none())
  }

  /// Whether nothing it inherits has state of its own, for [`Self::init_fresh`].
  pub(crate) fn is_fresh(&self, target: Ref<'_, '_>) -> Result<bool> {
    Ok(target.get(self.events.id())?.by_ref().is_undefined() && target.get(self.most.id())?.by_ref().is_undefined())
  }

  /// [`Self::init`] with no options, for an object `new` has just made of a
  /// class whose prototypes hold no state of their own.
  pub(crate) fn init_fresh(&self, target: Ref<'_, '_>) -> Result<()> {
    let engine = target.engine();
    target.define(self.events.id(), engine.table()?)?;
    target.define(self.count.id(), engine.int(0))?;
    target.define(self.most.id(), engine.undefined())?;
    if self.captures.get() {
      target.define(self.capture.id(), engine.bool(true))?;
    }
    Ok(())
  }

  /// What makes any object an emitter.
  pub(crate) fn init(&self, target: &Object<'js>, options: &Value<'js>) -> Result<()> {
    let known: Value<'js> = target.get(self.events.atom())?;
    let inherited: Value<'js> = match target.get_prototype() {
      Some(prototype) => prototype.get(self.events.atom())?,
      None => Value::new_undefined(target.ctx().clone()),
    };
    // Set before this ran, by a subclass that knows its own events.
    let shaped = !known.is_undefined() && known != inherited;
    if !shaped {
      self.empty(target)?;
    }
    target.set(self.shape.atom(), shaped)?;
    let most: Value<'js> = target.get(self.most.atom())?;
    if check::truthy(&most)? {
      target.set(self.most.atom(), most)?;
    } else {
      target.set(self.most.atom(), rquickjs::Undefined)?;
    }
    if let Some(options) = options.as_object() {
      let capture: Value<'js> = options.read("captureRejections")?;
      if check::truthy(&capture)? {
        let capture = check::boolean(target.ctx(), &capture, "options.captureRejections")?;
        return target.set(self.capture.atom(), capture);
      }
    }
    target.set(self.capture.atom(), self.captures.get())
  }

  pub(super) fn most(&self, target: &Object<'js>) -> Result<Value<'js>> {
    let own: Value<'js> = target.get(self.most.atom())?;
    if own.is_undefined() {
      return Ok(Value::new_number(target.ctx().clone(), self.default_most.get()));
    }
    Ok(own)
  }

  /// A listener that answers with a promise may have it watched.
  fn watch(
    &self,
    ctx: &Ctx<'js>,
    target: Ref<'_, '_>,
    answer: &Value<'js>,
    kind: Ref<'_, '_>,
    args: Args<'_>,
  ) -> Result<()> {
    let target: Object<'js> = target.to_value(ctx).get()?;
    let watched = (|| {
      let Some(promise) = answer.as_object() else {
        return Ok(());
      };
      let then: Value<'js> = promise.read("then")?;
      if !then.is_function() {
        return Ok(());
      }
      let rest = Array::new(ctx.clone())?;
      for at in 0..args.len() {
        rest.set(at, args.at(crate::utils::raw::Engine::new(ctx), at).to_value(ctx))?;
      }
      let held = [target.clone().into_value(), kind.to_value(ctx), rest.into_value()];
      let refused = native(ctx, "", 1, &held, |call| {
        // On a later tick, so that what comes of it is no rejection of this
        // promise.
        crate::uncaught::tick(
          call.ctx(),
          tell_of_rejection,
          &[call.held_ref(0), call.held_ref(1), call.held_ref(2), call.arg_ref(0)],
        )?;
        call.undefined()
      })?;
      let nothing = Value::new_undefined(ctx.clone());
      apply(&then, answer, &[nothing, refused.into_value()])?;
      Ok(())
    })();
    match watched {
      Ok(()) => Ok(()),
      Err(error) => {
        let thrown = caught(ctx, error)?;
        self.tell(&target, "error", &[thrown])
      },
    }
  }

  /// `target.emit(name, ...args)`, whichever `emit` it has.
  fn tell(&self, target: &Object<'js>, name: &str, args: &[Value<'js>]) -> Result<()> {
    let name = rquickjs::String::from_str(target.ctx().clone(), name)?.into_value();
    let mut all = vec![name];
    all.extend_from_slice(args);
    apply(&target.get(self.emit.atom())?, target.as_value(), &all)?;
    Ok(())
  }

  /// What a listener was before `once` wrapped it.
  fn unwrapped(&self, listener: &Value<'js>) -> Result<Value<'js>> {
    if let Some(object) = listener.as_object() {
      let inner: Value<'js> = object.get(self.listener.atom())?;
      if !inner.is_undefined() && !inner.is_null() {
        return Ok(inner);
      }
    }
    Ok(listener.clone())
  }

  pub(crate) fn add(
    &self,
    ctx: &Ctx<'js>,
    target: Ref<'_, '_>,
    kind: Ref<'_, '_>,
    listener: Ref<'_, '_>,
    first: bool,
  ) -> Result<()> {
    if !listener.is_function() {
      return check::function(ctx, &listener.to_value(ctx), "listener");
    }
    let engine = target.engine();
    let mut table = target.get(self.events.id())?;
    if table.by_ref().is_undefined() {
      table = engine.table()?;
      target.set(self.events.id(), table.by_ref().to_own())?;
      target.set(self.count.id(), engine.int(0))?;
    } else if !table.by_ref().get(self.new_listener.id())?.by_ref().is_undefined() {
      // Before it is added, so that one for `newListener` does not hear of
      // itself. A listener may have put another table in place.
      let inner = self.inner(listener)?;
      let name = rquickjs::String::from_str(ctx.clone(), "newListener")?.into_value();
      target.invoke(self.emit.id(), &[Ref::of(&name), kind, inner.by_ref()])?;
      table = target.get(self.events.id())?;
    }
    let (table, name) = (table.by_ref(), kind.key()?);
    let known = table.get(name.id())?;
    let known = known.by_ref();
    if known.is_undefined() {
      table.set(name.id(), listener.to_own())?;
      let count = target.get(self.count.id())?.by_ref().int();
      return target.set(self.count.id(), engine.int(count + 1));
    }
    let made;
    let (list, count) = if known.is_array() {
      let end = known.len()?;
      if first {
        for at in (0..end).rev() {
          known.put(at + 1, known.at(at)?)?;
        }
      }
      known.put(if first { 0 } else { end }, listener.to_own())?;
      (known, end + 1)
    } else {
      made = engine.list(&if first { [listener, known] } else { [known, listener] })?;
      table.set(name.id(), made.by_ref().to_own())?;
      (made.by_ref(), 2)
    };
    let own = target.get(self.most.id())?;
    let most = if own.by_ref().is_undefined() {
      self.default_most.get()
    } else {
      own.by_ref().to_value(ctx).as_number().unwrap_or(0.0)
    };
    if most > 0.0 && f64::from(count) > most && !list.get(self.warned.id())?.by_ref().is_true() {
      list.set(self.warned.id(), engine.bool(true))?;
      let target: Object<'js> = target.to_value(ctx).get()?;
      return warn(&target, &kind.to_value(ctx), count as usize, most, &EMITTER);
    }
    Ok(())
  }

  /// What a listener was before `once` wrapped it.
  fn inner<'c>(&self, listener: Ref<'_, 'c>) -> Result<Own<'c>> {
    let inner = listener.get(self.listener.id())?;
    Ok(if inner.by_ref().is_nullish() {
      listener.to_own()
    } else {
      inner
    })
  }

  /// Whether `found`, as it is kept, is `listener`: itself, or what `once` put
  /// around it.
  fn is_kept(&self, found: Ref<'_, '_>, listener: Ref<'_, '_>) -> Result<bool> {
    Ok(found.is(listener) || found.get(self.listener.id())?.by_ref().is(listener))
  }

  /// Take a name whose last listener goes out of the table.
  fn forget(&self, target: Ref<'_, '_>, table: Ref<'_, '_>, name: Id) -> Result<()> {
    let engine = target.engine();
    let left = target.get(self.count.id())?.by_ref().int() - 1;
    target.set(self.count.id(), engine.int(left))?;
    if target.get(self.shape.id())?.by_ref().is_true() {
      return table.set(name, engine.undefined());
    }
    if left == 0 {
      return target.set(self.events.id(), engine.table()?);
    }
    table.remove(name)
  }

  pub(crate) fn remove(
    &self,
    ctx: &Ctx<'js>,
    target: Ref<'_, '_>,
    kind: Ref<'_, '_>,
    listener: Ref<'_, '_>,
  ) -> Result<()> {
    if !listener.is_function() {
      return check::function(ctx, &listener.to_value(ctx), "listener");
    }
    let table = target.get(self.events.id())?;
    let table = table.by_ref();
    if table.is_undefined() {
      return Ok(());
    }
    let name = kind.key()?;
    let known = table.get(name.id())?;
    let known = known.by_ref();
    if known.is_undefined() {
      return Ok(());
    }
    let removed = if known.is_array() {
      let end = known.len()?;
      let mut place = None;
      for at in (0..end).rev() {
        if self.is_kept(known.at(at)?.by_ref(), listener)? {
          place = Some(at);
          break;
        }
      }
      let Some(place) = place else {
        return Ok(());
      };
      if end == 2 {
        table.set(name.id(), known.at(1 - place)?)?;
      } else {
        for at in place + 1..end {
          known.put(at - 1, known.at(at)?)?;
        }
        known.cut(end - 1)?;
      }
      listener
    } else {
      if !self.is_kept(known, listener)? {
        return Ok(());
      }
      self.forget(target, table, name.id())?;
      known
    };
    if table.get(self.remove_listener.id())?.by_ref().is_undefined() {
      return Ok(());
    }
    let event = rquickjs::String::from_str(ctx.clone(), "removeListener")?.into_value();
    let inner = self.inner(removed)?;
    target.invoke(self.emit.id(), &[Ref::of(&event), kind, inner.by_ref()])?;
    Ok(())
  }

  /// What is kept for a name: nothing, one, or several.
  fn kept(&self, target: &Object<'js>, kind: &Value<'js>) -> Result<Vec<Value<'js>>> {
    let Some(table) = self.table(target)? else {
      return Ok(Vec::new());
    };
    let known: Value<'js> = table.get(Atom::from_value(target.ctx().clone(), kind)?)?;
    if known.is_undefined() {
      return Ok(Vec::new());
    }
    match known.as_array() {
      Some(list) => list.iter().collect(),
      None => Ok(vec![known]),
    }
  }

  /// A listener that removes itself as it is first called.
  fn wrap_once(&self, call: &Call<'_, 'js>) -> Result<Function<'js>> {
    let held = [call.this(), call.arg(0), call.arg(1)];
    let wrapper = knowing_itself(call.ctx(), "wrapper", 0, &held, |call| {
      let itself = call.held(3);
      if itself.is_undefined() {
        return call.undefined();
      }
      call.hold(3, call.undefined()?);
      let (target, kind, listener) = (call.held(0), call.held(1), call.held(2));
      let remove = emitters(call.ctx())?.remove_listener.id();
      Ref::of(&target).invoke(remove, &[Ref::of(&kind), Ref::of(&itself)])?;
      Ok(
        call
          .pass_on(Ref::of(&listener), Ref::of(&target), 0)?
          .into_value(call.ctx()),
      )
    })?;
    Ref::of(wrapper.as_value()).define(self.listener.id(), call.arg_ref(1).to_own())?;
    Ok(wrapper)
  }
}

/// How a warning names what has too many listeners.
pub(super) struct Named {
  class: &'static str,
  property: &'static str,
  remedy: &'static str,
}

const EMITTER: Named = Named {
  class: "EventEmitter",
  property: "emitter",
  remedy: "emitter.setMaxListeners()",
};

pub(super) const EVENT_TARGET: Named = Named {
  class: "EventTarget",
  property: "target",
  remedy: "events.setMaxListeners()",
};

/// Warn of more listeners than there should be.
pub(super) fn warn<'js>(target: &Object<'js>, kind: &Value<'js>, count: usize, most: f64, named: &Named) -> Result<()> {
  let ctx = target.ctx();
  let shallow = Object::new(ctx.clone())?;
  shallow.write("depth", -1)?;
  let shown: String = inspect_function(ctx)?.call((target.clone(), shallow))?;
  let name = match kind.as_symbol() {
    Some(symbol) => symbol_text(symbol)?,
    None => text_of(kind)?,
  };
  let Named {
    class,
    property,
    remedy,
  } = named;
  let message = format!(
    "Possible {class} memory leak detected. {count} {name} listeners added to {shown}. MaxListeners is {most}. Use {remedy} to increase limit"
  );
  let error: rquickjs::function::Constructor<'js> = ctx.globals().get("Error")?;
  let warning: Object<'js> = error.construct((message,))?;
  warning.write("name", "MaxListenersExceededWarning")?;
  warning.set(*property, target.clone())?;
  warning.write("type", kind.clone())?;
  warning.write("count", count)?;
  let Ok(process) = process_object(ctx) else {
    return Ok(());
  };
  let warn: Function<'js> = process.read("emitWarning")?;
  warn.call((rquickjs::function::This(process), warning))
}

fn symbol_text(symbol: &rquickjs::Symbol<'_>) -> Result<String> {
  let described: Value<'_> = symbol.description()?;
  let described = if described.is_undefined() {
    String::new()
  } else {
    text_of(&described)?
  };
  Ok(format!("Symbol({described})"))
}

/// The emitter, the event, what it came with, and the rejection.
fn tell_of_rejection(ctx: &Ctx<'_>, args: &[Ref<'_, '_>]) -> Result<()> {
  let emitters = emitters(ctx)?;
  let [target, kind, came, error, ..] = args else {
    return Ok(());
  };
  let target: Object<'_> = target.to_value(ctx).get()?;
  let error = error.to_value(ctx);
  let handler: Value<'_> = target.get(emitters.rejection.clone())?;
  if handler.is_function() {
    let mut args = vec![error, kind.to_value(ctx)];
    for value in came.to_value(ctx).get::<Array<'_>>()?.iter() {
      args.push(value?);
    }
    apply(&handler, target.as_value(), &args)?;
    return Ok(());
  }
  // Or a listener for `error` that rejects would go round for ever.
  let before = emitters.captures(Ref::of(target.as_value()))?;
  target.set(emitters.capture.atom(), false)?;
  let told = emitters.tell(&target, "error", &[error]);
  finally(ctx, told, || target.set(emitters.capture.atom(), before))
}

/// The error of an `error` event that nothing listens for.
fn unheard(ctx: &Ctx<'_>, args: Args<'_>) -> rquickjs::Error {
  let error = args.at(crate::utils::raw::Engine::new(ctx), 0).to_value(ctx);
  if error.is_error() {
    return ctx.throw(error);
  }
  let shown = inspect_function(ctx)
    .and_then(|inspect| inspect.call::<_, String>((error.clone(),)))
    .or_else(|failed| {
      caught(ctx, failed)?;
      text_of(&error)
    });
  let made = shown.and_then(|shown| {
    let made = crate::node::make_error(
      ctx,
      "Error",
      Some("ERR_UNHANDLED_ERROR"),
      &format!("Unhandled error. ({shown})"),
    )?;
    if let Some(object) = made.as_object() {
      object.write("context", error)?;
    }
    Ok(made)
  });
  match made {
    Ok(made) => ctx.throw(made),
    Err(failed) => failed,
  }
}

fn emit<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let emitters = emitters(call.ctx())?;
  let kind = call.arg_ref(0);
  let name = kind.key()?;
  let heard = emitters.send(call.ctx(), target(&call)?, name.id(), kind, call.rest(1))?;
  call.answer(heard)
}

impl<'js> Emitters<'js> {
  /// `target.emit(kind, ...args)`, where `emit` is known to be ours.
  pub(crate) fn send(
    &self,
    ctx: &Ctx<'js>,
    this: Ref<'_, '_>,
    name: Id,
    kind: Ref<'_, '_>,
    args: Args<'_>,
  ) -> Result<bool> {
    let is_error = name == self.error.id();
    let table = this.get(self.events.id())?;
    let table = table.by_ref();
    if table.is_undefined() {
      return if is_error { Err(unheard(ctx, args)) } else { Ok(false) };
    }
    let mut known = table.get(name)?;
    if is_error {
      if !table.get(self.watched.id())?.by_ref().is_undefined() {
        let mut all = vec![Ref::of(&self.monitor)];
        all.extend((0..args.len()).map(|at| args.at(this.engine(), at)));
        this.invoke(self.emit.id(), &all)?;
        known = table.get(name)?;
      }
      if known.by_ref().is_undefined() {
        return Err(unheard(ctx, args));
      }
    }
    let known = known.by_ref();
    if known.is_undefined() {
      return Ok(false);
    }
    let heard = |listener: Ref<'_, '_>| -> Result<()> {
      let answer = args.call(listener, this)?;
      if answer.by_ref().is_nullish() || !self.captures(this)? {
        return Ok(());
      }
      self.watch(ctx, this, &answer.into_value(ctx), kind, args)
    };
    if known.is_array() {
      // As they are now: one that is added or removed meanwhile changes nothing.
      let count = known.len()?;
      let mut listeners = Vec::with_capacity(count as usize);
      for at in 0..count {
        listeners.push(known.at(at)?);
      }
      listeners.iter().try_for_each(|listener| heard(listener.by_ref()))?;
    } else {
      heard(known)?;
    }
    Ok(true)
  }

  /// Whether anything listens for an event.
  pub(crate) fn listens(&self, target: &Object<'js>, name: &str) -> Result<bool> {
    let name = Name::new(target.ctx(), name)?;
    Ok(self.count(Ref::of(target.as_value()), name.id())? > 0)
  }

  /// How many listen for an event.
  pub(crate) fn count(&self, target: Ref<'_, '_>, name: Id) -> Result<u32> {
    let table = target.get(self.events.id())?;
    if !table.by_ref().is_object() {
      return Ok(0);
    }
    let known = table.by_ref().get(name)?;
    let known = known.by_ref();
    if known.is_array() {
      return known.len();
    }
    Ok(u32::from(!known.is_undefined()))
  }
}

fn target<'a>(call: &'a Call<'_, '_>) -> Result<Ref<'a, 'a>> {
  let this = call.this_ref();
  if this.is_object() {
    return Ok(this);
  }
  Err(rquickjs::Exception::throw_type(call.ctx(), "not an EventEmitter"))
}

fn add<'js>(call: &Call<'_, 'js>, first: bool) -> Result<Value<'js>> {
  let emitters = emitters(call.ctx())?;
  emitters.add(call.ctx(), target(call)?, call.arg_ref(0), call.arg_ref(1), first)?;
  Ok(call.this())
}

fn add_once<'js>(call: &Call<'_, 'js>, first: bool) -> Result<Value<'js>> {
  let this = target(call)?;
  if !call.arg_ref(1).is_function() {
    check::function(call.ctx(), &call.arg(1), "listener")?;
  }
  let emitters = emitters(call.ctx())?;
  let wrapped = emitters.wrap_once(call)?.into_value();
  let add = if first {
    &emitters.prepend_listener
  } else {
    &emitters.on
  };
  this.invoke(add.id(), &[call.arg_ref(0), Ref::of(&wrapped)])?;
  Ok(call.this())
}

fn remove_all<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let emitters = emitters(call.ctx())?;
  let this = instance(&call)?;
  let Some(table) = emitters.table(&this)? else {
    return Ok(this.into_value());
  };
  let told = !table
    .get::<_, Value<'js>>(emitters.remove_listener.atom())?
    .is_undefined();
  if call.count() == 0 {
    if told {
      for key in own_keys(&table)? {
        if Atom::from_value(call.ctx().clone(), &key)? != emitters.remove_listener.atom() {
          invoke(this.as_value(), "removeAllListeners", &[key])?;
        }
      }
      let last = rquickjs::String::from_str(call.ctx().clone(), "removeListener")?;
      invoke(this.as_value(), "removeAllListeners", &[last.into_value()])?;
    }
    emitters.empty(&this)?;
    this.set(emitters.shape.atom(), false)?;
    return Ok(this.into_value());
  }
  let kind = call.arg(0);
  if told {
    for listener in emitters.kept(&this, &kind)?.into_iter().rev() {
      invoke(this.as_value(), "removeListener", &[kind.clone(), listener])?;
    }
    return Ok(this.into_value());
  }
  let name = Atom::from_value(call.ctx().clone(), &kind)?;
  this.set(emitters.shape.atom(), false)?;
  if !table.get::<_, Value<'js>>(name)?.is_undefined() {
    let key = call.arg_ref(0).key()?;
    emitters.forget(target(&call)?, Ref::of(table.as_value()), key.id())?;
  }
  Ok(this.into_value())
}

/// `Reflect.ownKeys`.
fn own_keys<'js>(object: &Object<'js>) -> Result<Vec<Value<'js>>> {
  object
    .own_keys(rquickjs::object::Filter::new().string().symbol())
    .collect()
}

const PROTOTYPE: &[(&str, i32, Native)] = &[
  ("setMaxListeners", 1, |call| {
    let this = instance(&call)?;
    check::number(call.ctx(), &call.arg(0), "setMaxListeners", 0.0)?;
    let emitters = emitters(call.ctx())?;
    // It would pass for one that a constructor made from here on.
    if emitters.captures.get() && emitters.captures(call.this_ref())? {
      this.set(emitters.capture.atom(), true)?;
    }
    this.set(emitters.most.atom(), call.arg(0))?;
    Ok(this.into_value())
  }),
  ("getMaxListeners", 0, |call| {
    emitters(call.ctx())?.most(&instance(&call)?)
  }),
  ("emit", 1, emit),
  ("addListener", 2, |call| add(&call, false)),
  ("on", 2, |call| add(&call, false)),
  ("prependListener", 2, |call| add(&call, true)),
  ("once", 2, |call| add_once(&call, false)),
  ("prependOnceListener", 2, |call| add_once(&call, true)),
  ("removeListener", 2, |call| {
    let emitters = emitters(call.ctx())?;
    emitters.remove(call.ctx(), target(&call)?, call.arg_ref(0), call.arg_ref(1))?;
    Ok(call.this())
  }),
  ("off", 2, |call| call.undefined()),
  ("removeAllListeners", 1, remove_all),
  ("listeners", 1, |call| {
    let emitters = emitters(call.ctx())?;
    let mut kept = emitters.kept(&instance(&call)?, &call.arg(0))?;
    for listener in &mut kept {
      *listener = emitters.unwrapped(listener)?;
    }
    call.answer(kept)
  }),
  ("rawListeners", 1, |call| {
    call.answer(emitters(call.ctx())?.kept(&instance(&call)?, &call.arg(0))?)
  }),
  ("listenerCount", 2, |call| {
    let emitters = emitters(call.ctx())?;
    let (kept, wanted) = (emitters.kept(&instance(&call)?, &call.arg(0))?, call.arg(1));
    if wanted.is_undefined() || wanted.is_null() {
      return call.answer(kept.len());
    }
    let mut count = 0;
    for listener in &kept {
      count += i32::from(emitters.is_kept(Ref::of(listener), Ref::of(&wanted))?);
    }
    call.answer(count)
  }),
  ("eventNames", 0, |call| {
    let mut names = Vec::new();
    if let Some(table) = emitters(call.ctx())?.table(&instance(&call)?)? {
      for key in own_keys(&table)? {
        // One whose last listener went may be left with nothing.
        if !table.get::<_, Value<'_>>(key.clone())?.is_undefined() {
          names.push(key);
        }
      }
    }
    call.answer(names)
  }),
];

pub(super) fn build<'js>(ctx: &Ctx<'js>) -> Result<Function<'js>> {
  let symbol: Function<'js> = ctx.globals().get("Symbol")?;
  let key = |name: &str| Name::of(&symbol.call::<_, Value<'js>>((name,))?);
  let atom = |name: &str| Name::new(ctx, name);
  let global: Function<'js> = symbol.get("for")?;
  let monitor: Value<'js> = symbol.call(("events.errorMonitor",))?;
  let prototype = Object::new(ctx.clone())?;
  let emitters = Emitters {
    events: atom("_events")?,
    count: atom("_eventsCount")?,
    most: atom("_maxListeners")?,
    error: atom("error")?,
    new_listener: atom("newListener")?,
    remove_listener: atom("removeListener")?,
    prepend_listener: atom("prependListener")?,
    listener: atom("listener")?,
    warned: atom("warned")?,
    emit: atom("emit")?,
    on: atom("on")?,
    capture: key("kCapture")?,
    shape: key("shapeMode")?,
    captures: Cell::new(false),
    watched: Name::of(&monitor)?,
    monitor,
    rejection: global.call(("nodejs.rejection",))?,
    target_most: key("events.maxEventTargetListeners")?,
    target_warned: key("events.maxEventTargetListenersWarned")?,
    default_most: Cell::new(10.0),
    prototype: prototype.clone(),
  };
  prototype.prop(emitters.capture.atom(), Property::from(false).writable())?;
  prototype.set(emitters.events.atom(), rquickjs::Undefined)?;
  prototype.set(emitters.count.atom(), 0)?;
  prototype.set(emitters.most.atom(), rquickjs::Undefined)?;
  let made = class(ctx, "EventEmitter", 1, &prototype, &[], |call| {
    let Some(made) = call.made(&call.held_as(0)?)? else {
      return Err(rquickjs::Exception::throw_type(
        call.ctx(),
        "EventEmitter needs an object to be called on, or `new`",
      ));
    };
    let emitters = self::emitters(call.ctx())?;
    let own = Ref::of(made.as_value());
    // What `new` made has nothing of its own, and the usual one inherits
    // nothing either.
    let fresh = call.arg_ref(0).is_undefined() && !call.this_ref().is(own) && emitters.is_fresh(own)?;
    if fresh {
      emitters.init_fresh(own)?;
    } else {
      emitters.init(&made, &call.arg(0))?;
    }
    call.answer(made)
  })?;
  methods(&prototype, true, PROTOTYPE)?;
  // One function under two names, as libraries compare them.
  prototype.set("on", prototype.get::<_, Value<'js>>("addListener")?)?;
  prototype.set("off", prototype.get::<_, Value<'js>>("removeListener")?)?;
  crate::utils::userdata::keep(ctx, Loaded(Rc::new(emitters)));
  Ok(made)
}
