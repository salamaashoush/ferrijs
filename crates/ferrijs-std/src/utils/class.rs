// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use rquickjs::{
  Array, Class, Ctx, Function, Object, Result, Value, atom::PredefinedAtom, class::JsClass, object::Property,
};

use super::primordials::{BasePrimordials, Primordial};

/// Which view an iterator yields: `keys()`, `values()`, or `entries()`.
#[derive(Clone, Copy)]
pub enum IterKind {
  Keys,
  Values,
  Entries,
}

/// Wrap an entry into a `{ value, done }` iterator result. `None` means done.
pub fn iterator_result<'js>(
  ctx: &Ctx<'js>,
  kind: IterKind,
  entry: Option<(Value<'js>, Value<'js>)>,
) -> Result<Object<'js>> {
  let obj = Object::new(ctx.clone())?;
  match entry {
    Some((key, value)) => {
      obj.set(PredefinedAtom::Done, false)?;
      match kind {
        IterKind::Keys => obj.set(PredefinedAtom::Value, key)?,
        IterKind::Values => obj.set(PredefinedAtom::Value, value)?,
        IterKind::Entries => {
          let entry = Array::new(ctx.clone())?;
          entry.set(0, key)?;
          entry.set(1, value)?;
          obj.set(PredefinedAtom::Value, entry)?;
        },
      }
    },
    None => obj.set(PredefinedAtom::Done, true)?,
  }
  Ok(obj)
}

/// Create a `WebIDL` iterator instance, wiring its prototype the first time:
/// the prototype inherits `%IteratorPrototype%` (so it's tagged
/// `[object Iterator]`) and `next` becomes enumerable. Idempotent — later
/// calls skip the setup — so callers just build iterators and never register
/// anything separately.
pub fn live_iterator<'js, C>(ctx: &Ctx<'js>, iter: C) -> Result<Class<'js, C>>
where
  C: JsClass<'js> + 'js,
{
  let instance = Class::<C>::instance(ctx.clone(), iter)?;
  if let Some(proto) = Class::<C>::prototype(ctx)? {
    let iterator_proto = &BasePrimordials::get(ctx)?.prototype_iterator;
    if proto.get_prototype().as_ref() != Some(iterator_proto) {
      proto.set_prototype(Some(iterator_proto))?;
      let next_fn: Function<'_> = proto.get(PredefinedAtom::Next)?;
      proto.prop(
        PredefinedAtom::Next,
        Property::from(next_fn).writable().enumerable().configurable(),
      )?;
    }
  }
  Ok(instance)
}
