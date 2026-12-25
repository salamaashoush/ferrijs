//! How the web's interfaces take their arguments, as Web IDL has it.

use rquickjs::atom::PredefinedAtom;
use rquickjs::convert::Coerced;
use rquickjs::{Ctx, Exception, Object, Result, Value};

use super::bytes::get_lossy_string;
use super::native::apply;
use crate::node::check;

/// A `USVString`: what a value reads as, with half a character replaced.
///
/// # Errors
///
/// What converting the value throws.
pub fn text<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<String> {
  if value.is_string() {
    return get_lossy_string(value.clone());
  }
  if value.is_symbol() {
    let message = "Cannot convert a Symbol value to a string";
    return Err(rquickjs::Exception::throw_type(ctx, message));
  }
  get_lossy_string(value.get::<Coerced<rquickjs::String<'js>>>()?.0.into_value())
}

/// A `ByteString`: every character of it is one byte on the wire.
///
/// # Errors
///
/// A `TypeError` for any other character.
pub fn byte_string<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<String> {
  let text = text(ctx, value)?;
  if text.is_ascii() || text.chars().all(|one| u32::from(one) <= 0xFF) {
    return Ok(text);
  }
  let (at, unit) = (text.encode_utf16().enumerate())
    .find(|(_, unit)| *unit > 0xFF)
    .unwrap_or_default();
  let message = format!(
    "Cannot convert argument to a ByteString because the character at index {at} has a value of {unit} which is \
     greater than 255."
  );
  Err(Exception::throw_type(ctx, &message))
}

/// The options in an argument for them, of which there may be none.
///
/// # Errors
///
/// A `TypeError` for what is no object.
pub fn dictionary<'js>(ctx: &Ctx<'js>, value: Option<Value<'js>>, name: &str) -> Result<Option<Object<'js>>> {
  match value {
    None => Ok(None),
    Some(value) if value.is_undefined() || value.is_null() => Ok(None),
    Some(value) => match value.into_object() {
      Some(object) => Ok(Some(object)),
      None => Err(Exception::throw_type(
        ctx,
        &format!("{name}: Expected object to be one of: Null, Undefined, Object."),
      )),
    },
  }
}

/// An option, if it is there.
///
/// # Errors
///
/// What reading it throws.
pub fn member<'js>(options: Option<&Object<'js>>, name: &str) -> Result<Option<Value<'js>>> {
  let Some(options) = options else { return Ok(None) };
  let value: Value<'js> = options.get(name)?;
  Ok((!value.is_undefined()).then_some(value))
}

/// `for (const item of of)`, with the iterator that `method` of it answers. The iterator is told when `body` fails.
/// # Errors
///
/// What the iterator or `body` fails with.
pub fn each<'js>(
  ctx: &Ctx<'js>,
  of: &Value<'js>,
  method: &Value<'js>,
  mut body: impl FnMut(Value<'js>) -> Result<()>,
) -> Result<()> {
  let not_iterator = || rquickjs::Exception::throw_type(ctx, "Result of the Symbol.iterator method is not an object");
  let iterator = apply(method, of, &[])?;
  let object = iterator.as_object().ok_or_else(not_iterator)?;
  let next: Value<'js> = object.get(PredefinedAtom::Next)?;
  loop {
    let step = apply(&next, &iterator, &[])?;
    let step = step.as_object().ok_or_else(not_iterator)?;
    if check::truthy(&step.get(PredefinedAtom::Done)?)? {
      return Ok(());
    }
    if let Err(error) = body(step.get(PredefinedAtom::Value)?) {
      let thrown = ctx.catch();
      let end: Value<'js> = object.get("return")?;
      if end.is_function() {
        // What it fails with is not what went wrong first.
        let _ = apply(&end, &iterator, &[]);
        let _ = ctx.catch();
      }
      return Err(if error.is_exception() { ctx.throw(thrown) } else { error });
    }
  }
}
