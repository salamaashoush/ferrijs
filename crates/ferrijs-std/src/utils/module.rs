// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use rquickjs::{Ctx, Object, Result, Value, module::Exports};

pub fn export_default<'js, F>(ctx: &Ctx<'js>, exports: &Exports<'js>, f: F) -> Result<()>
where
  F: FnOnce(&Object<'js>) -> Result<()>,
{
  let default = Object::new(ctx.clone())?;
  f(&default)?;

  for name in default.keys::<String>() {
    let name = name?;
    let value: Value<'_> = default.get(&name)?;
    exports.export(name, value)?;
  }

  exports.export("default", default)?;

  Ok(())
}
