//! Two things the engine knows of an object and does not say: which layout it has, and
//! how many hold it.
//!
//! Where they are is not written down here. It is looked for once a realm, in objects
//! that are made so that only one place fits, and where that fails nothing is known.

#![allow(unsafe_code)]

use rquickjs::{Ctx, JsLifetime, Object, Result, Value, qjs};

/// Where in an object, in words and in numbers of 32 bits from where it starts.
#[derive(Clone, Copy)]
pub(crate) struct Inside {
  layout: usize,
  holders: isize,
  /// The layout of an array that has its items in a row and nothing besides: every one is
  /// there, and is a value and not a getter.
  row: usize,
}

struct Known(Option<Inside>);

// SAFETY: numbers.
unsafe impl JsLifetime<'_> for Known {
  type Changed<'to> = Known;
}

fn start<T>(value: qjs::JSValue) -> *const T {
  // SAFETY: only asked of objects, which are pointers to blocks aligned for any word.
  unsafe { qjs::JS_VALUE_GET_PTR(value).cast::<T>().cast_const() }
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
  /// `object` is a live object of the realm this is of.
  pub unsafe fn layout(self, object: qjs::JSValue) -> usize {
    unsafe { start::<usize>(object).add(self.layout).read() }
  }

  /// How many references there are to an object.
  ///
  /// # Safety
  ///
  /// The same.
  pub unsafe fn holders(self, object: qjs::JSValue) -> i32 {
    unsafe { start::<i32>(object).offset(self.holders).read() }
  }

  pub const fn is_row(self, layout: usize) -> bool {
    layout == self.row
  }
}

fn look(ctx: &Ctx<'_>) -> Result<Option<Inside>> {
  let make = |names: [&str; 2]| {
    let object = Object::new(ctx.clone())?;
    object.prop(
      names[0],
      rquickjs::object::Property::from(1)
        .enumerable()
        .writable()
        .configurable(),
    )?;
    object.prop(
      names[1],
      rquickjs::object::Property::from(2)
        .enumerable()
        .writable()
        .configurable(),
    )?;
    Ok::<_, rquickjs::Error>(object.into_value())
  };
  let (one, same, other) = (make(["a", "b"])?, make(["a", "b"])?, make(["a", "c"])?);
  let raw = ctx.as_raw().as_ptr();
  let places = |value: &Value<'_>| {
    // SAFETY: a live object, which is a block of the engine's.
    let size = unsafe { qjs::js_malloc_usable_size(raw, start::<std::ffi::c_void>(value.as_raw())) };
    size as usize / size_of::<usize>()
  };
  let count = places(&one).min(places(&same)).min(places(&other));
  // SAFETY: within each of the objects.
  let word = |value: &Value<'_>, at: usize| unsafe { start::<usize>(value.as_raw()).add(at).read() };
  let mut layouts = (0..count).filter(|at| {
    let layout = word(&one, *at);
    layout != 0 && layout == word(&same, *at) && layout != word(&other, *at)
  });
  let (Some(layout), None) = (layouts.next(), layouts.next()) else {
    return Ok(None);
  };
  // The count is with the engine's own header, just before the object, or at its start.
  let read = |at: isize| unsafe { start::<i32>(one.as_raw()).offset(at).read() };
  let candidates = [-2_isize, -1, 0, 1];
  let before = candidates.map(read);
  let held = [one.clone(), one.clone(), one.clone()];
  let after = candidates.map(read);
  drop(held);
  let again = candidates.map(read);
  let mut holders = (0..candidates.len()).filter(|at| before[*at] == 1 && after[*at] == 4 && again[*at] == 1);
  let (Some(holders), None) = (holders.next(), holders.next()) else {
    return Ok(None);
  };
  let array = rquickjs::Array::new(ctx.clone())?.into_value();
  // SAFETY: a live object, larger than the place is far.
  let row = unsafe { start::<usize>(array.as_raw()).add(layout).read() };
  Ok(Some(Inside {
    layout,
    holders: candidates[holders],
    row,
  }))
}
