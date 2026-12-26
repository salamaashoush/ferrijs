//! Web-platform globals: `atob` / `btoa`,
//! `structuredClone`, `performance`, `FormData`, the compression streams
//! and the timers.
//!
//! The timers are not installed by [`init`]: they carry host state across
//! a scheduled callback, so the host installs them with its own
//! [`CallbackPolicy`](crate::web::timers::CallbackPolicy).

pub mod blob_bytes;
pub(crate) mod clone;
mod common;
pub mod compression;
pub mod form_data;
pub mod js_iterator;
pub mod messaging;
mod near;
pub mod performance;
pub mod performance_observer;
pub(crate) mod post;
pub mod shared;
pub mod timers;
#[cfg(feature = "urlpattern")]
pub mod url_pattern;
pub mod websocket;
pub(crate) mod wire;

use base64::Engine as _;
use base64::engine::GeneralPurpose;
use base64::engine::general_purpose::GeneralPurposeConfig;
use rquickjs::Ctx;
use rquickjs::function::Func;
use rquickjs::object::Property;

use crate::exceptions::DOMException;

/// Install `atob`, `btoa`, `structuredClone`, `reportError`, `performance`,
/// `FormData`, `CompressionStream` / `DecompressionStream`, `MessageChannel`
/// with the message and error events, and `URLPattern`.
///
/// # Errors
///
/// Propagates the global writes.
pub fn init(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  init_base(ctx)?;
  performance::init(ctx)?;
  init_form_data(ctx)?;
  compression::install(ctx)?;
  messaging::install(ctx)?;
  #[cfg(feature = "urlpattern")]
  url_pattern::install(ctx)?;
  Ok(())
}

/// `atob`, `btoa`, `structuredClone` and `reportError`: the part of [`init`]
/// that is four functions, which a lazy realm installs eagerly.
///
/// # Errors
///
/// Propagates the global writes.
pub fn init_base(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  let globals = ctx.globals();

  // btoa/atob over a Latin1 "binary string", per the WHATWG contract.
  // Writable and configurable but not enumerable: the attributes the
  // engine's own pair carried when this replaced them in place, kept now
  // that the realm is built without the engine's.
  globals.prop(
    "btoa",
    Property::from(Func::from(|ctx: Ctx<'_>, s: String| -> rquickjs::Result<String> {
      let mut bytes = Vec::with_capacity(s.len());
      for ch in s.chars() {
        let c = ch as u32;
        if c > 0xFF {
          let message = "string contains characters outside the Latin1 range";
          return Err(DOMException::invalid_character_error(&ctx, message));
        }
        bytes.push(c as u8);
      }
      Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
    }))
    .writable()
    .enumerable()
    .configurable(),
  )?;
  globals.prop(
    "atob",
    Property::from(Func::from(|ctx: Ctx<'_>, s: String| -> rquickjs::Result<String> {
      let bytes = forgiving_base64_decode(&s).map_err(|m| DOMException::invalid_character_error(&ctx, m))?;
      Ok(bytes.into_iter().map(|b| b as char).collect())
    }))
    .writable()
    .enumerable()
    .configurable(),
  )?;

  globals.set("structuredClone", Func::from(clone::structured_clone))?;
  globals.set("reportError", Func::from(messaging::report_error))?;
  shared::install_atomics(ctx)?;
  Ok(())
}

/// The `FormData` constructor.
///
/// # Errors
///
/// Propagates the global write.
pub fn init_form_data(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  rquickjs::Class::<form_data::FormDataJs>::define(&ctx.globals())
}

/// WHATWG "forgiving-base64 decode"
/// (<https://infra.spec.whatwg.org/#forgiving-base64-decode>): strip
/// ALL ASCII whitespace (not just the ends), reject a length ≡ 1 mod 4,
/// tolerate missing/partial `=` padding, and discard non-zero trailing
/// bits. `base64::STANDARD` does none of this (canonical padding only,
/// no whitespace), so a spec-conformant `atob` needs the explicit
/// algorithm here.
fn forgiving_base64_decode(input: &str) -> Result<Vec<u8>, &'static str> {
  let mut s: String = input
    .chars()
    .filter(|c| !matches!(c, '\t' | '\n' | '\u{0C}' | '\r' | ' '))
    .collect();
  // At most two trailing '=' are stripped; any remaining '=' (or one
  // that leaves length ≡ 1 mod 4) is invalid.
  if s.ends_with('=') {
    s.pop();
    if s.ends_with('=') {
      s.pop();
    }
  }
  if s.len() % 4 == 1 || s.contains('=') {
    return Err("invalid base64 length");
  }
  if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/') {
    return Err("invalid base64 character");
  }
  // No-pad alphabet, padding indifferent (we stripped it), trailing
  // bits discarded — exactly the forgiving contract.
  let engine = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
      .with_encode_padding(false)
      .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
      .with_decode_allow_trailing_bits(true),
  );
  engine.decode(s.as_bytes()).map_err(|_| "invalid base64")
}
