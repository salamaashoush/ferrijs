// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use rquickjs::{
  Ctx, Error, Exception, FromJs, IntoAtom, Object, Result, Value,
  atom::PredefinedAtom,
  function::{Constructor, IntoJsFunc},
  object::Property,
};

pub trait ObjectExt<'js> {
  fn get_optional<K: IntoAtom<'js> + Clone, V: FromJs<'js>>(&self, k: K) -> Result<Option<V>>;
  #[cfg(feature = "crypto")]
  fn get_required<K: AsRef<str>, V: FromJs<'js>>(&self, k: K, object_name: &'static str) -> Result<V>;
  #[cfg(feature = "crypto")]
  fn into_object_or_throw(self, ctx: &Ctx<'js>, object_name: &'static str) -> Result<Object<'js>>;
}

impl<'js> ObjectExt<'js> for Object<'js> {
  fn get_optional<K: IntoAtom<'js> + Clone, V: FromJs<'js> + Sized>(&self, k: K) -> Result<Option<V>> {
    self.get::<K, Option<V>>(k)
  }

  #[cfg(feature = "crypto")]
  fn get_required<K: AsRef<str>, V: FromJs<'js>>(&self, k: K, object_name: &'static str) -> Result<V> {
    let k = k.as_ref();
    self
      .get::<&str, Option<V>>(k)?
      .ok_or_else(|| Exception::throw_type(self.ctx(), &[object_name, " '", k, "' property required"].concat()))
  }

  #[cfg(feature = "crypto")]
  fn into_object_or_throw(self, _: &Ctx<'js>, _: &'static str) -> Result<Object<'js>> {
    Ok(self)
  }
}

impl<'js> ObjectExt<'js> for Value<'js> {
  fn get_optional<K: IntoAtom<'js> + Clone, V: FromJs<'js>>(&self, k: K) -> Result<Option<V>> {
    if let Some(obj) = self.as_object() {
      return obj.get_optional(k);
    }
    Ok(None)
  }

  #[cfg(feature = "crypto")]
  fn get_required<K: AsRef<str>, V: FromJs<'js>>(&self, k: K, object_name: &'static str) -> Result<V> {
    self
      .as_object()
      .ok_or_else(|| not_a_object_error(self.ctx(), object_name))?
      .get_required(k, object_name)
  }

  #[cfg(feature = "crypto")]
  fn into_object_or_throw(self, ctx: &Ctx<'js>, object_name: &'static str) -> Result<Object<'js>> {
    self.into_object().ok_or_else(|| not_a_object_error(ctx, object_name))
  }
}

#[must_use]
pub fn not_a_object_error(ctx: &Ctx<'_>, object_name: &str) -> Error {
  Exception::throw_type(ctx, &[object_name, " is not an object"].concat())
}

/// Build a constructor that behaves like `class Name extends Parent`
pub fn define_subclass<'js, F, P>(
  ctx: &Ctx<'js>,
  name: &str,
  parent: &Constructor<'js>,
  construct: F,
) -> Result<Constructor<'js>>
where
  F: IntoJsFunc<'js, P> + 'js,
{
  let parent_proto: Object<'_> = parent.get(PredefinedAtom::Prototype)?;
  let proto = Object::new(ctx.clone())?;
  proto.set_prototype(Some(&parent_proto))?;
  let constructor = Constructor::new_prototype(ctx, proto, construct)?;
  constructor.set_prototype(parent.as_object())?;
  constructor.prop(PredefinedAtom::Name, Property::from(name).configurable())?;
  Ok(constructor)
}
