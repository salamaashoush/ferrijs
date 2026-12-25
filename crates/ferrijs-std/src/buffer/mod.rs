//! `Buffer`, `Blob` and `File`.

// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use crate::utils::native::{Call, native};
use crate::utils::{
  object::define_subclass,
  primordials::{BasePrimordials, Primordial},
};
use rquickjs::{
  Ctx, Function, Object, Result, Value,
  function::{Args, Constructor, Rest},
  module::{Declarations, Exports, ModuleDef},
};

pub use self::array_buffer_view::*;
pub use self::blob::*;
pub use self::class::*;
pub use self::file::*;

mod array_buffer_view;
mod blob;
mod class;
mod file;
mod transcode;

pub struct BufferModule;

/// What the module exports beside its default, which has them all.
const EXPORTS: &[&str] = &[
  "Buffer",
  "Blob",
  "File",
  "atob",
  "btoa",
  "constants",
  "isAscii",
  "isLatin1",
  "isUtf8",
  "kMaxLength",
  "kStringMaxLength",
  "INSPECT_MAX_BYTES",
  "transcode",
];

impl ModuleDef for BufferModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    for name in EXPORTS {
      declare.declare(*name)?;
    }
    declare.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    let namespace = namespace(ctx)?;
    for name in EXPORTS {
      exports.export(*name, namespace.get::<_, Value<'js>>(*name)?)?;
    }
    exports.export("default", namespace)?;
    Ok(())
  }
}

/// `node:buffer`, for `import` and `require` alike.
pub(crate) fn namespace<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  const LONGEST_STRING: u32 = (1 << 30) - 1;
  let globals = ctx.globals();
  let namespace = Object::new(ctx.clone())?;
  for name in ["Buffer", "Blob", "File", "atob", "btoa"] {
    let value: Value<'js> = globals.get(name)?;
    if !value.is_undefined() {
      namespace.set(name, value)?;
    }
  }
  let constants = Object::new(ctx.clone())?;
  constants.set("MAX_LENGTH", u32::MAX)?;
  constants.set("MAX_STRING_LENGTH", LONGEST_STRING)?;
  namespace.set("constants", constants)?;
  let is_ascii = native(ctx, "isAscii", 1, &[], |call| is_text(&call, <[u8]>::is_ascii))?;
  let is_utf8 = native(ctx, "isUtf8", 1, &[], |call| {
    is_text(&call, |bytes| std::str::from_utf8(bytes).is_ok())
  })?;
  namespace.set("isAscii", is_ascii)?;
  namespace.set("isUtf8", is_utf8)?;
  let is_latin1 = native(ctx, "isLatin1", 1, &[], |call| {
    let input = call.arg(0);
    crate::node::check::string(call.ctx(), &input, "input")?;
    // Half of a surrogate pair is no text for Rust, and not of Latin-1 either.
    let is_one = match input.get::<String>() {
      Ok(text) => text.chars().all(|char| u32::from(char) <= 0xFF),
      Err(error) => {
        crate::utils::native::caught(call.ctx(), error)?;
        false
      },
    };
    call.answer(is_one)
  })?;
  namespace.set("isLatin1", is_latin1)?;
  namespace.set("transcode", native(ctx, "transcode", 3, &[], transcode::TRANSCODE)?)?;
  namespace.set("kMaxLength", u32::MAX)?;
  namespace.set("kStringMaxLength", LONGEST_STRING)?;
  namespace.set("INSPECT_MAX_BYTES", 50)?;
  Ok(namespace)
}

/// Reserve `BufferPrimordials`' slot, for a realm that
/// installs `Buffer` lazily. See `crate::utils::primordials::Reserved`.
pub(crate) fn reserve_primordials(ctx: &Ctx<'_>) {
  BufferPrimordials::reserve(ctx);
}

pub fn init<'js>(ctx: &Ctx<'js>) -> Result<()> {
  BasePrimordials::init(ctx)?;

  // Buffer extends the native Uint8Array: it forwards construction to the
  // Uint8Array constructor and inherits its static and prototype members.
  let uint8array = BasePrimordials::get(ctx)?.constructor_uint8array.clone();
  let buffer_ctor = define_subclass(
    ctx,
    stringify!(Buffer),
    &uint8array,
    |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
      let uint8array = &BasePrimordials::get(&ctx)?.constructor_uint8array;
      let mut ctor_args = Args::new(ctx.clone(), args.0.len());
      ctor_args.push_args(args.0)?;
      ctor_args.construct::<Value<'_>>(uint8array)
    },
  )?;
  let buffer: Object<'_> = Object::from_value(buffer_ctor.into_value())?;
  set_prototype(ctx, buffer)?;

  BufferPrimordials::init(ctx)?;

  add_missing_prototype_methods(ctx)?;

  // Blob
  rquickjs::Class::<Blob<'_>>::define(&ctx.globals())?;

  // File
  rquickjs::Class::<File<'_>>::define(&ctx.globals())?;
  // `File` extends `Blob` in the spec. rquickjs classes do not inherit,
  // which leaves the two unrelated: `file instanceof Blob` is
  // false and none of Blob's methods are reachable — the chain is wired
  // here.
  chain_file_to_blob(ctx)?;

  //init primordials
  let _ = BufferPrimordials::get(ctx)?;

  Ok(())
}

/// Node `Buffer` prototype methods the class macro cannot put there.
fn add_missing_prototype_methods<'js>(ctx: &Ctx<'js>) -> Result<()> {
  let buffer: Constructor<'js> = ctx.globals().get(stringify!(Buffer))?;
  let prototype: Object<'js> = buffer.get(rquickjs::atom::PredefinedAtom::Prototype)?;

  class::define(
    &prototype,
    "equals",
    Function::new(
      ctx.clone(),
      |this: rquickjs::function::This<Object<'js>>, other: Object<'js>| -> Result<bool> {
        let (a, b) = (bytes_of(&this.0)?, bytes_of(&other)?);
        Ok(a == b)
      },
    )?,
  )?;

  class::define(
    &prototype,
    "toJSON",
    Function::new(
      ctx.clone(),
      |ctx: Ctx<'js>, this: rquickjs::function::This<Object<'js>>| -> Result<Object<'js>> {
        let json = Object::new(ctx.clone())?;
        json.set("type", "Buffer")?;
        json.set("data", bytes_of(&this.0)?)?;
        Ok(json)
      },
    )?,
  )?;

  // The string-aware search and fill, `compare` and the
  // byte swaps. Ours, in `node/buffer.rs`.
  crate::node::buffer::install(ctx, &buffer, &prototype)?;

  Ok(())
}

/// The bytes behind a `Buffer` (or any `Uint8Array` view).
fn bytes_of(object: &Object<'_>) -> Result<Vec<u8>> {
  match crate::utils::bytes::ObjectBytes::from_array_buffer(object)? {
    Some(bytes) => Ok(bytes.as_bytes(object.ctx())?.to_vec()),
    None => Ok(Vec::new()),
  }
}

/// Point `File.prototype` at `Blob.prototype`, which is what makes a
/// `File` an instance of `Blob`.
fn chain_file_to_blob<'js>(ctx: &Ctx<'js>) -> Result<()> {
  let blob_proto = rquickjs::Class::<Blob<'js>>::prototype(ctx)?;
  let file_proto = rquickjs::Class::<File<'js>>::prototype(ctx)?;
  if let (Some(blob_proto), Some(file_proto)) = (blob_proto, file_proto) {
    file_proto.set_prototype(Some(&blob_proto))?;
  }
  Ok(())
}

fn is_text<'js>(call: &Call<'_, 'js>, is: fn(&[u8]) -> bool) -> Result<Value<'js>> {
  let input = call.arg(0);
  if !crate::text::is_buffer_source(&input) {
    let expected = "an instance of ArrayBuffer, Buffer, or TypedArray";
    return Err(crate::node::check::invalid_type(call.ctx(), "input", expected, &input));
  }
  let ctx = call.ctx();
  let bytes = crate::utils::bytes::ObjectBytes::from(ctx, &input)?;
  match bytes.as_bytes(ctx) {
    Ok(bytes) => call.answer(is(bytes)),
    // Its memory was given away, which leaves it empty.
    Err(error) => {
      crate::utils::native::caught(ctx, error)?;
      call.answer(is(&[]))
    },
  }
}
