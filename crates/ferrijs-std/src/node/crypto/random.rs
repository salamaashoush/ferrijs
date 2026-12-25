//! Random bytes, numbers and UUIDs, after Node 27's
//! `lib/internal/crypto/random.js`.

use rquickjs::{Ctx, IntoJs as _, Object, Result, Value};

use super::{fault::Outcome, job};
use crate::crypto::random;
use crate::node::util::types::{Class, class_of};
use crate::node::{check, coded};
use crate::uncaught::tick;
use crate::utils::alloc::zeroed;
use crate::utils::bytes::ObjectBytes;
use crate::utils::native::{Call, Native};
use crate::utils::raw::Ref;

/// The most that is made at once.
const MOST: f64 = 2_147_483_647.0;

/// What is worth another thread: less is filled faster than one is woken.
const MUCH: usize = 64 * 1024;

pub(super) const BYTES: Native = |call| {
  let ctx = call.ctx();
  let callback = call.arg(1);
  let size = size_of(ctx, &call.arg(0), "size", 1.0, 0.0, MOST)?;
  if !callback.is_undefined() {
    check::function(ctx, &callback, "callback")?;
  }
  let mut bytes = zeroed(ctx, "size", size)?;
  let now = callback.is_undefined() || size < MUCH;
  if now {
    random::fill(&mut bytes);
  }
  let run = move || {
    if !now {
      random::fill(&mut bytes);
    }
    Ok(bytes)
  };
  job(ctx, &callback, run, made)
};

fn made<'js>(ctx: &Ctx<'js>, bytes: Vec<u8>) -> Result<Vec<Value<'js>>> {
  Ok(vec![crate::buffer::Buffer(bytes).into_js(ctx)?])
}

/// `assertSize` and `assertOffset`: a count of elements, in bytes.
fn size_of<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str, each: f64, least: f64, most: f64) -> Result<usize> {
  let Some(count) = value.as_number() else {
    return Err(check::invalid_type(ctx, name, "of type number", value));
  };
  let bytes = count * each;
  if bytes.is_nan() || bytes > most || bytes < least {
    let bytes = Value::new_number(ctx.clone(), bytes);
    return Err(check::out_of_range(
      ctx,
      name,
      &format!(">= {least} && <= {most}"),
      &bytes,
    ));
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
  Ok(bytes as usize)
}

/// A buffer to be filled, and the part of it.
struct Room<'js> {
  object: Object<'js>,
  from: usize,
  to: usize,
}

fn length_of(object: &Object<'_>) -> Result<(usize, usize)> {
  let class = class_of(object.ctx(), object.as_raw());
  let each: usize = match class {
    Class::ArrayBuffer | Class::SharedArrayBuffer | Class::DataView => 1,
    _ => object.get("BYTES_PER_ELEMENT")?,
  };
  Ok((object.get("byteLength")?, each))
}

#[allow(clippy::cast_precision_loss)] // No buffer is that long.
fn room<'js>(ctx: &Ctx<'js>, buffer: &Value<'js>, offset: &Value<'js>, size: &Value<'js>) -> Result<Room<'js>> {
  let object = fillable(ctx, buffer)?;
  let (length, each) = length_of(&object)?;
  let from = if offset.is_undefined() {
    0
  } else {
    size_of(ctx, offset, "offset", each as f64, 0.0, length as f64)?
  };
  let to = if size.is_undefined() {
    length
  } else {
    let size = size_of(ctx, size, "size", each as f64, 0.0, MOST)?;
    if from + size > length {
      let end = Value::new_number(ctx.clone(), (from + size) as f64);
      return Err(check::out_of_range(ctx, "size + offset", &format!("<= {length}"), &end));
    }
    from + size
  };
  Ok(Room { object, from, to })
}

fn fillable<'js>(ctx: &Ctx<'js>, buffer: &Value<'js>) -> Result<Object<'js>> {
  match buffer.as_object() {
    Some(object) if !buffer.is_string() && super::given::is_bytes(buffer)? => Ok(object.clone()),
    _ => Err(check::invalid_type(
      ctx,
      "buf",
      "an instance of ArrayBuffer or ArrayBufferView",
      buffer,
    )),
  }
}

/// Do something with the memory behind a buffer or a view of one. `with_it` must
/// not run script.
pub(crate) fn with_memory<'js, T>(
  ctx: &Ctx<'js>,
  object: &Object<'js>,
  with_it: impl FnOnce(&mut [u8]) -> T,
) -> Result<T> {
  let gone = || rquickjs::Exception::throw_type(ctx, "The buffer is detached");
  let (buffer, length, offset) = ObjectBytes::from_array_buffer(object)?
    .map(|bytes| bytes.get_array_buffer())
    .transpose()?
    .flatten()
    .ok_or_else(gone)?;
  if length == 0 {
    return Ok(with_it(&mut []));
  }
  let memory = buffer.as_raw().ok_or_else(gone)?;
  // SAFETY: within the buffer, which `object` keeps and nothing else looks at
  // before this returns.
  #[allow(unsafe_code)]
  let memory = unsafe { std::slice::from_raw_parts_mut(memory.cast::<u8>().as_ptr().add(offset), length) };
  Ok(with_it(memory))
}

pub(super) const FILL_SYNC: Native = |call| {
  let ctx = call.ctx();
  let Room { object, from, to } = room(ctx, &call.arg(0), &call.arg(1), &call.arg(2))?;
  with_memory(ctx, &object, |memory| random::fill(&mut memory[from..to]))?;
  Ok(object.into_value())
};

pub(super) const FILL: Native = |call| {
  let ctx = call.ctx();
  let buffer = call.arg(0);
  fillable(ctx, &buffer)?;
  let undefined = Value::new_undefined(ctx.clone());
  let (offset, size, callback) = match (call.arg(1), call.arg(2)) {
    (callback, _) if callback.is_function() => (undefined.clone(), undefined, callback),
    (offset, callback) if callback.is_function() => (offset, undefined, callback),
    (offset, size) => (offset, size, call.arg(3)),
  };
  check::function(ctx, &callback, "callback")?;
  let Room { object, from, to } = room(ctx, &buffer, &offset, &size)?;
  // Made aside, as the script may use or give away its own meanwhile.
  let run = move || -> Outcome<Vec<u8>> { Ok(random::bytes(to - from)) };
  job(ctx, &callback, run, move |ctx, bytes| {
    // One that is shorter by now, or gone, has nowhere to put them.
    let _ = with_memory(ctx, &object, |memory| {
      if let Some(room) = memory.get_mut(from..to) {
        room.copy_from_slice(&bytes);
      }
    });
    Ok(vec![object.into_value()])
  })
};

/// The widest range a number is drawn from.
const WIDEST: f64 = 281_474_976_710_655.0;

fn safe_integer<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<f64> {
  match value.as_number() {
    Some(number) if number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0 => Ok(number),
    _ => Err(check::invalid_type(ctx, name, "a safe integer", value)),
  }
}

pub(super) const INT: Native = |call| {
  let ctx = call.ctx();
  let has_least = !(call.arg_ref(1).is_undefined() || call.arg_ref(1).is_function());
  let (least, end, callback) = if has_least {
    (call.arg(0), call.arg(1), call.arg(2))
  } else {
    (Value::new_int(ctx.clone(), 0), call.arg(0), call.arg(1))
  };
  if !callback.is_undefined() {
    check::function(ctx, &callback, "callback")?;
  }
  let (from, to) = (safe_integer(ctx, &least, "min")?, safe_integer(ctx, &end, "max")?);
  if to <= from {
    let range = format!("greater than the value of \"min\" ({from})");
    return Err(check::out_of_range(ctx, "max", &range, &end));
  }
  let range = to - from;
  if range > WIDEST {
    let name = if has_least { "max - min" } else { "max" };
    let range = Value::new_number(ctx.clone(), range);
    return Err(check::out_of_range(ctx, name, &format!("<= {WIDEST}"), &range));
  }
  #[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
  )] // Within 2^48.
  let drawn = Value::new_number(ctx.clone(), random::below(range as u64) as f64 + from);
  if callback.is_undefined() {
    return Ok(drawn);
  }
  let undefined = call.engine().undefined();
  tick(
    ctx,
    |_, args| args[0].call(args[1], &[args[1], args[2]]).map(drop),
    &[Ref::of(&callback), undefined.by_ref(), Ref::of(&drawn)],
  )?;
  call.undefined()
};

fn check_options(call: &Call<'_, '_>) -> Result<()> {
  if let Some(options) = check::options(call.ctx(), &call.arg(0), "options")? {
    let fresh: Value<'_> = options.get("disableEntropyCache")?;
    if !fresh.is_undefined() {
      check::boolean(call.ctx(), &fresh, "options.disableEntropyCache")?;
    }
  }
  Ok(())
}

pub(super) const UUID: Native = |call| {
  check_options(&call)?;
  call.answer(random::uuid())
};

pub(super) const UUID_7: Native = |call| {
  check_options(&call)?;
  call.answer(random::uuid_of_now())
};

/// `getRandomValues`, which the web has as well.
pub(crate) const VALUES: Native = |call| {
  let ctx = call.ctx();
  let array = call.arg(0);
  let class = class_of(ctx, array.as_raw());
  let Some(object) = array.as_object().filter(|_| class.view().is_some()) else {
    let message = "Failed to execute 'getRandomValues' on 'Crypto': 1st argument is not an ArrayBufferView.";
    return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", message));
  };
  if matches!(
    class,
    Class::DataView | Class::Float16Array | Class::Float32Array | Class::Float64Array
  ) {
    let message = "The data argument must be an integer-type TypedArray";
    return Err(crate::exceptions::DOMException::type_mismatch_error(ctx, message));
  }
  let filled = with_memory(ctx, object, |memory| {
    let fits = memory.len() <= 65_536;
    if fits {
      random::fill(memory);
    }
    fits
  })?;
  if !filled {
    let message = "The requested length exceeds 65,536 bytes";
    return Err(crate::exceptions::DOMException::quota_exceeded_error(ctx, message));
  }
  Ok(array)
};
