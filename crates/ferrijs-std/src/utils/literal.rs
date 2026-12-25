//! Properties whose name is a literal in our own code.
//!
//! The engine finds a name by hashing and comparing its text, which for a short one costs
//! more than the property. A literal is always at the same address, so a realm looks up
//! each once and knows it by that from then on.

use std::cell::RefCell;

use rquickjs::{Atom, Ctx, FromJs, IntoJs, JsLifetime, Object, Result};
use rustc_hash::FxHashMap;

use super::raw::{Engine, Id, Own, Ref};

#[derive(Default)]
struct Literals<'js>(RefCell<FxHashMap<(usize, usize), (Id, Atom<'js>)>>);

// SAFETY: the atoms are of the context the userdata is stored on; `Changed` only renames
// that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Literals<'js> {
  type Changed<'to> = Literals<'to>;
}

/// The name that `text` spells, which the realm keeps.
pub(crate) fn literal(ctx: &Ctx<'_>, text: &'static str) -> Result<Id> {
  let place = (text.as_ptr() as usize, text.len());
  if let Some(known) = ctx.userdata::<Literals<'_>>()
    && let Some((id, _)) = known.0.borrow().get(&place)
  {
    return Ok(*id);
  }
  learn(ctx, text, place)
}

#[cold]
fn learn(ctx: &Ctx<'_>, text: &str, place: (usize, usize)) -> Result<Id> {
  if ctx.userdata::<Literals<'_>>().is_none() {
    super::userdata::keep(ctx, Literals::default());
  }
  let name = super::raw::Name::new(ctx, text)?;
  if let Some(known) = ctx.userdata::<Literals<'_>>() {
    known.0.borrow_mut().insert(place, (name.id(), name.atom()));
  }
  Ok(name.id())
}

/// [`Object::get`] and [`Object::set`] for such a name.
pub(crate) trait Literal<'js> {
  fn read<V: FromJs<'js>>(&self, name: &'static str) -> Result<V>;
  fn write(&self, name: &'static str, value: impl IntoJs<'js>) -> Result<()>;
}

impl<'js> Literal<'js> for Object<'js> {
  fn read<V: FromJs<'js>>(&self, name: &'static str) -> Result<V> {
    let ctx = self.ctx();
    let value = Ref::of(self.as_value()).get(literal(ctx, name)?)?;
    V::from_js(ctx, value.into_value(ctx))
  }

  fn write(&self, name: &'static str, value: impl IntoJs<'js>) -> Result<()> {
    let ctx = self.ctx();
    let value = Own::from_value(value.into_js(ctx)?, Engine::new(ctx));
    Ref::of(self.as_value()).set(literal(ctx, name)?, value)
  }
}
