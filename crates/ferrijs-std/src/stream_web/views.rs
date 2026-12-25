//! Memory and the views on it, as the engine has them and not as a script may
//! have changed them.

#![allow(unsafe_code)]

use rquickjs::{Coerced, Ctx, FromJs as _, Object, Result, Value, qjs};

use super::W;
use crate::node::check;
use crate::utils::raw::{Own, Ref};

/// The functions of the engine that nothing else reaches.
pub(super) struct Views<'js> {
  buffer: Value<'js>,
  transfer: Value<'js>,
  detached: Value<'js>,
  length: Value<'js>,
  data_view: Value<'js>,
  view_buffer: Value<'js>,
  view_offset: Value<'js>,
  view_length: Value<'js>,
}

impl<'js> Views<'js> {
  pub fn new(ctx: &Ctx<'js>) -> Result<Self> {
    let reflect: Object<'js> = ctx.globals().get("Object")?;
    let describe: rquickjs::Function<'js> = reflect.get("getOwnPropertyDescriptor")?;
    let part = |class: &str| -> Result<(Value<'js>, Object<'js>)> {
      let class: Object<'js> = ctx.globals().get(class)?;
      Ok((class.clone().into_value(), class.get("prototype")?))
    };
    let getter = |of: &Object<'js>, name: &str| -> Result<Value<'js>> {
      describe.call::<_, Object<'js>>((of.clone(), name))?.get("get")
    };
    let (buffer, buffers) = part("ArrayBuffer")?;
    let (data_view, views) = part("DataView")?;
    Ok(Self {
      buffer,
      transfer: buffers.get("transfer")?,
      detached: getter(&buffers, "detached")?,
      length: getter(&buffers, "byteLength")?,
      data_view,
      view_buffer: getter(&views, "buffer")?,
      view_offset: getter(&views, "byteOffset")?,
      view_length: getter(&views, "byteLength")?,
    })
  }
}

/// Which class of view: an engine's number for a typed array, or a `DataView`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Class(i32);

const DATA_VIEW: Class = Class(-1);
pub(super) const UINT8: Class = Class(crate::utils::raw::UINT8);

pub(super) struct View<'a> {
  pub buffer: Own<'a>,
  pub offset: usize,
  /// In bytes.
  pub length: usize,
  /// The bytes of one element.
  pub element: usize,
  pub class: Class,
}

fn ask<'a>(w: W<'a, '_>, function: &'a Value<'_>, on: Ref<'_, '_>) -> Result<Own<'a>> {
  Ref::of(function).call(w.here(on), &[])
}

fn whole_of(number: &Own<'_>) -> usize {
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A length of the engine's.
  let length = number.by_ref().as_number().unwrap_or(0.0) as usize;
  length
}

/// What `value` is a view of; `None` if it is not one.
pub(super) fn view<'a>(w: W<'a, '_>, value: Ref<'_, '_>) -> Result<Option<View<'a>>> {
  if !value.is_object() {
    return Ok(None);
  }
  let engine = w.engine();
  // SAFETY: a live value of this context, and room for what is answered.
  let class = unsafe { qjs::JS_GetTypedArrayType(value.raw()) };
  if class >= 0 {
    let (mut offset, mut length, mut element) = (0, 0, 0);
    // SAFETY: as above.
    let buffer = unsafe {
      let ctx = engine.raw();
      qjs::JS_GetTypedArrayBuffer(ctx, value.raw(), &raw mut offset, &raw mut length, &raw mut element)
    };
    let buffer = engine.plain(buffer);
    if !buffer.by_ref().is_object() {
      return Err(rquickjs::Error::Exception);
    }
    return Ok(Some(View {
      buffer,
      offset: usize::try_from(offset).unwrap_or(0),
      length: usize::try_from(length).unwrap_or(0),
      element: usize::try_from(element).unwrap_or(1),
      class: Class(class),
    }));
  }
  let views = &w.s.views;
  let buffer = match ask(w, &views.view_buffer, value) {
    Ok(buffer) => buffer,
    Err(error) => {
      // No `DataView` either.
      drop(w.caught(error)?);
      return Ok(None);
    },
  };
  Ok(Some(View {
    buffer,
    offset: whole_of(&ask(w, &views.view_offset, value)?),
    length: whole_of(&ask(w, &views.view_length, value)?),
    element: 1,
    class: DATA_VIEW,
  }))
}

/// The view an argument is to be.
pub(super) fn wanted<'a>(w: W<'a, '_>, value: Ref<'_, '_>, name: &str) -> Result<View<'a>> {
  view(w, value)?.ok_or_else(|| {
    check::invalid_type(
      w.ctx,
      name,
      "an instance of Buffer, TypedArray, or DataView",
      &value.to_value(w.ctx),
    )
  })
}

/// A new view of a class, over `length` bytes of `buffer`.
pub(super) fn make<'a>(
  w: W<'a, '_>,
  class: Class,
  buffer: Ref<'_, '_>,
  offset: usize,
  length: usize,
  element: usize,
) -> Result<Own<'a>> {
  #[allow(clippy::cast_precision_loss)] // No memory is that large.
  let number = |of: usize| w.engine().number(of as f64);
  let (offset, count) = (number(offset), number(length / element.max(1)));
  let args = [w.here(buffer), offset.by_ref(), count.by_ref()];
  if class == DATA_VIEW {
    return Ref::of(&w.s.views.data_view).construct(&args);
  }
  let mut raw = args.map(Ref::raw);
  #[allow(clippy::cast_sign_loss, clippy::unnecessary_cast)] // The engine's own number, never negative.
  let kind = class.0 as qjs::JSTypedArrayEnum;
  // SAFETY: a live context, whose values the call borrows.
  let made = unsafe { qjs::JS_NewTypedArray(w.engine().raw(), 3, raw.as_mut_ptr(), kind) };
  let made = w.engine().plain(made);
  if made.by_ref().is_object() {
    Ok(made)
  } else {
    Err(rquickjs::Error::Exception)
  }
}

pub(super) fn bytes_of<'a>(w: W<'a, '_>, buffer: Ref<'_, '_>, offset: usize, length: usize) -> Result<Own<'a>> {
  make(w, UINT8, buffer, offset, length, 1)
}

/// `TransferArrayBuffer`: the same memory in a buffer of its own, with none left
/// in this one.
pub(super) fn transfer<'a>(w: W<'a, '_>, buffer: Ref<'_, '_>) -> Result<Own<'a>> {
  ask(w, &w.s.views.transfer, buffer)
}

pub(super) fn is_buffer(value: Ref<'_, '_>) -> bool {
  // SAFETY: only looked at.
  unsafe { qjs::JS_IsArrayBuffer(value.raw()) }
}

pub(super) fn is_detached(w: W<'_, '_>, buffer: Ref<'_, '_>) -> Result<bool> {
  Ok(ask(w, &w.s.views.detached, buffer)?.by_ref().is_true())
}

pub(super) fn length_of(w: W<'_, '_>, buffer: Ref<'_, '_>) -> Result<usize> {
  Ok(whole_of(&ask(w, &w.s.views.length, buffer)?))
}

/// New memory. The engine makes it, under the limit it has.
pub(super) fn allocate<'a>(w: W<'a, '_>, length: usize) -> Result<Own<'a>> {
  #[allow(clippy::cast_precision_loss)] // No memory is that large.
  let length = w.engine().number(length as f64);
  Ref::of(&w.s.views.buffer).construct(&[length.by_ref()])
}

/// Copy `count` bytes from one buffer into another.
pub(super) fn copy(
  w: W<'_, '_>,
  (to, to_offset): (Ref<'_, '_>, usize),
  (from, from_offset): (Ref<'_, '_>, usize),
  count: usize,
) -> Result<()> {
  if count == 0 {
    return Ok(());
  }
  let start = |buffer: Ref<'_, '_>, offset: usize| -> Result<*mut u8> {
    let mut size = 0;
    // SAFETY: a live context and a value of it.
    let start = unsafe { qjs::JS_GetArrayBuffer(w.engine().raw(), &raw mut size, buffer.raw()) };
    if start.is_null() {
      return Err(rquickjs::Error::Exception);
    }
    let size = usize::try_from(size).unwrap_or(0);
    if offset.checked_add(count).is_none_or(|end| end > size) {
      return Err(w.invalid_state("The view is outside of its buffer"));
    }
    // SAFETY: within the memory, as just checked.
    Ok(unsafe { start.add(offset) })
  };
  let from = start(from, from_offset)?;
  let to = start(to, to_offset)?;
  // SAFETY: `count` bytes from either are within their buffers; they may overlap.
  unsafe { std::ptr::copy(from, to, count) };
  Ok(())
}

/// `CloneAsUint8Array`
pub(super) fn clone<'a>(w: W<'a, '_>, value: Ref<'_, '_>) -> Result<Own<'a>> {
  let from = wanted(w, value, "chunk")?;
  let memory = allocate(w, from.length)?;
  copy(
    w,
    (memory.by_ref(), 0),
    (from.buffer.by_ref(), from.offset),
    from.length,
  )?;
  bytes_of(w, memory.by_ref(), 0, from.length)
}

/// `[EnforceRange] unsigned long long`
pub(super) fn whole(w: W<'_, '_>, value: Ref<'_, '_>, name: &str) -> Result<usize> {
  let number = Coerced::<f64>::from_js(w.ctx, value.to_value(w.ctx))?.0.trunc();
  if !(0.0..=9_007_199_254_740_991.0).contains(&number) {
    let value = value.to_value(w.ctx);
    return Err(crate::node::throw_error(
      w.ctx,
      "TypeError",
      Some("ERR_OUT_OF_RANGE"),
      &format!(
        "The value of \"{name}\" is out of range. It must be >= 0 && <= 9007199254740991. Received {}",
        crate::node::render::text_of(&value).unwrap_or_default()
      ),
    ));
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and within range.
  let number = number as usize;
  Ok(number)
}

/// The arguments of `reader.read(view, { min })`, and how many bytes the least is.
pub(super) fn to_fill<'a>(w: W<'a, '_>, value: Ref<'_, '_>, options: Ref<'_, '_>) -> Result<(View<'a>, usize)> {
  let view = wanted(w, value, "view")?;
  let least = match w.dictionary(options, "options")? {
    Some(options) => w.get(options.by_ref(), &w.s.n.min)?,
    None => w.undefined(),
  };
  if is_detached(w, view.buffer.by_ref())? {
    return Err(w.invalid_state("Viewed ArrayBuffer is detached"));
  }
  if view.length == 0 || length_of(w, view.buffer.by_ref())? == 0 {
    return Err(w.invalid_state("View or Viewed ArrayBuffer is zero-length or detached"));
  }
  let least = if least.by_ref().is_nullish() {
    1.0
  } else if let Some(least) = least.by_ref().as_number() {
    if least.fract() != 0.0 || !least.is_finite() || least <= 0.0 {
      return Err(w.invalid_value("TypeError", "options.min", w.engine().number(least).by_ref()));
    }
    least
  } else {
    let given = least.into_value(w.ctx);
    return Err(check::invalid_type(w.ctx, "options.min", "of type number", &given));
  };
  #[allow(clippy::cast_precision_loss)] // No memory is that large.
  let most = (view.length / view.element) as f64;
  if least > most {
    let given = w.engine().number(least).into_value(w.ctx);
    let range = if view.class == DATA_VIEW {
      "<= view.byteLength"
    } else {
      "<= view.length"
    };
    return Err(check::out_of_range(w.ctx, "options.min", range, &given));
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and no more than the view.
  let least = least as usize;
  let least = least * view.element;
  Ok((view, least))
}
