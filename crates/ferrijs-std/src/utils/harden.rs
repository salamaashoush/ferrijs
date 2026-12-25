//! Objects that nobody can change any more, with all that they lead to.

use std::mem::MaybeUninit;
use std::ptr;

use rquickjs::{Ctx, JsLifetime, Result, Value, qjs};
use rustc_hash::FxHashSet;

use super::raw::Ref;

/// Freeze `roots` and everything they lead to by a property, an accessor or their
/// prototype.
///
/// # Errors
///
/// When the engine is out of memory.
#[allow(unsafe_code)]
pub fn harden<'js>(ctx: &Ctx<'js>, roots: impl IntoIterator<Item = Value<'js>>) -> Result<()> {
  let raw = ctx.as_raw().as_ptr();
  let mut left: Vec<Value<'js>> = roots.into_iter().filter(Value::is_object).collect();
  let mut seen = FxHashSet::default();
  while let Some(value) = left.pop() {
    if !seen.insert(Ref::of(&value).address()) {
      continue;
    }
    let mut take = |value: qjs::JSValue| {
      // SAFETY: the reference is ours, from `JS_GetOwnProperty` or `JS_GetPrototype`.
      let value = unsafe { Value::from_raw(ctx.clone(), value) };
      if value.is_object() && !seen.contains(&Ref::of(&value).address()) {
        left.push(value);
      }
    };
    // SAFETY: a live context and object. The names are the engine's to free, and each
    // descriptor is filled in where the call answers 1.
    unsafe {
      if qjs::JS_FreezeObject(raw, value.as_raw()) < 0 {
        return Err(rquickjs::Error::Exception);
      }
      let (mut names, mut count) = (ptr::null_mut(), 0);
      let which = (qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_SYMBOL_MASK).cast_signed();
      if qjs::JS_GetOwnPropertyNames(raw, &raw mut names, &raw mut count, value.as_raw(), which) < 0 {
        return Err(rquickjs::Error::Exception);
      }
      let mut failed = false;
      for at in 0..count as usize {
        let mut own = MaybeUninit::<qjs::JSPropertyDescriptor>::uninit();
        let found = qjs::JS_GetOwnProperty(raw, own.as_mut_ptr(), value.as_raw(), (*names.add(at)).atom);
        if found > 0 {
          let own = own.assume_init();
          take(own.value);
          take(own.getter);
          take(own.setter);
        } else if found < 0 {
          failed = true;
          break;
        }
      }
      qjs::JS_FreePropertyEnum(raw, names, count);
      if failed {
        return Err(rquickjs::Error::Exception);
      }
      take(qjs::JS_GetPrototype(raw, value.as_raw()));
    }
  }
  Ok(())
}

/// That the classes of the platform are to be hardened as they are installed.
struct Hardened;

// SAFETY: it holds nothing.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Hardened {
  type Changed<'to> = Hardened;
}

/// Harden the classes among the globals, and from now on each that a lazy group
/// installs. An object that is no function, such as `process` or `console`, is there to
/// be changed and stays as it is.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn harden_classes(ctx: &Ctx<'_>) -> Result<()> {
  crate::utils::userdata::keep(ctx, Hardened);
  let names = rquickjs::Filter::new().string();
  let names: Vec<String> = ctx.globals().own_keys(names).collect::<Result<_>>()?;
  classes(ctx, names.iter().map(String::as_str))
}

/// The same for these globals, in a realm where that was asked for.
pub(crate) fn installed<'a>(ctx: &Ctx<'_>, names: impl Iterator<Item = &'a str>) -> Result<()> {
  if ctx.userdata::<Hardened>().is_none() {
    return Ok(());
  }
  classes(ctx, names)
}

#[allow(unsafe_code)]
fn classes<'a>(ctx: &Ctx<'_>, names: impl Iterator<Item = &'a str>) -> Result<()> {
  let (raw, globals) = (ctx.as_raw().as_ptr(), ctx.globals());
  let mut found = Vec::new();
  for name in names {
    let name = rquickjs::Atom::from_str(ctx.clone(), name)?.to_value()?;
    // SAFETY: as in `harden`. An accessor is left alone, since reading it installs what
    // nobody has asked for yet.
    unsafe {
      let atom = qjs::JS_ValueToAtom(raw, name.as_raw());
      let mut own = MaybeUninit::<qjs::JSPropertyDescriptor>::uninit();
      let is_there = qjs::JS_GetOwnProperty(raw, own.as_mut_ptr(), globals.as_raw(), atom);
      qjs::JS_FreeAtom(raw, atom);
      if is_there < 0 {
        return Err(rquickjs::Error::Exception);
      }
      if is_there > 0 {
        let own = own.assume_init();
        let [value, _, _] = [own.value, own.getter, own.setter].map(|value| Value::from_raw(ctx.clone(), value));
        if value.is_function() {
          found.push(value);
        }
      }
    }
  }
  harden(ctx, found)
}
