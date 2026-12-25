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
}

impl<'js> ObjectExt<'js> for Object<'js> {
  fn get_optional<K: IntoAtom<'js> + Clone, V: FromJs<'js> + Sized>(&self, k: K) -> Result<Option<V>> {
    self.get::<K, Option<V>>(k)
  }
}

impl<'js> ObjectExt<'js> for Value<'js> {
  fn get_optional<K: IntoAtom<'js> + Clone, V: FromJs<'js>>(&self, k: K) -> Result<Option<V>> {
    if let Some(obj) = self.as_object() {
      return obj.get_optional(k);
    }
    Ok(None)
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
