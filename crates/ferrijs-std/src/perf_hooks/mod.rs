// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use crate::utils::module::export_default;
use rquickjs::{
  Ctx, Object, Result,
  module::{Declarations, Exports, ModuleDef},
};

pub struct PerfHooksModule;

impl ModuleDef for PerfHooksModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare("performance")?;
    declare.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export_default(ctx, exports, |default| {
      let globals = ctx.globals();

      let performance: Object<'_> = globals.get("performance")?;
      default.set("performance", performance)?;

      Ok(())
    })
  }
}
