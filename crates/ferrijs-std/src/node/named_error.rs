//! Errors that have a name of the host's.

use std::cell::RefCell;

use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use crate::utils::native::class;

/// The classes a host asked for, by name.
#[derive(Default)]
struct Classes<'js>(RefCell<Vec<(String, Constructor<'js>)>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Classes<'js> {
  type Changed<'to> = Classes<'to>;
}

/// Those of the language that take a message first.
const BUILT_IN: &[&str] = &[
  "Error",
  "TypeError",
  "RangeError",
  "SyntaxError",
  "ReferenceError",
  "EvalError",
  "URIError",
];

fn known<'js>(ctx: &Ctx<'js>, name: &str) -> Option<Constructor<'js>> {
  let classes = ctx.userdata::<Classes<'js>>()?;
  let classes = classes.0.borrow();
  let found = classes.iter().find(|(known, _)| known == name);
  found.map(|(_, class)| class.clone())
}

/// `class Name extends Error {}`, made once in a realm, for a host whose scripts are to
/// tell its errors apart with `instanceof`. [`error`] and
/// [`throw_named`](super::throw_named) make those of this name of it from then on. It
/// is not put on `globalThis`.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn error_class<'js>(ctx: &Ctx<'js>, name: &str) -> Result<Constructor<'js>> {
  if let Some(known) = known(ctx, name) {
    return Ok(known);
  }
  if BUILT_IN.contains(&name) {
    return ctx.globals().get(name);
  }
  let base: Object<'js> = ctx.globals().get("Error")?;
  let prototype = Object::new(ctx.clone())?;
  let inherited: Object<'js> = base.get("prototype")?;
  prototype.set_prototype(Some(&inherited))?;
  prototype.prop("name", Property::from(name).writable().configurable())?;
  let held = [base.clone().into_value(), name.into_js(ctx)?];
  let made = class(ctx, name, 1, &prototype, &held, |call| {
    let name: String = call.held_as(2)?;
    Ok(call.construct(&call.held(1), &name)?.into_value())
  })?;
  let made: Object<'js> = made.into_value().get()?;
  made.set_prototype(Some(&base))?;
  let made: Constructor<'js> = made.into_value().get()?;
  if ctx.userdata::<Classes<'js>>().is_none() {
    crate::utils::userdata::keep(ctx, Classes::default());
  }
  if let Some(classes) = ctx.userdata::<Classes<'js>>() {
    classes.0.borrow_mut().push((name.to_owned(), made.clone()));
  }
  Ok(made)
}

/// An `Error` as a value: of the class of this name, if the language or
/// [`error_class`] has one, and else an `Error` that is called so. `stack` is for one
/// that happened elsewhere; without it, it is where the script is now.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn error<'js>(ctx: &Ctx<'js>, name: &str, message: &str, stack: Option<&str>) -> Result<Value<'js>> {
  let own = known(ctx, name);
  let is_named = own.is_some() || BUILT_IN.contains(&name);
  let class = match own {
    Some(own) => own,
    None => ctx.globals().get(if is_named { name } else { "Error" })?,
  };
  let error: Object<'js> = class.construct((message,))?;
  let plain = |value| Property::from(value).writable().configurable();
  if !is_named {
    error.prop("name", plain(name))?;
  }
  if let Some(stack) = stack {
    error.prop("stack", plain(stack))?;
  }
  Ok(error.into_value())
}
