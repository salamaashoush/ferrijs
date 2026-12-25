// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use crate::utils::given::Given;
use std::slice;

use crate::encoding::Encoder;
use crate::iterable_enum;
use crate::node::coded;
use crate::utils::alloc::zeroed;
use crate::utils::{
  bytes::{ObjectBytes, get_array_bytes, get_start_end_indexes},
  error_messages::{ERROR_MSG_ARRAY_BUFFER_DETACHED, ERROR_MSG_NOT_ARRAY_BUFFER},
  primordials::Primordial,
  result::ResultExt,
  string::{get_coerced_string, get_string},
};
use rquickjs::{
  Array, ArrayBuffer, Ctx, Exception, Function, IntoAtom, IntoJs, JsLifetime, Object, Result, TypedArray, Value,
  atom::PredefinedAtom,
  function::Constructor,
  object::Property,
  prelude::{Func, Rest, This},
  qjs,
};

#[derive(JsLifetime)]
pub struct BufferPrimordials<'js> {
  constructor: Constructor<'js>,
  prototype: Object<'js>,
}

impl<'js> Primordial<'js> for BufferPrimordials<'js> {
  const LAZY_GLOBAL: Option<&'static str> = Some("Buffer");

  fn new(ctx: &Ctx<'js>) -> Result<Self>
  where
    Self: Sized,
  {
    let constructor: Constructor<'_> = ctx.globals().get(stringify!(Buffer))?;
    let prototype: Object<'_> = constructor.get(PredefinedAtom::Prototype)?;

    Ok(Self { constructor, prototype })
  }
}

pub struct Buffer(pub Vec<u8>);

fn resolve_view_bytes<'js>(
  ctx: &Ctx<'js>,
  array_buffer: ArrayBuffer<'js>,
  byte_length: usize,
  byte_offset: usize,
) -> Result<&'js mut [u8]> {
  let raw = array_buffer
    .as_raw()
    .ok_or(ERROR_MSG_ARRAY_BUFFER_DETACHED)
    .or_throw(ctx)?;

  if byte_offset > raw.len() || byte_length > raw.len() - byte_offset {
    return Err(Exception::throw_range(
      ctx,
      "The value of \"byteOffset\" is out of range",
    ));
  }

  // SAFETY: bounds checked above.
  Ok(unsafe { slice::from_raw_parts_mut(raw.cast::<u8>().as_ptr().add(byte_offset), byte_length) })
}

impl<'js> IntoJs<'js> for Buffer {
  fn into_js(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    let array_buffer = ArrayBuffer::new(ctx.clone(), self.0)?;
    Self::from_array_buffer(ctx, array_buffer)
  }
}

impl<'js> Buffer {
  #[must_use]
  pub fn alloc(length: usize) -> Self {
    Self(vec![0; length])
  }

  pub fn to_string(&self, ctx: &Ctx<'js>, encoding: &str) -> Result<String> {
    Encoder::from_str(encoding)
      .and_then(|enc| enc.encode_to_string(self.0.as_ref(), true))
      .or_throw(ctx)
  }

  fn from_array_buffer(ctx: &Ctx<'js>, buffer: ArrayBuffer<'js>) -> Result<Value<'js>> {
    // Construct the Uint8Array view directly and set `Buffer.prototype`
    // instead of bouncing through the JS `Buffer` subclass closure + `Rest<Value>` Vec.
    let proto = BufferPrimordials::get(ctx)?.prototype.clone();
    let raw_ctx = ctx.as_raw().as_ptr();
    let mut args = [buffer.as_value().as_raw()];
    let ta = unsafe {
      qjs::JS_NewTypedArray(
        raw_ctx,
        1,
        args.as_mut_ptr(),
        qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8,
      )
    };
    if unsafe { qjs::JS_VALUE_GET_NORM_TAG(ta) } == qjs::JS_TAG_EXCEPTION {
      return Err(rquickjs::Error::Exception);
    }
    if unsafe { qjs::JS_SetPrototype(raw_ctx, ta, proto.as_raw()) } < 0 {
      unsafe { qjs::JS_FreeValue(raw_ctx, ta) };
      return Err(rquickjs::Error::Exception);
    }
    Ok(unsafe { Value::from_raw(ctx.clone(), ta) })
  }

  fn from_array_buffer_offset_length(
    ctx: &Ctx<'js>,
    array_buffer: ArrayBuffer<'js>,
    offset: usize,
    length: usize,
  ) -> Result<Value<'js>> {
    let proto = BufferPrimordials::get(ctx)?.prototype.clone();
    let raw_ctx = ctx.as_raw().as_ptr();
    let off_val = i32::try_from(offset).map_or_else(
      |_| qjs::JS_NewFloat64(offset as f64),
      |i| qjs::JS_MKVAL(qjs::JS_TAG_INT, i),
    );
    let len_val = i32::try_from(length).map_or_else(
      |_| qjs::JS_NewFloat64(length as f64),
      |i| qjs::JS_MKVAL(qjs::JS_TAG_INT, i),
    );
    let mut args = [array_buffer.as_value().as_raw(), off_val, len_val];
    let ta = unsafe {
      qjs::JS_NewTypedArray(
        raw_ctx,
        3,
        args.as_mut_ptr(),
        qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8,
      )
    };
    if unsafe { qjs::JS_VALUE_GET_NORM_TAG(ta) } == qjs::JS_TAG_EXCEPTION {
      return Err(rquickjs::Error::Exception);
    }
    if unsafe { qjs::JS_SetPrototype(raw_ctx, ta, proto.as_raw()) } < 0 {
      unsafe { qjs::JS_FreeValue(raw_ctx, ta) };
      return Err(rquickjs::Error::Exception);
    }
    Ok(unsafe { Value::from_raw(ctx.clone(), ta) })
  }

  fn from_encoding(ctx: &Ctx<'js>, mut bytes: Vec<u8>, encoding: Option<String>) -> Result<Value<'js>> {
    if let Some(encoding) = encoding {
      let encoder = Encoder::from_str(&encoding).or_throw(ctx)?;
      bytes = encoder.decode(bytes).or_throw(ctx)?;
    }
    Buffer(bytes).into_js(ctx)
  }

  fn from_string_encoding(ctx: &Ctx<'js>, string: String, encoding: Option<String>) -> Result<Value<'js>> {
    let bytes = if let Some(encoding) = encoding {
      let encoder = Encoder::from_str(&encoding).or_throw(ctx)?;
      encoder.decode_from_string(string).or_throw(ctx)?
    } else {
      string.into_bytes()
    };
    Buffer(bytes).into_js(ctx)
  }
}

// Static Methods
fn alloc<'js>(ctx: Ctx<'js>, length: usize, fill: Given<Value<'js>>, encoding: Given<String>) -> Result<Value<'js>> {
  if let Some(value) = fill.0 {
    if let Some(value) = value.as_string() {
      let string = value.to_string()?;

      if let Some(encoding) = encoding.0 {
        let encoder = Encoder::from_str(&encoding).or_throw(&ctx)?;
        let bytes = encoder.decode_from_string(string).or_throw(&ctx)?;
        return alloc_byte_ref(&ctx, &bytes, length);
      }

      let byte_ref = string.as_bytes();

      return alloc_byte_ref(&ctx, byte_ref, length);
    }
    if let Some(value) = value.as_int() {
      let mut bytes = zeroed(&ctx, "size", length)?;
      bytes.fill(value as u8);
      return Buffer(bytes).into_js(&ctx);
    }
    if let Some(obj) = value.as_object()
      && let Some(ob) = ObjectBytes::from_array_buffer(obj)?
    {
      let bytes = ob.as_bytes(&ctx)?;
      return alloc_byte_ref(&ctx, bytes, length);
    }
  }

  Buffer(zeroed(&ctx, "size", length)?).into_js(&ctx)
}

fn alloc_byte_ref<'js>(ctx: &Ctx<'js>, pattern: &[u8], length: usize) -> Result<Value<'js>> {
  let mut bytes = zeroed(ctx, "size", length)?;
  if !pattern.is_empty() {
    for chunk in bytes.chunks_mut(pattern.len()) {
      chunk.copy_from_slice(&pattern[..chunk.len()]);
    }
  }
  Buffer(bytes).into_js(ctx)
}

/// `Buffer.allocUnsafe` and `allocUnsafeSlow`. Zeroed all the same: a script has no business
/// seeing what the host had in that memory, and fresh pages come zeroed anyway.
fn alloc_unsafe(ctx: Ctx<'_>, size: usize) -> Result<Value<'_>> {
  Buffer(zeroed(&ctx, "size", size)?).into_js(&ctx)
}

fn byte_length<'js>(ctx: Ctx<'js>, value: Value<'js>, encoding: Given<String>) -> Result<usize> {
  //slow path
  // Node measures a string by its encoding's arithmetic
  // rather than by decoding it, and measures anything else by its bytes
  // whatever the encoding says.
  if let (Some(encoding), Some(string)) = (encoding.0.as_deref(), value.as_string()) {
    let encoder = Encoder::from_str(encoding).or_throw(&ctx)?;
    let text = string.to_string()?;
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let units = utf16.len();
    let padding = u16::from(b'=');
    return Ok(match encoder {
      Encoder::Hex => units >> 1,
      // `base64ByteLength`: up to two trailing `=` do not count.
      Encoder::Base64 | Encoder::Base64Url => {
        let mut len = units;
        if len > 0 && utf16[len - 1] == padding {
          len -= 1;
        }
        if len > 1 && utf16[len - 1] == padding {
          len -= 1;
        }
        (len * 3) >> 2
      },
      Encoder::Utf16le | Encoder::Utf16be => units * 2,
      Encoder::Latin1 | Encoder::Ascii | Encoder::Windows1252 => units,
      Encoder::Utf8 => text.len(),
    });
  }
  //fast path
  if let Some(val) = value.as_string() {
    return Ok(val.to_string()?.len());
  }

  if let Some(array) = value.as_array() {
    for val in array.iter::<u8>() {
      val.or_throw_msg(&ctx, "array value is not u8")?;
    }

    return Ok(array.len());
  }

  if let Some(obj) = value.as_object()
    && let Some(ob) = ObjectBytes::from_array_buffer(obj)?
  {
    return Ok(ob.as_bytes(&ctx)?.len());
  }

  Err(Exception::throw_message(
    &ctx,
    "value must be typed DataView, Buffer, ArrayBuffer, Uint8Array or string",
  ))
}

fn concat<'js>(ctx: Ctx<'js>, list: Array<'js>, max_length: Given<usize>) -> Result<Value<'js>> {
  let mut bytes = Vec::new();
  let mut total_length = 0;
  let mut length;
  for value in list.iter::<Object<'_>>() {
    let typed_array = TypedArray::<u8>::from_object(value?)?;
    // SAFETY: copied before the iterator advances, which is the only
    // thing here that re-enters JS.
    let bytes_ref: &[u8] = unsafe { typed_array.as_bytes() }.unwrap_or_default();

    length = bytes_ref.len();

    if length == 0 {
      continue;
    }

    if let Some(max_length) = max_length.0 {
      total_length += length;
      if total_length > max_length {
        let diff = max_length - (total_length - length);
        bytes.extend_from_slice(&bytes_ref[0..diff]);
        break;
      }
    }
    bytes.extend_from_slice(bytes_ref);
  }

  Buffer(bytes).into_js(&ctx)
}

fn from<'js>(
  ctx: Ctx<'js>,
  value: Value<'js>,
  offset_or_encoding: Given<Value<'js>>,
  length: Given<usize>,
) -> Result<Value<'js>> {
  let mut encoding: Option<String> = None;
  let mut offset = 0;

  if let Some(offset_or_encoding) = offset_or_encoding.0 {
    if offset_or_encoding.is_string() {
      encoding = Some(offset_or_encoding.get()?);
    } else if offset_or_encoding.is_number() {
      offset = offset_or_encoding.get()?;
    }
  }

  // WARN: This is currently bugged for strings that can't be converted to utf8
  // See https://github.com/quickjs-ng/quickjs/issues/992
  if let Some(string) = get_string(&value)? {
    return Buffer::from_string_encoding(&ctx, string, encoding)?.into_js(&ctx);
  }
  if let Some(bytes) = get_array_bytes(&value, offset, length.0)? {
    return Buffer::from_encoding(&ctx, bytes, encoding)?.into_js(&ctx);
  }

  if let Some(obj) = value.as_object()
    && let Some(ab_bytes) = ObjectBytes::from_array_buffer(obj)?
  {
    let bytes = ab_bytes.as_bytes(&ctx)?;
    let (start, end) = get_start_end_indexes(bytes.len(), length.0, offset);

    //buffers from buffer should be copied
    if obj.get::<_, Option<String>>(PredefinedAtom::Meta)?.as_deref() == Some(stringify!(Buffer)) || encoding.is_some()
    {
      let bytes = bytes.into();
      return Buffer::from_encoding(&ctx, bytes, encoding)?.into_js(&ctx);
    }
    let (array_buffer, _, source_offset) = ab_bytes
      .get_array_buffer()?
      .or_throw_msg(&ctx, ERROR_MSG_NOT_ARRAY_BUFFER)?;
    return Buffer::from_array_buffer_offset_length(&ctx, array_buffer, start + source_offset, end - start);
  }

  if let Some(string) = get_coerced_string(&value) {
    return Buffer::from_string_encoding(&ctx, string, encoding)?.into_js(&ctx);
  }

  Err(Exception::throw_message(
    &ctx,
    "value must be typed DataView, Buffer, ArrayBuffer, Uint8Array or interpretable as string",
  ))
}

fn is_buffer<'js>(ctx: Ctx<'js>, value: Value<'js>) -> Result<bool> {
  if let Some(object) = value.as_object() {
    let constructor = BufferPrimordials::get(&ctx)?;
    return Ok(object.is_instance_of(&constructor.constructor));
  }

  Ok(false)
}

fn is_encoding(value: Value<'_>) -> Result<bool> {
  if let Some(js_string) = value.as_string() {
    let std_string = js_string.to_string()?;
    return Ok(Encoder::from_str(std_string.as_str()).is_ok());
  }

  Ok(false)
}

// Prototype Methods
fn copy<'js>(this: This<Object<'js>>, ctx: Ctx<'js>, target: Value<'js>, args: Rest<Option<usize>>) -> Result<usize> {
  let target = target
    .as_object()
    .and_then(|object| ObjectBytes::from_array_buffer(object).transpose())
    .transpose()?
    .ok_or_else(|| {
      coded(
        &ctx,
        "TypeError",
        "ERR_INVALID_ARG_TYPE",
        "The \"target\" argument must be an instance of Buffer or Uint8Array",
      )
    })?;
  let mut args_iter = args.0.into_iter();
  let target_start = args_iter.next().flatten().unwrap_or_default();
  let source_start = args_iter.next().flatten().unwrap_or_default();
  let source_end = args_iter.next().flatten().unwrap_or_else(|| this.0.len());

  let source_bytes = ObjectBytes::from(&ctx, this.0.as_inner())?;
  let source_bytes = source_bytes.as_bytes(&ctx)?;

  if source_start > source_bytes.len() {
    return Err(Exception::throw_range(
      &ctx,
      "The value of \"sourceStart\" is out of range",
    ));
  }

  // sourceEnd is clamped (not an error), unlike sourceStart above.
  let source_end = source_end.min(source_bytes.len());

  let mut copyable_length = 0;

  if source_start >= source_end {
    return Ok(copyable_length);
  }

  if let Some((array_buffer, target_byte_length, target_byte_offset)) = target.get_array_buffer()? {
    let target_bytes = resolve_view_bytes(&ctx, array_buffer, target_byte_length, target_byte_offset)?;

    if target_start <= target_bytes.len() {
      copyable_length = (source_end - source_start).min(target_bytes.len() - target_start);

      target_bytes[target_start..target_start + copyable_length]
        .copy_from_slice(&source_bytes[source_start..source_start + copyable_length]);
    }
  }

  Ok(copyable_length)
}

fn subarray<'js>(this: This<Object<'js>>, ctx: Ctx<'js>, start: Given<isize>, end: Given<isize>) -> Result<Value<'js>> {
  let view = TypedArray::<u8>::from_object(this.0.clone())?;

  let array_buffer = view.arraybuffer()?;
  let view_offset = this.0.get::<_, isize>("byteOffset")?;
  let view_length = this.0.get::<_, isize>("byteLength")?;

  let start_index = start.0.map_or(0, |s| {
    if s < 0 {
      (view_length + s).max(0)
    } else {
      s.min(view_length)
    }
  });

  let end_index = end.0.map_or(view_length, |e| {
    if e < 0 {
      (view_length + e).max(0)
    } else {
      e.min(view_length)
    }
  });

  let length = (end_index - start_index).max(0) as usize;
  let new_offset = (view_offset + start_index).max(0) as usize;

  Buffer::from_array_buffer_offset_length(&ctx, array_buffer, new_offset, length)
}

fn to_string(
  this: This<Object<'_>>,
  ctx: Ctx<'_>,
  encoding: Given<String>,
  start: Given<i32>,
  end: Given<i32>,
) -> Result<String> {
  let typed_array = TypedArray::<u8>::from_object(this.0)?;
  // SAFETY: the slicing and the encoder are pure Rust; nothing here
  // re-enters script.
  let bytes: &[u8] = unsafe { typed_array.as_bytes() }.unwrap_or_default();

  let start = start.0.map_or(0, |s| s.max(0) as usize).min(bytes.len());
  let end = end.0.map_or(bytes.len(), |e| e.max(0) as usize).min(bytes.len());
  let bytes = &bytes[start..end];

  let encoder = Encoder::from_optional_str(encoding.0.as_deref()).or_throw(&ctx)?;
  encoder.encode_to_string(bytes, true).or_throw(&ctx)
}

fn write<'js>(this: This<Object<'js>>, ctx: Ctx<'js>, string: String, args: Rest<Value<'js>>) -> Result<usize> {
  let (offset, length, encoding) = get_write_parameters(&ctx, &args, this.0.len())?;

  let target = ObjectBytes::from(&ctx, this.0.as_inner())?;

  let mut writable_length = 0;

  if let Some((array_buffer, target_byte_length, target_byte_offset)) = target.get_array_buffer()? {
    let target_bytes = resolve_view_bytes(&ctx, array_buffer, target_byte_length, target_byte_offset)?;

    let encoder = Encoder::from_str(&encoding).or_throw(&ctx)?;

    if encoder.as_label() == "utf-8" {
      let (source_slice, valid_length) = safe_byte_slice(&string, length.min(string.len()));
      writable_length = valid_length;
      target_bytes[offset..offset + writable_length].copy_from_slice(source_slice);
    } else {
      let decode_bytes = encoder.decode_from_string(string).or_throw(&ctx)?;
      writable_length = length.min(decode_bytes.len());
      target_bytes[offset..offset + writable_length].copy_from_slice(&decode_bytes[..writable_length]);
    }
  }

  Ok(writable_length)
}

fn get_write_parameters<'js>(ctx: &Ctx<'js>, args: &Rest<Value<'js>>, len: usize) -> Result<(usize, usize, String)> {
  let mut offset = 0;
  let mut length = len;
  let mut encoding = "utf8".to_owned();

  if let Some(v1) = args.0.first() {
    if let Some(s) = v1.as_string() {
      return Ok((0, len, s.to_string()?));
    }
    offset = v1.as_int().unwrap_or(0) as usize;
    if offset > len {
      return Err(Exception::throw_range(ctx, "The value of \"offset\" is out of range"));
    }
    length = len - offset;
  }

  if let Some(v2) = args.0.get(1) {
    if let Some(s) = v2.as_string() {
      return Ok((offset, len - offset, s.to_string()?));
    }
    length = v2.as_int().map_or(len - offset, |l| (l as usize).min(len - offset));
  }

  if let Some(v3) = args.0.get(2)
    && let Some(s) = v3.as_string()
  {
    encoding = s.to_string()?;
  }

  Ok((offset, length, encoding))
}

fn safe_byte_slice(s: &str, end: usize) -> (&[u8], usize) {
  let bytes = s.as_bytes();

  if bytes.len() <= end {
    return (bytes, bytes.len());
  }

  let valid_end = s.char_indices().map(|(i, _)| i).rfind(|&i| i <= end).unwrap_or(0);

  (&bytes[0..valid_end], valid_end)
}

#[derive(Clone, Copy)]
pub enum Endian {
  Little,
  Big,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NumberKind {
  Int8,
  UInt8,
  Int16,
  UInt16,
  Int32,
  UInt32,
  Float32,
  Float64,
  BigInt,
  BigUInt,
}

impl NumberKind {
  #[must_use]
  pub fn bits(self) -> u8 {
    match self {
      NumberKind::Int8 => 8,
      NumberKind::UInt8 => 8,
      NumberKind::Int16 => 16,
      NumberKind::UInt16 => 16,
      NumberKind::Int32 => 32,
      NumberKind::UInt32 => 32,
      NumberKind::Float32 => 32,
      NumberKind::Float64 => 64,
      NumberKind::BigInt => 64,
      NumberKind::BigUInt => 64,
    }
  }

  #[must_use]
  pub fn is_signed(self) -> bool {
    matches!(self, NumberKind::Int8 | NumberKind::Int16 | NumberKind::Int32)
  }

  #[must_use]
  pub fn prototype(self) -> &'static [(Endian, &'static str, Option<&'static str>)] {
    match self {
      NumberKind::Int8 => &[(Endian::Little, "Int8", None)],
      NumberKind::UInt8 => &[(Endian::Little, "UInt8", Some("Uint8"))],
      NumberKind::Int16 => &[(Endian::Little, "Int16LE", None), (Endian::Big, "Int16BE", None)],
      NumberKind::UInt16 => &[
        (Endian::Little, "UInt16LE", Some("Uint16LE")),
        (Endian::Big, "UInt16BE", Some("Uint16BE")),
      ],
      NumberKind::Int32 => &[(Endian::Little, "Int32LE", None), (Endian::Big, "Int32BE", None)],
      NumberKind::UInt32 => &[
        (Endian::Little, "UInt32LE", Some("Uint32LE")),
        (Endian::Big, "UInt32BE", Some("Uint32BE")),
      ],
      NumberKind::Float32 => &[(Endian::Little, "FloatLE", None), (Endian::Big, "FloatBE", None)],
      NumberKind::Float64 => &[(Endian::Little, "DoubleLE", None), (Endian::Big, "DoubleBE", None)],
      NumberKind::BigInt => &[(Endian::Little, "BigInt64LE", None), (Endian::Big, "BigInt64BE", None)],
      NumberKind::BigUInt => &[
        (Endian::Little, "BigUInt64LE", Some("BigUint64LE")),
        (Endian::Big, "BigUInt64BE", Some("BigUint64BE")),
      ],
    }
  }
}

iterable_enum!(
  NumberKind, Int8, UInt8, Int16, UInt16, Int32, UInt32, Float32, Float64, BigInt, BigUInt
);

#[allow(clippy::too_many_arguments)]
fn write_buf<'js>(
  this: &This<Object<'js>>,
  ctx: &Ctx<'js>,
  value: &Value<'js>,
  offset: &Given<usize>,
  endian: Endian,
  kind: NumberKind,
) -> Result<usize> {
  let offset = offset.0.unwrap_or_default();

  // Extract and convert value
  let (byte_count, bytes) = match kind {
    NumberKind::BigInt => {
      let Some(bigint) = value.as_big_int() else {
        return Err(Exception::throw_type(ctx, "Expected BigInt"));
      };
      let (byte_count, val) = (8, bigint.clone().to_i64().or_throw(ctx)? as u64);
      (byte_count, endian_bytes(val, endian))
    },
    NumberKind::BigUInt => {
      return Err(Exception::throw_type(ctx, "Uint64 is not supported"));
    },
    NumberKind::Float32 => {
      let Some(float_val) = value.as_float() else {
        return Err(Exception::throw_type(ctx, "Expected number"));
      };
      match endian {
        Endian::Big => (4, (float_val as f32).to_bits().to_be_bytes().to_vec()),
        Endian::Little => (4, (float_val as f32).to_bits().to_le_bytes().to_vec()),
      }
    },
    NumberKind::Float64 => {
      let Some(float_val) = value.as_float() else {
        return Err(Exception::throw_type(ctx, "Expected number"));
      };
      match endian {
        Endian::Big => (8, float_val.to_bits().to_be_bytes().to_vec()),
        Endian::Little => (8, float_val.to_bits().to_le_bytes().to_vec()),
      }
    },
    NumberKind::Int8
    | NumberKind::UInt8
    | NumberKind::Int16
    | NumberKind::UInt16
    | NumberKind::Int32
    | NumberKind::UInt32 => {
      let Some(int_val) = value.as_number() else {
        return Err(Exception::throw_type(ctx, "Expected number"));
      };
      let int_val = int_val as i64;
      let bit_mask = (1i64 << kind.bits()) - 1;
      let max_val = if kind.is_signed() {
        (1i64 << (kind.bits() - 1)) - 1
      } else {
        bit_mask
      };
      let min_val = if kind.is_signed() { -max_val - 1 } else { 0 };

      if int_val < min_val || int_val > max_val {
        return Err(Exception::throw_range(ctx, "Value out of range"));
      }

      let masked = int_val & bit_mask;
      (
        (kind.bits() / 8) as usize,
        shifted_bytes(masked as u64, kind.bits(), endian),
      )
    },
  };

  if offset >= this.0.len() || offset + byte_count > this.0.len() {
    return Err(Exception::throw_range(ctx, "The specified offset is out of range"));
  }

  let target = ObjectBytes::from(ctx, this.0.as_inner())?;
  let mut writable_length = 0;

  if let Some((array_buffer, target_byte_length, target_byte_offset)) = target.get_array_buffer()? {
    let target_bytes = resolve_view_bytes(ctx, array_buffer, target_byte_length, target_byte_offset)?;

    writable_length = offset + bytes.len();
    target_bytes[offset..writable_length].copy_from_slice(&bytes);
  }

  Ok(writable_length)
}

fn read_buf<'js>(
  this: &This<Object<'js>>,
  ctx: &Ctx<'js>,
  offset: &Given<usize>,
  endian: Endian,
  kind: NumberKind,
) -> Result<Value<'js>> {
  // Retrieve the array buffer
  let target = ObjectBytes::from(ctx, this.0.as_inner())?;
  let Some((array_buffer, target_byte_length, target_byte_offset)) = target.get_array_buffer()? else {
    return Err(Exception::throw_message(ctx, ERROR_MSG_NOT_ARRAY_BUFFER));
  };
  let target_bytes = resolve_view_bytes(ctx, array_buffer, target_byte_length, target_byte_offset)?;

  // Enforce the bounds
  let start = offset.0.unwrap_or_default();
  let end = start + (kind.bits() / 8) as usize;
  if end > target_bytes.len() {
    return Err(Exception::throw_range(ctx, "The value of \"offset\" is out of range"));
  }

  let bytes = &target_bytes[start..end];
  macro_rules! number {
    ($number:ty) => {{
      let raw = bytes.try_into().or_throw(ctx)?;
      match endian {
        Endian::Big => <$number>::from_be_bytes(raw),
        Endian::Little => <$number>::from_le_bytes(raw),
      }
    }};
  }

  let value = match kind {
    NumberKind::BigInt => {
      let value = number!(i64);
      Value::new_big_int(ctx.clone(), value)?
    },
    NumberKind::BigUInt => {
      return Err(Exception::throw_type(ctx, "Uint64 is not supported"));
    },
    NumberKind::Float32 => {
      let value = number!(f32);
      Value::new_float(ctx.clone(), f64::from(value))
    },
    NumberKind::Float64 => {
      let value = number!(f64);
      Value::new_float(ctx.clone(), value)
    },
    NumberKind::Int8 => {
      let value = number!(i8);
      Value::new_int(ctx.clone(), i32::from(value))
    },
    NumberKind::UInt8 => {
      let value = number!(u8);
      Value::new_int(ctx.clone(), i32::from(value))
    },
    NumberKind::Int16 => {
      let value = number!(i16);
      Value::new_int(ctx.clone(), i32::from(value))
    },
    NumberKind::UInt16 => {
      let value = number!(u16);
      Value::new_int(ctx.clone(), i32::from(value))
    },
    NumberKind::Int32 => {
      let value = number!(i32);
      Value::new_int(ctx.clone(), value)
    },
    NumberKind::UInt32 => {
      let value = number!(u32);
      Value::new_float(ctx.clone(), f64::from(value))
    },
  };
  Ok(value)
}

fn endian_bytes(value: u64, endian: Endian) -> Vec<u8> {
  match endian {
    Endian::Big => value.to_be_bytes(),
    Endian::Little => value.to_le_bytes(),
  }
  .to_vec()
}

fn shifted_bytes(mut val: u64, bits: u8, endian: Endian) -> Vec<u8> {
  let byte_count = (bits / 8) as usize;
  let mut bytes = vec![0u8; byte_count];

  #[allow(clippy::needless_range_loop)]
  for i in 0..byte_count {
    let shift = match endian {
      Endian::Big => (byte_count - 1 - i) * 8,
      Endian::Little => i * 8,
    };
    bytes[i] = (val >> shift) as u8;
    val &= !(0xFF << shift); // Clear processed bits
  }
  bytes
}

/// Raw `QuickJS` entry point for `Buffer.from` with a zero-Rust-alloc
/// fast path for `Buffer.from(utf8String)`. All other overloads delegate to `from`.
unsafe extern "C" fn buffer_from_cfunc(
  raw_ctx: *mut qjs::JSContext,
  _this: qjs::JSValue,
  argc: std::ffi::c_int,
  argv: *mut qjs::JSValue,
) -> qjs::JSValue {
  let Some(nn) = std::ptr::NonNull::new(raw_ctx) else {
    return qjs::JS_EXCEPTION;
  };
  let ctx = unsafe { Ctx::from_raw(nn) };
  if argc >= 1 && !argv.is_null() {
    let arg0 = unsafe { *argv };
    let tag0 = unsafe { qjs::JS_VALUE_GET_TAG(arg0) };
    let no_encoding = argc == 1 || unsafe { qjs::JS_VALUE_GET_TAG(*argv.add(1)) } == qjs::JS_TAG_UNDEFINED;
    if no_encoding && (tag0 == qjs::JS_TAG_STRING || tag0 == qjs::JS_TAG_STRING_ROPE) {
      let Ok(primordials) = BufferPrimordials::get(&ctx) else {
        return qjs::JS_EXCEPTION;
      };
      let proto_raw = primordials.prototype.as_raw();
      let mut len: qjs::size_t = 0;
      let ptr = unsafe { qjs::JS_ToCStringLen2(raw_ctx, &raw mut len, arg0, false) };
      if ptr.is_null() {
        return qjs::JS_EXCEPTION;
      }
      let ab = unsafe { qjs::JS_NewArrayBufferCopy(raw_ctx, ptr.cast::<u8>(), len) };
      unsafe { qjs::JS_FreeCString(raw_ctx, ptr) };
      if unsafe { qjs::JS_VALUE_GET_NORM_TAG(ab) } == qjs::JS_TAG_EXCEPTION {
        return qjs::JS_EXCEPTION;
      }
      let mut args = [ab];
      let ta = unsafe {
        qjs::JS_NewTypedArray(
          raw_ctx,
          1,
          args.as_mut_ptr(),
          qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8,
        )
      };
      unsafe { qjs::JS_FreeValue(raw_ctx, ab) };
      if unsafe { qjs::JS_VALUE_GET_NORM_TAG(ta) } == qjs::JS_TAG_EXCEPTION {
        return qjs::JS_EXCEPTION;
      }
      if unsafe { qjs::JS_SetPrototype(raw_ctx, ta, proto_raw) } < 0 {
        unsafe { qjs::JS_FreeValue(raw_ctx, ta) };
        return qjs::JS_EXCEPTION;
      }
      return ta;
    }
  }
  let val0 = if argc >= 1 && !argv.is_null() {
    let raw = unsafe { *argv };
    let dup = if unsafe { qjs::JS_VALUE_HAS_REF_COUNT(raw) } {
      unsafe { qjs::JS_DupValue(raw_ctx, raw) }
    } else {
      raw
    };
    unsafe { Value::from_raw(ctx.clone(), dup) }
  } else {
    Value::new_undefined(ctx.clone())
  };
  let val1 = if argc >= 2 && !argv.is_null() {
    let raw = unsafe { *argv.add(1) };
    if unsafe { qjs::JS_VALUE_GET_TAG(raw) } == qjs::JS_TAG_UNDEFINED {
      Given(None)
    } else {
      let dup = if unsafe { qjs::JS_VALUE_HAS_REF_COUNT(raw) } {
        unsafe { qjs::JS_DupValue(raw_ctx, raw) }
      } else {
        raw
      };
      Given(Some(unsafe { Value::from_raw(ctx.clone(), dup) }))
    }
  } else {
    Given(None)
  };
  let val2 = if argc >= 3 && !argv.is_null() {
    let raw = unsafe { *argv.add(2) };
    if unsafe { qjs::JS_VALUE_GET_TAG(raw) } == qjs::JS_TAG_UNDEFINED {
      Given(None)
    } else {
      let dup = if unsafe { qjs::JS_VALUE_HAS_REF_COUNT(raw) } {
        unsafe { qjs::JS_DupValue(raw_ctx, raw) }
      } else {
        raw
      };
      let v = unsafe { Value::from_raw(ctx.clone(), dup) };
      match rquickjs::FromJs::from_js(&ctx, v) {
        Ok(n) => Given(Some(n)),
        Err(e) => {
          let _ = Exception::throw_type(&ctx, &e.to_string());
          return qjs::JS_EXCEPTION;
        },
      }
    }
  } else {
    Given(None)
  };
  match from(ctx, val0, val1, val2) {
    // The engine takes a reference of its own. A `Value` that is forgotten would
    // keep the whole realm: it holds on to its context as well.
    Ok(val) => unsafe { qjs::JS_DupValue(raw_ctx, val.as_raw()) },
    Err(_) => qjs::JS_EXCEPTION,
  }
}

/// Give an object a property of its own, as assigning to it does unless what it
/// inherits is frozen: `Uint8Array` has a `from` and a `subarray` as well.
pub(crate) fn define<'js>(object: &Object<'js>, name: impl IntoAtom<'js>, value: impl IntoJs<'js>) -> Result<()> {
  let own = Property::from(value.into_js(object.ctx())?);
  object.prop(name, own.writable().configurable().enumerable())
}

pub(crate) fn set_prototype<'js>(ctx: &Ctx<'js>, constructor: Object<'js>) -> Result<()> {
  define(&constructor, "alloc", Func::from(alloc))?;
  define(&constructor, "allocUnsafe", Func::from(alloc_unsafe))?;
  define(&constructor, "allocUnsafeSlow", Func::from(alloc_unsafe))?;
  define(&constructor, "byteLength", Func::from(byte_length))?;
  define(&constructor, "concat", Func::from(concat))?;
  let from_raw = unsafe {
    qjs::JS_NewCFunction2(
      ctx.as_raw().as_ptr(),
      Some(buffer_from_cfunc),
      c"from".as_ptr(),
      1,
      qjs::JSCFunctionEnum_JS_CFUNC_generic,
      0,
    )
  };
  define(&constructor, PredefinedAtom::From, unsafe {
    Value::from_raw(ctx.clone(), from_raw)
  })?;
  define(&constructor, "isBuffer", Func::from(is_buffer))?;
  define(&constructor, "isEncoding", Func::from(is_encoding))?;

  let prototype: &Object<'_> = &constructor.get(PredefinedAtom::Prototype)?;
  define(prototype, "copy", Func::from(copy))?;
  define(prototype, "subarray", Func::from(subarray))?;
  define(prototype, PredefinedAtom::ToString, Func::from(to_string))?;
  define(prototype, "write", Func::from(write))?;

  // Set all write and read methods
  for kind in NumberKind::iter() {
    for (endian, name, alias) in kind.prototype() {
      let write_func = Function::new(ctx.clone(), |t, c, v, o| write_buf(&t, &c, &v, &o, *endian, *kind))?;
      let read_func = Function::new(ctx.clone(), |t, c, o| read_buf(&t, &c, &o, *endian, *kind))?;
      if let Some(alias) = alias {
        define(prototype, ["write", alias].concat(), write_func.clone())?;
        define(prototype, ["read", alias].concat(), read_func.clone())?;
      }
      define(prototype, ["write", name].concat(), write_func)?;
      define(prototype, ["read", name].concat(), read_func)?;
    }
  }

  //not assessable from js
  prototype.prop(PredefinedAtom::Meta, stringify!(Buffer))?;

  ctx.globals().set(stringify!(Buffer), constructor)?;

  Ok(())
}

#[cfg(test)]
mod tests {
  use crate::test::{ModuleEvaluator, call_test, test_async_with};

  use crate::buffer::BufferModule;

  #[tokio::test]
  async fn test_subarray() {
    test_async_with(|ctx| {
      Box::pin(async move {
        crate::buffer::init(&ctx).unwrap();
        ModuleEvaluator::eval_rust::<BufferModule>(ctx.clone(), "buffer")
          .await
          .unwrap();

        let data = "hello world".to_string().into_bytes();
        let module = ModuleEvaluator::eval_js(
          ctx.clone(),
          "test",
          r#"
                        import { Buffer } from 'buffer';

                        export async function test(data) {
                            let buffer = Buffer.from(data);
                            let sub = buffer.subarray(6, 11); // "world" part
                            return sub.toString();
                        }
                    "#,
        )
        .await
        .unwrap();
        let result = call_test::<String, _>(&ctx, &module, (data,)).await;
        assert_eq!(result, "world");
      })
    })
    .await;
  }

  #[tokio::test]
  async fn test_subarray_partial() {
    test_async_with(|ctx| {
      Box::pin(async move {
        crate::buffer::init(&ctx).unwrap();
        ModuleEvaluator::eval_rust::<BufferModule>(ctx.clone(), "buffer")
          .await
          .unwrap();

        let data = "hello world".to_string().into_bytes();
        let module = ModuleEvaluator::eval_js(
          ctx.clone(),
          "test",
          r#"
                        import { Buffer } from 'buffer';

                        export async function test(data) {
                            let buffer = Buffer.from(data);
                            let sub = buffer.subarray(0, 5); // "hello" part
                            return sub.toString();
                        }
                    "#,
        )
        .await
        .unwrap();
        let result = call_test::<String, _>(&ctx, &module, (data,)).await;
        assert_eq!(result, "hello");
      })
    })
    .await;
  }

  #[tokio::test]
  async fn test_subarray_out_of_bounds() {
    test_async_with(|ctx| {
      Box::pin(async move {
        crate::buffer::init(&ctx).unwrap();
        ModuleEvaluator::eval_rust::<BufferModule>(ctx.clone(), "buffer")
          .await
          .unwrap();

        let data = "hello world".to_string().into_bytes();
        let module = ModuleEvaluator::eval_js(
          ctx.clone(),
          "test",
          r#"
                        import { Buffer } from 'buffer';

                        export async function test(data) {
                            let buffer = Buffer.from(data);
                            let sub = buffer.subarray(6, 20); // "world" part but goes out of bounds
                            return sub.toString();
                        }
                    "#,
        )
        .await
        .unwrap();
        let result = call_test::<String, _>(&ctx, &module, (data,)).await;
        assert_eq!(result, "world");
      })
    })
    .await;
  }

  #[tokio::test]
  async fn test_read_int_32_be() {
    test_async_with(|ctx| {
      Box::pin(async move {
        crate::buffer::init(&ctx).unwrap();
        ModuleEvaluator::eval_rust::<BufferModule>(ctx.clone(), "buffer")
          .await
          .unwrap();

        let data = "hello world".to_string().into_bytes();
        let module = ModuleEvaluator::eval_js(
          ctx.clone(),
          "test",
          r"
                        import { Buffer } from 'buffer';

                        export async function test(data) {
                            const buf = Buffer.from([1, 2, 3, 4, 0, 0, 0, 0]);
                            return buf.readInt32BE();
                        }
                    ",
        )
        .await
        .unwrap();
        let result = call_test::<i32, _>(&ctx, &module, (data,)).await;
        assert_eq!(result, 0x0102_0304);
      })
    })
    .await;
  }
}
