//! `Buffer`, after Node 27's `lib/buffer.js`.
//!
//! One is a `Uint8Array` whose prototype is `Buffer.prototype`. There is no pool: each has
//! memory of its own, so `buf.buffer` is as long as `buf`.

#![allow(unsafe_code)]

use rquickjs::atom::PredefinedAtom;
use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{ArrayBuffer, Ctx, Function, IntoAtom, IntoJs, JsLifetime, Object, Result, Value, qjs};

use super::coding::{Coding, byte_length, decoded, encoded, fitting, memory, place, text_length};
use super::numbers::{self, out_of_bounds};
use super::search::{self, LONGEST, as_number, needed, to_byte};
use crate::node::check;
use crate::utils::alloc::zeroed;
use crate::utils::native::{Call, Native, apply, class, getter, methods, native};
use crate::utils::primordials::Primordial;
use crate::utils::raw::Ref;
use crate::utils::weight;

#[derive(JsLifetime)]
pub struct BufferPrimordials<'js> {
  prototype: Object<'js>,
}

impl<'js> Primordial<'js> for BufferPrimordials<'js> {
  const LAZY_GLOBAL: Option<&'static str> = Some("Buffer");

  fn new(ctx: &Ctx<'js>) -> Result<Self>
  where
    Self: Sized,
  {
    let constructor: Constructor<'_> = ctx.globals().get("Buffer")?;
    Ok(Self {
      prototype: constructor.get(PredefinedAtom::Prototype)?,
    })
  }
}

/// Bytes for a script, which has them as a `Buffer` without a copy.
pub struct Buffer(pub Vec<u8>);

impl<'js> IntoJs<'js> for Buffer {
  fn into_js(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    over(ctx, &weight::buffer(ctx, self.0)?, None)
  }
}

/// A `Buffer` over all of `memory`, or over so many bytes of it from the first on.
fn over<'js>(ctx: &Ctx<'js>, memory: &ArrayBuffer<'js>, part: Option<(usize, usize)>) -> Result<Value<'js>> {
  view(ctx, Ref::of(memory.as_value()), part)
}

fn view<'js>(ctx: &Ctx<'js>, memory: Ref<'_, '_>, part: Option<(usize, usize)>) -> Result<Value<'js>> {
  let raw = ctx.as_raw().as_ptr();
  let size = |size: usize| match i32::try_from(size) {
    Ok(size) => qjs::JS_MKVAL(qjs::JS_TAG_INT, size),
    Err(_) => qjs::JS_NewFloat64(as_number(size)),
  };
  let (start, length) = part.unwrap_or((0, 0));
  let mut args = [memory.raw(), size(start), size(length)];
  let count = if part.is_some() { 3 } else { 1 };
  let prototype = BufferPrimordials::get(ctx)?.prototype.as_raw();
  // SAFETY: live values of this context, of which the engine takes references of its own.
  unsafe {
    let kind = qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8;
    let made = Value::from_raw(ctx.clone(), qjs::JS_NewTypedArray(raw, count, args.as_mut_ptr(), kind));
    if qjs::JS_IsException(made.as_raw()) || qjs::JS_SetPrototype(raw, made.as_raw(), prototype) < 0 {
      return Err(rquickjs::Error::Exception);
    }
    Ok(made)
  }
}

/// A `Buffer` over part of the memory of `memory`, an `ArrayBuffer` of either kind.
pub(crate) fn over_part<'js>(ctx: &Ctx<'js>, memory: &Value<'js>, start: usize, length: usize) -> Result<Value<'js>> {
  view(ctx, Ref::of(memory), Some((start, length)))
}

fn copied<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Value<'js>> {
  if bytes.len() < weight::SMALL {
    // The engine has room for so little, and counts it itself.
    return over(ctx, &ArrayBuffer::new_copy(ctx.clone(), bytes)?, None);
  }
  weight::check_room(ctx, bytes.len())?;
  Buffer(bytes.to_vec()).into_js(ctx)
}

/// The memory of a typed array of any kind: the whole of it, and which part.
fn part_of<'js>(ctx: &Ctx<'js>, array: Ref<'_, '_>) -> Result<(Value<'js>, usize, usize)> {
  let (mut start, mut length, mut width) = (0, 0, 0);
  // SAFETY: a live value, of which the engine says itself if it is no such array.
  let memory = unsafe {
    let raw = ctx.as_raw().as_ptr();
    let memory = qjs::JS_GetTypedArrayBuffer(raw, array.raw(), &raw mut start, &raw mut length, &raw mut width);
    if qjs::JS_IsException(memory) {
      return Err(rquickjs::Error::Exception);
    }
    Value::from_raw(ctx.clone(), memory)
  };
  Ok((memory, start as usize, length as usize))
}

fn is_typed_array(value: Ref<'_, '_>) -> bool {
  // SAFETY: only looked at.
  value.is_object() && unsafe { qjs::JS_GetTypedArrayType(value.raw()) } >= 0
}

fn is_array_buffer(value: Ref<'_, '_>) -> bool {
  // SAFETY: only looked at.
  value.is_object() && unsafe { qjs::JS_IsArrayBuffer(value.raw()) }
}

/// Whether it is one that realms share, which the engine has another class for.
fn is_shared(value: &Value<'_>) -> Result<bool> {
  let class: Value<'_> = value.ctx().globals().get("SharedArrayBuffer")?;
  let one = value.as_object().zip(class.as_object());
  Ok(one.is_some_and(|(one, class)| one.is_instance_of(class)))
}

/// The bytes of anything over an `ArrayBuffer`, or of one.
pub(crate) fn any_bytes(value: &Value<'_>) -> Result<Option<(*mut u8, usize)>> {
  if let Some(found) = place(Ref::of(value)) {
    return Ok(Some(found));
  }
  let is_one = is_typed_array(Ref::of(value)) || crate::text::is_buffer_source(value) || is_shared(value)?;
  if !is_one {
    return Ok(None);
  }
  let nothing = (std::ptr::null_mut(), 0);
  if is_array_buffer(Ref::of(value)) || is_shared(value)? {
    let mut length = 0;
    // SAFETY: a live value; one whose memory was given away has none.
    unsafe {
      let raw = value.ctx().as_raw().as_ptr();
      let start = qjs::JS_GetArrayBuffer(raw, &raw mut length, value.as_raw());
      if start.is_null() {
        qjs::JS_FreeValue(raw, qjs::JS_GetException(raw));
        return Ok(Some(nothing));
      }
      return Ok(Some((start, length as usize)));
    }
  }
  let bytes = crate::utils::bytes::ObjectBytes::from(value.ctx(), value)?;
  // rquickjs asks whether it is this or that, and leaves the engine's answer pending.
  value.ctx().catch();
  let Some((memory, length, start)) = bytes.get_array_buffer()? else {
    return Ok(Some(nothing));
  };
  let Some(whole) = memory.as_raw() else {
    return Ok(Some((std::ptr::null_mut(), 0)));
  };
  let whole = (whole.as_ptr().cast::<u8>(), whole.len());
  if start + length > whole.1 {
    return Ok(Some((std::ptr::null_mut(), 0)));
  }
  // SAFETY: within the memory, as was just seen.
  Ok(Some((unsafe { whole.0.add(start) }, length)))
}

/// `Buffer.from(string, encoding)`
fn from_text<'js>(ctx: &Ctx<'js>, text: Ref<'_, '_>, coding: Ref<'_, '_>) -> Result<Value<'js>> {
  let coding = Coding::loosely(ctx, coding)?;
  let mut made = None;
  encoded(text, coding, |bytes| {
    made = Some(copied(ctx, bytes)?);
    Ok(())
  })?;
  made.ok_or(rquickjs::Error::Unknown)
}

/// `Number(value)`, and nothing for what is none.
fn number_or(value: Ref<'_, '_>, other: f64) -> Result<f64> {
  if value.is_undefined() {
    return Ok(other);
  }
  let number = value.to_number()?;
  Ok(if number.is_nan() { other } else { number })
}

/// Over the memory that the script has already.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
fn from_memory<'js>(call: &Call<'_, 'js>, memory: Ref<'_, '_>, args: [Ref<'_, '_>; 2]) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let mut size = 0;
  // SAFETY: only its size is asked for; memory that was given away has none.
  unsafe {
    let raw = ctx.as_raw().as_ptr();
    if qjs::JS_GetArrayBuffer(raw, &raw mut size, memory.raw()).is_null() {
      qjs::JS_FreeValue(raw, qjs::JS_GetException(raw));
      size = 0;
    }
  }
  let start = number_or(args[0], 0.0)?;
  let room = as_number(size as usize) - start;
  if room < 0.0 {
    return Err(out_of_bounds(ctx, Some("offset")));
  }
  let length = if args[1].is_undefined() {
    room
  } else {
    number_or(args[1], 0.0)?.max(0.0)
  };
  if length > room {
    return Err(out_of_bounds(ctx, Some("length")));
  }
  if start < 0.0 {
    return Err(out_of_bounds(ctx, Some("offset")));
  }
  view(ctx, memory, Some((start.trunc() as usize, length.trunc() as usize)))
}

/// Of the elements, each as a byte.
fn from_list<'js>(ctx: &Ctx<'js>, list: &Value<'js>, length: f64) -> Result<Value<'js>> {
  let list = Ref::of(list);
  if let Some(bytes) = place(list) {
    // SAFETY: copied at once.
    return copied(ctx, unsafe { memory(bytes) });
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // `zeroed` looks at it.
  let length = if length > 0.0 {
    length.min(LONGEST).trunc() as usize
  } else {
    0
  };
  let mut bytes = zeroed(ctx, "length", length)?;
  for (index, byte) in (0u32..).zip(&mut bytes) {
    let element = list.at(index)?;
    let element = element.by_ref();
    *byte = if element.is_int() {
      element.int().to_le_bytes()[0]
    } else {
      to_byte(element.to_number()?)
    };
  }
  Buffer(bytes).into_js(ctx)
}

fn length_of(object: &Object<'_>) -> Result<Option<f64>> {
  Ok(object.get::<_, Value<'_>>(PredefinedAtom::Length)?.as_number())
}

/// `Buffer.from`, of these arguments.
fn from<'js>(call: &Call<'_, 'js>, value: &Value<'js>, args: [Ref<'_, '_>; 2]) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let given = Ref::of(value);
  if given.is_string() {
    return from_text(ctx, given, args[0]);
  }
  if let Some(object) = value.as_object().filter(|_| !value.is_function()) {
    if is_array_buffer(given) || (!given.is_plain() && is_shared(value)?) {
      return from_memory(call, given, args);
    }
    if place(given).is_some() || value.is_array() {
      return from_list(ctx, value, length_of(object)?.unwrap_or(0.0));
    }
    let method: Value<'js> = object.get("valueOf")?;
    if check::truthy(&method)? {
      let inner = apply(&method, value, &[])?;
      if inner != *value && (inner.is_string() || (inner.is_object() && !inner.is_function())) {
        return from(call, &inner, args);
      }
    }
    let has_memory = |object: &Object<'js>| -> Result<bool> {
      let memory: Value<'js> = object.get("buffer")?;
      Ok(is_array_buffer(Ref::of(&memory)) || is_shared(&memory)?)
    };
    let length: Value<'js> = object.get(PredefinedAtom::Length)?;
    if !length.is_undefined() || has_memory(object)? {
      return from_list(ctx, value, length.as_number().unwrap_or(0.0));
    }
    let kind: Value<'js> = object.get("type")?;
    if kind
      .as_string()
      .is_some_and(|kind| kind.to_string().is_ok_and(|kind| kind == "Buffer"))
    {
      let data: Value<'js> = object.get("data")?;
      if let Some(list) = data.as_array() {
        return from_list(ctx, &data, as_number(list.len()));
      }
    }
    let method: Value<'js> = object.get(PredefinedAtom::SymbolToPrimitive)?;
    if method.is_function() {
      let hint = rquickjs::String::from_str(ctx.clone(), "string")?.into_value();
      let text = apply(&method, value, &[hint])?;
      if text.is_string() {
        return from_text(ctx, Ref::of(&text), args[0]);
      }
    }
  }
  let expected = "of type string or an instance of Buffer, ArrayBuffer, or Array or an Array-like Object";
  Err(check::invalid_type(ctx, "first argument", expected, value))
}

/// A size that a script asks for.
fn size(ctx: &Ctx<'_>, given: Ref<'_, '_>) -> Result<Vec<u8>> {
  let given = given.to_value(ctx);
  let size = match given.as_number() {
    Some(size) if (0.0..=LONGEST).contains(&size) => size,
    Some(_) => {
      return Err(check::out_of_range(
        ctx,
        "size",
        &format!(">= 0 && <= {LONGEST}"),
        &given,
      ));
    },
    None => return Err(check::invalid_type(ctx, "size", "of type number", &given)),
  };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
  zeroed(ctx, "size", size as usize)
}

const STATICS: &[(&str, i32, Native)] = &[
  ("from", 3, |call| {
    from(&call, &call.arg(0), [call.arg_ref(1), call.arg_ref(2)])
  }),
  ("copyBytesFrom", 3, |call| {
    let ctx = call.ctx();
    let array = call.arg_ref(0);
    if !is_typed_array(array) {
      return Err(check::invalid_type(
        ctx,
        "view",
        "an instance of TypedArray",
        &call.arg(0),
      ));
    }
    let count = array
      .get(crate::utils::literal::literal(ctx, "length")?)?
      .by_ref()
      .to_number()?;
    let start = if call.arg_ref(1).is_undefined() {
      0.0
    } else {
      check::integer(ctx, &call.arg(1), "offset", 0.0)?
    };
    let end = if call.arg_ref(2).is_undefined() {
      count
    } else {
      (start + check::integer(ctx, &call.arg(2), "length", 0.0)?).min(count)
    };
    if end <= start {
      return copied(ctx, &[]);
    }
    let (_, _, length) = part_of(ctx, array)?;
    let value = call.arg(0);
    let bytes = any_bytes(&value)?.unwrap_or((std::ptr::null_mut(), 0));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
    let (width, start, end) = (length / count.max(1.0) as usize, start as usize, end as usize);
    // SAFETY: copied at once.
    let bytes = unsafe { memory(bytes) }.get(start * width..end * width);
    copied(ctx, bytes.unwrap_or_default())
  }),
  ("of", 0, |call| {
    let bytes = (0..call.count()).map(|index| Ok(to_byte(call.arg_ref(index).to_number()?)));
    Buffer(bytes.collect::<Result<_>>()?).into_js(call.ctx())
  }),
  ("alloc", 3, |call| {
    let ctx = call.ctx();
    let bytes = size(ctx, call.arg_ref(0))?;
    let is_filled = !bytes.is_empty() && !call.arg_ref(1).is_undefined();
    let made = Buffer(bytes).into_js(ctx)?;
    if is_filled {
      let nothing = call.engine().undefined();
      let args = [call.arg_ref(1), nothing.by_ref(), nothing.by_ref(), call.arg_ref(2)];
      search::fill(&call, &made, args)?;
    }
    Ok(made)
  }),
  // Zeroed all the same: a script has no business seeing what the host had there, and
  // fresh memory comes zeroed anyway.
  ("allocUnsafe", 2, UNFILLED),
  ("allocUnsafeSlow", 2, UNFILLED),
  ("isBuffer", 1, |call| {
    let value = call.arg_ref(0);
    let is_one = value.is_object() && {
      let prototype = BufferPrimordials::get(call.ctx())?.prototype.clone();
      value.inherits(Ref::of(prototype.as_value()))?
    };
    call.answer(is_one)
  }),
  ("isEncoding", 1, |call| {
    let name = call.arg_ref(0);
    let is_one = name.is_string() && Coding::named(crate::utils::chars::Text::of(name)?.bytes()).is_some();
    call.answer(is_one)
  }),
  ("compare", 2, search::COMPARE),
  ("concat", 2, |call| {
    let ctx = call.ctx();
    let list = call.arg(0);
    let Some(list) = list.as_array() else {
      return Err(check::invalid_type(ctx, "list", "an instance of Array", &list));
    };
    let count = u32::try_from(list.len()).unwrap_or(u32::MAX);
    let all = Ref::of(list.as_value());
    let mut whole = 0;
    let limit = call.arg_ref(1);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // `zeroed` looks at it.
    let limit = if limit.is_undefined() || count == 0 {
      None
    } else {
      Some(check::integer(ctx, &call.arg(1), "length", 0.0)? as usize)
    };
    let mut parts = Vec::new();
    for index in 0..count {
      let part = all.at(index)?;
      whole += needed(&call, part.by_ref(), &format!("list[{index}]"))?.1;
      parts.push(part);
    }
    let whole = limit.unwrap_or(whole);
    let mut bytes = zeroed(ctx, "length", whole)?;
    let mut at = 0;
    for part in &parts {
      // SAFETY: copied at once. A getter in the list may have run since it was looked at.
      let part = place(part.by_ref()).map_or(&[][..], |part| unsafe { memory(part) });
      let length = part.len().min(whole - at);
      bytes[at..at + length].copy_from_slice(&part[..length]);
      at += length;
    }
    Buffer(bytes).into_js(ctx)
  }),
  ("byteLength", 2, |call| {
    let ctx = call.ctx();
    let text = call.arg_ref(0);
    if text.is_string() {
      // One it does not know is no error here.
      let coding = Some(call.arg_ref(1)).filter(|coding| coding.is_string());
      let coding = coding.map_or(Ok(Coding::Utf8), |coding| {
        let name = crate::utils::chars::Text::of(coding)?;
        Ok::<_, rquickjs::Error>(Coding::named(name.bytes()).unwrap_or(Coding::Utf8))
      })?;
      return call.answer(as_number(byte_length(text, coding)?));
    }
    let Some((_, length)) = any_bytes(&call.arg(0))? else {
      let expected = "of type string or an instance of Buffer or ArrayBuffer";
      return Err(check::invalid_type(ctx, "string", expected, &call.arg(0)));
    };
    call.answer(as_number(length))
  }),
  ("stringLength", 1, |call| {
    let ctx = call.ctx();
    let given = call.arg(0);
    let is_one = is_typed_array(Ref::of(&given)) || is_array_buffer(Ref::of(&given)) || is_shared(&given)?;
    let Some(bytes) = any_bytes(&given)?.filter(|_| is_one) else {
      let expected = "an instance of ArrayBuffer, Buffer, or TypedArray";
      return Err(check::invalid_type(ctx, "input", expected, &given));
    };
    if !call.arg_ref(1).is_undefined() {
      check::string(ctx, &call.arg(1), "encoding")?;
    }
    let coding = Coding::of(ctx, call.arg_ref(1))?;
    // SAFETY: only looked at, while nothing of a script's runs.
    let length = text_length(unsafe { memory(bytes) }, coding);
    call.answer(as_number(length))
  }),
];

const UNFILLED: Native = |call| {
  let ctx = call.ctx();
  let bytes = size(ctx, call.arg_ref(0))?;
  let alignment = call.arg_ref(1);
  if !alignment.is_undefined() {
    let value = call.arg(1);
    let alignment = check::between(ctx, &value, "alignment", 1.0, f64::from(1 << 30))?;
    if alignment.log2().fract() != 0.0 {
      return Err(check::invalid_value(
        ctx,
        "TypeError",
        "alignment",
        &value,
        "must be a power of two",
      ));
    }
  }
  Buffer(bytes).into_js(ctx)
};

/// A place in the buffer that a script gives, counted from the end where it is negative.
fn adjusted(given: Ref<'_, '_>, length: usize, other: usize) -> Result<usize> {
  if given.is_undefined() {
    return Ok(other);
  }
  let at = if given.is_int() {
    f64::from(given.int())
  } else {
    given.to_number()?.trunc()
  };
  let length_f = as_number(length);
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
  Ok(if at.is_nan() {
    0
  } else if at < 0.0 {
    (at + length_f).max(0.0) as usize
  } else {
    at.min(length_f) as usize
  })
}

const SUBARRAY: Native = |call| {
  let ctx = call.ctx();
  let length = needed(&call, call.this_ref(), "buffer")?.1;
  let start = adjusted(call.arg_ref(0), length, 0)?;
  let end = adjusted(call.arg_ref(1), length, length)?;
  let (memory, offset, length) = part_of(ctx, call.this_ref())?;
  let (start, end) = (start.min(length), end.min(length));
  view(ctx, Ref::of(&memory), Some((offset + start, end.saturating_sub(start))))
};

/// `this.subarray(start, end)`, whosever that is.
const SLICE: Native = |call| {
  let is_own = {
    let prototype = call.this_ref().prototype()?;
    let ours = BufferPrimordials::get(call.ctx())?;
    prototype.by_ref().is_same(Ref::of(ours.prototype.as_value()))
  };
  if is_own {
    return SUBARRAY(call);
  }
  let subarray = crate::utils::literal::literal(call.ctx(), "subarray")?;
  let part = call.this_ref().invoke(subarray, &[call.arg_ref(0), call.arg_ref(1)])?;
  Ok(call.give(part))
};

/// `buf.toString(encoding, start, end)`
const TO_STRING: Native = |call| {
  let ctx = call.ctx();
  let length = needed(&call, call.this_ref(), "buffer")?.1;
  let (mut start, mut end) = (0, length);
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
  if call.count() > 1 {
    let first = number_or(call.arg_ref(1), 0.0)?;
    if first >= as_number(length) && first > 0.0 {
      return call.answer("");
    }
    start = first.max(0.0) as usize;
    let last = call.arg_ref(2);
    if !last.is_undefined() {
      end = number_or(last, 0.0)?.clamp(0.0, as_number(length)) as usize;
    }
    if end <= start {
      return call.answer("");
    }
  }
  let coding = Coding::of(ctx, call.arg_ref(0))?;
  // Where it is now: what came before may have run a script.
  let now = needed(&call, call.this_ref(), "buffer")?;
  // SAFETY: only looked at, while nothing of a script's runs.
  let bytes: &[u8] = unsafe { memory(now) };
  let part = bytes.get(start..end.min(now.1)).unwrap_or_default();
  Ok(call.give(decoded(call.engine(), part, coding)?))
};

/// Write text at `start`, no more than `length` bytes of it and no part of a character.
fn put(call: &Call<'_, '_>, text: Ref<'_, '_>, start: usize, length: usize, coding: Coding) -> Result<usize> {
  if !text.is_string() {
    let message = "argument must be a string";
    return Err(crate::node::coded(
      call.ctx(),
      "TypeError",
      "ERR_INVALID_ARG_TYPE",
      message,
    ));
  }
  let mut written = 0;
  encoded(text, coding, |bytes| {
    let now = needed(call, call.this_ref(), "buffer")?;
    // SAFETY: written at once.
    let room = unsafe { memory(now) }.get_mut(start..).unwrap_or_default();
    let length = length.min(room.len());
    written = fitting(bytes, coding, length);
    room[..written].copy_from_slice(&bytes[..written]);
    Ok(())
  })?;
  Ok(written)
}

/// `buf.write(string, offset, length, encoding)`
const WRITE: Native = |call| {
  let ctx = call.ctx();
  let whole = needed(&call, call.this_ref(), "buffer")?.1;
  let [text, offset, length, mut coding] = [0, 1, 2, 3].map(|index| call.arg_ref(index));
  if offset.is_undefined() {
    return call.answer(as_number(put(&call, text, 0, whole, Coding::Utf8)?));
  }
  let mut start = 0;
  let mut most = whole;
  if offset.is_string() && length.is_undefined() {
    coding = offset;
  } else {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
    let place_of = |index: usize, name: &str| {
      check::between(ctx, &call.arg(index), name, 0.0, as_number(whole)).map(|place| place as usize)
    };
    start = place_of(1, "offset")?;
    most = whole - start;
    if length.is_string() {
      coding = length;
    } else if !length.is_undefined() {
      most = most.min(place_of(2, "length")?);
    }
  }
  let coding = if coding.is_true() {
    Coding::of(ctx, coding)?
  } else {
    Coding::Utf8
  };
  call.answer(as_number(put(&call, text, start, most, coding)?))
};

/// `buf.utf8Slice(start, end)` and its like, which are not documented but called.
fn slice_text<'js>(call: Call<'_, 'js>, coding: Coding) -> Result<Value<'js>> {
  let length = needed(&call, call.this_ref(), "buffer")?.1;
  let place_of = |index: usize, other: usize| -> Result<usize> {
    let place = number_or(call.arg_ref(index), as_number(other))?.trunc();
    if place < 0.0 {
      return Err(outside(&call));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
    Ok(place as usize)
  };
  let start = place_of(0, 0)?;
  let end = place_of(1, length)?.max(start);
  let now = needed(&call, call.this_ref(), "buffer")?;
  // SAFETY: only looked at, while nothing of a script's runs.
  let bytes: &[u8] = unsafe { memory(now) };
  let part = bytes.get(start..end).ok_or_else(|| outside(&call))?;
  Ok(call.give(decoded(call.engine(), part, coding)?))
}

fn outside(call: &Call<'_, '_>) -> rquickjs::Error {
  crate::node::coded(call.ctx(), "RangeError", "ERR_OUT_OF_RANGE", "Index out of range")
}

/// `buf.utf8Write(string, offset, length)` and its like.
fn write_text<'js>(call: Call<'_, 'js>, coding: Coding) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let whole = as_number(needed(&call, call.this_ref(), "buffer")?.1);
  let start = number_or(call.arg_ref(1), 0.0)?.trunc();
  if !(0.0..=whole).contains(&start) {
    return Err(out_of_bounds(ctx, Some("offset")));
  }
  let length = number_or(call.arg_ref(2), whole - start)?.trunc();
  if !(0.0..=whole - start).contains(&length) {
    return Err(out_of_bounds(ctx, Some("length")));
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
  let written = put(&call, call.arg_ref(0), start as usize, length as usize, coding)?;
  call.answer(as_number(written))
}

/// `buf.copy(target, targetStart, sourceStart, sourceEnd)`
const COPY: Native = |call| {
  let ctx = call.ctx();
  let view_of = |value: &Value<'_>, name: &str| {
    let found = any_bytes(value)?.filter(|_| !is_array_buffer(Ref::of(value)));
    found.ok_or_else(|| check::invalid_type(ctx, name, "an instance of Buffer or Uint8Array", value))
  };
  let (source, target) = (call.this(), call.arg(0));
  let from = view_of(&source, "source")?;
  let into = view_of(&target, "target")?;
  // A whole number, down from one that is none, or 0 for what is no number.
  let whole = |index: usize, other: f64| -> Result<f64> {
    let given = call.arg_ref(index);
    if given.is_undefined() {
      return Ok(other);
    }
    let number = number_or(given, 0.0)?;
    let is_safe = number.fract() == 0.0 && number.is_finite() || number.abs() <= LONGEST;
    Ok(if is_safe { number.floor() } else { 0.0 })
  };
  let refuse =
    |name: &str, range: &str, given: f64| check::out_of_range(ctx, name, range, &Value::new_number(ctx.clone(), given));
  let into_start = whole(1, 0.0)?;
  if into_start < 0.0 {
    return Err(refuse("targetStart", ">= 0", into_start));
  }
  let start = whole(2, 0.0)?;
  let most = as_number(from.1);
  if !(0.0..=most).contains(&start) {
    return Err(refuse("sourceStart", &format!(">= 0 && <= {most}"), start));
  }
  let end = whole(3, most)?;
  if end < 0.0 {
    return Err(refuse("sourceEnd", ">= 0", end));
  }
  if into_start >= as_number(into.1) || start >= end {
    return call.answer(0);
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
  let (into_start, start, end) = (into_start as usize, start as usize, end.min(most) as usize);
  // Where they are now: what came before may have run a script.
  let (from, into) = (view_of(&source, "source")?, view_of(&target, "target")?);
  let count = end
    .min(from.1)
    .saturating_sub(start)
    .min(into.1.saturating_sub(into_start));
  if count > 0 {
    // SAFETY: within both, which may be the same memory.
    unsafe { std::ptr::copy(from.0.add(start), into.0.add(into_start), count) };
  }
  call.answer(as_number(count))
};

const INSPECT: Native = |call| {
  needed(&call, call.this_ref(), "buffer")?;
  let text = crate::node::render::buffer_text(call.ctx(), &call.this())?;
  call.answer(text)
};

macro_rules! codings {
  ($($coding:ident: $slice:literal, $write:literal);+ $(;)?) => {
    &[$(
      ($slice, 2, |call| slice_text(call, Coding::$coding)),
      ($write, 3, |call| write_text(call, Coding::$coding)),
    )+]
  };
}

const TEXTS: &[(&str, i32, Native)] = codings! {
  Ascii: "asciiSlice", "asciiWrite";
  Base64: "base64Slice", "base64Write";
  Base64Url: "base64urlSlice", "base64urlWrite";
  Latin1: "latin1Slice", "latin1Write";
  Hex: "hexSlice", "hexWrite";
  Ucs2: "ucs2Slice", "ucs2Write";
  Utf8: "utf8Slice", "utf8Write";
};

const METHODS: &[(&str, i32, Native)] = &[
  ("copy", 4, COPY),
  ("write", 4, WRITE),
  ("slice", 2, SLICE),
  ("subarray", 2, SUBARRAY),
  ("toJSON", 0, |call| {
    let ctx = call.ctx();
    let engine = call.engine();
    let this = needed(&call, call.this_ref(), "buffer")?;
    // SAFETY: only looked at: making an array of numbers runs nothing of a script's.
    let list = engine.bytes_list(unsafe { memory(this) })?;
    let json = Object::new(ctx.clone())?;
    json.set("type", "Buffer")?;
    json.set("data", list.into_value(ctx))?;
    call.answer(json)
  }),
];

/// `Buffer(value, encodingOrOffset, length)`, with `new` or without.
const BUFFER: Native = |call| {
  let given = call.arg_ref(0);
  if given.as_number().is_none() {
    return from(&call, &call.arg(0), [call.arg_ref(1), call.arg_ref(2)]);
  }
  if call.arg_ref(1).is_string() {
    return Err(check::invalid_type(
      call.ctx(),
      "string",
      "of type string",
      &call.arg(0),
    ));
  }
  Buffer(size(call.ctx(), given)?).into_js(call.ctx())
};

/// What the methods of `Uint8Array` make their answers with: a `Uint8Array` as it would
/// make it, with the prototype of a `Buffer`. It holds that class.
const PLAIN: Native = |call| {
  let class: Constructor<'_> = call.held_as(1)?;
  let args: Vec<Value<'_>> = call.args(0);
  let made: Object<'_> = class.construct((rquickjs::function::Rest(args),))?;
  made.set_prototype(Some(&BufferPrimordials::get(call.ctx())?.prototype))?;
  Ok(made.into_value())
};

/// Give an object a property of its own, as assigning to it does unless what it inherits
/// is frozen: `Uint8Array` has a `from` and a `subarray` as well.
pub(crate) fn define<'js>(object: &Object<'js>, name: impl IntoAtom<'js>, value: impl IntoJs<'js>) -> Result<()> {
  let own = Property::from(value.into_js(object.ctx())?);
  object.prop(name, own.writable().configurable().enumerable())
}

/// Put the class on `globalThis`.
pub(crate) fn install<'js>(ctx: &Ctx<'js>, base: &Constructor<'js>) -> Result<()> {
  let prototype = Object::new_proto(ctx.clone(), Some(&base.get(PredefinedAtom::Prototype)?))?;
  methods(&prototype, true, METHODS)?;
  methods(&prototype, true, TEXTS)?;
  search::install(&prototype)?;
  numbers::install(&prototype)?;
  let to_string = native(ctx, "toString", 3, &[], TO_STRING)?;
  define(&prototype, PredefinedAtom::ToString, to_string.clone())?;
  define(&prototype, "toLocaleString", to_string)?;
  let custom = rquickjs::Symbol::new_global(ctx.clone(), "nodejs.util.inspect.custom")?;
  let inspect = native(ctx, "inspect", 2, &[], INSPECT)?;
  define(&prototype, custom, inspect.clone())?;
  define(&prototype, "inspect", inspect)?;
  // Older names for `buffer` and `byteOffset`.
  getter(&prototype, true, "parent", |call| own(&call, "buffer"))?;
  getter(&prototype, true, "offset", |call| own(&call, "byteOffset"))?;

  let made = class(ctx, "Buffer", 3, &prototype, &[], BUFFER)?;
  made.set_prototype(base.as_object())?;
  methods(&made, true, STATICS)?;
  define(&made, "poolSize", 64 * 1024)?;
  let plain = class(ctx, "FastBuffer", 0, &prototype, &[base.clone().into_value()], PLAIN)?;
  // Making that class said it was the constructor.
  prototype.prop(
    PredefinedAtom::Constructor,
    Property::from(made.clone()).writable().configurable(),
  )?;
  let species: Function<'js> = native(ctx, "get [Symbol.species]", 0, &[plain.into_value()], |call| {
    Ok(call.held(0))
  })?;
  let symbols: Object<'js> = ctx.globals().get("Symbol")?;
  define_getter(&made, symbols.get("species")?, species)?;
  ctx.globals().set("Buffer", made)
}

/// A member that a `Buffer` has, and `Buffer.prototype` itself has none of.
fn own<'js>(call: &Call<'_, 'js>, name: &'static str) -> Result<Value<'js>> {
  let this = call.this();
  match this.as_object().filter(|_| is_typed_array(Ref::of(&this))) {
    Some(this) => this.get(name),
    None => call.undefined(),
  }
}

/// An accessor under a symbol.
fn define_getter<'js>(object: &Object<'js>, name: Value<'js>, get: Function<'js>) -> Result<()> {
  let ctx = object.ctx();
  let described = Object::new(ctx.clone())?;
  described.set("get", get)?;
  described.set("configurable", true)?;
  let define: Function<'js> = ctx.globals().get::<_, Object<'js>>("Object")?.get("defineProperty")?;
  define.call((object.clone(), name, described))
}
