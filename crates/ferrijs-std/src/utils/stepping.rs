//! Iterators of Rust, for which `for...of` makes no `{ value, done }`.
//!
//! The engine has a kind of function for that, which its own iterators have for
//! their `next`: it answers with the value and says beside it whether that was the
//! last. Called by a script it makes the object after all.

use std::ffi::c_int;
use std::ptr::NonNull;

use rquickjs::{Ctx, Function, Result, Value, qjs};

/// What an iterator does for each step.
pub trait Steps {
  fn step<'js>(ctx: &Ctx<'js>, this: &Value<'js>) -> Result<Option<Value<'js>>>;
}

type Next =
  unsafe extern "C" fn(*mut qjs::JSContext, qjs::JSValue, c_int, *mut qjs::JSValue, *mut c_int, c_int) -> qjs::JSValue;

#[allow(unsafe_code)]
unsafe extern "C" fn next<S: Steps>(
  raw: *mut qjs::JSContext,
  this: qjs::JSValue,
  _: c_int,
  _: *mut qjs::JSValue,
  done: *mut c_int,
  _: c_int,
) -> qjs::JSValue {
  let stepped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    // SAFETY: called by the engine, with its live context and a value that is
    // borrowed for the call, of which this takes a reference of its own.
    let (ctx, this) = unsafe {
      let ctx = Ctx::from_raw(NonNull::new_unchecked(raw));
      let this = Value::from_raw(ctx.clone(), qjs::JS_DupValue(raw, this));
      (ctx, this)
    };
    match S::step(&ctx, &this) {
      // SAFETY: the reference is the caller's, who lets go of it.
      Ok(Some(value)) => (unsafe { qjs::JS_DupValue(raw, value.as_raw()) }, false),
      Ok(None) => (qjs::JS_UNDEFINED, true),
      Err(error) => {
        if !error.is_exception() {
          let _ = rquickjs::CaughtError::from_error(&ctx, error).throw(&ctx);
        }
        (qjs::JS_EXCEPTION, false)
      },
    }
  }));
  let (value, is_done) = stepped.unwrap_or_else(|_| {
    // SAFETY: the live context; the message is text of its own.
    unsafe { qjs::JS_ThrowInternalError(raw, c"an iterator panicked".as_ptr()) };
    (qjs::JS_EXCEPTION, false)
  });
  // SAFETY: room for one number, which the engine gave.
  unsafe { *done = c_int::from(is_done) };
  value
}

/// The `next` of an iterator.
///
/// # Errors
///
/// When the engine cannot make a function.
#[allow(unsafe_code)]
pub fn stepper<'js, S: Steps>(ctx: &Ctx<'js>, name: &str) -> Result<Function<'js>> {
  let name = std::ffi::CString::new(name)?;
  // SAFETY: the engine calls a function of this kind with exactly these arguments,
  // for which there is no type but the one of plain functions in its interface. It
  // copies the name.
  let made = unsafe {
    let body = std::mem::transmute::<Next, qjs::JSCFunction>(next::<S>);
    let kind = qjs::JSCFunctionEnum_JS_CFUNC_iterator_next;
    let made = qjs::JS_NewCFunction2(ctx.as_raw().as_ptr(), body, name.as_ptr(), 0, kind, 0);
    if qjs::JS_IsException(made) {
      return Err(rquickjs::Error::Exception);
    }
    Value::from_raw(ctx.clone(), made)
  };
  made.get()
}
