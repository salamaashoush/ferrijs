//! The streams that hashes, ciphers and signatures also are.
//!
//! Nearly every script calls `update` and `digest` and never knows. So neither
//! `node:stream` nor a stream's state is made until something asks for a part of
//! one: the prototype above ours is a stand-in, which puts the real one in its
//! place the first time a name is looked for that is not ours.

use rquickjs::class::{ClassKind, JsCell, JsClass, PropertyName, Readable, Trace, Tracer};
use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Atom, Class, Ctx, JsLifetime, Object, Result, Value};

use super::crypto;
use crate::node::render::text_of;
use crate::utils::native::{Native, accessor, apply, no_names};

/// What the instances of a class are, beside what the class says.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Base {
  Transform,
  Writable,
}

pub(super) struct StandIn<'js> {
  base: Base,
  /// The prototypes that have it for theirs.
  of: Vec<Object<'js>>,
}

// SAFETY: `Changed` only renames the lifetime of the values.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for StandIn<'js> {
  type Changed<'to> = StandIn<'to>;
}

impl<'js> Trace<'js> for StandIn<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    for prototype in &self.of {
      prototype.trace(tracer);
    }
  }
}

fn put_in_place<'js>(this: &JsCell<'js, StandIn<'js>>, ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let (base, of) = {
    let this = this.borrow();
    (this.base, this.of.clone())
  };
  let real = real(ctx, base)?;
  for prototype in of {
    prototype.set_prototype(Some(&real))?;
  }
  Ok(real)
}

impl<'js> JsClass<'js> for StandIn<'js> {
  const NAME: &'static str = "Object";
  const KIND: ClassKind = ClassKind::Exotic;
  type Mutable = Readable;

  fn constructor(_: &Ctx<'js>) -> Result<Option<Constructor<'js>>> {
    Ok(None)
  }

  fn exotic_get_property(
    this: &JsCell<'js, Self>,
    ctx: &Ctx<'js>,
    atom: Atom<'js>,
    receiver: Value<'js>,
  ) -> Result<Value<'js>> {
    let real = put_in_place(this, ctx)?;
    match receiver.as_object() {
      Some(receiver) => receiver.get(atom),
      None => real.get(atom),
    }
  }

  fn exotic_set_property(
    this: &JsCell<'js, Self>,
    ctx: &Ctx<'js>,
    atom: Atom<'js>,
    receiver: Value<'js>,
    value: Value<'js>,
  ) -> Result<bool> {
    put_in_place(this, ctx)?;
    if let Some(receiver) = receiver.as_object() {
      receiver.set(atom, value)?;
    }
    Ok(true)
  }

  fn exotic_get_own_property_names(_: &JsCell<'js, Self>, ctx: &Ctx<'js>) -> Result<Vec<PropertyName<'js>>> {
    no_names(ctx)
  }

  fn exotic_has_property(this: &JsCell<'js, Self>, ctx: &Ctx<'js>, atom: Atom<'js>) -> Result<bool> {
    put_in_place(this, ctx)?.contains_key(atom)
  }
}

/// Reads one of the two states, which makes both: the constructor of the stream
/// is called on what is asked, with the options it was made with. Held: that
/// constructor, and the name.
const STATE: Native = |call| {
  let ctx = call.ctx();
  let this = call.this();
  let Some(stream) = this.as_object() else {
    return call.undefined();
  };
  // The prototype itself, looked at by whoever lists what there is.
  if crypto(ctx)?.is_prototype(stream) {
    return call.undefined();
  }
  let options: Value<'_> = stream.get("_options")?;
  apply(&call.held(0), &this, &[options])?;
  let states: Value<'_> = stream.get("_writableState")?;
  if let Some(states) = states.as_object() {
    states.set("decodeStrings", false)?;
  }
  stream.get(text_of(&call.held(1))?)
};

const SET_STATE: Native = |call| {
  if let Some(stream) = call.this().as_object() {
    let value = Property::from(call.arg(0)).writable().configurable().enumerable();
    stream.prop(text_of(&call.held(1))?, value)?;
  }
  call.undefined()
};

/// What stands between a class of ours and the stream it is.
fn real<'js>(ctx: &Ctx<'js>, base: Base) -> Result<Object<'js>> {
  let kept = crypto(ctx)?;
  let place = &kept.lines[base as usize];
  if let Some(real) = place.borrow().clone() {
    return Ok(real);
  }
  let streams = crate::node::stream::stream_namespace(ctx)?;
  let class: Object<'js> = streams.get(match base {
    Base::Transform => "Transform",
    Base::Writable => "Writable",
  })?;
  let real = Object::new_proto(ctx.clone(), Some(&class.get::<_, Object<'js>>("prototype")?))?;
  for name in ["_readableState", "_writableState"] {
    if base == Base::Writable && name == "_readableState" {
      continue;
    }
    let held = [
      class.clone().into_value(),
      rquickjs::String::from_str(ctx.clone(), name)?.into_value(),
    ];
    accessor(&real, true, name, &held, STATE, Some(SET_STATE))?;
  }
  *place.borrow_mut() = Some(real.clone());
  Ok(real)
}

/// Have what inherits from `prototypes` be streams, once that matters.
pub(super) fn are_streams<'js>(ctx: &Ctx<'js>, base: Base, prototypes: &[&Object<'js>]) -> Result<()> {
  let of: Vec<Object<'js>> = prototypes.iter().map(|prototype| (*prototype).clone()).collect();
  if crate::node::stream::is_loaded(ctx) {
    let real = real(ctx, base)?;
    return of.iter().try_for_each(|prototype| prototype.set_prototype(Some(&real)));
  }
  let null = Object::new(ctx.clone())?;
  let stand_in = Class::instance_proto(StandIn { base, of: of.clone() }, null)?;
  of.iter()
    .try_for_each(|prototype| prototype.set_prototype(Some(&stand_in)))
}
