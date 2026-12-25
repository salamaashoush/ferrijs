// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
//! Bytes as text in Rust. What a script encodes goes through `buffer::coding`.

use std::borrow::Cow;

use hex_simd::AsciiCase;

/// Unlike a `Buffer`, this refuses what is no base64.
///
/// # Errors
///
/// When it is none.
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

#[must_use]
pub fn bytes_to_hex_string(bytes: &[u8]) -> String {
  hex_simd::encode_to_string(bytes, AsciiCase::Lower)
}
