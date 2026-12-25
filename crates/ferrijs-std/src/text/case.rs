//! `toUpperCase` and `toLowerCase`, in place of the engine's.
//!
//! The engine asks the tables of Unicode about each character and puts the answers
//! together one at a time. ASCII, which most of it is, needs neither. The rest goes to
//! the engine.

use rquickjs::object::Property;
use rquickjs::{Ctx, Object, Result, Value};

use crate::utils::chars::Text;
use crate::utils::native::{Call, native};

fn convert<'js>(call: &Call<'_, 'js>, change: fn(&[u8]) -> Vec<u8>) -> Result<Value<'js>> {
  let this = call.this_ref();
  if this.is_string() {
    let text = Text::of(this)?;
    if text.bytes().is_ascii() {
      return Ok(call.give(call.engine().text(&change(text.bytes()))?));
    }
  }
  Ok(call.give(call.pass_on(call.held_ref(0), this, 0)?))
}

pub(crate) fn init(ctx: &Ctx<'_>) -> Result<()> {
  let prototype: Object<'_> = ctx.globals().get::<_, Object<'_>>("String")?.get("prototype")?;
  let upper = native(ctx, "toUpperCase", 0, &[prototype.get("toUpperCase")?], |call| {
    convert(&call, <[u8]>::to_ascii_uppercase)
  })?;
  let lower = native(ctx, "toLowerCase", 0, &[prototype.get("toLowerCase")?], |call| {
    convert(&call, <[u8]>::to_ascii_lowercase)
  })?;
  for (name, function) in [("toUpperCase", upper), ("toLowerCase", lower)] {
    prototype.prop(name, Property::from(function).writable().configurable())?;
  }
  Ok(())
}
