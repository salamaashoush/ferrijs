//! `node:stream` and `node:stream/promises`, over `node::streams`.
//!
//! They are made the first time the realm asks for a stream, so a realm that
//! never imports one pays nothing. Every specifier and `require` in a realm
//! gets the same instance, so `require('stream').Readable === (await
//! import('node:stream')).Readable`.

use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

/// The members `node:stream` exports by name, besides `default`.
const STREAM_EXPORTS: &[&str] = &[
  "Readable",
  "Writable",
  "Duplex",
  "Transform",
  "PassThrough",
  "duplexPair",
  "Stream",
  "pipeline",
  "finished",
  "addAbortSignal",
  "compose",
  "destroy",
  "isDestroyed",
  "isDisturbed",
  "isErrored",
  "isReadable",
  "isWritable",
  "setDefaultHighWaterMark",
  "getDefaultHighWaterMark",
  "promises",
  "_isArrayBufferView",
  "_isUint8Array",
  "_uint8ArrayToBuffer",
];

const PROMISES_EXPORTS: &[&str] = &["pipeline", "finished"];

/// A realm's instance: the `stream` and `stream/promises` exports.
#[derive(JsLifetime)]
struct Instance<'js> {
  stream: Object<'js>,
  promises: Object<'js>,
}

fn instance<'js>(ctx: &Ctx<'js>) -> Result<(Object<'js>, Object<'js>)> {
  if let Some(instance) = ctx.userdata::<Instance<'js>>() {
    return Ok((instance.stream.clone(), instance.promises.clone()));
  }
  let stream = super::streams::build(ctx)?;
  let promises: Object<'js> = stream.get("promises")?;
  let _ = ctx.store_userdata(Instance {
    stream: stream.clone(),
    promises: promises.clone(),
  });
  #[cfg(feature = "crypto")]
  super::crypto::streams_are_made(ctx)?;
  Ok((stream, promises))
}

/// Whether the realm has it already.
#[cfg(feature = "crypto")]
pub(super) fn is_loaded(ctx: &Ctx<'_>) -> bool {
  ctx.userdata::<Instance<'_>>().is_some()
}

/// `require('stream')`: the `Stream` constructor, as in Node.
pub(crate) fn stream_namespace<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  Ok(instance(ctx)?.0)
}

/// `require('stream/promises')`.
pub(crate) fn promises_namespace<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  Ok(instance(ctx)?.1)
}

fn export_members<'js>(exports: &Exports<'js>, from: &Object<'js>, names: &[&str]) -> Result<()> {
  exports.export("default", from.clone())?;
  for name in names {
    exports.export(*name, from.get::<_, Value<'js>>(*name)?)?;
  }
  Ok(())
}

pub struct StreamModule;

impl ModuleDef for StreamModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare("default")?;
    for name in STREAM_EXPORTS {
      declare.declare(*name)?;
    }
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export_members(exports, &stream_namespace(ctx)?, STREAM_EXPORTS)
  }
}

pub struct StreamPromisesModule;

impl ModuleDef for StreamPromisesModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare("default")?;
    for name in PROMISES_EXPORTS {
      declare.declare(*name)?;
    }
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export_members(exports, &promises_namespace(ctx)?, PROMISES_EXPORTS)
  }
}
