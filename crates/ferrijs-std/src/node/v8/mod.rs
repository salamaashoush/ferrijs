//! `node:v8`: V8's format for values, and the numbers of this engine's heap.
//!
//! What only V8 has, such as its snapshots, is refused with
//! `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`.

pub(crate) mod serdes;

use rquickjs::{Array, Ctx, Object, Result, Value};

use super::bundled::bundled_module;
use super::process::system::heap;
use super::{check, coded, unavailable};
use crate::utils::native::{Call, Native, methods};

const MEMBERS: &[(&str, i32, Native)] = &[
  // Tells apart what one build compiled from what another did.
  ("cachedDataVersionTag", 0, |call| {
    let version = env!("CARGO_PKG_VERSION").bytes();
    let tag = version.fold(2_166_136_261_u32, |tag, byte| {
      (tag ^ u32::from(byte)).wrapping_mul(16_777_619)
    });
    call.answer(f64::from(tag))
  }),
  ("getHeapStatistics", 0, heap_statistics),
  ("getHeapSpaceStatistics", 0, |call| {
    call.answer(Array::new(call.ctx().clone())?)
  }),
  ("getHeapCodeStatistics", 0, |call| {
    let usage = heap(call.ctx());
    let answer = Object::new(call.ctx().clone())?;
    answer.set("code_and_metadata_size", 0)?;
    answer.set("bytecode_and_metadata_size", usage.js_func_code_size)?;
    answer.set("external_script_source_size", 0)?;
    answer.set("cpu_profiler_metadata_size", 0)?;
    call.answer(answer)
  }),
  ("setFlagsFromString", 1, |call| {
    check::string(call.ctx(), &call.arg(0), "flags")?;
    call.undefined()
  }),
  ("isStringOneByteRepresentation", 1, |call| {
    let content = call.arg(0);
    check::string(call.ctx(), &content, "content")?;
    let text = super::render::text_of(&content)?;
    call.answer(text.chars().all(|one| u32::from(one) < 0x100))
  }),
  ("takeCoverage", 0, |call| call.undefined()),
  ("stopCoverage", 0, |call| call.undefined()),
  ("serialize", 1, serdes::serialize),
  ("deserialize", 1, serdes::deserialize),
  ("getHeapSnapshot", 1, |call| {
    Err(unavailable(call.ctx(), "v8.getHeapSnapshot"))
  }),
  ("writeHeapSnapshot", 2, |call| {
    Err(unavailable(call.ctx(), "v8.writeHeapSnapshot"))
  }),
];

fn heap_statistics<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let usage = heap(call.ctx());
  // Without a limit it is the largest a script can count to.
  let limit = Some(usage.malloc_limit)
    .filter(|limit| *limit > 0)
    .unwrap_or((1 << 53) - 1);
  let answer = Object::new(call.ctx().clone())?;
  for (name, value) in [
    ("total_heap_size", usage.malloc_size),
    ("total_heap_size_executable", 0),
    ("total_physical_size", usage.malloc_size),
    ("total_available_size", limit.saturating_sub(usage.malloc_size).max(0)),
    ("used_heap_size", usage.memory_used_size),
    ("heap_size_limit", limit),
    ("malloced_memory", usage.malloc_size),
    ("peak_malloced_memory", usage.malloc_size),
    ("does_zap_garbage", 0),
    ("number_of_native_contexts", 1),
    ("number_of_detached_contexts", 0),
    ("total_global_handles_size", 0),
    ("used_global_handles_size", 0),
    ("external_memory", usage.binary_object_size),
    ("total_allocated_bytes", usage.malloc_size),
  ] {
    answer.set(name, value)?;
  }
  call.answer(answer)
}

fn no_snapshot<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let message = "Operation cannot be invoked when not building startup snapshot";
  Err(coded(call.ctx(), "Error", "ERR_NOT_BUILDING_SNAPSHOT", message))
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let exports = Object::new(ctx.clone())?;
  methods(&exports, true, MEMBERS)?;
  let snapshot = Object::new(ctx.clone())?;
  methods(
    &snapshot,
    true,
    &[
      ("addDeserializeCallback", 2, no_snapshot),
      ("addSerializeCallback", 2, no_snapshot),
      ("setDeserializeMainFunction", 2, no_snapshot),
      ("isBuildingSnapshot", 0, |call| call.answer(false)),
    ],
  )?;
  exports.set("startupSnapshot", snapshot)?;
  serdes::install(&exports)?;
  Ok(exports)
}

bundled_module!(
  /// `import v8 from 'node:v8'`.
  V8Module,
  build,
  [
    "cachedDataVersionTag",
    "getHeapStatistics",
    "getHeapSpaceStatistics",
    "getHeapCodeStatistics",
    "setFlagsFromString",
    "isStringOneByteRepresentation",
    "takeCoverage",
    "stopCoverage",
    "serialize",
    "deserialize",
    "getHeapSnapshot",
    "writeHeapSnapshot",
    "startupSnapshot",
    "Serializer",
    "Deserializer",
    "DefaultSerializer",
    "DefaultDeserializer"
  ]
);
