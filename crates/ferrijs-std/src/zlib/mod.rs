//! `node:zlib`, after Node 27's `lib/zlib.js`.

pub(crate) mod engine;
mod options;
mod stream;

use std::cell::RefCell;

use rquickjs::function::Constructor;
use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::object::Property;
use rquickjs::{Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use crate::buffer::Buffer;
use crate::buffer::coding::{Coding, bytes_of};
use crate::node::{check, coded};
use crate::utils::bytes::ObjectBytes;
use crate::utils::native::{Call, Native, apply, caught, class, constructible, native};
use crate::utils::raw::Ref;
use engine::{Engine, Fault, Mode, all_with};
use options::{Options, buffer_too_large};

/// What there is of each: its class, the function, and what it is.
const KINDS: &[(&str, &str, Mode)] = &[
  ("Deflate", "deflate", Mode::Deflate),
  ("Inflate", "inflate", Mode::Inflate),
  ("Gzip", "gzip", Mode::Gzip),
  ("Gunzip", "gunzip", Mode::Gunzip),
  ("DeflateRaw", "deflateRaw", Mode::DeflateRaw),
  ("InflateRaw", "inflateRaw", Mode::InflateRaw),
  ("Unzip", "unzip", Mode::Unzip),
  #[cfg(feature = "brotli")]
  ("BrotliCompress", "brotliCompress", Mode::BrotliEncode),
  #[cfg(feature = "brotli")]
  ("BrotliDecompress", "brotliDecompress", Mode::BrotliDecode),
  #[cfg(feature = "zstd")]
  ("ZstdCompress", "zstdCompress", Mode::ZstdCompress),
  #[cfg(feature = "zstd")]
  ("ZstdDecompress", "zstdDecompress", Mode::ZstdDecompress),
];

const CODES: &[(&str, i32)] = &[
  ("Z_OK", 0),
  ("Z_STREAM_END", 1),
  ("Z_NEED_DICT", 2),
  ("Z_ERRNO", -1),
  ("Z_STREAM_ERROR", -2),
  ("Z_DATA_ERROR", -3),
  ("Z_MEM_ERROR", -4),
  ("Z_BUF_ERROR", -5),
  ("Z_VERSION_ERROR", -6),
];

const FLUSHES: &[(&str, i32)] = &[
  ("Z_NO_FLUSH", 0),
  ("Z_PARTIAL_FLUSH", 1),
  ("Z_SYNC_FLUSH", 2),
  ("Z_FULL_FLUSH", 3),
  ("Z_FINISH", 4),
  ("Z_BLOCK", 5),
];

const LIMITS: &[(&str, f64)] = &[
  ("Z_NO_COMPRESSION", 0.0),
  ("Z_BEST_SPEED", 1.0),
  ("Z_BEST_COMPRESSION", 9.0),
  ("Z_DEFAULT_COMPRESSION", -1.0),
  ("Z_FILTERED", 1.0),
  ("Z_HUFFMAN_ONLY", 2.0),
  ("Z_RLE", 3.0),
  ("Z_FIXED", 4.0),
  ("Z_DEFAULT_STRATEGY", 0.0),
  ("ZLIB_VERNUM", 5120.0),
  ("DEFLATE", 1.0),
  ("INFLATE", 2.0),
  ("GZIP", 3.0),
  ("GUNZIP", 4.0),
  ("DEFLATERAW", 5.0),
  ("INFLATERAW", 6.0),
  ("UNZIP", 7.0),
  ("BROTLI_DECODE", 8.0),
  ("BROTLI_ENCODE", 9.0),
  ("ZSTD_DECOMPRESS", 11.0),
  ("ZSTD_COMPRESS", 10.0),
  ("Z_MIN_WINDOWBITS", 8.0),
  ("Z_MAX_WINDOWBITS", 15.0),
  ("Z_DEFAULT_WINDOWBITS", 15.0),
  ("Z_MIN_CHUNK", 64.0),
  ("Z_MAX_CHUNK", f64::INFINITY),
  ("Z_DEFAULT_CHUNK", 16384.0),
  ("Z_MIN_MEMLEVEL", 1.0),
  ("Z_MAX_MEMLEVEL", 9.0),
  ("Z_DEFAULT_MEMLEVEL", 8.0),
  ("Z_MIN_LEVEL", -1.0),
  ("Z_MAX_LEVEL", 9.0),
  ("Z_DEFAULT_LEVEL", -1.0),
];

#[cfg(feature = "brotli")]
const BROTLI: &[(&str, i32)] = &[
  ("BROTLI_OPERATION_PROCESS", 0),
  ("BROTLI_OPERATION_FLUSH", 1),
  ("BROTLI_OPERATION_FINISH", 2),
  ("BROTLI_OPERATION_EMIT_METADATA", 3),
  ("BROTLI_PARAM_MODE", 0),
  ("BROTLI_MODE_GENERIC", 0),
  ("BROTLI_MODE_TEXT", 1),
  ("BROTLI_MODE_FONT", 2),
  ("BROTLI_DEFAULT_MODE", 0),
  ("BROTLI_PARAM_QUALITY", 1),
  ("BROTLI_MIN_QUALITY", 0),
  ("BROTLI_MAX_QUALITY", 11),
  ("BROTLI_DEFAULT_QUALITY", 11),
  ("BROTLI_PARAM_LGWIN", 2),
  ("BROTLI_MIN_WINDOW_BITS", 10),
  ("BROTLI_MAX_WINDOW_BITS", 24),
  ("BROTLI_LARGE_MAX_WINDOW_BITS", 30),
  ("BROTLI_DEFAULT_WINDOW", 22),
  ("BROTLI_PARAM_LGBLOCK", 3),
  ("BROTLI_MIN_INPUT_BLOCK_BITS", 16),
  ("BROTLI_MAX_INPUT_BLOCK_BITS", 24),
  ("BROTLI_PARAM_DISABLE_LITERAL_CONTEXT_MODELING", 4),
  ("BROTLI_PARAM_SIZE_HINT", 5),
  ("BROTLI_PARAM_LARGE_WINDOW", 6),
  ("BROTLI_PARAM_NPOSTFIX", 7),
  ("BROTLI_PARAM_NDIRECT", 8),
  ("BROTLI_DECODER_RESULT_ERROR", 0),
  ("BROTLI_DECODER_RESULT_SUCCESS", 1),
  ("BROTLI_DECODER_RESULT_NEEDS_MORE_INPUT", 2),
  ("BROTLI_DECODER_RESULT_NEEDS_MORE_OUTPUT", 3),
  ("BROTLI_DECODER_PARAM_DISABLE_RING_BUFFER_REALLOCATION", 0),
  ("BROTLI_DECODER_PARAM_LARGE_WINDOW", 1),
  ("BROTLI_DECODER_NO_ERROR", 0),
  ("BROTLI_DECODER_SUCCESS", 1),
  ("BROTLI_DECODER_NEEDS_MORE_INPUT", 2),
  ("BROTLI_DECODER_NEEDS_MORE_OUTPUT", 3),
  ("BROTLI_DECODER_ERROR_FORMAT_EXUBERANT_NIBBLE", -1),
  ("BROTLI_DECODER_ERROR_FORMAT_RESERVED", -2),
  ("BROTLI_DECODER_ERROR_FORMAT_EXUBERANT_META_NIBBLE", -3),
  ("BROTLI_DECODER_ERROR_FORMAT_SIMPLE_HUFFMAN_ALPHABET", -4),
  ("BROTLI_DECODER_ERROR_FORMAT_SIMPLE_HUFFMAN_SAME", -5),
  ("BROTLI_DECODER_ERROR_FORMAT_CL_SPACE", -6),
  ("BROTLI_DECODER_ERROR_FORMAT_HUFFMAN_SPACE", -7),
  ("BROTLI_DECODER_ERROR_FORMAT_CONTEXT_MAP_REPEAT", -8),
  ("BROTLI_DECODER_ERROR_FORMAT_BLOCK_LENGTH_1", -9),
  ("BROTLI_DECODER_ERROR_FORMAT_BLOCK_LENGTH_2", -10),
  ("BROTLI_DECODER_ERROR_FORMAT_TRANSFORM", -11),
  ("BROTLI_DECODER_ERROR_FORMAT_DICTIONARY", -12),
  ("BROTLI_DECODER_ERROR_FORMAT_WINDOW_BITS", -13),
  ("BROTLI_DECODER_ERROR_FORMAT_PADDING_1", -14),
  ("BROTLI_DECODER_ERROR_FORMAT_PADDING_2", -15),
  ("BROTLI_DECODER_ERROR_FORMAT_DISTANCE", -16),
  ("BROTLI_DECODER_ERROR_FORMAT_BLOCK_SWITCH", -17),
  ("BROTLI_DECODER_ERROR_COMPOUND_DICTIONARY", -18),
  ("BROTLI_DECODER_ERROR_DICTIONARY_NOT_SET", -19),
  ("BROTLI_DECODER_ERROR_INVALID_ARGUMENTS", -20),
  ("BROTLI_DECODER_ERROR_ALLOC_CONTEXT_MODES", -21),
  ("BROTLI_DECODER_ERROR_ALLOC_TREE_GROUPS", -22),
  ("BROTLI_DECODER_ERROR_ALLOC_CONTEXT_MAP", -25),
  ("BROTLI_DECODER_ERROR_ALLOC_RING_BUFFER_1", -26),
  ("BROTLI_DECODER_ERROR_ALLOC_RING_BUFFER_2", -27),
  ("BROTLI_DECODER_ERROR_ALLOC_BLOCK_TYPE_TREES", -30),
  ("BROTLI_DECODER_ERROR_UNREACHABLE", -31),
];

#[cfg(feature = "zstd")]
const ZSTD: &[(&str, i32)] = &[
  ("ZSTD_e_continue", 0),
  ("ZSTD_e_flush", 1),
  ("ZSTD_e_end", 2),
  ("ZSTD_fast", 1),
  ("ZSTD_dfast", 2),
  ("ZSTD_greedy", 3),
  ("ZSTD_lazy", 4),
  ("ZSTD_lazy2", 5),
  ("ZSTD_btlazy2", 6),
  ("ZSTD_btopt", 7),
  ("ZSTD_btultra", 8),
  ("ZSTD_btultra2", 9),
  ("ZSTD_c_compressionLevel", 100),
  ("ZSTD_c_windowLog", 101),
  ("ZSTD_c_hashLog", 102),
  ("ZSTD_c_chainLog", 103),
  ("ZSTD_c_searchLog", 104),
  ("ZSTD_c_minMatch", 105),
  ("ZSTD_c_targetLength", 106),
  ("ZSTD_c_strategy", 107),
  ("ZSTD_c_enableLongDistanceMatching", 160),
  ("ZSTD_c_ldmHashLog", 161),
  ("ZSTD_c_ldmMinMatch", 162),
  ("ZSTD_c_ldmBucketSizeLog", 163),
  ("ZSTD_c_ldmHashRateLog", 164),
  ("ZSTD_c_contentSizeFlag", 200),
  ("ZSTD_c_checksumFlag", 201),
  ("ZSTD_c_dictIDFlag", 202),
  ("ZSTD_c_nbWorkers", 400),
  ("ZSTD_c_jobSize", 401),
  ("ZSTD_c_overlapLog", 402),
  ("ZSTD_d_windowLogMax", 100),
  ("ZSTD_CLEVEL_DEFAULT", 3),
];

/// Every constant, in Node's order.
fn constants<'js>(ctx: &Ctx<'js>) -> Result<Vec<(&'static str, Value<'js>)>> {
  let whole = |list: &'static [(&'static str, i32)]| list.iter().map(|(name, value)| (*name, f64::from(*value)));
  #[allow(unused_mut)] // Without either of the other two.
  let mut all: Vec<(&'static str, f64)> = whole(FLUSHES)
    .chain(whole(CODES))
    .chain(LIMITS.iter().copied())
    .collect();
  #[cfg(feature = "brotli")]
  all.extend(whole(BROTLI));
  #[cfg(feature = "zstd")]
  all.extend(whole(ZSTD).chain(whole(engine::ZSTD_ERRORS)));
  Ok(
    all
      .into_iter()
      .map(|(name, value)| (name, Value::new_number(ctx.clone(), value)))
      .collect(),
  )
}

fn fault<'js>(ctx: &Ctx<'js>, fault: &Fault) -> Result<Value<'js>> {
  if fault.code == "ERR_ZLIB_INITIALIZATION_FAILED" {
    return crate::node::make_error(ctx, "Error", Some(&fault.code), &fault.message);
  }
  let class: Constructor<'js> = ctx.globals().get("Error")?;
  let error: Object<'js> = class.construct((fault.message.as_str(),))?;
  error.set("errno", fault.number)?;
  error.set("code", fault.code.as_str())?;
  Ok(error.into_value())
}

fn throw(ctx: &Ctx<'_>, problem: &Fault) -> rquickjs::Error {
  match fault(ctx, problem) {
    Ok(error) => ctx.throw(error),
    Err(error) => error,
  }
}

fn trailing_junk(ctx: &Ctx<'_>) -> rquickjs::Error {
  let message = "Trailing junk found after the end of the compressed stream";
  coded(ctx, "TypeError", "ERR_TRAILING_JUNK_AFTER_STREAM_END", message)
}

/// Whatever there is to compress, as bytes.
fn input<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str, expected: &str) -> Result<Vec<u8>> {
  if value.is_string() {
    return crate::node::render::with_text(value, <[u8]>::to_vec);
  }
  if let Some(bytes) = Ref::of(value).bytes() {
    return Ok(bytes.to_vec());
  }
  if value.is_object()
    && !value.is_array()
    && let Some(bytes) = value
      .as_object()
      .map(ObjectBytes::from_array_buffer)
      .transpose()?
      .flatten()
  {
    return Ok(bytes.as_bytes(ctx)?.to_vec());
  }
  Err(check::invalid_type(ctx, name, expected, value))
}

const ANY: &str = "of type string or an instance of Buffer, TypedArray, DataView, or ArrayBuffer";

/// Everything at once, on any thread.
struct Whole {
  engine: Engine,
  input: Vec<u8>,
  most: usize,
  flush: i32,
  strict: bool,
}

enum Outcome {
  Bytes(Vec<u8>, usize),
  TooLong(usize),
  Junk,
  Fault(Fault),
}

impl Whole {
  fn run(mut self) -> Outcome {
    match all_with(&mut self.engine, &self.input, self.most, self.flush, &mut Vec::new()) {
      Ok(Some((_, taken))) if self.strict && taken < self.input.len() => Outcome::Junk,
      Ok(Some((bytes, taken))) => Outcome::Bytes(bytes, taken),
      Ok(None) => Outcome::TooLong(self.most),
      Err(fault) => Outcome::Fault(fault),
    }
  }
}

impl Outcome {
  fn into_js<'js>(self, ctx: &Ctx<'js>, info: Option<&Object<'js>>) -> Result<Value<'js>> {
    match self {
      Self::Bytes(bytes, taken) => {
        let bytes = Buffer(bytes).into_js(ctx)?;
        let Some(engine) = info else {
          return Ok(bytes);
        };
        engine.set("bytesWritten", taken)?;
        let both = Object::new(ctx.clone())?;
        both.set("buffer", bytes)?;
        both.set("engine", engine.clone())?;
        Ok(both.into_value())
      },
      Self::TooLong(most) => Err(buffer_too_large(ctx, most)),
      Self::Junk => Err(trailing_junk(ctx)),
      Self::Fault(fault) => Err(throw(ctx, &fault)),
    }
  }
}

fn kind_of(call: &Call<'_, '_>) -> Result<(&'static str, Mode)> {
  let (name, _, mode) = KINDS[call.held_as::<usize>(0)?];
  Ok((name, mode))
}

/// The stream there would have been, for one who wants to know what became of it.
fn info<'js>(call: &Call<'_, 'js>, name: &str, options: &Value<'js>, asked: &Options) -> Result<Option<Object<'js>>> {
  if !asked.info {
    return Ok(None);
  }
  let class: Constructor<'js> = namespace(call.ctx())?.get(name)?;
  let engine: Object<'js> = class.construct((options.clone(),))?;
  stream::close(&engine)?;
  Ok(Some(engine))
}

const AT_ONCE: Native = |call| {
  let ctx = call.ctx();
  let (name, mode) = kind_of(&call)?;
  let options = call.arg(1);
  let asked = Options::read(ctx, &options, mode)?;
  let bytes = input(ctx, &call.arg(0), "buffer", ANY)?;
  if options.is_undefined() && bytes.len() <= SMALL && mode.can_wait() {
    let [_, end, _] = mode.family().flushes();
    if matches!(mode, Mode::Gunzip | Mode::Unzip) {
      let raw = |engine: &mut Engine, room: &mut Vec<u8>| engine::plain_gzip(engine, &bytes, asked.most, room);
      if let Ok(Some(out)) = with_idle(ctx, Mode::InflateRaw, raw) {
        return Buffer(out).into_js(ctx);
      }
    }
    let made = with_idle(ctx, mode, |engine, room| {
      all_with(engine, &bytes, asked.most, end, room)
    });
    return match made.and_then(|made| made) {
      Ok(Some((out, _))) => Buffer(out).into_js(ctx),
      Ok(None) => Err(buffer_too_large(ctx, asked.most)),
      Err(fault) => Err(throw(ctx, &fault)),
    };
  }
  let whole = Whole {
    most: asked.most,
    flush: asked.finish,
    strict: asked.setup.strict,
    engine: Engine::new(asked.setup.clone()).map_err(|fault| throw(ctx, &fault))?,
    input: bytes,
  };
  let info = info(&call, name, &options, &asked)?;
  whole.run().into_js(ctx, info.as_ref())
};

const LATER: Native = |call| {
  let ctx = call.ctx();
  let (name, mode) = kind_of(&call)?;
  let (mut options, mut callback) = (call.arg(1), call.arg(2));
  if options.is_function() {
    callback = std::mem::replace(&mut options, call.undefined()?);
  }
  let mut asked = Options::read(ctx, &options, mode)?;
  check::function(ctx, &callback, "callback")?;
  let expected = "of type string or an instance of Buffer, TypedArray, or DataView";
  let data = call.arg(0);
  // As a stream takes text that is written to it.
  let encoding = match options.as_object() {
    Some(options) if data.is_string() => options.get::<_, Value<'_>>("defaultEncoding")?,
    _ => call.undefined()?,
  };
  let bytes = if encoding.is_string() {
    bytes_of(&data, Coding::of(ctx, Ref::of(&encoding))?)?
  } else {
    input(ctx, &data, "chunk", expected)?
  };
  #[cfg(feature = "zstd")]
  if mode == Mode::ZstdCompress && asked.setup.size.is_none() {
    asked.setup.size = Some(bytes.len() as u64);
  }
  let whole = Whole {
    most: asked.most,
    flush: asked.finish,
    strict: asked.setup.strict,
    engine: Engine::new(std::mem::replace(&mut asked.setup, engine::Setup::new(mode)))
      .map_err(|fault| throw(ctx, &fault))?,
    input: bytes,
  };
  let info = info(&call, name, &options, &asked)?;
  let ctx = ctx.clone();
  crate::background::start(&ctx.clone(), async move {
    let outcome = tokio::task::spawn_blocking(move || whole.run()).await;
    crate::background::turn(&ctx).await;
    let answer = match outcome {
      Ok(outcome) => outcome.into_js(&ctx, info.as_ref()),
      Err(error) => Err(rquickjs::Exception::throw_internal(&ctx, &error.to_string())),
    };
    let args = match answer {
      Ok(value) => Ok(vec![Value::new_null(ctx.clone()), value]),
      Err(error) => caught(&ctx, error).map(|error| vec![error]),
    };
    let nothing = Value::new_undefined(ctx.clone());
    let told = args.and_then(|args| apply(&callback, &nothing, &args));
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
  call.undefined()
};

const CREATE: Native = |call| {
  let class: Constructor<'_> = call.held_as(0)?;
  class.construct((call.arg(0),))
};

fn is_view(value: &Value<'_>) -> bool {
  let class = crate::node::util::types::class_of(value.ctx(), value.as_raw());
  class == crate::node::util::types::Class::DataView || class.view().is_some()
}

fn checksum(call: &Call<'_, '_>, run: fn(u32, &[u8]) -> u32) -> Result<f64> {
  let ctx = call.ctx();
  let data = call.arg(0);
  let expected = "of type string or an instance of Buffer, TypedArray, or DataView";
  if !data.is_string() && !is_view(&data) {
    return Err(check::invalid_type(ctx, "data", expected, &data));
  }
  let start = call.arg(1);
  let start = if start.is_undefined() {
    0.0
  } else {
    check::between(ctx, &start, "value", 0.0, f64::from(u32::MAX))?
  };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
  let start = start as u32;
  if let Some(bytes) = Ref::of(&data).bytes() {
    return Ok(f64::from(run(start, bytes)));
  }
  Ok(f64::from(run(start, &input(ctx, &data, "data", expected)?)))
}

struct Loaded<'js> {
  module: Object<'js>,
  /// One of each that is done with, for calls that ask for nothing special: what it
  /// works with takes longer to set up than a small input to go through it.
  idle: RefCell<[Option<Engine>; 12]>,
  /// Where what they give goes first.
  room: RefCell<Vec<u8>>,
}

/// More than this is not worth keeping one for.
const SMALL: usize = 256 * 1024;

fn with_idle<T>(
  ctx: &Ctx<'_>,
  mode: Mode,
  body: impl FnOnce(&mut Engine, &mut Vec<u8>) -> T,
) -> std::result::Result<T, Fault> {
  let at = mode as usize;
  let loaded = ctx.userdata::<Loaded<'_>>();
  let idle = loaded.as_ref().and_then(|loaded| loaded.idle.borrow_mut()[at].take());
  let mut engine = match idle {
    Some(engine) => engine,
    None => Engine::new(engine::Setup::new(mode))?,
  };
  let Some(loaded) = loaded else {
    return Ok(body(&mut engine, &mut Vec::new()));
  };
  let done = body(&mut engine, &mut loaded.room.borrow_mut());
  if engine.reset().is_ok() {
    loaded.idle.borrow_mut()[at] = Some(engine);
  }
  Ok(done)
}

// SAFETY: the value is of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

/// `require('zlib')`.
pub(crate) fn namespace<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(loaded.module.clone());
  }
  crate::lazy::ensure(ctx, "Buffer")?;
  let module = Object::new(ctx.clone())?;
  let one = |value: usize| value.into_js(ctx);
  module.set(
    "crc32",
    native(ctx, "crc32", 1, &[], |call| {
      call.answer(checksum(&call, zlib_rs::crc32::crc32)?)
    })?,
  )?;
  module.set(
    "crc32c",
    native(ctx, "crc32c", 1, &[], |call| {
      call.answer(checksum(&call, engine::crc32c)?)
    })?,
  )?;
  let base = stream::prototypes(ctx)?;
  for (index, (name, function, mode)) in KINDS.iter().enumerate() {
    let above = if mode.family() == engine::Family::Zlib {
      &base.zlib
    } else {
      &base.any
    };
    let prototype = Object::new_proto(ctx.clone(), Some(above))?;
    let made = class(
      ctx,
      name,
      1,
      &prototype,
      &[one(index)?, base.any.clone().into_value()],
      stream::NEW,
    )?;
    let plain = |value: Value<'js>| Property::from(value).writable().configurable();
    prototype.prop("constructor", plain(made.clone().into_value()))?;
    module.set(*name, made.clone())?;
    module.set(*function, native(ctx, function, 3, &[one(index)?], LATER)?)?;
    let at_once = format!("{function}Sync");
    module.set(at_once.as_str(), native(ctx, &at_once, 2, &[one(index)?], AT_ONCE)?)?;
    let create = format!("create{name}");
    let maker = native(ctx, &create, 1, &[made.into_value()], CREATE)?;
    constructible(&maker);
    module.prop(create.as_str(), Property::from(maker).enumerable().configurable())?;
  }
  let (all, codes) = (Object::new_proto(ctx.clone(), None)?, Object::new(ctx.clone())?);
  for (name, value) in constants(ctx)? {
    all.prop(name, Property::from(value.clone()).enumerable())?;
    if !name.starts_with("BROTLI") {
      module.prop(name, Property::from(value))?;
    }
  }
  for (name, value) in CODES {
    codes.prop(*name, Property::from(*value).enumerable())?;
    codes.prop(value.to_string(), Property::from(*name).enumerable())?;
  }
  module.prop("constants", Property::from(all).enumerable())?;
  let freeze: rquickjs::Function<'js> = ctx.globals().get::<_, Object<'js>>("Object")?.get("freeze")?;
  freeze.call::<_, Value<'js>>((codes.clone(),))?;
  module.prop("codes", Property::from(codes).enumerable())?;
  crate::utils::userdata::keep(
    ctx,
    Loaded {
      module: module.clone(),
      idle: RefCell::default(),
      room: RefCell::default(),
    },
  );
  Ok(module)
}

/// What the ES module exports: whatever there is to see on the other.
fn exports() -> Vec<String> {
  let mut names: Vec<String> = ["crc32", "crc32c", "constants", "codes"].map(str::to_owned).into();
  for (class, function, _) in KINDS {
    names.extend([
      (*class).to_owned(),
      (*function).to_owned(),
      format!("{function}Sync"),
      format!("create{class}"),
    ]);
  }
  names
}

pub struct ZlibModule;

impl ModuleDef for ZlibModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare("default")?;
    for name in exports() {
      declare.declare(name)?;
    }
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, to: &Exports<'js>) -> Result<()> {
    let module = namespace(ctx)?;
    for name in exports() {
      let value: Value<'js> = module.get(name.as_str())?;
      to.export(name, value)?;
    }
    to.export("default", module)?;
    Ok(())
  }
}
