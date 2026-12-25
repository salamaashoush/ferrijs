//! What `node:util` says of the system's errors, of signals and of the stack.

use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Array, Ctx, Function, IntoJs as _, Object, Result, Value};

use super::wrap::text;
use crate::node::render::text_of;
use crate::node::{check, system_error};
use crate::utils::native::{Call, apply, finally, native};

/// The number of an error, which is negative.
fn number<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<i32> {
  let Some(number) = value.as_number() else {
    return Err(check::invalid_type(ctx, "err", "of type number", value));
  };
  if number >= 0.0 || number.fract() != 0.0 || number < -9_007_199_254_740_991.0 {
    return Err(check::out_of_range(ctx, "err", "a negative integer", value));
  }
  #[allow(clippy::cast_possible_truncation)] // One that does not fit names no error either.
  Ok(number as i32)
}

fn name_of(number: i32) -> String {
  system_error::known(number).map_or_else(|| format!("Unknown system error {number}"), |(name, _)| name.to_owned())
}

pub(super) fn error_name<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let number = number(call.ctx(), &call.arg(0))?;
  call.answer(name_of(number))
}

pub(super) fn error_message<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let number = number(call.ctx(), &call.arg(0))?;
  call.answer(system_error::known(number).map_or_else(
    || format!("Unknown system error {number}"),
    |(_, message)| message.to_owned(),
  ))
}

pub(super) fn error_map<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let class: Constructor<'js> = call.ctx().globals().get("Map")?;
  class.construct((system_error::names(call.ctx())?,))
}

/// `_errnoException(err, syscall[, original])`.
pub(super) fn errno_exception<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let code = name_of(number(ctx, &call.arg(0))?);
  let syscall = text_of(&call.arg(1))?;
  let original = call.arg(2);
  let message = if check::truthy(&original)? {
    format!("{syscall} {code} {}", text_of(&original)?)
  } else {
    format!("{syscall} {code}")
  };
  let error = made(ctx, &message)?;
  error.set("errno", call.arg(0))?;
  error.set("code", code)?;
  error.set("syscall", call.arg(1))?;
  call.answer(error)
}

fn made<'js>(ctx: &Ctx<'js>, message: &str) -> Result<Object<'js>> {
  let class: Constructor<'js> = ctx.globals().get("Error")?;
  class.construct((message,))
}

/// `_exceptionWithHostPort(err, syscall, address, port, additional)`.
pub(super) fn host_port_exception<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let code = name_of(number(ctx, &call.arg(0))?);
  let (address, port, local) = (call.arg(2), call.arg(3), call.arg(4));
  let mut message = format!("{} {code}", text_of(&call.arg(1))?);
  if port.as_number().is_some_and(|port| port > 0.0) {
    message = format!("{message} {}:{}", text_of(&address)?, text_of(&port)?);
  } else if check::truthy(&address)? {
    message = format!("{message} {}", text_of(&address)?);
  }
  if check::truthy(&local)? {
    message = format!("{message} - Local ({})", text_of(&local)?);
  }
  let error = made(ctx, &message)?;
  error.set("errno", call.arg(0))?;
  error.set("code", code)?;
  error.set("syscall", call.arg(1))?;
  error.set("address", address)?;
  if check::truthy(&port)? {
    error.set("port", port)?;
  }
  call.answer(error)
}

pub(super) fn signal_exit_code<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let signals = crate::os::signals(ctx)?;
  let name = call.arg(0);
  if name.is_string()
    && let Some(number) = signals.get::<_, Option<i32>>(text_of(&name)?)?
  {
    return call.answer(128 + number);
  }
  let names: Vec<String> = signals
    .keys::<String>()
    .map(|name| name.map(|name| format!("'{name}'")))
    .collect::<Result<_>>()?;
  let reason = format!("must be one of: {}", names.join(", "));
  Err(check::invalid_value(ctx, "TypeError", "signalCode", &name, &reason))
}

// ---- the stack

fn site<'js>(ctx: &Ctx<'js>, site: &Object<'js>) -> Result<Value<'js>> {
  let ask = |name: &str| -> Result<Value<'js>> {
    let method: Value<'js> = site.get(name)?;
    apply(&method, site.as_value(), &[])
  };
  let or_nothing = |value: Value<'js>| {
    if value.is_null() || value.is_undefined() {
      text(ctx, "")
    } else {
      Ok(value)
    }
  };
  let shown = Object::new(ctx.clone())?;
  shown.set("functionName", or_nothing(ask("getFunctionName")?)?)?;
  shown.set("scriptId", "0")?;
  shown.set("scriptName", or_nothing(ask("getFileName")?)?)?;
  shown.set("lineNumber", ask("getLineNumber")?)?;
  let column = ask("getColumnNumber")?;
  shown.set("columnNumber", column.clone())?;
  shown.set("column", column)?;
  shown.into_js(ctx)
}

/// It holds itself, to be left out of what it answers.
pub(super) fn call_sites<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (mut count, mut options) = (call.arg(0), call.arg(1));
  if options.is_undefined() && count.is_object() {
    options = std::mem::replace(&mut count, call.undefined()?);
  }
  if let Some(options) = check::options(ctx, &options, "options")? {
    let mapped: Value<'js> = options.get("sourceMap")?;
    if !mapped.is_undefined() {
      check::boolean(ctx, &mapped, "options.sourceMap")?;
    }
  }
  let count = if count.is_undefined() {
    10.0
  } else {
    check::between(ctx, &count, "frameCount", 1.0, 200.0)?
  };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // At most 200, and whole.
  let count = count as usize;

  let class: Object<'js> = ctx.globals().get("Error")?;
  let limit: Value<'js> = class.get("stackTraceLimit")?;
  let prepare: Value<'js> = class.get("prepareStackTrace")?;
  let holder = Object::new(ctx.clone())?;
  let taken = (|| {
    class.set("stackTraceLimit", count)?;
    class.set(
      "prepareStackTrace",
      native(ctx, "prepareStackTrace", 2, &[], |call| Ok(call.arg(1)))?,
    )?;
    let capture: Function<'js> = class.get("captureStackTrace")?;
    capture.call::<_, ()>((holder.clone(), call.held(0)))?;
    holder.get::<_, Array<'js>>("stack")
  })();
  let taken = finally(ctx, taken, || {
    class.set("stackTraceLimit", limit)?;
    class.prop(
      "prepareStackTrace",
      Property::from(prepare).writable().configurable().enumerable(),
    )
  })?;
  let sites = Array::new(ctx.clone())?;
  for (at, found) in taken.iter::<Object<'js>>().take(count).enumerate() {
    sites.set(at, site(ctx, &found?)?)?;
  }
  call.answer(sites)
}
