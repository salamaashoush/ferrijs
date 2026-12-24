//! WHATWG `CompressionStream` / `DecompressionStream`.
//!
//! Both are "generic transform streams": not `TransformStream`
//! subclasses, but objects exposing the `readable` / `writable` pair of
//! one. This builds a real `TransformStream` (the class in
//! [`crate::stream_web`]) whose `transform` and `flush` are
//! native functions, so backpressure, cancellation and `pipeThrough`
//! all come from the spec-exact stream machinery rather than being
//! reimplemented here.
//!
//! The formats are the spec's: `brotli`, `deflate` (in zlib's wrapper),
//! `deflate-raw` and `gzip`. zstd is not one of them.

use std::cell::RefCell;
use std::io::Write as _;

use rquickjs::{Class, Coerced, Ctx, TypedArray, Value, class::Trace};

use crate::stream_web::{Outlet, Transformer, show, transform_stream};

#[cfg(feature = "brotli")]
const CHUNK: usize = 4096;
/// What Node compresses a stream with, rather than the best there is.
#[cfg(feature = "brotli")]
const BROTLI_QUALITY: u32 = 11;
#[cfg(feature = "brotli")]
const BROTLI_WINDOW: u32 = 22;

/// The streaming coder behind one `CompressionStream` /
/// `DecompressionStream`. Each variant writes into a `Vec<u8>` that is
/// drained after every chunk, so nothing accumulates beyond one
/// transform step.
enum Coder {
  GzipEncode(flate2::write::GzEncoder<Vec<u8>>),
  DeflateEncode(flate2::write::ZlibEncoder<Vec<u8>>),
  DeflateRawEncode(flate2::write::DeflateEncoder<Vec<u8>>),
  GzipDecode(flate2::write::GzDecoder<Vec<u8>>),
  DeflateDecode(flate2::write::ZlibDecoder<Vec<u8>>),
  DeflateRawDecode(flate2::write::DeflateDecoder<Vec<u8>>),
  #[cfg(feature = "brotli")]
  BrotliEncode(Box<brotli::CompressorWriter<Vec<u8>>>),
  #[cfg(feature = "brotli")]
  BrotliDecode(Box<brotli::DecompressorWriter<Vec<u8>>>),
}

impl Coder {
  fn new(format: &str, decompress: bool) -> Option<Self> {
    let level = flate2::Compression::default();
    Some(match (format, decompress) {
      ("gzip", false) => Self::GzipEncode(flate2::write::GzEncoder::new(Vec::new(), level)),
      ("deflate", false) => Self::DeflateEncode(flate2::write::ZlibEncoder::new(Vec::new(), level)),
      ("deflate-raw", false) => Self::DeflateRawEncode(flate2::write::DeflateEncoder::new(Vec::new(), level)),
      ("gzip", true) => Self::GzipDecode(flate2::write::GzDecoder::new(Vec::new())),
      ("deflate", true) => Self::DeflateDecode(flate2::write::ZlibDecoder::new(Vec::new())),
      ("deflate-raw", true) => Self::DeflateRawDecode(flate2::write::DeflateDecoder::new(Vec::new())),
      #[cfg(feature = "brotli")]
      ("brotli", false) => {
        let coder = brotli::CompressorWriter::new(Vec::new(), CHUNK, BROTLI_QUALITY, BROTLI_WINDOW);
        Self::BrotliEncode(Box::new(coder))
      },
      #[cfg(feature = "brotli")]
      ("brotli", true) => Self::BrotliDecode(Box::new(brotli::DecompressorWriter::new(Vec::new(), CHUNK))),
      _ => return None,
    })
  }

  /// Feed input, and return whatever output became available with what went
  /// wrong after it. No output is normal: a coder may buffer until it has a full
  /// block.
  fn push(&mut self, data: &[u8]) -> (Vec<u8>, Option<std::io::Error>) {
    macro_rules! push {
      ($coder:ident) => {{
        let failed = $coder.write_all(data).err();
        (std::mem::take($coder.get_mut()), failed)
      }};
    }
    // A decoder holds on to what it has until it is asked for it.
    macro_rules! pull {
      ($coder:ident) => {{
        let failed = $coder.write_all(data).err();
        let failed = $coder.flush().err().map_or(failed, Some);
        (std::mem::take($coder.get_mut()), failed)
      }};
    }
    match self {
      Self::GzipEncode(c) => push!(c),
      Self::DeflateEncode(c) => push!(c),
      Self::DeflateRawEncode(c) => push!(c),
      Self::GzipDecode(c) => pull!(c),
      Self::DeflateDecode(c) => pull!(c),
      Self::DeflateRawDecode(c) => pull!(c),
      #[cfg(feature = "brotli")]
      Self::BrotliEncode(c) => push!(c),
      #[cfg(feature = "brotli")]
      Self::BrotliDecode(c) => pull!(c),
    }
  }

  /// End the stream and return the trailing output (gzip's CRC/length
  /// trailer, the deflate final block, …).
  fn finish(self) -> std::io::Result<Vec<u8>> {
    match self {
      Self::GzipEncode(c) => c.finish(),
      Self::DeflateEncode(c) => c.finish(),
      Self::DeflateRawEncode(c) => c.finish(),
      Self::GzipDecode(c) => c.finish(),
      Self::DeflateDecode(c) => c.finish(),
      Self::DeflateRawDecode(c) => c.finish(),
      #[cfg(feature = "brotli")]
      Self::BrotliEncode(c) => c.finish(),
      #[cfg(feature = "brotli")]
      Self::BrotliDecode(mut c) => {
        c.close()?;
        Ok(std::mem::take(c.get_mut()))
      },
    }
  }
}

/// Bytes of a `BufferSource` chunk. Per spec anything else is a
/// `TypeError` — a string is NOT encoded implicitly, because the caller
/// would silently get UTF-8 where they may have meant something else.
fn buffer_source_bytes<'js>(ctx: &Ctx<'js>, chunk: &Value<'js>) -> rquickjs::Result<Vec<u8>> {
  // The shared extractor, with this call site's spec wording on failure.
  crate::node::bytes::buffer_source_bytes(ctx, chunk).map_err(|_| {
    rquickjs::Exception::throw_type(
      ctx,
      "Failed to execute 'write': chunk could not be converted to a BufferSource",
    )
  })
}

/// Give `bytes` to the readable side, skipping an empty step (the spec enqueues
/// only when the coder actually produced output).
fn enqueue<'js>(ctx: &Ctx<'js>, out: &Outlet<'js>, bytes: Vec<u8>) -> rquickjs::Result<()> {
  if bytes.is_empty() {
    return Ok(());
  }
  out.chunk(&TypedArray::new(ctx.clone(), bytes)?.into_value())
}

fn io_error(ctx: &Ctx<'_>, what: &str, e: &std::io::Error) -> rquickjs::Error {
  rquickjs::Exception::throw_type(ctx, &format!("{what}: {e}"))
}

/// `Some` until `flush` consumes it; `None` after, so a late write
/// cannot resurrect a finished coder.
struct Coding(RefCell<Option<Coder>>);

impl Transformer for Coding {
  fn transform<'js>(&self, ctx: &Ctx<'js>, chunk: Value<'js>, out: &Outlet<'js>) -> rquickjs::Result<()> {
    let bytes = buffer_source_bytes(ctx, &chunk)?;
    let (coded, failed) = match self.0.borrow_mut().as_mut() {
      Some(coder) => coder.push(&bytes),
      None => return Err(rquickjs::Exception::throw_type(ctx, "the stream is already closed")),
    };
    enqueue(ctx, out, coded)?;
    match failed {
      Some(e) => Err(io_error(ctx, "compression failed", &e)),
      None => Ok(()),
    }
  }

  fn flush<'js>(&self, ctx: &Ctx<'js>, out: &Outlet<'js>) -> rquickjs::Result<()> {
    let Some(coder) = self.0.take() else {
      return Ok(());
    };
    let rest = coder
      .finish()
      .map_err(|e| io_error(ctx, "compression failed at end of stream", &e))?;
    enqueue(ctx, out, rest)
  }
}

/// The `readable` / `writable` pair every generic transform stream
/// exposes. Both classes below are this plus a constructor.
#[derive(Trace)]
struct Duplex<'js> {
  readable: Value<'js>,
  writable: Value<'js>,
}

impl<'js> Duplex<'js> {
  fn new(ctx: &Ctx<'js>, format: &str, decompress: bool) -> rquickjs::Result<Self> {
    let what = if decompress {
      "DecompressionStream"
    } else {
      "CompressionStream"
    };
    let Some(coder) = Coder::new(format, decompress) else {
      return Err(crate::node::coded(
        ctx,
        "TypeError",
        "ERR_INVALID_ARG_VALUE",
        &format!(
          "Failed to construct '{what}': '{format}' is not a valid enum value of type CompressionFormat \
           (expected 'brotli', 'deflate', 'deflate-raw' or 'gzip')"
        ),
      ));
    };
    let (readable, writable) = transform_stream(ctx, Coding(RefCell::new(Some(coder))))?;
    Ok(Self { readable, writable })
  }
}

/// WHATWG `CompressionStream`.
#[derive(Trace)]
#[rquickjs::class(rename = "CompressionStream")]
pub struct CompressionStreamJs<'js> {
  inner: Duplex<'js>,
}

/// WHATWG `DecompressionStream`.
#[derive(Trace)]
#[rquickjs::class(rename = "DecompressionStream")]
pub struct DecompressionStreamJs<'js> {
  inner: Duplex<'js>,
}

#[allow(unsafe_code)]
unsafe impl<'js> rquickjs::JsLifetime<'js> for CompressionStreamJs<'js> {
  type Changed<'to> = CompressionStreamJs<'to>;
}
#[allow(unsafe_code)]
unsafe impl<'js> rquickjs::JsLifetime<'js> for DecompressionStreamJs<'js> {
  type Changed<'to> = DecompressionStreamJs<'to>;
}

#[rquickjs::methods]
impl<'js> CompressionStreamJs<'js> {
  /// Spec: every platform object carries `Symbol.toStringTag`, so
  /// `Object.prototype.toString.call(x)` reads `[object CompressionStream]`.
  #[qjs(prop, rename = rquickjs::atom::PredefinedAtom::SymbolToStringTag, configurable)]
  #[must_use]
  pub fn to_string_tag() -> &'static str {
    "CompressionStream"
  }

  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'js>, format: Coerced<String>) -> rquickjs::Result<Self> {
    Ok(Self {
      inner: Duplex::new(&ctx, &format.0, false)?,
    })
  }

  #[qjs(get, rename = "readable")]
  #[must_use]
  pub fn readable(&self) -> Value<'js> {
    self.inner.readable.clone()
  }

  #[qjs(get, rename = "writable")]
  #[must_use]
  pub fn writable(&self) -> Value<'js> {
    self.inner.writable.clone()
  }
}

#[rquickjs::methods]
impl<'js> DecompressionStreamJs<'js> {
  /// Spec: every platform object carries `Symbol.toStringTag`, so
  /// `Object.prototype.toString.call(x)` reads `[object DecompressionStream]`.
  #[qjs(prop, rename = rquickjs::atom::PredefinedAtom::SymbolToStringTag, configurable)]
  #[must_use]
  pub fn to_string_tag() -> &'static str {
    "DecompressionStream"
  }

  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'js>, format: Coerced<String>) -> rquickjs::Result<Self> {
    Ok(Self {
      inner: Duplex::new(&ctx, &format.0, true)?,
    })
  }

  #[qjs(get, rename = "readable")]
  #[must_use]
  pub fn readable(&self) -> Value<'js> {
    self.inner.readable.clone()
  }

  #[qjs(get, rename = "writable")]
  #[must_use]
  pub fn writable(&self) -> Value<'js> {
    self.inner.writable.clone()
  }
}

pub fn install(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  let globals = ctx.globals();
  Class::<CompressionStreamJs<'_>>::define(&globals)?;
  Class::<DecompressionStreamJs<'_>>::define(&globals)?;
  show::wrapper::<CompressionStreamJs<'_>>(ctx, |call| {
    show::members(&call, "CompressionStream", &["readable", "writable"])
  })?;
  show::wrapper::<DecompressionStreamJs<'_>>(ctx, |call| {
    show::members(&call, "DecompressionStream", &["readable", "writable"])
  })?;
  Ok(())
}
