// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use std::result::Result as StdResult;

use rquickjs::{Ctx, Exception, Result};

pub trait ResultExt<T> {
  fn or_throw_msg(self, ctx: &Ctx<'_>, msg: &str) -> Result<T>;
  fn or_throw_type(self, ctx: &Ctx<'_>, msg: &str) -> Result<T>;
  fn or_throw(self, ctx: &Ctx<'_>) -> Result<T>;
}

impl<T, E: std::fmt::Display> ResultExt<T> for StdResult<T, E> {
  fn or_throw_msg(self, ctx: &Ctx<'_>, msg: &str) -> Result<T> {
    self.map_err(|e| Exception::throw_message(ctx, &describe(msg, &e)))
  }
  fn or_throw_type(self, ctx: &Ctx<'_>, msg: &str) -> Result<T> {
    self.map_err(|e| Exception::throw_type(ctx, &describe(msg, &e)))
  }

  fn or_throw(self, ctx: &Ctx<'_>) -> Result<T> {
    self.map_err(|err| Exception::throw_message(ctx, &err.to_string()))
  }
}

fn describe(msg: &str, error: &dyn std::fmt::Display) -> String {
  if msg.is_empty() {
    error.to_string()
  } else {
    format!("{msg}. {error}")
  }
}

impl<T> ResultExt<T> for Option<T> {
  fn or_throw_msg(self, ctx: &Ctx<'_>, msg: &str) -> Result<T> {
    self.ok_or_else(|| Exception::throw_message(ctx, msg))
  }
  fn or_throw_type(self, ctx: &Ctx<'_>, msg: &str) -> Result<T> {
    self.ok_or_else(|| Exception::throw_type(ctx, msg))
  }

  fn or_throw(self, ctx: &Ctx<'_>) -> Result<T> {
    self.ok_or_else(|| Exception::throw_message(ctx, "Value is not present"))
  }
}
