//! `buffer.transcode`: the bytes of a text in another encoding.

use rquickjs::{IntoJs as _, Result, Value};

use super::Buffer;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native};
use crate::utils::raw::Ref;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Encoding {
  Ascii,
  Latin1,
  Utf8,
  Utf16,
}

/// Of the ones that Node has converters for: `hex` and the like are none.
fn named(call: &Call<'_, '_>, index: usize) -> Result<Option<Encoding>> {
  let name = call.arg(index);
  if name.is_undefined() {
    return Ok(Some(Encoding::Utf8));
  }
  let Some(name) = name.as_string() else { return Ok(None) };
  Ok(match name.to_string()?.to_ascii_lowercase().as_str() {
    "ascii" => Some(Encoding::Ascii),
    "latin1" | "binary" => Some(Encoding::Latin1),
    "utf8" | "utf-8" => Some(Encoding::Utf8),
    "ucs2" | "ucs-2" | "utf16le" | "utf-16le" => Some(Encoding::Utf16),
    _ => None,
  })
}

fn converted(source: &[u8], from: Encoding, to: Encoding) -> Option<Vec<u8>> {
  let text = match from {
    // Only UTF-16 is refused what it has no character for.
    Encoding::Utf8 if to == Encoding::Utf16 => std::str::from_utf8(source).ok()?.into(),
    Encoding::Utf8 => String::from_utf8_lossy(source),
    Encoding::Latin1 => source.iter().map(|byte| char::from(*byte)).collect(),
    Encoding::Ascii => {
      let char_of = |byte: &u8| {
        if byte.is_ascii() {
          char::from(*byte)
        } else {
          char::REPLACEMENT_CHARACTER
        }
      };
      source.iter().map(char_of).collect()
    },
    Encoding::Utf16 => {
      let (units, _) = source.as_chunks::<2>();
      let units = units.iter().map(|unit| u16::from_le_bytes(*unit));
      char::decode_utf16(units).collect::<std::result::Result<_, _>>().ok()?
    },
  };
  let within = |most: u32| {
    let byte_of = |char| {
      u8::try_from(u32::from(char))
        .ok()
        .filter(|byte| u32::from(*byte) <= most)
    };
    text.chars().map(|char| byte_of(char).unwrap_or(b'?')).collect()
  };
  Some(match to {
    Encoding::Utf8 => text.into_owned().into_bytes(),
    Encoding::Utf16 => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
    Encoding::Latin1 => within(0xFF),
    Encoding::Ascii => within(0x7F),
  })
}

pub(super) const TRANSCODE: Native = |call| {
  let ctx = call.ctx();
  let source: Value<'_> = call.arg(0);
  let Some(bytes) = Ref::of(&source).bytes() else {
    let expected = "an instance of Buffer or Uint8Array";
    return Err(check::invalid_type(ctx, "source", expected, &source));
  };
  let failed = |code: &str| coded(ctx, "Error", code, &format!("Unable to transcode Buffer [{code}]"));
  if bytes.is_empty() {
    return Buffer(Vec::new()).into_js(ctx);
  }
  let (Some(from), Some(to)) = (named(&call, 1)?, named(&call, 2)?) else {
    return Err(failed("U_ILLEGAL_ARGUMENT_ERROR"));
  };
  match converted(bytes, from, to) {
    Some(converted) => Buffer(converted).into_js(ctx),
    None => Err(failed("U_INVALID_CHAR_FOUND")),
  }
};
