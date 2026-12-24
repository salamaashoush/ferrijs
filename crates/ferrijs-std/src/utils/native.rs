//! Functions of our own that hold on to JavaScript values.
//!
//! A Rust closure over one is a reference the collector cannot see: a cycle
//! through it is never freed, and stops the process as its realm ends. Here the
//! engine keeps the values, with the function, and follows them like any
//! others.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;

use rquickjs::atom::PredefinedAtom;
use rquickjs::object::Property;
use rquickjs::{Ctx, FromJs, Function, IntoJs, Object, Result, Value, qjs};

/// A call of a [`Native`].
pub struct Call<'a, 'js> {
  ctx: Ctx<'js>,
  this: qjs::JSValue,
  args: &'a [qjs::JSValue],
  held: &'a [qjs::JSValue],
}

/// The body of such a function. It may capture nothing: what it needs is held.
pub type Native = for<'a, 'js> fn(Call<'a, 'js>) -> Result<Value<'js>>;

impl<'js> Call<'_, 'js> {
  #[allow(unsafe_code)]
  fn own(&self, value: qjs::JSValue) -> Value<'js> {
    // SAFETY: borrowed from the caller for the call, so this takes its own.
    unsafe { Value::from_raw(self.ctx.clone(), qjs::JS_DupValue(self.ctx.as_raw().as_ptr(), value)) }
  }

  pub fn ctx(&self) -> &Ctx<'js> {
    &self.ctx
  }

  pub fn this(&self) -> Value<'js> {
    self.own(self.this)
  }

  /// An argument, `undefined` where there is none.
  pub fn arg(&self, index: usize) -> Value<'js> {
    self
      .args
      .get(index)
      .map_or_else(|| Value::new_undefined(self.ctx.clone()), |value| self.own(*value))
  }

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
  pub fn held(&self, index: usize) -> Value<'js> {
    self.own(self.held[index])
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
  let (ctx, body, args, held) = unsafe {
    let address = qjs::JS_VALUE_GET_FLOAT64(*data);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // An address, put there whole.
    let body: Native = std::mem::transmute::<usize, Native>(address as usize);
    let slice = |start: *mut qjs::JSValue, count: std::ffi::c_int| match usize::try_from(count) {
      Ok(count) if count > 0 => std::slice::from_raw_parts(start, count),
      _ => &[],
    };
    (
      Ctx::from_raw(live),
      body,
      slice(argv, argc),
      slice(data.add(1), held_count),
    )
  };
  let call = Call {
    ctx: ctx.clone(),
    this,
    args,
    held,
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
  let address = Value::new_float(ctx.clone(), body as usize as f64);
  let mut data = Vec::with_capacity(held.len() + 1);
  data.push(address.as_raw());
  data.extend(held.iter().map(Value::as_raw));
  let count = i32::try_from(held.len()).unwrap_or(i32::MAX);
  // SAFETY: the engine takes references of its own to the data.
  let function = unsafe {
    Value::from_raw(
      ctx.clone(),
      qjs::JS_NewCFunctionData(
        ctx.as_raw().as_ptr(),
        Some(enter),
        length,
        count,
        count + 1,
        data.as_mut_ptr(),
      ),
    )
  };
  let function = function.into_function().ok_or(rquickjs::Error::Exception)?;
  function.with_name(name)
}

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
#[allow(unsafe_code)]
pub fn getter(object: &Object<'_>, enumerable: bool, name: &str, body: Native) -> Result<()> {
  let ctx = object.ctx();
  let get = native(ctx, &format!("get {name}"), 0, &[], body)?.into_value();
  // SAFETY: a live object of this context. The engine keeps the reference to
  // the getter that is made here, and the atom is let go of again.
  let defined = unsafe {
    let raw = ctx.as_raw().as_ptr();
    let atom = qjs::JS_NewAtomLen(raw, name.as_ptr().cast(), name.len() as _);
    let get = qjs::JS_DupValue(raw, get.as_raw());
    let seen = if enumerable { qjs::JS_PROP_ENUMERABLE } else { 0 };
    let flags = (qjs::JS_PROP_CONFIGURABLE | seen).cast_signed();
    let defined = qjs::JS_DefinePropertyGetSet(raw, object.as_raw(), atom, get, qjs::JS_UNDEFINED, flags);
    qjs::JS_FreeAtom(raw, atom);
    defined
  };
  if defined < 0 {
    Err(rquickjs::Error::Exception)
  } else {
    Ok(())
  }
}

/// `function.apply(this, args)`, for whatever `function` is.
#[allow(unsafe_code)]
pub fn apply<'js>(function: &Value<'js>, this: &Value<'js>, args: &[Value<'js>]) -> Result<Value<'js>> {
  let ctx = function.ctx();
  let mut raw: Vec<qjs::JSValue> = args.iter().map(Value::as_raw).collect();
  let count = i32::try_from(raw.len()).unwrap_or(i32::MAX);
  // SAFETY: all of them live in this context, and the call borrows them.
  unsafe {
    let answer = qjs::JS_Call(
      ctx.as_raw().as_ptr(),
      function.as_raw(),
      this.as_raw(),
      count,
      raw.as_mut_ptr(),
    );
    if qjs::JS_IsException(answer) {
      return Err(rquickjs::Error::Exception);
    }
    Ok(Value::from_raw(ctx.clone(), answer))
  }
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
