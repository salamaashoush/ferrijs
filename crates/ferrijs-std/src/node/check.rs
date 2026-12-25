//! Node's `internal/validators` and the errors they throw.

use rquickjs::function::Constructor;
use rquickjs::{Ctx, Object, Result, Value};

use super::render::text_of;
use super::{coded, path::received};

/// `ERR_INVALID_ARG_TYPE`. `expected` reads on from "must be".
#[must_use]
pub fn invalid_type(ctx: &Ctx<'_>, name: &str, expected: &str, value: &Value<'_>) -> rquickjs::Error {
  let subject = match name {
    name if name.ends_with(" argument") => name.to_owned(),
    name if name.contains('.') => format!("\"{name}\" property"),
    name => format!("\"{name}\" argument"),
  };
  let message = format!("The {subject} must be {expected}. Received {}", received(ctx, value));
  coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message)
}

/// A number as a message shows it: a large one with its thousands apart.
fn with_separators(value: &Value<'_>) -> Result<String> {
  let text = text_of(value)?;
  let is_big = value.is_big_int();
  let digits = text.trim_start_matches('-');
  let is_large = digits.len() > 10 || (digits.len() == 10 && digits > "4294967296");
  let shown = if (is_big || value.is_number()) && is_large && digits.bytes().all(|byte| byte.is_ascii_digit()) {
    let sign = &text[..text.len() - digits.len()];
    let (first, rest) = digits.split_at((digits.len() - 1) % 3 + 1);
    let groups = rest.as_bytes().chunks(3).map(String::from_utf8_lossy);
    groups.fold(format!("{sign}{first}"), |shown, group| shown + "_" + &group)
  } else {
    text
  };
  Ok(if is_big { shown + "n" } else { shown })
}

/// `ERR_OUT_OF_RANGE`. `range` reads on from "It must be".
#[must_use]
pub fn out_of_range(ctx: &Ctx<'_>, name: &str, range: &str, value: &Value<'_>) -> rquickjs::Error {
  let shown = with_separators(value).unwrap_or_default();
  let message = format!("The value of \"{name}\" is out of range. It must be {range}. Received {shown}");
  coded(ctx, "RangeError", "ERR_OUT_OF_RANGE", &message)
}

/// `ERR_INVALID_ARG_VALUE`, of the class `kind`. `reason` reads on from the name.
#[must_use]
pub fn invalid_value(ctx: &Ctx<'_>, kind: &str, name: &str, value: &Value<'_>, reason: &str) -> rquickjs::Error {
  let shown =
    super::util::inspect_function(value.ctx()).and_then(|inspect| inspect.call::<_, String>((value.clone(),)));
  let mut shown = match shown {
    Ok(shown) => shown,
    Err(error) => return error,
  };
  if shown.chars().count() > 128 {
    shown = shown.chars().take(128).collect::<String>() + "...";
  }
  let what = if name.contains('.') { "property" } else { "argument" };
  let message = format!("The {what} '{name}' {reason}. Received {shown}");
  coded(ctx, kind, "ERR_INVALID_ARG_VALUE", &message)
}

pub(crate) fn function(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> Result<()> {
  if value.is_function() {
    return Ok(());
  }
  Err(invalid_type(ctx, name, "of type function", value))
}

pub(crate) fn string(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> Result<()> {
  if value.is_string() {
    return Ok(());
  }
  Err(invalid_type(ctx, name, "of type string", value))
}

/// A whole number of 32 bits, whichever way the engine stores it: one that was
/// parsed or calculated may be there as a double.
pub(crate) fn int(value: &Value<'_>) -> Option<i32> {
  let number = value.as_number()?;
  #[allow(clippy::cast_possible_truncation)] // Compared with what it was.
  let whole = number as i32;
  (f64::from(whole).to_bits() == number.to_bits() || (whole == 0 && number == 0.0)).then_some(whole)
}

pub(crate) fn boolean(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> Result<bool> {
  value
    .as_bool()
    .ok_or_else(|| invalid_type(ctx, name, "of type boolean", value))
}

/// An object that is neither an array nor a function.
pub(crate) fn object<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<Object<'js>> {
  match value.as_object() {
    Some(object) if !value.is_array() && !value.is_function() => Ok(object.clone()),
    _ => Err(invalid_type(ctx, name, "of type object", value)),
  }
}

/// [`object`], where leaving it out is an empty one.
pub(crate) fn options<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<Option<Object<'js>>> {
  if value.is_undefined() {
    return Ok(None);
  }
  object(ctx, value, name).map(Some)
}

/// A number no less than `least`.
pub(crate) fn number(ctx: &Ctx<'_>, value: &Value<'_>, name: &str, least: f64) -> Result<f64> {
  match value.as_number() {
    Some(number) if number >= least => Ok(number),
    Some(_) => Err(out_of_range(ctx, name, &format!(">= {least}"), value)),
    None => Err(invalid_type(ctx, name, "of type number", value)),
  }
}

/// A whole number from `least` to what a double holds exactly.
pub(crate) fn integer(ctx: &Ctx<'_>, value: &Value<'_>, name: &str, least: f64) -> Result<f64> {
  between(ctx, value, name, least, 9_007_199_254_740_991.0)
}

/// A whole number from `least` to `most`.
pub(crate) fn between(ctx: &Ctx<'_>, value: &Value<'_>, name: &str, least: f64, most: f64) -> Result<f64> {
  match value.as_number() {
    Some(number) if number.fract() != 0.0 || !number.is_finite() => Err(out_of_range(ctx, name, "an integer", value)),
    Some(number) if (least..=most).contains(&number) => Ok(number),
    Some(_) => Err(out_of_range(ctx, name, &format!(">= {least} && <= {most}"), value)),
    None => Err(invalid_type(ctx, name, "of type number", value)),
  }
}

/// An `AbortSignal`, or whatever passes for one; `None` where there is none.
pub(crate) fn abort_signal<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<Option<Object<'js>>> {
  if value.is_undefined() {
    return Ok(None);
  }
  if let Some(signal) = value.as_object().filter(|_| !value.is_function())
    && signal.contains_key("aborted")?
  {
    return Ok(Some(signal.clone()));
  }
  Err(invalid_type(ctx, name, "an instance of AbortSignal", value))
}

pub(crate) fn is_aborted(signal: Option<&Object<'_>>) -> Result<bool> {
  match signal {
    Some(signal) => truthy(&signal.get("aborted")?),
    None => Ok(false),
  }
}

/// Node's `AbortError`, with the signal's reason for its cause.
pub(crate) fn abort_error<'js>(ctx: &Ctx<'js>, signal: Option<&Object<'js>>) -> Result<Value<'js>> {
  let class: Constructor<'js> = ctx.globals().get("Error")?;
  let message = "The operation was aborted";
  let error: Object<'js> = match signal {
    Some(signal) => {
      let options = Object::new(ctx.clone())?;
      options.set("cause", signal.get::<_, Value<'js>>("reason")?)?;
      class.construct((message, options))?
    },
    None => class.construct((message,))?,
  };
  error.set("name", "AbortError")?;
  error.set("code", "ABORT_ERR")?;
  Ok(error.into_value())
}

pub(crate) fn truthy(value: &Value<'_>) -> Result<bool> {
  match value.as_bool() {
    Some(is) => Ok(is),
    None if value.is_undefined() || value.is_null() => Ok(false),
    None if value.is_object() => Ok(true),
    None => Ok(value.get::<rquickjs::Coerced<bool>>()?.0),
  }
}

/// `ERR_INVALID_THIS`.
pub(crate) fn invalid_this(ctx: &Ctx<'_>, class: &str) -> rquickjs::Error {
  let message = format!("Value of \"this\" must be of type {class}");
  super::coded(ctx, "TypeError", "ERR_INVALID_THIS", &message)
}

/// `ERR_MISSING_ARGS`.
pub(crate) fn missing(ctx: &Ctx<'_>, names: &[&str]) -> rquickjs::Error {
  let quoted: Vec<String> = names.iter().map(|name| format!("\"{name}\"")).collect();
  let (last, rest) = quoted
    .split_last()
    .map_or(("", &[][..]), |(last, rest)| (last.as_str(), rest));
  let (list, noun) = match rest.len() {
    0 => (last.to_owned(), "argument"),
    1 => (format!("{} and {last}", rest[0]), "arguments"),
    _ => (format!("{}, and {last}", rest.join(", ")), "arguments"),
  };
  coded(
    ctx,
    "TypeError",
    "ERR_MISSING_ARGS",
    &format!("The {list} {noun} must be specified"),
  )
}
