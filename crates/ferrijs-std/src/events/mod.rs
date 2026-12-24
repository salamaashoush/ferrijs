// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
//! `EventTarget`, `Event` and the events that extend it.

pub mod event;
pub mod event_target;
pub(crate) mod extended;

use rquickjs::{Class, Ctx, Object, Result, Value};

pub use event::Event;
pub use event_target::{EventTarget, Listeners, Wanted};

use crate::node::render::text_of;
use crate::utils::native::methods;

/// What listens to `event` on a target; `None` for any other object.
pub(crate) fn listeners_of<'js>(target: &Object<'js>, event: &Value<'js>) -> Result<Option<Vec<Value<'js>>>> {
  let Some(listeners) = Listeners::of(target) else {
    return Ok(None);
  };
  if event.is_symbol() {
    return Ok(Some(Vec::new()));
  }
  Ok(Some(listeners.callbacks(&text_of(event)?)))
}

/// Give a class that has [`Listeners`] what every target has.
pub(crate) fn define_target(prototype: &Object<'_>) -> Result<()> {
  methods(prototype, true, event_target::METHODS)
}

pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();
  Class::<EventTarget<'_>>::define(&globals)?;
  Class::<Event<'_>>::define(&globals)?;
  if let Some(prototype) = Class::<EventTarget<'_>>::prototype(ctx)? {
    define_target(&prototype)?;
  }
  let class: Object<'_> = globals.get("Event")?;
  let prototype: Object<'_> = class.get("prototype")?;
  for (phase, name) in ["NONE", "CAPTURING_PHASE", "AT_TARGET", "BUBBLING_PHASE"]
    .into_iter()
    .enumerate()
  {
    for holder in [&class, &prototype] {
      holder.prop(name, rquickjs::object::Property::from(phase).enumerable())?;
    }
  }
  Ok(())
}

/// `CustomEvent`, which few scripts make.
pub fn init_custom(ctx: &Ctx<'_>) -> Result<()> {
  extended::define(ctx, &["CustomEvent"])
}
