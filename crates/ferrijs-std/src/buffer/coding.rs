//! What `Buffer` makes of text and text of a `Buffer`, in each of its encodings.

#![allow(unsafe_code)]

use std::borrow::Cow;

use hex_simd::AsciiCase;
use rquickjs::{Ctx, Result, Value, qjs};

use crate::node::coded;
use crate::utils::chars::{Text, Units};
use crate::utils::raw::{Engine, Own, Ref};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Coding {
  Utf8,
  /// UTF-16, the lower byte first.
  Ucs2,
  Latin1,
  Ascii,
  Base64,
  Base64Url,
  Hex,
}

impl Coding {
  /// `normalizeEncoding`, of a name that is there.
  pub fn named(name: &[u8]) -> Option<Self> {
    // The names are short, and mostly written so.
    match name {
      b"utf8" => return Some(Self::Utf8),
      b"hex" => return Some(Self::Hex),
      b"base64" => return Some(Self::Base64),
      name if name.len() > 9 => return None,
      _ => {},
    }
    let mut lower = [0; 9];
    let lower = &mut lower[..name.len()];
    lower.copy_from_slice(name);
    lower.make_ascii_lowercase();
    Some(match &*lower {
      b"utf8" | b"utf-8" => Self::Utf8,
      b"ucs2" | b"ucs-2" | b"utf16le" | b"utf-16le" => Self::Ucs2,
      b"latin1" | b"binary" => Self::Latin1,
      b"ascii" => Self::Ascii,
      b"base64" => Self::Base64,
      b"base64url" => Self::Base64Url,
      b"hex" => Self::Hex,
      _ => return None,
    })
  }

  pub fn name(self) -> &'static str {
    match self {
      Self::Utf8 => "utf8",
      Self::Ucs2 => "utf16le",
      Self::Latin1 => "latin1",
      Self::Ascii => "ascii",
      Self::Base64 => "base64",
      Self::Base64Url => "base64url",
      Self::Hex => "hex",
    }
  }

  /// Of an argument, for which `undefined` stands for UTF-8.
  pub fn of(ctx: &Ctx<'_>, name: Ref<'_, '_>) -> Result<Self> {
    if name.is_undefined() {
      return Ok(Self::Utf8);
    }
    let text = Text::of(name)?;
    Self::named(text.bytes()).ok_or_else(|| {
      let name = String::from_utf8_lossy(text.bytes());
      coded(
        ctx,
        "TypeError",
        "ERR_UNKNOWN_ENCODING",
        &format!("Unknown encoding: {name}"),
      )
    })
  }

  /// [`Self::of`], where what is no name and an empty one stand for UTF-8 too.
  pub fn loosely(ctx: &Ctx<'_>, name: Ref<'_, '_>) -> Result<Self> {
    if !name.is_string() || name.is_empty_text() {
      return Ok(Self::Utf8);
    }
    Self::of(ctx, name)
  }
}

/// UTF-8 with the character that stands for none in the place of half a one.
fn mended(bytes: &[u8]) -> Cow<'_, [u8]> {
  // What the engine writes is no UTF-8 for this reason alone.
  if memchr::memchr(0xED, bytes).is_none() || std::str::from_utf8(bytes).is_ok() {
    return Cow::Borrowed(bytes);
  }
  let mut out = Vec::with_capacity(bytes.len());
  let mut rest = bytes;
  while let Some(at) = memchr::memchr(0xED, rest) {
    // A character of its own that begins so goes on below 0xA0.
    let is_half = rest.get(at + 1).is_some_and(|next| *next >= 0xA0);
    let end = (at + 3).min(rest.len());
    out.extend_from_slice(&rest[..at]);
    out.extend_from_slice(if is_half { b"\xEF\xBF\xBD" } else { &rest[at..end] });
    rest = &rest[end..];
  }
  out.extend_from_slice(rest);
  Cow::Owned(out)
}

/// The value of a character in either of the alphabets, or something above 63.
const SIXES: [u8; 256] = {
  let mut table = [0xFF; 256];
  let mut at = 0;
  while at < 26 {
    table[b'A' as usize + at] = at as u8;
    table[b'a' as usize + at] = at as u8 + 26;
    at += 1;
  }
  at = 0;
  while at < 10 {
    table[b'0' as usize + at] = at as u8 + 52;
    at += 1;
  }
  table[b'+' as usize] = 62;
  table[b'-' as usize] = 62;
  table[b'/' as usize] = 63;
  table[b'_' as usize] = 63;
  table
};

/// As Node does, which never fails: both alphabets, no other character, up to the first
/// `=`.
pub(crate) fn from_base64(text: &[u8]) -> Vec<u8> {
  // Most of it is as it should be.
  let whole = match text {
    [.., b'='] => base64_simd::STANDARD.decode_to_vec(text),
    _ => base64_simd::STANDARD_NO_PAD.decode_to_vec(text),
  };
  if let Ok(bytes) = whole {
    return bytes;
  }
  let mut out = Vec::with_capacity(text.len() / 4 * 3 + 3);
  let mut fours = text.as_chunks::<4>().0.iter();
  let mut read = 0;
  for four in fours.by_ref() {
    let [a, b, c, d] = four.map(|byte| SIXES[usize::from(byte)]);
    if (a | b | c | d) > 63 {
      break;
    }
    out.extend_from_slice(&[a << 2 | b >> 4, b << 4 | c >> 2, c << 6 | d]);
    read += 4;
  }
  let mut group = 0u32;
  let mut filled = 0;
  for byte in text[read..].iter().take_while(|byte| **byte != b'=') {
    let six = SIXES[usize::from(*byte)];
    if six > 63 {
      continue;
    }
    group = group << 6 | u32::from(six);
    filled += 1;
    if filled == 4 {
      out.extend_from_slice(&group.to_be_bytes()[1..]);
      (group, filled) = (0, 0);
    }
  }
  let bytes = (group << (6 * (4 - filled) as u32 % 24)).to_be_bytes();
  match filled {
    2 => out.push(bytes[1]),
    3 => out.extend_from_slice(&bytes[1..3]),
    _ => {},
  }
  out
}

/// Pairs of digits, up to the first that is none.
pub(crate) fn from_hex(text: &[u8]) -> Vec<u8> {
  let pairs = &text[..text.len() & !1];
  if let Ok(bytes) = hex_simd::decode_to_vec(pairs) {
    return bytes;
  }
  let digit = |byte: u8| char::from(byte).to_digit(16);
  let bytes = pairs.as_chunks::<2>().0.iter().map_while(|[high, low]| {
    let byte = digit(*high)? << 4 | digit(*low)?;
    u8::try_from(byte).ok()
  });
  bytes.collect()
}

/// The bytes of a string. The caller sees to it that the text is there while they are.
pub(crate) fn encoded(text: Ref<'_, '_>, coding: Coding, body: impl FnOnce(&[u8]) -> Result<()>) -> Result<()> {
  let all = Text::of(text)?;
  let bytes = all.bytes();
  let is_plain = bytes.is_ascii();
  #[allow(clippy::cast_possible_truncation)] // As Node, which takes the lower byte.
  match coding {
    Coding::Utf8 if is_plain => body(bytes),
    Coding::Utf8 => body(&mended(bytes)),
    Coding::Latin1 | Coding::Ascii if is_plain => body(bytes),
    Coding::Latin1 | Coding::Ascii => {
      let units = Units::of(text)?;
      let low: Vec<u8> = units.all().iter().map(|unit| *unit as u8).collect();
      body(&low)
    },
    Coding::Ucs2 => {
      let units = Units::of(text)?;
      let bytes: Vec<u8> = units.all().iter().flat_map(|unit| unit.to_le_bytes()).collect();
      body(&bytes)
    },
    Coding::Base64 | Coding::Base64Url => body(&from_base64(bytes)),
    Coding::Hex => body(&from_hex(bytes)),
  }
}

/// How many bytes a string would be, as Node reckons it.
pub(crate) fn byte_length(text: Ref<'_, '_>, coding: Coding) -> Result<usize> {
  if coding == Coding::Utf8 {
    // Half a character is three bytes, and so is what stands for it.
    return Ok(Text::of(text)?.len());
  }
  let count = text.len()? as usize;
  Ok(match coding {
    Coding::Ucs2 => count * 2,
    Coding::Hex => count / 2,
    Coding::Base64 | Coding::Base64Url => {
      let text = Text::of(text)?;
      let padding = text
        .bytes()
        .iter()
        .rev()
        .take(2)
        .take_while(|byte| **byte == b'=')
        .count();
      count.saturating_sub(padding) * 3 / 4
    },
    _ => count,
  })
}

/// How long the text of `bytes` would be.
pub(crate) fn text_length(bytes: &[u8], coding: Coding) -> usize {
  let length = bytes.len();
  match coding {
    Coding::Utf8 if bytes.is_ascii() => length,
    Coding::Utf8 => String::from_utf8_lossy(bytes).chars().map(char::len_utf16).sum(),
    Coding::Ucs2 => length / 2,
    Coding::Hex => length * 2,
    Coding::Base64 => length.div_ceil(3) * 4,
    Coding::Base64Url => (length * 4).div_ceil(3),
    Coding::Latin1 | Coding::Ascii => length,
  }
}

/// The text of what should be UTF-8.
pub(crate) fn utf8_text<'c>(engine: Engine<'c>, bytes: &[u8]) -> Result<Own<'c>> {
  // Mending goes byte by byte even where there is nothing to mend.
  if bytes.is_ascii() || std::str::from_utf8(bytes).is_ok() {
    return engine.text(bytes);
  }
  engine.text(String::from_utf8_lossy(bytes).as_bytes())
}

/// The text of `bytes`.
pub(crate) fn decoded<'c>(engine: Engine<'c>, bytes: &[u8], coding: Coding) -> Result<Own<'c>> {
  match coding {
    Coding::Utf8 | Coding::Latin1 | Coding::Ascii if bytes.is_ascii() => engine.text(bytes),
    Coding::Utf8 => utf8_text(engine, bytes),
    Coding::Latin1 => {
      let text: String = bytes.iter().map(|byte| char::from(*byte)).collect();
      engine.text(text.as_bytes())
    },
    Coding::Ascii => {
      let plain: Vec<u8> = bytes.iter().map(|byte| byte & 0x7F).collect();
      engine.text(&plain)
    },
    Coding::Ucs2 => {
      let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|unit| u16::from_le_bytes(*unit))
        .collect();
      engine.units(&units)
    },
    Coding::Hex => engine.text(hex_simd::encode_to_string(bytes, AsciiCase::Lower).as_bytes()),
    Coding::Base64 => engine.text(base64_simd::STANDARD.encode_to_string(bytes).as_bytes()),
    Coding::Base64Url => engine.text(base64_simd::URL_SAFE_NO_PAD.encode_to_string(bytes).as_bytes()),
  }
}

/// How much of `bytes` fits into `room` without cutting a character in two.
pub(crate) fn fitting(bytes: &[u8], coding: Coding, room: usize) -> usize {
  if bytes.len() <= room {
    return bytes.len();
  }
  match coding {
    Coding::Utf8 => {
      let mut end = room;
      while end > 0 && bytes[end] & 0xC0 == 0x80 {
        end -= 1;
      }
      end
    },
    Coding::Ucs2 => room & !1,
    _ => room,
  }
}

/// A view of `length` bytes of the engine's memory at `start`, of the script's own.
///
/// # Safety
///
/// No script runs and nothing gives the memory away while it is used.
pub(crate) unsafe fn memory<'a>((start, length): (*mut u8, usize)) -> &'a mut [u8] {
  if start.is_null() {
    return &mut [];
  }
  unsafe { std::slice::from_raw_parts_mut(start, length) }
}

/// Where the bytes of a `Uint8Array` are, a `Buffer` among them. Those of one whose
/// memory was given away are none.
pub(crate) fn place(value: Ref<'_, '_>) -> Option<(*mut u8, usize)> {
  let raw = value.engine().raw();
  // SAFETY: a live value, of which the class is looked at first.
  unsafe {
    if qjs::JS_GetTypedArrayType(value.raw()).cast_unsigned() != qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8 {
      return None;
    }
    let mut length = 0;
    let start = qjs::JS_GetUint8Array(raw, &raw mut length, value.raw());
    if start.is_null() {
      qjs::JS_FreeValue(raw, qjs::JS_GetException(raw));
      return Some((std::ptr::null_mut(), 0));
    }
    Some((start, length as usize))
  }
}

/// [`encoded`], kept.
pub(crate) fn bytes_of(text: &Value<'_>, coding: Coding) -> Result<Vec<u8>> {
  let mut out = Vec::new();
  encoded(Ref::of(text), coding, |bytes| {
    out = bytes.to_vec();
    Ok(())
  })?;
  Ok(out)
}
