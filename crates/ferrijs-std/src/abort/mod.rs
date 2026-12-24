// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
#![allow(clippy::new_without_default)]
use crate::utils::primordials::{BasePrimordials, Primordial};
use rquickjs::{Class, Ctx, Result};

pub use self::{abort_controller::AbortController, abort_signal::AbortSignal};

mod abort_controller;
mod abort_signal;

pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();

  BasePrimordials::init(ctx)?;

  Class::<AbortController<'_>>::define(&globals)?;
  Class::<AbortSignal<'_>>::define(&globals)?;

  // Its own methods as well as those it inherits: its listeners are kept in it.
  if let (Some(prototype), Some(target)) = (
    Class::<AbortSignal<'_>>::prototype(ctx)?,
    Class::<crate::events::EventTarget<'_>>::prototype(ctx)?,
  ) {
    prototype.set_prototype(Some(&target))?;
  }

  Ok(())
}
