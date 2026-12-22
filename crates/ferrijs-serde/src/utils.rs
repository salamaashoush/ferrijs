use alloc::string::String;
use core::str;

use rquickjs::{String as JSString, Value};

use crate::err::{Error, Result};

pub fn as_key(v: &Value<'_>) -> Result<String> {
  match v.as_string() {
    Some(string) => string_lossy(string),
    None => Err(Error::new("map keys must be a string")),
  }
}

/// The text of `string`, with U+FFFD for each lone surrogate: a JS string may hold one, and
/// a Rust string may not.
pub fn string_lossy(string: &JSString<'_>) -> Result<String> {
  let text = string.clone().to_cstring().map_err(Error::new)?;
  Ok(decode(text.as_bytes()))
}

fn decode(mut bytes: &[u8]) -> String {
  let mut text = String::with_capacity(bytes.len());
  loop {
    let error = match str::from_utf8(bytes) {
      Ok(valid) => {
        text.push_str(valid);
        return text;
      },
      Err(error) => error,
    };
    let (valid, rest) = bytes.split_at(error.valid_up_to());
    text.push_str(str::from_utf8(valid).unwrap_or_default());
    text.push(char::REPLACEMENT_CHARACTER);
    // A lone surrogate is three bytes, each an error of its own to `from_utf8`, but one
    // character: https://simonsapin.github.io/wtf-8/#converting-wtf-8-utf-8
    let skip = match rest {
      [0xED, 0xA0..=0xBF, 0x80..=0xBF, ..] => 3,
      _ => error.error_len().unwrap_or(rest.len()),
    };
    bytes = &rest[skip..];
  }
}
