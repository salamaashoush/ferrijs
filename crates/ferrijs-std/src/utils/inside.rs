//! What the engine knows of an object and does not say: which layout it has, how many hold
//! it, and where its values are.
//!
//! These are its own structures, which another version of it may have otherwise. So they
//! are only read of the version they were written down from, on machines with words of 64
//! bits, and once objects that are made for it look as they should. Where any of that is
//! not so nothing is known, and whoever asks goes the long way. Nothing is written to them.

#![allow(unsafe_code)]

use std::ffi::CStr;

use rquickjs::object::Property;
use rquickjs::{Array, Ctx, JsLifetime, Object, Result, Value, qjs};

use super::raw::Keys;

/// The engine that the structures below are of.
const VERSION: &CStr = c"0.18.0";

/// `JSObject`, up to what an array has.
#[repr(C)]
struct Body {
  link: [usize; 2],
  marks: u16,
  class: u16,
  shape: *const Shape,
  slots: *const qjs::JSValue,
  weak: usize,
  size: usize,
  items: *const qjs::JSValue,
  count: u32,
}

/// `JSShape`, after which are `mask + 1` numbers and then the names.
#[repr(C)]
struct Shape {
  link: [usize; 2],
  marks: u32,
  hash: u32,
  mask: u32,
  size: i32,
  count: i32,
  deleted: i32,
  next: usize,
  proto: usize,
}

/// `JSShapeProperty`
#[repr(C)]
struct Named {
  /// The flags are its top six bits.
  marks: u32,
  name: qjs::JSAtom,
}

/// That the structures are as they are here, and what an array looks like.
#[derive(Clone, Copy)]
pub(crate) struct Inside {
  /// The layout of an array that has its items in a row and nothing besides: every one is
  /// a value and not a getter.
  row: usize,
}

struct Known(Option<Inside>);

// SAFETY: a number.
unsafe impl JsLifetime<'_> for Known {
  type Changed<'to> = Known;
}

unsafe fn body<'a>(object: qjs::JSValue) -> &'a Body {
  unsafe { &*qjs::JS_VALUE_GET_PTR(object).cast::<Body>() }
}

impl Inside {
  pub fn of(ctx: &Ctx<'_>) -> Result<Option<Self>> {
    if let Some(known) = ctx.userdata::<Known>() {
      return Ok(known.0);
    }
    let found = look(ctx)?;
    super::userdata::keep(ctx, Known(found));
    Ok(found)
  }

  /// What tells the layout of an object from all others, for as long as it has it.
  ///
  /// # Safety
  ///
  /// `object` is a live object of a realm that this is of.
  #[inline]
  #[allow(clippy::unused_self)] // To have one says that there is something to be read.
  pub unsafe fn layout(self, object: qjs::JSValue) -> usize {
    unsafe { body(object).shape as usize }
  }

  /// How many references there are to an object.
  ///
  /// # Safety
  ///
  /// The same.
  #[inline]
  #[allow(clippy::unused_self)]
  pub unsafe fn holders(self, object: qjs::JSValue) -> i32 {
    // The last of the header that is before each block.
    unsafe { qjs::JS_VALUE_GET_PTR(object).cast::<i32>().sub(1).read() }
  }

  #[inline]
  pub const fn is_row(self, layout: usize) -> bool {
    layout == self.row
  }

  /// The items of an array whose layout [`Self::is_row`]. Its length may be past them.
  ///
  /// # Safety
  ///
  /// The same, and nothing that may change the array happens while they are looked at.
  #[inline]
  pub unsafe fn items<'a>(self, array: qjs::JSValue) -> &'a [qjs::JSValue] {
    let body = unsafe { body(array) };
    if body.count == 0 {
      return &[];
    }
    unsafe { std::slice::from_raw_parts(body.items, body.count as usize) }
  }

  /// The values of an object, or the length of an array in a row, in the order of the names of its layout.
  ///
  /// # Safety
  ///
  /// As for [`Self::items`], and `count` is of a layout that [`Self::is_plain`], which the
  /// object has.
  #[inline]
  #[allow(clippy::unused_self)]
  pub unsafe fn slots<'a>(self, object: qjs::JSValue, count: usize) -> &'a [qjs::JSValue] {
    if count == 0 {
      return &[];
    }
    unsafe { std::slice::from_raw_parts(body(object).slots, count) }
  }

  /// Whether `keys` are all that an object has, in the order that its values are in, and
  /// each is an ordinary value.
  ///
  /// # Safety
  ///
  /// `object` is a live object of a realm that this is of.
  #[allow(clippy::unused_self)]
  pub unsafe fn is_plain(self, object: qjs::JSValue, keys: &Keys<'_>) -> bool {
    const ORDINARY: u32 = qjs::JS_PROP_C_W_E;
    let shape = unsafe { body(object).shape };
    let (count, deleted) = unsafe { ((*shape).count, (*shape).deleted) };
    if deleted != 0 || usize::try_from(count) != Ok(keys.len()) {
      return false;
    }
    let names = unsafe {
      shape
        .add(1)
        .cast::<u32>()
        .add((*shape).mask as usize + 1)
        .cast::<Named>()
    };
    keys.iter().enumerate().all(|(at, key)| {
      let known = unsafe { &*names.add(at) };
      known.name == key.raw() && known.marks >> 26 == ORDINARY
    })
  }
}

fn is_number(value: &qjs::JSValue, number: i32) -> bool {
  // SAFETY: a value, of which the tag is looked at first.
  unsafe { qjs::JS_VALUE_GET_TAG(*value) == qjs::JS_TAG_INT && qjs::JS_VALUE_GET_INT(*value) == number }
}

fn look(ctx: &Ctx<'_>) -> Result<Option<Inside>> {
  // SAFETY: a text that is always there.
  let version = unsafe { CStr::from_ptr(qjs::JS_GetVersion()) };
  if version != VERSION || !cfg!(target_pointer_width = "64") || size_of::<qjs::JSValue>() != 16 {
    return Ok(None);
  }
  let make = |names: [&str; 2]| {
    let object = Object::new(ctx.clone())?;
    for (name, value) in names.into_iter().zip([71, 72]) {
      object.prop(name, Property::from(value).enumerable().writable().configurable())?;
    }
    Ok::<_, rquickjs::Error>(object.into_value())
  };
  let (one, same, other) = (make(["a", "b"])?, make(["a", "b"])?, make(["a", "c"])?);
  let array: Array<'_> = Array::new(ctx.clone())?;
  let empty = array.as_value().as_raw();
  // SAFETY: a live array and objects of that version, whose structures these are.
  let inside = unsafe {
    let inside = Inside {
      row: body(empty).shape as usize,
    };
    let engine = super::raw::Engine::new(ctx);
    let keys = super::raw::Ref::from_raw(engine, one.as_raw()).keys(false)?;
    let layout = |value: &Value<'_>| inside.layout(value.as_raw());
    let is_laid_out = layout(&one) == layout(&same) && layout(&one) != layout(&other);
    if !is_laid_out || !inside.is_plain(one.as_raw(), &keys) || inside.is_plain(other.as_raw(), &keys) {
      return Ok(None);
    }
    let slots = inside.slots(one.as_raw(), 2);
    let before = inside.holders(one.as_raw());
    let held = one.clone();
    let after = inside.holders(one.as_raw());
    drop(held);
    if !is_number(&slots[0], 71) || !is_number(&slots[1], 72) || (before, after) != (1, 2) {
      return Ok(None);
    }
    inside
  };
  for (at, number) in [81, 82, 83].into_iter().enumerate() {
    array.set(at, number)?;
  }
  // SAFETY: as above.
  let items = unsafe { inside.items(array.as_value().as_raw()) };
  let is_row = inside.is_row(unsafe { inside.layout(array.as_value().as_raw()) });
  let length = unsafe { inside.slots(array.as_value().as_raw(), 1) };
  let fits = is_number(&length[0], 3)
    && items.len() == 3
    && items.iter().zip(81..).all(|(item, number)| is_number(item, number));
  Ok((is_row && fits).then_some(inside))
}

#[cfg(test)]
mod tests {
  use super::Inside;

  /// Without it messages are slower and nothing else tells. An engine that fails here has
  /// other structures, or another version: write them down anew.
  #[test]
  fn the_engine_is_the_one_that_is_known() {
    let runtime = rquickjs::Runtime::new().expect("runtime");
    let context = rquickjs::Context::full(&runtime).expect("context");
    context.with(|ctx| assert!(Inside::of(&ctx).expect("looks").is_some()));
  }
}
