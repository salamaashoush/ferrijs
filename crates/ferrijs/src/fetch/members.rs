//! What the members of the Fetch classes have in common.

use ferrijs_std::utils::instance::instance;
use ferrijs_std::utils::native::Call;
use rquickjs::atom::PredefinedAtom;
use rquickjs::class::JsClass;
use rquickjs::object::Property;
use rquickjs::{Class, Ctx, Exception, Object, Result, Value};

/// The object a member is called on.
pub(super) fn on<'js, C: JsClass<'js>>(call: &Call<'_, 'js>) -> Result<Class<'js, C>> {
  instance::<C>(&call.this()).ok_or_else(|| Exception::throw_type(call.ctx(), "Illegal invocation"))
}

pub(super) fn required(call: &Call<'_, '_>, name: &str, count: usize) -> Result<()> {
  let given = call.count();
  if given >= count {
    return Ok(());
  }
  let (arguments, present) = (
    if count == 1 { "argument" } else { "arguments" },
    if given == 0 { "only 0" } else { "only 1" },
  );
  let message = format!("{name}: {count} {arguments} required, but {present} present.");
  Err(Exception::throw_type(call.ctx(), &message))
}

/// Under `new` the engine passes the class for `this`.
pub(super) fn constructed(ctx: &Ctx<'_>, this: &Value<'_>, name: &str) -> Result<()> {
  if this.is_function() {
    return Ok(());
  }
  let message = format!("Class constructor {name} cannot be invoked without 'new'");
  Err(Exception::throw_type(ctx, &message))
}

/// The constructor and the prototype of a class, for the first time in a realm.
pub(super) fn class<'js, C: JsClass<'js>>(ctx: &Ctx<'js>, length: i32) -> Result<(Object<'js>, Object<'js>)> {
  let missing = || Exception::throw_internal(ctx, "a class without a constructor");
  let constructor = Class::<C>::create_constructor(ctx)?.ok_or_else(missing)?;
  let prototype = Class::<C>::prototype(ctx)?.ok_or_else(missing)?;
  let constructor: Object<'js> = constructor.into_value().get()?;
  constructor.prop(PredefinedAtom::Length, Property::from(length).configurable())?;
  Ok((constructor, prototype))
}

pub(super) fn tag(prototype: &Object<'_>, name: &str) -> Result<()> {
  prototype.prop(PredefinedAtom::SymbolToStringTag, Property::from(name).configurable())
}

/// Say of a type that has one lifetime, that of the realm, that it does.
macro_rules! lives {
  ($($name:ident),+) => {$(
    // SAFETY: `'js` is the only lifetime of it, and is what `Changed` changes.
    #[allow(unsafe_code)]
    unsafe impl<'js> rquickjs::JsLifetime<'js> for $name<'js> {
      type Changed<'to> = $name<'to>;
    }
  )+};
}

pub(super) use lives;
