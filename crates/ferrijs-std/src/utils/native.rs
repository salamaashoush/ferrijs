//! Functions of our own that hold on to JavaScript values.
//!
//! A Rust closure over one is a reference the collector cannot see: a cycle
//! through it is never freed, and stops the process as its realm ends. Here the
//! engine keeps the values, with the function, and follows them like any
//! others.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;

use super::raw::{Engine, Own, Ref};
use rquickjs::atom::PredefinedAtom;
use rquickjs::class::JsClass;
use rquickjs::object::Property;
use rquickjs::{Class, Ctx, FromJs, Function, IntoJs, Object, Result, Value, qjs};

/// A call of a [`Native`].
pub struct Call<'a, 'js> {
  ctx: Ctx<'js>,
  this: qjs::JSValue,
  args: &'a [qjs::JSValue],
  /// The function's own storage, which [`Call::hold`] writes to.
  held: *mut qjs::JSValue,
  held_count: usize,
}

thread_local! {
  /// Where to put the storage of the next function that is entered, which then
  /// does nothing else. It is how one comes to hold itself.
  static PROBE: Cell<Option<*mut qjs::JSValue>> = const { Cell::new(None) };
  static PROBING: Cell<bool> = const { Cell::new(false) };
}

/// Arguments that are passed on.
#[derive(Clone, Copy)]
pub struct Args<'a>(&'a [qjs::JSValue]);

impl<'a> Args<'a> {
  /// Those of `values`, whose raw values are put in `room`.
  pub fn of<'r>(values: &'r [Ref<'_, '_>], room: &'r mut [qjs::JSValue; 6]) -> Args<'r> {
    let count = values.len().min(room.len());
    for (place, value) in room.iter_mut().zip(values) {
      *place = value.raw();
    }
    Args(&room[..count])
  }

  #[must_use]
  pub fn len(self) -> usize {
    self.0.len()
  }

  #[must_use]
  pub fn is_empty(self) -> bool {
    self.0.is_empty()
  }

  #[allow(unsafe_code)]
  #[must_use]
  pub fn at<'c>(self, engine: Engine<'c>, index: usize) -> Ref<'a, 'c> {
    // SAFETY: whatever is passed on is alive for `'a`.
    unsafe { Ref::from_raw(engine, self.0.get(index).copied().unwrap_or(qjs::JS_UNDEFINED)) }
  }

  pub fn call<'c>(self, function: Ref<'_, 'c>, this: Ref<'_, '_>) -> Result<Own<'c>> {
    function.call_raw(this, self.0)
  }
}

/// The body of such a function. It may capture nothing: what it needs is held.
pub type Native = for<'a, 'js> fn(Call<'a, 'js>) -> Result<Value<'js>>;

impl<'js> Call<'_, 'js> {
  #[allow(unsafe_code)]
  fn own(&self, value: qjs::JSValue) -> Value<'js> {
    // SAFETY: borrowed from the caller for the call, so this takes its own.
    unsafe { Value::from_raw(self.ctx.clone(), qjs::JS_DupValue(self.ctx.as_raw().as_ptr(), value)) }
  }

  #[must_use]
  pub fn ctx(&self) -> &Ctx<'js> {
    &self.ctx
  }

  #[must_use]
  pub fn this(&self) -> Value<'js> {
    self.own(self.this)
  }

  /// This call's values, for work that is to cost no more than it must.
  #[must_use]
  pub fn engine(&self) -> Engine<'_> {
    Engine::new(&self.ctx)
  }

  #[allow(unsafe_code)]
  fn borrow(&self, value: qjs::JSValue) -> Ref<'_, '_> {
    // SAFETY: whatever a call is given is alive until it returns.
    unsafe { Ref::from_raw(self.engine(), value) }
  }

  /// One of the values the function was made with, borrowed. It must not be let
  /// go of with [`Self::hold`] meanwhile.
  #[allow(unsafe_code)]
  #[must_use]
  pub fn held_ref(&self, index: usize) -> Ref<'_, '_> {
    assert!(index < self.held_count, "a value that is not held");
    // SAFETY: within the function's storage, which its caller keeps alive.
    self.borrow(unsafe { *self.held.add(index) })
  }

  /// This call's arguments, but for the first `skip`, to pass on.
  #[must_use]
  pub fn rest(&self, skip: usize) -> Args<'_> {
    Args(self.args.get(skip..).unwrap_or_default())
  }

  /// What was passed, from `skip` on.
  #[must_use]
  pub fn refs(&self, skip: usize) -> Vec<Ref<'_, '_>> {
    (skip..self.args.len()).map(|at| self.arg_ref(at)).collect()
  }

  #[must_use]
  pub fn give(&self, value: Own<'_>) -> Value<'js> {
    value.into_value(&self.ctx)
  }

  #[must_use]
  pub fn this_ref(&self) -> Ref<'_, '_> {
    self.borrow(self.this)
  }

  #[must_use]
  pub fn arg_ref(&self, index: usize) -> Ref<'_, '_> {
    self.borrow(self.args.get(index).copied().unwrap_or(qjs::JS_UNDEFINED))
  }

  /// Call `function` on `this` with this call's own arguments, but for the
  /// first `skip`.
  pub fn pass_on<'c>(&self, function: Ref<'_, 'c>, this: Ref<'_, '_>, skip: usize) -> Result<Own<'c>> {
    function.call_raw(this, self.args.get(skip..).unwrap_or_default())
  }

  /// The same call without the first `skip` arguments, for a function that passes
  /// on what another was called with.
  #[must_use]
  pub fn after(&self, skip: usize) -> Call<'_, 'js> {
    Call {
      ctx: self.ctx.clone(),
      this: self.this,
      args: self.args.get(skip..).unwrap_or_default(),
      held: self.held,
      held_count: self.held_count,
    }
  }

  /// How many arguments were passed.
  #[must_use]
  pub fn count(&self) -> usize {
    self.args.len()
  }

  /// An argument, `undefined` where there is none.
  #[must_use]
  pub fn arg(&self, index: usize) -> Value<'js> {
    self
      .args
      .get(index)
      .map_or_else(|| Value::new_undefined(self.ctx.clone()), |value| self.own(*value))
  }

  #[must_use]
  pub fn args(&self, from: usize) -> Vec<Value<'js>> {
    self
      .args
      .get(from..)
      .unwrap_or_default()
      .iter()
      .map(|value| self.own(*value))
      .collect()
  }

  /// One of the values the function was made with.
  #[allow(unsafe_code)]
  #[must_use]
  pub fn held(&self, index: usize) -> Value<'js> {
    assert!(index < self.held_count, "a value that is not held");
    // SAFETY: within the function's storage, which its caller keeps alive.
    self.own(unsafe { *self.held.add(index) })
  }

  /// Hold another value in the place of one, for this function's next calls.
  #[allow(unsafe_code)]
  pub fn hold(&self, index: usize, value: Value<'js>) {
    assert!(index < self.held_count, "a value that is not held");
    // SAFETY: as in `held`. The storage has its own reference to the new value
    // before the one to the old is given up, which may run a finalizer.
    unsafe {
      let raw = self.ctx.as_raw().as_ptr();
      let old = std::mem::replace(&mut *self.held.add(index), qjs::JS_DupValue(raw, value.as_raw()));
      qjs::JS_FreeValue(raw, old);
    }
  }

  pub fn held_as<T: FromJs<'js>>(&self, index: usize) -> Result<T> {
    self.held(index).get()
  }

  pub fn answer(&self, value: impl IntoJs<'js>) -> Result<Value<'js>> {
    value.into_js(&self.ctx)
  }

  pub fn undefined(&self) -> Result<Value<'js>> {
    Ok(Value::new_undefined(self.ctx.clone()))
  }

  /// `super(...)` with this call's own arguments, for a class named `name` whose
  /// base makes the object. It takes `new`.
  #[allow(unsafe_code)]
  pub fn construct(&self, base: &Value<'js>, name: &str) -> Result<Object<'js>> {
    if !self.this_ref().is_function() {
      let message = format!("Class constructor {name} cannot be invoked without 'new'");
      return Err(rquickjs::Exception::throw_type(&self.ctx, &message));
    }
    let count = i32::try_from(self.args.len()).unwrap_or(i32::MAX);
    // SAFETY: under `new` the engine passes the class asked for as `this`. The
    // call borrows all it is given.
    let made = unsafe {
      let raw = self.ctx.as_raw().as_ptr();
      let args = self.args.as_ptr().cast_mut();
      let made = qjs::JS_CallConstructor2(raw, base.as_raw(), self.this, count, args);
      if qjs::JS_IsException(made) {
        return Err(rquickjs::Error::Exception);
      }
      Value::from_raw(self.ctx.clone(), made)
    };
    made.get()
  }

  /// Whether a [`class`] was called with `new`, and not as the method of a function
  /// that it is a property of.
  pub fn is_new(&self) -> Result<bool> {
    let this = self.this();
    let Some(asked) = this.as_function() else {
      return Ok(false);
    };
    let asked: Value<'js> = asked.get(PredefinedAtom::Prototype)?;
    let asked = Ref::of(&asked);
    Ok(asked.is_same(self.held_ref(0)) || asked.inherits(self.held_ref(0))?)
  }

  /// Refuse a call of a [`class`] without `new`.
  pub fn needs_new(&self, name: &str) -> Result<()> {
    if self.is_new()? {
      return Ok(());
    }
    let message = format!("Class constructor {name} cannot be invoked without 'new'");
    Err(rquickjs::Exception::throw_type(&self.ctx, &message))
  }

  /// What a [`class`] of `C`'s prototype answers `new` with, whichever class of its line
  /// that was for.
  pub fn instance<C: JsClass<'js>>(&self, name: &str, value: C) -> Result<Value<'js>> {
    let this = self.this();
    let Some(asked) = this.as_function() else {
      return self.needs_new(name).and_then(|()| self.undefined());
    };
    let made = Class::instance(self.ctx.clone(), value)?;
    let asked: Value<'js> = asked.get(PredefinedAtom::Prototype)?;
    if !Ref::of(&asked).is_same(self.held_ref(0)) {
      made.set_prototype(asked.as_object())?;
    }
    Ok(made.into_value())
  }

  /// The object a constructor is to fill in: a new one under `new`, whichever
  /// class that was for, and `this` for a caller that brought its own, as
  /// `Base.call(this)` does. `None` when it was called as a plain function.
  pub fn made(&self, prototype: &Object<'js>) -> Result<Option<Object<'js>>> {
    let this = self.this();
    let Some(object) = this.as_object() else {
      return Ok(None);
    };
    if let Some(class) = this.as_function() {
      // Under `new` the engine passes the class asked for in the place of
      // `this`. A function that is only being filled in has no prototype of
      // this line.
      let asked: Value<'js> = class.get(PredefinedAtom::Prototype)?;
      if asked == *prototype.as_value() {
        let made = self.engine().object(Ref::of(&asked))?.into_value(&self.ctx);
        return Ok(made.into_object());
      }
      let mut line = asked.as_object().cloned();
      while let Some(one) = line {
        if one == *prototype {
          return Object::new_proto(self.ctx.clone(), asked.as_object()).map(Some);
        }
        line = one.get_prototype();
      }
    }
    Ok(Some(object.clone()))
  }
}

#[allow(unsafe_code)]
unsafe extern "C" fn enter(
  raw: *mut qjs::JSContext,
  this: qjs::JSValue,
  argc: std::ffi::c_int,
  argv: *mut qjs::JSValue,
  held_count: std::ffi::c_int,
  data: *mut qjs::JSValue,
) -> qjs::JSValue {
  let Some(live) = NonNull::new(raw) else {
    return qjs::JS_EXCEPTION;
  };
  // SAFETY: the engine passes a live context, `argc` arguments and the data the
  // function was made with: the body's address, then `held_count` values.
  // SAFETY: the values the function was made with follow the body's address.
  let own = unsafe { data.add(1) };
  if PROBING.replace(false) {
    PROBE.set(Some(own));
    return qjs::JS_UNDEFINED;
  }
  let (ctx, body, args) = unsafe {
    let address = if qjs::JS_VALUE_GET_TAG(*data) == qjs::JS_TAG_INT {
      f64::from(qjs::JS_VALUE_GET_INT(*data))
    } else {
      qjs::JS_VALUE_GET_FLOAT64(*data)
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // An address, put there whole.
    let body: Native = std::mem::transmute::<usize, Native>(address as usize);
    let slice = |start: *mut qjs::JSValue, count: std::ffi::c_int| match usize::try_from(count) {
      Ok(count) if count > 0 => std::slice::from_raw_parts(start, count),
      _ => &[],
    };
    (Ctx::from_raw(live), body, slice(argv, argc))
  };
  let call = Call {
    ctx: ctx.clone(),
    this,
    args,
    held: own,
    held_count: usize::try_from(held_count).unwrap_or(0),
  };
  let answer = catch_unwind(AssertUnwindSafe(|| body(call)))
    .unwrap_or_else(|_| Err(rquickjs::Exception::throw_internal(&ctx, "a native function panicked")));
  match answer {
    // SAFETY: one reference for the engine, beside the one dropped here.
    Ok(value) => unsafe { qjs::JS_DupValue(raw, value.as_raw()) },
    Err(error) => {
      if !error.is_exception() {
        let _ = rquickjs::CaughtError::from_error(&ctx, error).throw(&ctx);
      }
      qjs::JS_EXCEPTION
    },
  }
}

/// A function named `name` over `held`.
#[allow(unsafe_code, clippy::cast_precision_loss)] // No address is past 2^53.
pub fn native<'js>(
  ctx: &Ctx<'js>,
  name: &str,
  length: i32,
  held: &[Value<'js>],
  body: Native,
) -> Result<Function<'js>> {
  let mut data = [qjs::JS_UNDEFINED; MOST_HELD + 1];
  let count = held.len();
  assert!(count <= MOST_HELD, "a function that holds too much");
  let address = Value::new_float(ctx.clone(), body as usize as f64);
  data[0] = address.as_raw();
  for (place, value) in data[1..].iter_mut().zip(held) {
    *place = value.as_raw();
  }
  let name = std::ffi::CString::new(name).unwrap_or_default();
  #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // At most `MOST_HELD`.
  let count = count as i32;
  // SAFETY: the engine copies the name and takes references of its own to the
  // values. A float is no reference to anything.
  let function = unsafe {
    Value::from_raw(
      ctx.clone(),
      qjs::JS_NewCFunctionData2(
        ctx.as_raw().as_ptr(),
        Some(enter),
        name.as_ptr(),
        length,
        count,
        count + 1,
        data.as_mut_ptr(),
      ),
    )
  };
  function.into_function().ok_or(rquickjs::Error::Exception)
}

/// [`native`], for borrowed values.
#[allow(unsafe_code, clippy::cast_precision_loss)] // No address is past 2^53.
pub fn native_raw<'c>(
  engine: Engine<'c>,
  name: &std::ffi::CStr,
  length: i32,
  held: &[Ref<'_, '_>],
  body: Native,
) -> Result<Own<'c>> {
  let mut data = [qjs::JS_UNDEFINED; MOST_HELD + 1];
  let count = held.len();
  assert!(count <= MOST_HELD, "a function that holds too much");
  let address = engine.number(body as usize as f64);
  data[0] = address.by_ref().raw();
  for (place, value) in data[1..].iter_mut().zip(held) {
    *place = value.raw();
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // At most `MOST_HELD`.
  let count = count as i32;
  // SAFETY: as in `native`.
  let function = unsafe {
    qjs::JS_NewCFunctionData2(
      engine.raw(),
      Some(enter),
      name.as_ptr(),
      length,
      count,
      count + 1,
      data.as_mut_ptr(),
    )
  };
  let function = engine.plain(function);
  if function.by_ref().is_function() {
    Ok(function)
  } else {
    Err(rquickjs::Error::Exception)
  }
}

/// How many values a function can hold: enough for any here, on the stack.
const MOST_HELD: usize = 8;

/// The same with a `prototype`, for use with `new`, `extends` and
/// `Base.call(this)`. The first of `held` is the prototype, so that the body
/// can [make](Call::made) an instance.
#[allow(unsafe_code)]
pub fn class<'js>(
  ctx: &Ctx<'js>,
  name: &str,
  length: i32,
  prototype: &Object<'js>,
  held: &[Value<'js>],
  body: Native,
) -> Result<Function<'js>> {
  let mut all = vec![prototype.clone().into_value()];
  all.extend_from_slice(held);
  let function = native(ctx, name, length, &all, body)?;
  // SAFETY: a live function; both calls borrow what they are passed.
  unsafe {
    let raw = ctx.as_raw().as_ptr();
    qjs::JS_SetConstructorBit(raw, function.as_raw(), true);
    qjs::JS_SetConstructor(raw, function.as_raw(), prototype.as_raw());
  }
  Ok(function)
}

/// Let `new` be used on a function of ours, which then answers with its object.
#[allow(unsafe_code)]
pub fn constructible(function: &Function<'_>) {
  // SAFETY: a live function, of which one bit is set.
  unsafe { qjs::JS_SetConstructorBit(function.ctx().as_raw().as_ptr(), function.as_raw(), true) };
}

/// Set functions that hold nothing, by name: `enumerable` as assigning to a
/// prototype leaves them, or not, as a class body does.
pub fn methods(object: &Object<'_>, enumerable: bool, list: &[(&str, i32, Native)]) -> Result<()> {
  for (name, length, body) in list {
    let method = Property::from(native(object.ctx(), name, *length, &[], *body)?)
      .configurable()
      .writable();
    if enumerable {
      object.prop(*name, method.enumerable())?;
    } else {
      object.prop(*name, method)?;
    }
  }
  Ok(())
}

/// Define a property that is read by calling `body`, as a class body does
/// when it is not `enumerable`.
pub fn getter(object: &Object<'_>, enumerable: bool, name: &str, body: Native) -> Result<()> {
  accessor(object, enumerable, name, &[], body, None)
}

/// The same, over `held`, for one that may also be written.
#[allow(unsafe_code)]
pub fn accessor<'js>(
  object: &Object<'js>,
  enumerable: bool,
  name: &str,
  held: &[Value<'js>],
  read: Native,
  write: Option<Native>,
) -> Result<()> {
  let ctx = object.ctx();
  let get = native(ctx, &format!("get {name}"), 0, held, read)?.into_value();
  let set = match write {
    Some(write) => native(ctx, &format!("set {name}"), 1, held, write)?.into_value(),
    None => Value::new_undefined(ctx.clone()),
  };
  // SAFETY: a live object of this context. The engine keeps the references to
  // both functions that are made here, and the atom is let go of again.
  let defined = unsafe {
    let raw = ctx.as_raw().as_ptr();
    let atom = qjs::JS_NewAtomLen(raw, name.as_ptr().cast(), name.len() as _);
    let get = qjs::JS_DupValue(raw, get.as_raw());
    let set = qjs::JS_DupValue(raw, set.as_raw());
    let seen = if enumerable { qjs::JS_PROP_ENUMERABLE } else { 0 };
    let flags = (qjs::JS_PROP_CONFIGURABLE | seen).cast_signed();
    let defined = qjs::JS_DefinePropertyGetSet(raw, object.as_raw(), atom, get, set, flags);
    qjs::JS_FreeAtom(raw, atom);
    defined
  };
  if defined < 0 {
    Err(rquickjs::Error::Exception)
  } else {
    Ok(())
  }
}

/// A function that also holds itself, after the rest of `held`: what it takes
/// to stop listening from inside a listener. That is a cycle, so it should
/// [`hold`](Call::hold) something else there once it is done.
#[allow(unsafe_code)]
pub fn knowing_itself<'js>(
  ctx: &Ctx<'js>,
  name: &str,
  length: i32,
  held: &[Value<'js>],
  body: Native,
) -> Result<Function<'js>> {
  let mut all = held.to_vec();
  all.push(Value::new_undefined(ctx.clone()));
  let function = native(ctx, name, length, &all, body)?;
  PROBING.set(true);
  let probed = apply(function.as_value(), &Value::new_undefined(ctx.clone()), &[]);
  PROBING.set(false);
  probed?;
  if let Some(own) = PROBE.take() {
    // SAFETY: the storage of the function just made, whose last place holds
    // `undefined`, which nothing need free.
    unsafe {
      *own.add(held.len()) = qjs::JS_DupValue(ctx.as_raw().as_ptr(), function.as_raw());
    }
  }
  Ok(function)
}

/// `function.apply(this, args)`, for whatever `function` is.
#[allow(unsafe_code)]
pub fn apply<'js>(function: &Value<'js>, this: &Value<'js>, args: &[Value<'js>]) -> Result<Value<'js>> {
  let raw: Vec<qjs::JSValue> = args.iter().map(Value::as_raw).collect();
  // SAFETY: `args` outlives the call, which borrows its values.
  unsafe { call_raw(function, this, &raw) }
}

/// # Safety
///
/// `args` are live values of the function's context.
#[allow(unsafe_code)]
unsafe fn call_raw<'js>(function: &Value<'js>, this: &Value<'js>, args: &[qjs::JSValue]) -> Result<Value<'js>> {
  let ctx = function.ctx();
  let count = i32::try_from(args.len()).unwrap_or(i32::MAX);
  // SAFETY: the rest live in this context too. The engine takes the arguments
  // as constant, whatever the binding says.
  unsafe {
    let answer = qjs::JS_Call(
      ctx.as_raw().as_ptr(),
      function.as_raw(),
      this.as_raw(),
      count,
      args.as_ptr().cast_mut(),
    );
    if qjs::JS_IsException(answer) {
      return Err(rquickjs::Error::Exception);
    }
    Ok(Value::from_raw(ctx.clone(), answer))
  }
}

/// The own names of an exotic object that has none.
///
/// rquickjs asks the engine for no memory to put none in, which the engine takes
/// for a failure: an error is left pending, and thrown by whatever comes next. So
/// there is one name, which nobody can see: it is not enumerable, and the object
/// says that it has no such property.
pub(crate) fn no_names<'js>(ctx: &Ctx<'js>) -> Result<Vec<rquickjs::class::PropertyName<'js>>> {
  let atom = rquickjs::Atom::from_predefined(ctx.clone(), PredefinedAtom::SymbolToStringTag);
  Ok(vec![rquickjs::class::PropertyName {
    atom,
    is_enumerable: false,
  }])
}

/// `{ ...value }`
pub(crate) fn spread<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Object<'js>> {
  let copy = Object::new(ctx.clone())?;
  assign(&copy, value)?;
  Ok(copy)
}

/// `Object.assign(object, value)`
pub(crate) fn assign<'js>(object: &Object<'js>, value: &Value<'js>) -> Result<()> {
  let Some(from) = value.as_object() else {
    return Ok(());
  };
  let every = rquickjs::Filter::new().string().symbol().enum_only();
  for name in from.own_keys::<rquickjs::Atom<'js>>(every) {
    let name = name?;
    object.set(name.clone(), from.get::<_, Value<'js>>(name)?)?;
  }
  Ok(())
}

/// What a `catch` would have in hand. An error that ends the script passes a
/// `catch` by, and so comes back as one.
#[allow(unsafe_code)]
pub fn caught<'js>(ctx: &Ctx<'js>, error: rquickjs::Error) -> Result<Value<'js>> {
  if !error.is_exception() {
    let _ = rquickjs::CaughtError::from_error(ctx, error).throw(ctx);
  }
  let value = ctx.catch();
  // SAFETY: a live value, only looked at.
  if unsafe { qjs::JS_IsUncatchableError(value.as_raw()) } {
    return Err(ctx.throw(value));
  }
  Ok(value)
}

/// `try { result } finally { last() }`: `last` runs with no error pending, and
/// one of its own takes the place of the first.
pub fn finally<T>(ctx: &Ctx<'_>, result: Result<T>, last: impl FnOnce() -> Result<()>) -> Result<T> {
  match result {
    Ok(value) => last().map(|()| value),
    Err(error) => {
      let thrown = caught(ctx, error)?;
      last()?;
      Err(ctx.throw(thrown))
    },
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use rquickjs::{Context, Runtime};

  #[test]
  fn held_values_live_with_the_function_and_go_with_it() {
    let runtime = Runtime::new().expect("runtime");
    let context = Context::full(&runtime).expect("context");
    context.with(|ctx| {
      let make = || {
        let object = Object::new(ctx.clone()).expect("object");
        object.set("n", 41).expect("set");
        let add = native(&ctx, "add", 1, &[object.clone().into_value()], |call| {
          let held: Object<'_> = call.held_as(0)?;
          call.answer(held.get::<_, i32>("n")? + call.arg(0).get::<i32>()?)
        })
        .expect("function");
        // A cycle, which is the whole point.
        object.set("add", add.clone()).expect("set");
        add
      };
      let add = make();
      assert_eq!(add.call::<_, i32>((1,)).expect("call"), 42);
      assert_eq!(add.get::<_, String>("name").expect("name"), "add");
      drop(add);
      ctx.run_gc();
    });
    // The runtime asserts at its end that nothing is left.
    drop(context);
    drop(runtime);
  }

  #[test]
  fn a_function_may_hold_itself_and_let_go() {
    let runtime = Runtime::new().expect("runtime");
    let context = Context::full(&runtime).expect("context");
    context.with(|ctx| {
      let one = Value::new_int(ctx.clone(), 1);
      let once = knowing_itself(&ctx, "once", 0, &[one], |call| {
        let itself = call.held(1);
        call.hold(1, call.undefined()?);
        call.hold(0, call.arg(0));
        call.answer(vec![itself, call.held(0)])
      })
      .expect("function");
      ctx.globals().set("once", once).expect("set");
      let out: String = ctx
        .eval("const a = once(5); const b = once('x'); JSON.stringify([a[0] === once, a[1], b[0] === undefined, b[1]])")
        .expect("eval");
      assert_eq!(out, r#"[true,5,true,"x"]"#);
      // One that never ran is a cycle for the collector.
      knowing_itself(&ctx, "", 0, &[], |call| call.undefined()).expect("function");
      ctx.run_gc();
    });
    drop(context);
    drop(runtime);
  }

  #[test]
  fn a_class_serves_new_extends_and_call() {
    let runtime = Runtime::new().expect("runtime");
    let context = Context::full(&runtime).expect("context");
    context.with(|ctx| {
      let prototype = Object::new(ctx.clone()).expect("object");
      let class = class(&ctx, "Base", 1, &prototype, &[], |call| {
        let Some(object) = call.made(&call.held_as(0)?)? else {
          return Err(rquickjs::Exception::throw_type(call.ctx(), "called plainly"));
        };
        object.set("given", call.arg(0))?;
        call.answer(object)
      })
      .expect("class");
      ctx.globals().set("Base", class).expect("set");
      let out: String = ctx
        .eval(
          r"const made = new Base(1); class Sub extends Base { constructor() { super(2) } } const sub = new Sub();
            function Old() { Base.call(this, 3) } Old.prototype = Object.create(Base.prototype); const old = new Old(); const filled = () => {}; Base.call(filled, 4);
            let plain; try { Base() } catch (e) { plain = e.message }
            JSON.stringify([made.given, made instanceof Base, made.constructor === Base, sub.given, sub instanceof Sub, sub instanceof Base, old.given, old instanceof Base, filled.given, plain])",
        )
        .expect("eval");
      assert_eq!(out, r#"[1,true,true,2,true,true,3,true,4,"called plainly"]"#);
    });
  }
}
