//! `process.env`: the variables a realm was granted, as a script's own copy.
//!
//! A script may change it, as programs do before they load a library or start
//! another program. It changes nothing else by that: the process's environment is
//! never written, which other threads may be reading, no grant is looked up here,
//! and a name that was not granted is as absent as one that does not exist.

use rquickjs::class::{ClassKind, JsCell, JsClass, PropertyDescriptor, PropertyName, Trace, Tracer, Writable};
use rquickjs::function::Constructor;
use rquickjs::{Atom, Class, Ctx, Exception, JsLifetime, Object, Result, Value};

use super::render::text_of;
use crate::utils::native::no_names;

pub(super) struct Environment {
  variables: Vec<(String, String)>,
}

// SAFETY: it holds nothing of the realm's.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Environment {
  type Changed<'to> = Environment;
}

impl<'js> Trace<'js> for Environment {
  fn trace<'a>(&self, _: Tracer<'a, 'js>) {}
}

/// Whether two names are of the same variable: Windows does not tell cases apart.
fn is_same(one: &str, other: &str) -> bool {
  if cfg!(windows) {
    one.eq_ignore_ascii_case(other)
  } else {
    one == other
  }
}

impl Environment {
  fn get(&self, name: &str) -> Option<&str> {
    let found = self.variables.iter().find(|(known, _)| is_same(known, name));
    found.map(|(_, value)| value.as_str())
  }

  fn set(&mut self, name: String, value: String) {
    match self.variables.iter_mut().find(|(known, _)| is_same(known, &name)) {
      Some((_, old)) => *old = value,
      None => self.variables.push((name, value)),
    }
  }
}

/// The name a property goes by; `None` for a symbol, of which there are none.
fn name_of(atom: &Atom<'_>) -> Result<Option<String>> {
  let name = atom.to_value()?;
  if name.is_symbol() {
    return Ok(None);
  }
  text_of(&name).map(Some)
}

fn no_symbols(ctx: &Ctx<'_>) -> rquickjs::Error {
  Exception::throw_type(ctx, "Cannot convert a Symbol value to a string")
}

impl<'js> JsClass<'js> for Environment {
  const NAME: &'static str = "Object";
  const KIND: ClassKind = ClassKind::Exotic;
  type Mutable = Writable;

  fn constructor(_: &Ctx<'js>) -> Result<Option<Constructor<'js>>> {
    Ok(None)
  }

  fn exotic_get_property(
    this: &JsCell<'js, Self>,
    ctx: &Ctx<'js>,
    atom: Atom<'js>,
    _: Value<'js>,
  ) -> Result<Value<'js>> {
    if let Some(name) = name_of(&atom)?
      && let Some(value) = this.borrow().get(&name)
    {
      return Ok(rquickjs::String::from_str(ctx.clone(), value)?.into_value());
    }
    // The engine looks no further once it has asked here.
    plain(ctx)?.get(atom)
  }

  fn exotic_set_property(
    this: &JsCell<'js, Self>,
    ctx: &Ctx<'js>,
    atom: Atom<'js>,
    _: Value<'js>,
    value: Value<'js>,
  ) -> Result<bool> {
    let name = name_of(&atom)?.ok_or_else(|| no_symbols(ctx))?;
    if value.is_symbol() {
      return Err(no_symbols(ctx));
    }
    let value = text_of(&value)?;
    this.borrow_mut().set(name, value);
    Ok(true)
  }

  fn exotic_delete_property(this: &JsCell<'js, Self>, _: &Ctx<'js>, atom: Atom<'js>) -> Result<bool> {
    if let Some(name) = name_of(&atom)? {
      this.borrow_mut().variables.retain(|(known, _)| !is_same(known, &name));
    }
    Ok(true)
  }

  fn exotic_has_property(this: &JsCell<'js, Self>, ctx: &Ctx<'js>, atom: Atom<'js>) -> Result<bool> {
    if let Some(name) = name_of(&atom)?
      && this.borrow().get(&name).is_some()
    {
      return Ok(true);
    }
    plain(ctx)?.contains_key(atom)
  }

  fn exotic_get_own_property(
    this: &JsCell<'js, Self>,
    ctx: &Ctx<'js>,
    atom: Atom<'js>,
  ) -> Result<Option<PropertyDescriptor<'js>>> {
    let Some(name) = name_of(&atom)? else {
      return Ok(None);
    };
    let this = this.borrow();
    let Some(value) = this.get(&name) else {
      return Ok(None);
    };
    let value = rquickjs::String::from_str(ctx.clone(), value)?.into_value();
    Ok(Some(PropertyDescriptor::new_value(value, true, true, true)))
  }

  fn exotic_get_own_property_names(this: &JsCell<'js, Self>, ctx: &Ctx<'js>) -> Result<Vec<PropertyName<'js>>> {
    let names = this.borrow();
    if names.variables.is_empty() {
      return no_names(ctx);
    }
    let names = names.variables.iter().map(|(name, _)| {
      Ok(PropertyName {
        atom: Atom::from_str(ctx.clone(), name)?,
        is_enumerable: true,
      })
    });
    names.collect()
  }
}

/// `Object.prototype`, which it inherits as any other object does.
fn plain<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let object = Object::new(ctx.clone())?;
  Ok(object.get_prototype().unwrap_or(object))
}

/// Whether it is a `process.env`, which is copied as any other object is.
pub(crate) fn is_one(value: &rquickjs::Value<'_>) -> bool {
  value
    .as_object()
    .is_some_and(|object| Class::<Environment>::from_object(object).is_some())
}

pub(super) fn new<'js>(ctx: &Ctx<'js>, variables: Vec<(String, String)>) -> Result<Object<'js>> {
  let made = Class::instance_proto(Environment { variables }, plain(ctx)?)?;
  Ok(made.into_inner())
}
