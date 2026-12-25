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

use rquickjs::{Class, Coerced, Ctx, TypedArray, Value, class::Trace};

use crate::node::util::types::{Class as Kind, class_of};
use crate::stream_web::{Outlet, Transformer, show, transform_stream};
use crate::zlib::engine::{Engine, Mode, Setup};

/// As much as is made at once.
const CHUNK: usize = 16 * 1024;

fn engine_for(format: &str, decompress: bool) -> Option<Engine> {
  let mode = match (format, decompress) {
    ("gzip", false) => Mode::Gzip,
    ("gzip", true) => Mode::Gunzip,
    ("deflate", false) => Mode::Deflate,
    ("deflate", true) => Mode::Inflate,
    ("deflate-raw", false) => Mode::DeflateRaw,
    ("deflate-raw", true) => Mode::InflateRaw,
    #[cfg(feature = "brotli")]
    ("brotli", false) => Mode::BrotliEncode,
    #[cfg(feature = "brotli")]
    ("brotli", true) => Mode::BrotliDecode,
    _ => return None,
  };
  let setup = Setup {
    strict: true,
    ..Setup::new(mode)
  };
  Engine::new(setup).ok()
}

/// What some input comes to, and what went wrong after that. No output is normal: a
/// compressor may wait until it has a full block.
fn push(engine: &mut Engine, input: &[u8], flush: i32) -> (Vec<u8>, Option<String>) {
  let (mut out, mut taken, mut given) = (Vec::new(), 0, 0);
  loop {
    out.resize(given + CHUNK, 0);
    match engine.run(&input[taken..], &mut out[given..], flush) {
      Ok(moved) => {
        taken += moved.taken;
        given += moved.given;
        if moved.given < CHUNK {
          out.truncate(given);
          let junk = (taken < input.len()).then(|| "there is more after the end of the compressed data".to_owned());
          return (out, junk);
        }
      },
      Err(fault) => {
        out.truncate(given);
        return (out, Some(fault.message));
      },
    }
  }
}

/// Bytes of a `BufferSource` chunk. Per spec anything else is a
/// `TypeError` — a string is NOT encoded implicitly, because the caller
/// would silently get UTF-8 where they may have meant something else.
fn buffer_source_bytes<'js>(ctx: &Ctx<'js>, chunk: &Value<'js>) -> rquickjs::Result<Vec<u8>> {
  if chunk.is_null() {
    let message = "May not write null values to stream";
    return Err(crate::node::coded(ctx, "TypeError", "ERR_STREAM_NULL_VALUES", message));
  }
  let is_shared = |value: &Value<'js>| class_of(ctx, value.as_raw()) == Kind::SharedArrayBuffer;
  let refuse = || {
    let expected = "an instance of ArrayBuffer, Buffer, TypedArray, or DataView";
    crate::node::check::invalid_type(ctx, "chunk", expected, chunk)
  };
  let kind = class_of(ctx, chunk.as_raw());
  let is_view = kind == Kind::DataView || kind.view().is_some();
  if kind != Kind::ArrayBuffer && !is_view {
    return Err(refuse());
  }
  // Another thread could change it while it is read.
  if let Some(view) = chunk.as_object().filter(|_| is_view)
    && is_shared(&view.get("buffer")?)
  {
    return Err(refuse());
  }
  crate::node::bytes::buffer_source_bytes(ctx, chunk)
}

/// Give `bytes` to the readable side, skipping an empty step (the spec enqueues
/// only when the coder actually produced output).
fn enqueue<'js>(ctx: &Ctx<'js>, out: &Outlet<'js>, bytes: Vec<u8>) -> rquickjs::Result<()> {
  if bytes.is_empty() {
    return Ok(());
  }
  out.chunk(&TypedArray::new(ctx.clone(), bytes)?.into_value())
}

fn failure(ctx: &Ctx<'_>, what: &str, why: &str) -> rquickjs::Error {
  rquickjs::Exception::throw_type(ctx, &format!("{what}: {why}"))
}

/// `Some` until `flush` consumes it; `None` after, so a late write
/// cannot resurrect a finished coder.
struct Coding {
  engine: RefCell<Option<Engine>>,
  /// The numbers for nothing and for the end.
  flushes: [i32; 2],
}

impl Transformer for Coding {
  fn transform<'js>(&self, ctx: &Ctx<'js>, chunk: Value<'js>, out: &Outlet<'js>) -> rquickjs::Result<()> {
    let bytes = buffer_source_bytes(ctx, &chunk)?;
    let (coded, failed) = match self.engine.borrow_mut().as_mut() {
      Some(engine) => push(engine, &bytes, self.flushes[0]),
      None => return Err(rquickjs::Exception::throw_type(ctx, "the stream is already closed")),
    };
    enqueue(ctx, out, coded)?;
    match failed {
      Some(why) => Err(failure(ctx, "compression failed", &why)),
      None => Ok(()),
    }
  }

  fn flush<'js>(&self, ctx: &Ctx<'js>, out: &Outlet<'js>) -> rquickjs::Result<()> {
    let Some(mut engine) = self.engine.take() else {
      return Ok(());
    };
    let (rest, failed) = push(&mut engine, &[], self.flushes[1]);
    if let Some(why) = failed {
      return Err(failure(ctx, "compression failed at end of stream", &why));
    }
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
    let Some(engine) = engine_for(format, decompress) else {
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
    let [none, end, _] = engine.family().flushes();
    let coding = Coding {
      engine: RefCell::new(Some(engine)),
      flushes: [none, end],
    };
    let (readable, writable) = transform_stream(ctx, coding)?;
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
