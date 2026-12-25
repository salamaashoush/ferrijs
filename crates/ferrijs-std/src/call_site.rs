//! The rest of V8's `CallSite`.
//!
//! The engine passes `Error.prepareStackTrace` real call sites, with half
//! the methods V8's have. `depd`, and with it Express, calls the others.
//! They go in when a script first sets `prepareStackTrace`, since nothing
//! else can reach a call site.

use rquickjs::function::{Func, This};
use std::ptr::NonNull;

use rquickjs::{Array, Ctx, Function, JsLifetime, Object, Result, Value, qjs};

#[derive(JsLifetime)]
struct Extended;

/// Put the hook on `Error`.
///
/// Through the engine's own calls: every realm pays for this, and the same
/// through `Object.defineProperty` costs it 30,000 instructions.
///
/// # Errors
///
/// Propagates the property definition.
#[allow(unsafe_code)]
pub fn install(ctx: &Ctx<'_>) -> Result<()> {
  let error: Object<'_> = ctx.globals().get("Error")?;
  let raw = ctx.as_raw().as_ptr();
  // SAFETY: the context is live and `error` is held throughout. The
  // descriptor's values are owned once `JS_GetOwnProperty` answers 1: the
  // getter passes to the new property, which takes it, and the setter is
  // copied by the function made over it and then freed.
  let defined = unsafe {
    let atom = qjs::JS_NewAtom(raw, c"prepareStackTrace".as_ptr());
    let mut slot = std::mem::MaybeUninit::<qjs::JSPropertyDescriptor>::zeroed();
    let mut defined = qjs::JS_GetOwnProperty(raw, slot.as_mut_ptr(), error.as_raw(), atom);
    if defined == 1 {
      let slot = slot.assume_init();
      let mut engine = slot.setter;
      let set = qjs::JS_NewCFunctionData(raw, Some(set_prepare), 1, 0, 1, &raw mut engine);
      qjs::JS_FreeValue(raw, engine);
      qjs::JS_FreeValue(raw, slot.value);
      defined = qjs::JS_DefinePropertyGetSet(
        raw,
        error.as_raw(),
        atom,
        slot.getter,
        set,
        qjs::JS_PROP_CONFIGURABLE.cast_signed(),
      );
    }
    qjs::JS_FreeAtom(raw, atom);
    defined
  };
  if defined < 0 {
    return Err(rquickjs::Error::Exception);
  }
  Ok(())
}

/// The setter, over the engine's own.
#[allow(unsafe_code)]
unsafe extern "C" fn set_prepare(
  raw: *mut qjs::JSContext,
  this: qjs::JSValue,
  argc: std::ffi::c_int,
  argv: *mut qjs::JSValue,
  _magic: std::ffi::c_int,
  data: *mut qjs::JSValue,
) -> qjs::JSValue {
  let engine = unsafe { *data };
  if argc > 0
    && unsafe { qjs::JS_IsFunction(raw, *argv) }
    && let Some(live) = NonNull::new(raw)
  {
    let ctx = unsafe { Ctx::from_raw(live) };
    if ctx.userdata::<Extended>().is_none() {
      crate::utils::userdata::keep(&ctx, Extended);
      // SAFETY: borrowed for the call, so each takes a reference of its own.
      let error = unsafe { Value::from_raw(ctx.clone(), qjs::JS_DupValue(raw, this)) };
      let engine = unsafe { Value::from_raw(ctx.clone(), qjs::JS_DupValue(raw, engine)) };
      if let (Some(error), Some(engine)) = (error.as_object(), engine.as_function())
        && extend(&ctx, error, engine).is_err()
      {
        return qjs::JS_EXCEPTION;
      }
    }
  }
  unsafe { qjs::JS_Call(raw, engine, this, argc, argv) }
}

/// Take one call site from the engine for its prototype, and complete that.
fn extend<'js>(ctx: &Ctx<'js>, error: &Object<'js>, engine: &Function<'js>) -> Result<()> {
  let sites = |_: Value<'js>, sites: Array<'js>| sites;
  engine.call::<_, ()>((This(error.clone()), Function::new(ctx.clone(), sites)?))?;
  let holder = Object::new(ctx.clone())?;
  error
    .get::<_, Function<'js>>("captureStackTrace")?
    .call::<_, ()>((holder.clone(),))?;
  let Some(prototype) = holder
    .get::<_, Array<'js>>("stack")
    .and_then(|sites| sites.get::<Object<'js>>(0))
    .ok()
    .and_then(|site| site.get_prototype())
  else {
    return Ok(());
  };

  for name in ["isEval", "isAsync", "isPromiseAll"] {
    prototype.set(name, Func::from(|| false))?;
  }
  for name in ["getTypeName", "getMethodName", "getPromiseIndex"] {
    prototype.set(name, Func::from(|ctx: Ctx<'js>| Value::new_null(ctx)))?;
  }
  for name in ["getThis", "getEvalOrigin"] {
    prototype.set(name, Func::from(|| ()))?;
  }
  prototype.set("isToplevel", Func::from(|| true))?;
  prototype.set("getPosition", Func::from(|| 0))?;
  prototype.set("getScriptHash", Func::from(|| ""))?;
  for (name, same) in [
    ("getScriptNameOrSourceURL", "getFileName"),
    ("getEnclosingLineNumber", "getLineNumber"),
    ("getEnclosingColumnNumber", "getColumnNumber"),
  ] {
    prototype.set(name, prototype.get::<_, Value<'js>>(same)?)?;
  }
  prototype.set("toString", Func::from(describe))
}

/// A call site as a line of a stack shows it.
fn describe(site: This<Object<'_>>) -> Result<String> {
  let text = |name: &str| -> Result<Option<String>> {
    let value: Value<'_> = site.get::<_, Function<'_>>(name)?.call((This(site.0.clone()),))?;
    Ok(
      value
        .as_string()
        .and_then(|text| text.to_string().ok())
        .filter(|text| !text.is_empty()),
    )
  };
  let number = |name: &str| -> Result<i32> { site.get::<_, Function<'_>>(name)?.call((This(site.0.clone()),)) };
  let native: bool = site.get::<_, Function<'_>>("isNative")?.call((This(site.0.clone()),))?;
  let place = if native {
    "native".to_owned()
  } else {
    let file = text("getFileName")?.unwrap_or_else(|| "<anonymous>".to_owned());
    format!("{file}:{}:{}", number("getLineNumber")?, number("getColumnNumber")?)
  };
  Ok(match text("getFunctionName")? {
    Some(name) => format!("{name} ({place})"),
    None => place,
  })
}
