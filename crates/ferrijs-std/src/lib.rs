//! Node's modules and the web platform's globals, for the ferrijs runtime.
//!
//! Streams, events, `AbortController`, `Buffer`, the text codecs, `crypto`, `fs`, `os`, `url`,
//! and compression began as [awslabs/llrt](https://github.com/awslabs/llrt) (Apache-2.0; see
//! `NOTICE`) and are maintained here since. Host-specific behaviour belongs in the embedding
//! runtime.

// What binding a JavaScript engine to specified APIs asks for. rquickjs hands `Ctx`, `Opt`,
// `This`, and values over by value; a method that promises something is `async` whether or
// not it waits, returns `Result` whether or not it fails, and needs `&self` to be called on an
// instance; fallible functions throw the exception their specification names; JS numbers are
// narrowed after they were range-checked. A specified algorithm reads best as one function in
// the specification's order, its cases listed one by one, its names those of the text.
#![allow(
  clippy::cast_possible_truncation,
  clippy::cast_possible_wrap,
  clippy::cast_precision_loss,
  clippy::cast_sign_loss,
  clippy::items_after_statements,
  clippy::match_same_arms,
  clippy::match_wildcard_for_single_variants,
  clippy::missing_errors_doc,
  clippy::missing_panics_doc,
  clippy::needless_pass_by_value,
  clippy::similar_names,
  clippy::struct_field_names,
  clippy::too_many_lines,
  clippy::unnecessary_wraps,
  clippy::unused_async,
  clippy::unused_async_trait_impl,
  clippy::unused_self
)]
// `#[rquickjs::class]` names the class without its lifetime.
#![allow(elided_lifetimes_in_paths)]
// Bytes cross into and out of memory QuickJS owns; each block says why it may.
#![allow(unsafe_code)]

pub mod abort;
pub mod background;
pub mod buffer;
mod call_site;
pub mod context;
#[cfg(feature = "crypto")]
mod crypto;
#[cfg(feature = "crypto")]
mod encoding;
pub mod ending;
pub mod events;
pub mod exceptions;
pub mod fs;
pub mod identity;
pub mod json;
/// Globals installed on first touch, for the standard library's own
/// groups and for a host's.
pub mod lazy;
#[doc(hidden)]
pub mod lowered;
pub mod modules;
mod navigator;
/// The Node modules, and what they share.
pub mod node;
mod os;
mod perf_hooks;
pub mod permissions;
pub mod stream_web;
mod string_decoder;
mod text;
mod tty;
pub mod uncaught;
pub mod url;
pub mod utils;
/// Web-platform globals that need no module of their own.
pub mod web;
mod zlib;

#[cfg(test)]
mod test;

use rquickjs::{Ctx, Result};

/// Install every web-standard global on `ctx`: `DOMException`, `Event` /
/// `EventTarget`, `AbortController` / `AbortSignal`, the full Streams
/// surface, `Buffer` / `Blob` / `File`, `crypto`, the text codecs,
/// `URL` / `URLSearchParams`, `atob` / `btoa`, `structuredClone`,
/// `performance`, `FormData`, the compression streams and `navigator`.
///
/// One entry point, so a host cannot install half the crate. What is
/// deliberately NOT here: the timers (they carry host state, see
/// [`web::timers`]), `process` (its `env` and `cwd` are the host's to
/// supply, see [`node::process`]), the Node modules (served through
/// [`modules::modules`] by the host's loader) and an `fs` global (Node
/// has none; [`fs::init`] is the opt-in).
pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  exceptions::init(ctx)?;
  call_site::install(ctx)?;
  json::init(ctx)?;
  text::case::init(ctx)?;
  events::init(ctx)?;
  events::init_custom(ctx)?;
  abort::init(ctx)?;
  stream_web::init(ctx)?;
  buffer::init(ctx)?;
  #[cfg(feature = "crypto")]
  crypto::init(ctx)?;
  text::init(ctx)?;
  url::init(ctx)?;
  web::init(ctx)?;
  navigator::init(ctx)?;
  for group in LAZY_GROUPS {
    lazy::hide(ctx, group.names)?;
  }
  Ok(())
}

/// One group of globals [`init_lazy`] defers: the names it defines and
/// the install that defines them.
pub struct LazyGroup {
  pub names: &'static [&'static str],
  pub install: fn(&Ctx<'_>) -> Result<()>,
}

/// The groups [`init_lazy`] leaves behind accessors, with the globals
/// each one defines. Every name a group's install puts on `globalThis`
/// is listed, or a script could read it before the install that makes
/// it; a test pins each list against what the install actually defines.
pub const LAZY_GROUPS: &[LazyGroup] = &[
  LazyGroup {
    names: &["DOMException", "QuotaExceededError"],
    install: exceptions::init_dom_exception,
  },
  LazyGroup {
    names: &[
      "ByteLengthQueuingStrategy",
      "CountQueuingStrategy",
      "ReadableByteStreamController",
      "ReadableStream",
      "ReadableStreamBYOBReader",
      "ReadableStreamBYOBRequest",
      "ReadableStreamDefaultController",
      "ReadableStreamDefaultReader",
      "WritableStream",
      "WritableStreamDefaultController",
      "WritableStreamDefaultWriter",
      "TransformStream",
      "TransformStreamDefaultController",
    ],
    install: stream_web::init,
  },
  LazyGroup {
    names: &["CustomEvent"],
    install: events::init_custom,
  },
  LazyGroup {
    names: &["Buffer", "Blob", "File"],
    install: buffer::init,
  },
  #[cfg(feature = "crypto")]
  LazyGroup {
    names: &["Crypto", "SubtleCrypto", "CryptoKey", "crypto"],
    install: crypto::init,
  },
  LazyGroup {
    names: &["TextEncoder", "TextDecoder", "TextEncoderStream", "TextDecoderStream"],
    install: text::init,
  },
  LazyGroup {
    names: &["URLSearchParams", "URL"],
    install: url::init,
  },
  LazyGroup {
    names: &[
      "PerformanceEntry",
      "PerformanceMark",
      "PerformanceMeasure",
      "PerformanceObserver",
      "PerformanceObserverEntryList",
      "Performance",
      "performance",
    ],
    install: web::performance::init,
  },
  LazyGroup {
    names: &["FormData"],
    install: web::init_form_data,
  },
  LazyGroup {
    names: &["CompressionStream", "DecompressionStream"],
    install: web::compression::install,
  },
  LazyGroup {
    names: web::messaging::NAMES,
    install: web::messaging::install,
  },
  #[cfg(feature = "urlpattern")]
  LazyGroup {
    names: &["URLPattern"],
    install: web::url_pattern::install,
  },
];

/// [`init`], with the heavier globals behind [`lazy`] accessors:
/// `DOMException`, the streams, `Buffer` / `Blob` / `File`, `crypto`, the text codecs, `URL`,
/// `performance`, `FormData` and the compression streams install on
/// first read. `Error.isError`, the events, abort, `atob` / `btoa`,
/// `structuredClone` and `navigator` install now, since every other group
/// leans on them or they cost next to nothing.
///
/// A realm built this way ends up with the same globals as [`init`]
/// gives it once each has been read; a test holds the two to that.
///
/// # Errors
///
/// Propagates the installs and the accessor definitions.
pub fn init_lazy(ctx: &Ctx<'_>) -> Result<()> {
  exceptions::init_base(ctx)?;
  call_site::install(ctx)?;
  json::init(ctx)?;
  text::case::init(ctx)?;
  events::init(ctx)?;
  abort::init(ctx)?;
  web::init_base(ctx)?;
  navigator::init(ctx)?;
  // Every primordial a lazy group makes, reserved while nothing can be
  // holding a userdata borrow: see `utils::primordials::Reserved`.
  exceptions::reserve_primordials(ctx);
  stream_web::reserve_primordials(ctx)?;
  buffer::reserve_primordials(ctx);
  for group in LAZY_GROUPS {
    lazy::define_platform(ctx, group.names, group.install)?;
  }
  Ok(())
}
