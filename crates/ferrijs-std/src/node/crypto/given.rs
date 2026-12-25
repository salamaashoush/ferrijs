//! What a script passes: bytes in any of the forms they come in, and options.

use rquickjs::{Ctx, IntoJs as _, Object, Result, Value};

use crate::buffer::Buffer;
use crate::encoding::Encoder;
use crate::node::render::text_of;
use crate::node::util::types::{Class, class_of};
use crate::node::{check, coded};
use crate::utils::bytes::{ObjectBytes, get_lossy_string};
use crate::utils::raw::Ref;

pub(super) const BYTES: &str = "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView";
pub(super) const VIEW: &str = "of type string or an instance of Buffer, TypedArray, or DataView";

pub(super) fn unknown_encoding(ctx: &Ctx<'_>, name: &str) -> rquickjs::Error {
  let message = format!("Unknown encoding: {name}");
  coded(ctx, "TypeError", "ERR_UNKNOWN_ENCODING", &message)
}

/// An encoding by its name; `None` for `buffer`, or for none at all.
pub(super) fn output_encoding<'js>(ctx: &Ctx<'js>, encoding: &Value<'js>) -> Result<Option<Encoder>> {
  if encoding.is_undefined() || !check::truthy(encoding)? {
    return Ok(None);
  }
  let name = text_of(encoding)?;
  if name.eq_ignore_ascii_case("buffer") {
    return Ok(None);
  }
  Encoder::from_str(&name)
    .map(Some)
    .map_err(|_| unknown_encoding(ctx, &name))
}

/// Bytes as `encoding` has them: a string, or a `Buffer`.
pub(super) fn encoded<'js>(ctx: &Ctx<'js>, bytes: Vec<u8>, encoding: Option<&Encoder>) -> Result<Value<'js>> {
  match encoding {
    None => Buffer(bytes).into_js(ctx),
    Some(encoder) => encoder
      .encode_to_string(&bytes, true)
      .map_err(|message| rquickjs::Exception::throw_message(ctx, &message))?
      .into_js(ctx),
  }
}

/// How the text of a string is to be read. UTF-8 for anything that is not the
/// name of an encoding and not a string either.
fn input_encoding<'js>(ctx: &Ctx<'js>, encoding: &Value<'js>) -> Result<Encoder> {
  if !encoding.is_string() {
    return Ok(Encoder::Utf8);
  }
  let name = text_of(encoding)?;
  if name.is_empty() || name.eq_ignore_ascii_case("buffer") {
    return Ok(Encoder::Utf8);
  }
  Encoder::from_str(&name).map_err(|_| unknown_encoding(ctx, &name))
}

fn text_bytes(text: &Value<'_>, encoder: &Encoder) -> Result<Vec<u8>> {
  Ok(
    encoder
      .decode_from_string(get_lossy_string(text.clone())?)
      .unwrap_or_default(),
  )
}

/// Do something with the bytes of a string or a view, which are not copied where
/// that can be helped. `use_them` must not run script.
pub(super) fn with_bytes<'js, T>(
  ctx: &Ctx<'js>,
  value: &Value<'js>,
  encoding: &Value<'js>,
  name: &str,
  expected: &str,
  use_them: impl FnOnce(&[u8]) -> T,
) -> Result<T> {
  let (mut use_them, mut answer) = (Some(use_them), None);
  look_at(ctx, value, encoding, name, expected, &mut |bytes| {
    answer = use_them.take().map(|use_them| use_them(bytes));
  })?;
  answer.ok_or_else(|| check::invalid_type(ctx, name, expected, value))
}

/// The one body of [`with_bytes`], whatever is done with them.
fn look_at<'js>(
  ctx: &Ctx<'js>,
  value: &Value<'js>,
  encoding: &Value<'js>,
  name: &str,
  expected: &str,
  use_them: &mut dyn FnMut(&[u8]),
) -> Result<()> {
  if let Some(text) = value.as_string() {
    let encoder = input_encoding(ctx, encoding)?;
    if matches!(encoder, Encoder::Utf8) {
      let text = text.clone().to_cstring()?;
      // The engine spells a lone surrogate with bytes that are no UTF-8, and all
      // of those begin with this one.
      if memchr::memchr(0xed, text.as_bytes()).is_none() {
        use_them(text.as_bytes());
        return Ok(());
      }
    }
    use_them(&text_bytes(value, &encoder)?);
    return Ok(());
  }
  if let Some(bytes) = Ref::of(value).bytes() {
    use_them(bytes);
    return Ok(());
  }
  // Where only a view will do, `expected` does not have the word.
  if (expected.contains("ArrayBuffer") || !is_buffer(value))
    && let Some(bytes) = object_bytes(value)?
  {
    use_them(bytes.as_bytes(ctx)?);
    return Ok(());
  }
  Err(check::invalid_type(ctx, name, expected, value))
}

fn is_buffer(value: &Value<'_>) -> bool {
  matches!(
    class_of(value.ctx(), value.as_raw()),
    Class::ArrayBuffer | Class::SharedArrayBuffer
  )
}

/// Whether it is a view of a buffer.
pub(super) fn is_view(value: &Value<'_>) -> bool {
  let class = class_of(value.ctx(), value.as_raw());
  class == Class::DataView || class.view().is_some()
}

fn object_bytes<'js>(value: &Value<'js>) -> Result<Option<ObjectBytes<'js>>> {
  match value.as_object() {
    Some(object) if is_buffer(value) || is_view(value) => ObjectBytes::from_array_buffer(object),
    _ => Ok(None),
  }
}

/// The bytes of a string, a view or an `ArrayBuffer`.
pub(super) fn bytes<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<Vec<u8>> {
  bytes_as(ctx, value, &Value::new_undefined(ctx.clone()), name, BYTES)
}

pub(super) fn bytes_as<'js>(
  ctx: &Ctx<'js>,
  value: &Value<'js>,
  encoding: &Value<'js>,
  name: &str,
  expected: &str,
) -> Result<Vec<u8>> {
  with_bytes(ctx, value, encoding, name, expected, <[u8]>::to_vec)
}

/// Whether it is bytes, or a string.
pub(crate) fn is_bytes(value: &Value<'_>) -> Result<bool> {
  Ok(value.is_string() || Ref::of(value).bytes().is_some() || object_bytes(value)?.is_some())
}

/// A member of what may be no object, or `undefined`.
pub(super) fn member<'js>(value: &Value<'js>, name: &str) -> Result<Value<'js>> {
  match value.as_object() {
    Some(object) => object.get(name),
    None => Ok(Value::new_undefined(value.ctx().clone())),
  }
}

/// A whole number from 0 to `most` that may be left out.
pub(super) fn length_option<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str, most: f64) -> Result<Option<f64>> {
  if value.is_undefined() {
    return Ok(None);
  }
  check::between(ctx, value, name, 0.0, most).map(Some)
}

/// An object whose members are all there from the start.
pub(super) fn object_of<'js>(ctx: &Ctx<'js>, members: &[(&str, Value<'js>)]) -> Result<Object<'js>> {
  let object = Object::new(ctx.clone())?;
  for (name, value) in members {
    object.set(*name, value.clone())?;
  }
  Ok(object)
}
