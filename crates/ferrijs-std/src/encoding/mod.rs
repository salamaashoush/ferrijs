// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use std::borrow::Cow;

use hex_simd::AsciiCase;

#[derive(Clone, PartialEq)]
pub enum Encoder {
  Hex,
  Base64,
  /// Node's `base64url`, the URL-safe alphabet with no
  /// padding when encoding; decoding takes either alphabet, as Node's
  /// does for both labels.
  Base64Url,
  /// WHATWG `windows-1252`: bytes 0x80-0x9F carry the punctuation
  /// block, everything else is Latin-1. What `TextDecoder` uses for
  /// this label family.
  Windows1252,
  /// Node's `latin1` / `binary` Buffer encoding: byte value IS the
  /// code point, and encoding truncates anything above U+00FF.
  Latin1,
  /// Node's `ascii` Buffer encoding, which MASKS the high bit rather
  /// than treating the byte as Latin-1.
  Ascii,
  Utf8,
  Utf16le,
  Utf16be,
}

/// Code points for bytes 0x80-0x9F under `windows-1252`. The five
/// unassigned slots map to the C1 control of the same value, per the
/// WHATWG index.
const WINDOWS_1252_HIGH: [char; 32] = [
  '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{02C6}',
  '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}',
  '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}',
  '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

fn windows_1252_to_string(bytes: &[u8]) -> String {
  bytes
    .iter()
    .map(|b| match b {
      0x80..=0x9F => WINDOWS_1252_HIGH[usize::from(b - 0x80)],
      other => char::from(*other),
    })
    .collect()
}

fn string_to_windows_1252(string: &str) -> Vec<u8> {
  string
    .chars()
    .map(|c| {
      if let Some(index) = WINDOWS_1252_HIGH.iter().position(|high| *high == c) {
        #[allow(clippy::cast_possible_truncation)]
        return 0x80 + index as u8;
      }
      u8::try_from(u32::from(c)).unwrap_or(b'?')
    })
    .collect()
}

/// Node's Buffer encodings. Node and the WHATWG Encoding Standard
/// disagree on what several labels MEAN — `latin1` is ISO-8859-1 for a
/// Buffer but `windows-1252` for a `TextDecoder`, and `ascii` masks the
/// high bit for a Buffer while decoding as `windows-1252` for a
/// `TextDecoder` — so each consumer looks its label up in its own map.
fn node_encoding(label: &str) -> Option<Encoder> {
  Some(match label {
    "buffer" | "utf-8" | "utf8" => Encoder::Utf8,
    "hex" => Encoder::Hex,
    "base64" => Encoder::Base64,
    "base64url" => Encoder::Base64Url,
    "ucs-2" | "ucs2" | "utf-16le" | "utf16le" => Encoder::Utf16le,
    "latin1" | "binary" => Encoder::Latin1,
    "ascii" => Encoder::Ascii,
    _ => return None,
  })
}

/// The WHATWG Encoding Standard's label index, for `TextDecoder`.
fn web_encoding(label: &str) -> Option<Encoder> {
  Some(match label {
    "ascii" | "latin1" | "ansi_x3.4-1968" | "cp1252" | "cp819" | "csisolatin1" | "ibm819" | "iso-8859-1"
    | "iso-ir-100" | "iso8859-1" | "iso88591" | "iso_8859-1" | "iso_8859-1:1987" | "l1" | "us-ascii"
    | "windows-1252" | "x-cp1252" => Encoder::Windows1252,
    "buffer" | "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8" | "x-unicode20utf8" => {
      Encoder::Utf8
    },
    "hex" => Encoder::Hex,
    "base64" => Encoder::Base64,
    "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "ucs2" | "unicode" | "unicodefeff" | "utf-16" | "utf-16le"
    | "utf16le" => Encoder::Utf16le,
    "unicodefffe" | "utf-16be" => Encoder::Utf16be,
    _ => return None,
  })
}

impl Encoder {
  pub fn from_optional_str(encoding: Option<&str>) -> Result<Self, String> {
    match encoding {
      Some(label) if !label.is_empty() => Self::from_str(label),
      _ => Ok(Self::Utf8),
    }
  }

  /// A Node Buffer encoding name.
  #[allow(clippy::should_implement_trait)]
  pub fn from_str(encoding: &str) -> Result<Self, String> {
    node_encoding(&encoding.trim_ascii().to_ascii_lowercase())
      .ok_or_else(|| ["The \"", encoding, "\" encoding is not supported"].concat())
  }

  /// A WHATWG Encoding Standard label, as `TextDecoder` takes.
  pub fn from_web_label(label: &str) -> Result<Self, String> {
    web_encoding(&label.trim_ascii().to_ascii_lowercase())
      .ok_or_else(|| ["The \"", label, "\" encoding is not supported"].concat())
  }

  /// A WHATWG label, defaulting to UTF-8 when absent or empty.
  pub fn from_optional_web_label(label: Option<&str>) -> Result<Self, String> {
    match label {
      Some(label) if !label.is_empty() => Self::from_web_label(label),
      _ => Ok(Self::Utf8),
    }
  }

  pub fn encode_to_string(&self, bytes: &[u8], lossy: bool) -> Result<String, String> {
    match self {
      Self::Hex => Ok(bytes_to_hex_string(bytes)),
      Self::Base64 => Ok(bytes_to_b64_string(bytes)),
      Self::Base64Url => Ok(bytes_to_b64_url_safe_string(bytes)),
      Self::Utf8 => bytes_to_utf8_string(bytes, lossy),
      Self::Windows1252 => Ok(windows_1252_to_string(bytes)),
      Self::Latin1 => Ok(bytes.iter().map(|b| char::from(*b)).collect()),
      Self::Ascii => Ok(bytes.iter().map(|b| char::from(b & 0x7F)).collect()),
      Self::Utf16le => bytes_to_utf16_string(bytes, Endian::Little, lossy),
      Self::Utf16be => bytes_to_utf16_string(bytes, Endian::Big, lossy),
    }
  }

  #[allow(dead_code)]
  pub fn encode(&self, bytes: &[u8]) -> Result<Vec<u8>, String> {
    match self {
      Self::Hex => Ok(bytes_to_hex(bytes)),
      Self::Base64 => Ok(bytes_to_b64(bytes)),
      Self::Base64Url => Ok(bytes_to_b64_url_safe_string(bytes).into_bytes()),
      Self::Utf8 | Self::Windows1252 | Self::Latin1 | Self::Ascii | Self::Utf16le | Self::Utf16be => Ok(bytes.to_vec()),
    }
  }

  pub fn decode<'a, T: Into<Cow<'a, [u8]>>>(&self, bytes: T) -> Result<Vec<u8>, String> {
    match self {
      Self::Hex => bytes_from_hex(bytes),
      Self::Base64 | Self::Base64Url => Ok(bytes_from_b64_node(&bytes.into())),
      Self::Utf8 | Self::Windows1252 | Self::Latin1 | Self::Ascii | Self::Utf16le | Self::Utf16be => {
        Ok(bytes.into().into())
      },
    }
  }

  pub fn decode_from_string(&self, string: String) -> Result<Vec<u8>, String> {
    match self {
      Self::Hex => bytes_from_hex(string.into_bytes()),
      Self::Base64 | Self::Base64Url => Ok(bytes_from_b64_node(string.as_bytes())),
      Self::Utf8 => Ok(string.into_bytes()),
      Self::Windows1252 => Ok(string_to_windows_1252(&string)),
      // Node truncates rather than refusing: `Buffer.from('€',
      // 'latin1')` is one byte, the low byte of the code point.
      #[allow(clippy::cast_possible_truncation)]
      Self::Latin1 => Ok(string.chars().map(|c| u32::from(c) as u8).collect()),
      #[allow(clippy::cast_possible_truncation)]
      Self::Ascii => Ok(string.chars().map(|c| (u32::from(c) as u8) & 0x7F).collect()),
      Self::Utf16le => Ok(string.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>()),
      Self::Utf16be => Ok(string.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>()),
    }
  }

  #[must_use]
  pub fn as_label(&self) -> &str {
    match self {
      Self::Hex => "hex",
      Self::Base64 => "base64",
      Self::Base64Url => "base64url",
      Self::Windows1252 => "windows-1252",
      Self::Latin1 => "latin1",
      Self::Ascii => "ascii",
      Self::Utf8 => "utf-8",
      Self::Utf16le => "utf-16le",
      Self::Utf16be => "utf-16be",
    }
  }
}

#[must_use]
pub fn bytes_to_hex(bytes: &[u8]) -> Vec<u8> {
  hex_simd::encode_type(bytes, AsciiCase::Lower)
}

// Node's hex decoding, which never fails. `hex_decode` in
// Node reads digit pairs and stops at the first pair holding a non-hex
// digit; an odd trailing digit is dropped. `Buffer.from('abc', 'hex')` is
// `<ab>`, where the strict SIMD decoder threw.
pub fn bytes_from_hex<'a, T: Into<Cow<'a, [u8]>>>(hex_bytes: T) -> Result<Vec<u8>, String> {
  let bytes = hex_bytes.into();
  let digit = |c: u8| (c as char).to_digit(16);
  let mut out = Vec::with_capacity(bytes.len() / 2);
  for [first, second] in bytes.as_chunks::<2>().0 {
    match (digit(*first), digit(*second)) {
      #[allow(clippy::cast_possible_truncation)]
      (Some(hi), Some(lo)) => out.push((hi << 4 | lo) as u8),
      _ => break,
    }
  }
  Ok(out)
}

// Node's base64 decoding, which never fails. Node's fallback
// decoder (nbytes `base64_decode`) takes both alphabets, skips any other
// character, stops at the first `=`, and turns a trailing 2 or 3 symbols
// into 1 or 2 bytes. `Buffer.from('Y!Q', 'base64')` is `<61>`.
fn bytes_from_b64_node(bytes: &[u8]) -> Vec<u8> {
  let value = |c: u8| match c {
    b'A'..=b'Z' => Some(c - b'A'),
    b'a'..=b'z' => Some(c - b'a' + 26),
    b'0'..=b'9' => Some(c - b'0' + 52),
    b'+' | b'-' => Some(62),
    b'/' | b'_' => Some(63),
    _ => None,
  };
  let mut out = Vec::with_capacity(bytes.len() / 4 * 3 + 2);
  let mut group = [0u8; 4];
  let mut filled = 0;
  for &c in bytes {
    if c == b'=' {
      break;
    }
    let Some(v) = value(c) else { continue };
    group[filled] = v;
    filled += 1;
    if filled == 4 {
      out.push(group[0] << 2 | group[1] >> 4);
      out.push(group[1] << 4 | group[2] >> 2);
      out.push(group[2] << 6 | group[3]);
      filled = 0;
    }
  }
  if filled >= 2 {
    out.push(group[0] << 2 | group[1] >> 4);
  }
  if filled == 3 {
    out.push(group[1] << 4 | group[2] >> 2);
  }
  out
}

#[cfg(feature = "crypto")]
pub fn bytes_from_b64<'a, T: Into<Cow<'a, [u8]>>>(base64_bytes: T) -> Result<Vec<u8>, String> {
  let bytes: Cow<'a, [u8]> = base64_bytes.into();

  //need to collect since memchr2_iter is borrowing bytes. This is fine since we're unlikely to contain url safe base64
  let url_safe_byte_positions: Vec<usize> = memchr::memchr2_iter(b'-', b'_', &bytes).collect();

  if url_safe_byte_positions.is_empty() {
    return base64_simd::forgiving_decode_to_vec(&bytes).map_err(|e| e.to_string());
  }

  //doesn't allocate for already owned data
  let mut bytes = bytes.into_owned();
  for pos in url_safe_byte_positions {
    bytes[pos] = match bytes[pos] {
      b'-' => b'+',
      b'_' => b'/',
      _ => unreachable!(),
    };
  }
  base64_simd::forgiving_decode_to_vec(&bytes).map_err(|e| e.to_string())
}

#[must_use]
pub fn bytes_to_b64_string(bytes: &[u8]) -> String {
  base64_simd::STANDARD.encode_to_string(bytes)
}

#[must_use]
pub fn bytes_to_b64_url_safe_string(bytes: &[u8]) -> String {
  base64_simd::URL_SAFE_NO_PAD.encode_to_string(bytes)
}

#[cfg(feature = "crypto")]
pub fn bytes_from_b64_url_safe(bytes: &[u8]) -> Result<Vec<u8>, String> {
  base64_simd::URL_SAFE_NO_PAD
    .decode_to_vec(bytes)
    .map_err(|e| e.to_string())
}

#[must_use]
pub fn bytes_to_b64(bytes: &[u8]) -> Vec<u8> {
  base64_simd::STANDARD.encode_type(bytes)
}

#[must_use]
pub fn bytes_to_hex_string(bytes: &[u8]) -> String {
  hex_simd::encode_to_string(bytes, AsciiCase::Lower)
}

pub fn bytes_to_utf8_string(bytes: &[u8], lossy: bool) -> Result<String, String> {
  if lossy {
    Ok(String::from_utf8_lossy(bytes).to_string())
  } else {
    String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string())
  }
}

#[derive(Clone, Copy)]
pub enum Endian {
  Little,
  Big,
}

pub fn bytes_to_utf16_string(bytes: &[u8], endian: Endian, lossy: bool) -> Result<String, String> {
  if !lossy && !bytes.len().is_multiple_of(2) {
    return Err("Input byte slice length must be even".to_string());
  }

  let data16: Vec<u16> = match endian {
    Endian::Little => bytes
      .as_chunks::<2>()
      .0
      .iter()
      .copied()
      .map(u16::from_le_bytes)
      .collect(),
    Endian::Big => bytes
      .as_chunks::<2>()
      .0
      .iter()
      .copied()
      .map(u16::from_be_bytes)
      .collect(),
  };

  let mut result = if lossy {
    String::from_utf16_lossy(&data16)
  } else {
    String::from_utf16(&data16).map_err(|e| e.to_string())?
  };

  // Odd trailing byte in lossy mode produces a replacement character
  if lossy && !bytes.len().is_multiple_of(2) {
    result.push('\u{FFFD}');
  }

  Ok(result)
}
