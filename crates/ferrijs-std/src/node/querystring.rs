//! `node:querystring`.

use std::borrow::Cow;

use rquickjs::{Array, Ctx, Function, IntoJs as _, Object, Result, Value, prelude::Opt};

use super::bundled::bundled_module;
use super::render::{text_of, with_text};
use crate::buffer::Buffer;
use crate::node::throw_error;
use crate::utils::native::{Call, caught, native};

/// `encodeURIComponent` for a string as the engine writes it out, where half of
/// a surrogate pair is three bytes of its own. As in Node such a half takes
/// whatever follows for its other, and is refused where nothing does.
fn encode(ctx: &Ctx<'_>, bytes: &[u8], out: &mut String) -> Result<()> {
  if let Ok(text) = std::str::from_utf8(bytes) {
    put(text.as_bytes(), out);
    return Ok(());
  }
  let mut units = units(bytes).into_iter();
  while let Some(unit) = units.next() {
    let code = if (0xd800..0xe000).contains(&unit) {
      let Some(next) = units.next() else {
        return Err(throw_error(ctx, "URIError", Some("ERR_INVALID_URI"), "URI malformed"));
      };
      0x1_0000 + ((u32::from(unit) & 0x3ff) << 10 | (u32::from(next) & 0x3ff))
    } else {
      u32::from(unit)
    };
    let character = char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER);
    put(character.encode_utf8(&mut [0; 4]).as_bytes(), out);
  }
  Ok(())
}

fn units(bytes: &[u8]) -> Vec<u16> {
  let mut units = Vec::with_capacity(bytes.len());
  let mut rest = bytes;
  while !rest.is_empty() {
    let good = match std::str::from_utf8(rest) {
      Ok(text) => text,
      Err(error) => std::str::from_utf8(&rest[..error.valid_up_to()]).unwrap_or_default(),
    };
    units.extend(good.encode_utf16());
    rest = &rest[good.len()..];
    if let [first, second, third, after @ ..] = rest {
      units.push((u16::from(first & 0xf) << 12) | (u16::from(second & 0x3f) << 6) | u16::from(third & 0x3f));
      rest = after;
    } else {
      break;
    }
  }
  units
}

fn put(text: &[u8], out: &mut String) {
  const HEX: &[u8; 16] = b"0123456789ABCDEF";
  for byte in text.iter().copied() {
    if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')') {
      out.push(char::from(byte));
    } else {
      out.push('%');
      out.push(char::from(HEX[usize::from(byte >> 4)]));
      out.push(char::from(HEX[usize::from(byte & 15)]));
    }
  }
}

/// Percent-decode what is well formed and keep the rest as it stands.
fn loosely(text: &[u8], spaces: bool) -> Vec<u8> {
  let mut bytes = text.to_vec();
  if spaces {
    for byte in &mut bytes {
      if *byte == b'+' {
        *byte = b' ';
      }
    }
  }
  percent_encoding::percent_decode(&bytes).collect()
}

/// `unescape`: strictly where the text allows it, loosely where it does not.
fn decode(text: &str) -> Cow<'_, str> {
  if !text.contains('%') {
    return Cow::Borrowed(text);
  }
  // Decoding loosely is decoding strictly when every escape is one and what
  // they make is UTF-8. Otherwise what is not is replaced, as a Buffer does.
  Cow::Owned(match String::from_utf8(loosely(text.as_bytes(), false)) {
    Ok(text) => text,
    Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
  })
}

fn unescape_buffer(text: String, spaces: Opt<Value<'_>>) -> Buffer {
  Buffer(loosely(
    text.as_bytes(),
    spaces.0.and_then(|value| value.as_bool()) == Some(true),
  ))
}

/// A field as text: a string, a number that is one, a boolean or a
/// `BigInt`, and nothing for anything else.
fn primitive(value: &Value<'_>) -> Result<Option<String>> {
  let finite = value.as_number().is_some_and(f64::is_finite);
  if value.is_string() || finite || value.is_bool() || value.type_of() == rquickjs::Type::BigInt {
    return text_of(value).map(Some);
  }
  Ok(None)
}

/// The functions a script may put its own in the place of, as Node documents.
fn replaced<'js>(call: &Call<'_, 'js>, name: &str, own: usize) -> Result<Option<Function<'js>>> {
  let exports: Object<'js> = call.held_as(0)?;
  let current: Value<'js> = exports.get(name)?;
  Ok(if current == call.held(own) {
    None
  } else {
    current.into_function()
  })
}

fn stringify<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let given = call.arg(0);
  let Some(object) = given.as_object().filter(|_| !given.is_function()) else {
    return call.answer("");
  };
  let or = |index: usize, default: &'static str| -> Result<Cow<'static, str>> {
    let value = call.arg(index);
    let given = value.get::<rquickjs::Coerced<bool>>()?.0;
    if given {
      text_of(&value).map(Cow::Owned)
    } else {
      Ok(Cow::Borrowed(default))
    }
  };
  let (separator, equals) = (or(1, "&")?, or(2, "=")?);
  let asked = match call.arg(3).as_object() {
    Some(options) => options.get::<_, Value<'js>>("encodeURIComponent")?.into_function(),
    None => None,
  };
  let custom = match asked {
    Some(custom) => Some(custom),
    None => replaced(&call, "escape", 1)?,
  };
  let field_text = |out: &mut String, value: &Value<'js>| -> Result<()> {
    let text = primitive(value)?;
    match &custom {
      Some(custom) => {
        let encoded: Value<'js> = custom.call((text.unwrap_or_default(),))?;
        out.push_str(&text_of(&encoded)?);
        Ok(())
      },
      None if value.is_string() => with_text(value, |bytes| encode(call.ctx(), bytes, out))?,
      None => encode(call.ctx(), text.unwrap_or_default().as_bytes(), out),
    }
  };
  let mut out = String::new();
  for key in object.keys::<rquickjs::String<'js>>() {
    let key = key?;
    let value: Value<'js> = object.get(key.clone())?;
    let mut prefix = String::new();
    field_text(&mut prefix, key.as_value())?;
    prefix.push_str(&equals);
    let mut field = |value: &Value<'js>| {
      if !out.is_empty() {
        out.push_str(&separator);
      }
      out.push_str(&prefix);
      field_text(&mut out, value)
    };
    match value.as_array() {
      Some(list) => list.iter::<Value<'js>>().try_for_each(|item| field(&item?))?,
      None => field(&value)?,
    }
  }
  call.answer(out)
}

fn parse<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let out = Object::new_proto(ctx.clone(), None)?;
  let given = call.arg(0);
  if !given.is_string() {
    return call.answer(out);
  }
  let text = text_of(&given)?;
  let or = |index: usize, default: &'static str| -> Result<Cow<'static, str>> {
    let value = call.arg(index);
    let given = value.get::<rquickjs::Coerced<bool>>()?.0;
    if given {
      text_of(&value).map(Cow::Owned)
    } else {
      Ok(Cow::Borrowed(default))
    }
  };
  let (separator, equals) = (or(1, "&")?, or(2, "=")?);
  let options = call.arg(3);
  let options = options.as_object();
  let (mut most, mut asked) = (1000.0, None);
  if let Some(options) = options {
    if let Some(keys) = options.get::<_, Value<'js>>("maxKeys")?.as_number() {
      most = if keys > 0.0 { keys } else { f64::INFINITY };
    }
    asked = options.get::<_, Value<'js>>("decodeURIComponent")?.into_function();
  }
  let custom = match asked {
    Some(custom) => Some(custom),
    None => replaced(&call, "unescape", 1)?,
  };
  let read = |part: &str| -> Result<Value<'js>> {
    let Some(custom) = &custom else {
      let spaced = if part.contains('+') {
        Cow::Owned(part.replace('+', " "))
      } else {
        Cow::Borrowed(part)
      };
      return decode(&spaced).into_owned().into_js(ctx);
    };
    // One that throws falls back on `unescape`, whichever that is.
    let spaced = part.replace('+', "%20");
    match custom.call::<_, Value<'js>>((spaced.as_str(),)) {
      Ok(value) => Ok(value),
      Err(error) => {
        caught(ctx, error)?;
        match replaced(&call, "unescape", 1)? {
          Some(unescape) => unescape.call((spaced, true)),
          None => decode(&spaced).into_owned().into_js(ctx),
        }
      },
    }
  };
  let mut count = 0.0;
  let mut left = Some(text.as_str());
  while let Some(rest) = left {
    let (field, after) = match find(rest, &separator) {
      Some(at) => (&rest[..at], Some(&rest[at + separator.len()..])),
      None => (rest, None),
    };
    left = after;
    if count >= most {
      break;
    }
    count += 1.0;
    if field.is_empty() {
      continue;
    }
    let (key, value) = match find(field, &equals) {
      Some(at) => (read(&field[..at])?, read(&field[at + equals.len()..])?),
      None => (read(field)?, "".into_js(ctx)?),
    };
    let known: Value<'js> = out.get(key.clone())?;
    if known.is_undefined() {
      out.set(key, value)?;
    } else if let Some(list) = known.as_array() {
      list.set(list.len(), value)?;
    } else {
      let list = Array::new(ctx.clone())?;
      list.set(0, known)?;
      list.set(1, value)?;
      out.set(key, list)?;
    }
  }
  call.answer(out)
}

/// Where `mark` first stands, as Node looks for it: a character that breaks a
/// match is not looked at again as the start of another, which shows with
/// marks like `=>` in `a==>b`.
fn find(text: &str, mark: &str) -> Option<usize> {
  let mark = mark.as_bytes();
  let mut matched = 0;
  for (at, byte) in text.bytes().enumerate() {
    if byte == mark[matched] {
      matched += 1;
      if matched == mark.len() {
        return Some(at + 1 - matched);
      }
    } else {
      matched = 0;
    }
  }
  None
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let exports = Object::new(ctx.clone())?;
  let escape = native(ctx, "escape", 1, &[], |call| {
    let mut value = call.arg(0);
    if value.is_symbol() {
      return Err(rquickjs::Exception::throw_type(
        call.ctx(),
        "Cannot convert a Symbol value to a string",
      ));
    }
    if value.is_object() {
      // `String(value)`, for which `toString` comes before `valueOf`.
      let string: Function<'_> = call.ctx().globals().get("String")?;
      value = string.call((value,))?;
    }
    let mut out = String::new();
    with_text(&value, |bytes| encode(call.ctx(), bytes, &mut out))??;
    call.answer(out)
  })?;
  let unescape = native(ctx, "unescape", 2, &[], |call| {
    let text = text_of(&call.arg(0))?;
    call.answer(decode(&text).into_owned())
  })?;
  exports.set(
    "unescapeBuffer",
    Function::new(ctx.clone(), unescape_buffer)?.with_name("unescapeBuffer")?,
  )?;
  exports.set("unescape", unescape.clone())?;
  exports.set("escape", escape.clone())?;
  let own = exports.clone().into_value();
  let stringify = native(ctx, "stringify", 4, &[own.clone(), escape.into_value()], stringify)?;
  exports.set("stringify", stringify.clone())?;
  exports.set("encode", stringify)?;
  let parse = native(ctx, "parse", 4, &[own, unescape.into_value()], parse)?;
  exports.set("parse", parse.clone())?;
  exports.set("decode", parse)?;
  Ok(exports)
}

bundled_module!(
  /// `import querystring from 'node:querystring'`.
  QuerystringModule,
  build,
  [
    "decode",
    "encode",
    "escape",
    "parse",
    "stringify",
    "unescape",
    "unescapeBuffer"
  ]
);
