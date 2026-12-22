//! `Buffer`, `Blob` and `File`.

// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use crate::utils::{
  module::export_default,
  object::define_subclass,
  primordials::{BasePrimordials, Primordial},
};
use rquickjs::{
  Ctx, Function, IntoJs, Object, Result, Value,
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

pub struct BufferModule;

impl ModuleDef for BufferModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare(stringify!(Buffer))?;
    declare.declare("atob")?;
    declare.declare("btoa")?;
    declare.declare("constants")?;
    declare.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    let globals = ctx.globals();
    let buf: Constructor<'_> = globals.get(stringify!(Buffer))?;

    let constants = Object::new(ctx.clone())?;
    constants.set("MAX_LENGTH", u32::MAX)?; // For QuickJS
    constants.set("MAX_STRING_LENGTH", (1 << 30) - 1)?; // For QuickJS

    let atob: Function<'_> = ctx.globals().get("atob")?;
    let btoa: Function<'_> = ctx.globals().get("btoa")?;

    export_default(ctx, exports, |default| {
      default.set(stringify!(Buffer), buf)?;
      default.set("atob", atob.into_js(ctx)?)?;
      default.set("btoa", btoa.into_js(ctx)?)?;
      default.set("constants", constants)?;
      Ok(())
    })?;

    Ok(())
  }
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

  prototype.set(
    "equals",
    Function::new(
      ctx.clone(),
      |this: rquickjs::function::This<Object<'js>>, other: Object<'js>| -> Result<bool> {
        let (a, b) = (bytes_of(&this.0)?, bytes_of(&other)?);
        Ok(a == b)
      },
    )?,
  )?;

  prototype.set(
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
