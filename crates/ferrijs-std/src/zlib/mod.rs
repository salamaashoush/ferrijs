// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use crate::utils::module::export_default;
use rquickjs::{
  Ctx, Result,
  function::Func,
  module::{Declarations, Exports, ModuleDef},
};

#[cfg(feature = "brotli")]
mod brotli;
mod codec;
#[cfg(feature = "zstd")]
mod zstd;

use std::io::Read;

use crate::utils::object::ObjectExt;
use rquickjs::{Exception, Value, prelude::Opt};

/// Reads the `maxOutputLength` option, which `node:zlib` uses to cap the output
/// of the convenience methods.
pub(crate) fn max_output_length(options: &Opt<Value<'_>>) -> Result<Option<usize>> {
  match options.0.as_ref() {
    Some(options) => options.get_optional::<_, usize>("maxOutputLength"),
    None => Ok(None),
  }
}

/// Drains `reader` into a buffer, rejecting output longer than `limit` bytes
/// with the same `RangeError` Node.js raises for `maxOutputLength`.
///
/// Reading stops one byte past the limit, so an over-long result is detected
/// without decompressing (or allocating) the rest of the payload.
pub(crate) fn read_to_end_limited<R: Read>(
  ctx: &Ctx<'_>,
  reader: R,
  limit: Option<usize>,
  capacity: usize,
) -> Result<Vec<u8>> {
  let Some(limit) = limit else {
    let mut dst = Vec::with_capacity(capacity);
    let mut reader = reader;
    reader.read_to_end(&mut dst)?;
    return Ok(dst);
  };

  let cutoff = limit.saturating_add(1);
  let mut dst = Vec::with_capacity(capacity.min(cutoff));
  reader.take(cutoff as u64).read_to_end(&mut dst)?;

  if dst.len() > limit {
    return Err(Exception::throw_range(
      ctx,
      &["Cannot create a Buffer larger than ", &limit.to_string(), " bytes"].concat(),
    ));
  }

  Ok(dst)
}

#[cfg(feature = "brotli")]
use self::brotli::{br_comp, br_comp_sync, br_decomp, br_decomp_sync};
use self::codec::{
  deflate, deflate_raw, deflate_raw_sync, deflate_sync, gunzip, gunzip_sync, gzip, gzip_sync, inflate, inflate_raw,
  inflate_raw_sync, inflate_sync,
};
#[cfg(feature = "zstd")]
use self::zstd::{zstd_comp, zstd_comp_sync, zstd_decomp, zstd_decomp_sync};

#[macro_export]
macro_rules! define_sync_function {
  ($fn_name:ident, $converter:expr, $command:expr) => {
    pub(crate) fn $fn_name<'js>(
      ctx: Ctx<'js>,
      value: ObjectBytes<'js>,
      options: Opt<Value<'js>>,
    ) -> Result<Value<'js>> {
      $converter(ctx.clone(), value, options, $command)
    }
  };
}

#[macro_export]
macro_rules! define_cb_function {
  ($fn_name:ident, $converter:expr, $command:expr) => {
    pub(crate) fn $fn_name<'js>(ctx: Ctx<'js>, value: ObjectBytes<'js>, args: Rest<Value<'js>>) -> Result<()> {
      let mut args_iter = args.0.into_iter().rev();
      let cb: Function<'_> = args_iter
        .next()
        .and_then(|v| v.into_function())
        .or_throw_msg(&ctx, "Callback parameter is not a function")?;
      let options = match args_iter.next() {
        Some(v) => Opt(Some(v)),
        None => Opt(None),
      };

      ctx.clone().spawn_exit(async move {
        match $converter(ctx.clone(), value, options, $command) {
          Ok(obj) => {
            () = cb.call((Null.into_js(&ctx), obj))?;
            Ok::<_, Error>(())
          },
          Err(err) => {
            // `Error::Exception` is only a marker; the thrown value
            // (and therefore the real message) lives in ctx.catch().
            let err = if matches!(err, Error::Exception) {
              ctx.catch()
            } else {
              Exception::from_message(ctx.clone(), &err.to_string())?.into_value()
            };
            () = cb.call((err,))?;
            Ok(())
          },
        }
      })?;
      Ok(())
    }
  };
}
pub struct ZlibModule;

impl ModuleDef for ZlibModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare("deflate")?;
    declare.declare("deflateSync")?;

    declare.declare("deflateRaw")?;
    declare.declare("deflateRawSync")?;

    declare.declare("gzip")?;
    declare.declare("gzipSync")?;

    declare.declare("inflate")?;
    declare.declare("inflateSync")?;

    declare.declare("inflateRaw")?;
    declare.declare("inflateRawSync")?;

    declare.declare("gunzip")?;
    declare.declare("gunzipSync")?;

    #[cfg(feature = "brotli")]
    declare.declare("brotliCompress")?;
    #[cfg(feature = "brotli")]
    declare.declare("brotliCompressSync")?;

    #[cfg(feature = "brotli")]
    declare.declare("brotliDecompress")?;
    #[cfg(feature = "brotli")]
    declare.declare("brotliDecompressSync")?;

    #[cfg(feature = "zstd")]
    declare.declare("zstdCompress")?;
    #[cfg(feature = "zstd")]
    declare.declare("zstdCompressSync")?;

    #[cfg(feature = "zstd")]
    declare.declare("zstdDecompress")?;
    #[cfg(feature = "zstd")]
    declare.declare("zstdDecompressSync")?;

    declare.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export_default(ctx, exports, |default| {
      default.set("deflate", Func::from(deflate))?;
      default.set("deflateSync", Func::from(deflate_sync))?;

      default.set("deflateRaw", Func::from(deflate_raw))?;
      default.set("deflateRawSync", Func::from(deflate_raw_sync))?;

      default.set("gzip", Func::from(gzip))?;
      default.set("gzipSync", Func::from(gzip_sync))?;

      default.set("inflate", Func::from(inflate))?;
      default.set("inflateSync", Func::from(inflate_sync))?;

      default.set("inflateRaw", Func::from(inflate_raw))?;
      default.set("inflateRawSync", Func::from(inflate_raw_sync))?;

      default.set("gunzip", Func::from(gunzip))?;
      default.set("gunzipSync", Func::from(gunzip_sync))?;

      #[cfg(feature = "brotli")]
      default.set("brotliCompress", Func::from(br_comp))?;
      #[cfg(feature = "brotli")]
      default.set("brotliCompressSync", Func::from(br_comp_sync))?;

      #[cfg(feature = "brotli")]
      default.set("brotliDecompress", Func::from(br_decomp))?;
      #[cfg(feature = "brotli")]
      default.set("brotliDecompressSync", Func::from(br_decomp_sync))?;

      #[cfg(feature = "zstd")]
      default.set("zstdCompress", Func::from(zstd_comp))?;
      #[cfg(feature = "zstd")]
      default.set("zstdCompressSync", Func::from(zstd_comp_sync))?;

      #[cfg(feature = "zstd")]
      default.set("zstdDecompress", Func::from(zstd_decomp))?;
      #[cfg(feature = "zstd")]
      default.set("zstdDecompressSync", Func::from(zstd_decomp_sync))?;

      Ok(())
    })
  }
}
