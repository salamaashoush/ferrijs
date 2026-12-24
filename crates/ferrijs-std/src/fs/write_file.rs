// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A whole file from a whole buffer, the common case. `fs.js` goes through a
//! descriptor when an option asks for more.

use crate::node::system_error;
use crate::utils::bytes::ObjectBytes;
use rquickjs::{Ctx, Result, Value};

pub async fn write_file<'js>(ctx: Ctx<'js>, path: String, data: Value<'js>) -> Result<()> {
  let bytes = ObjectBytes::from(&ctx, &data)?;
  tokio::fs::write(&path, bytes.as_bytes(&ctx)?)
    .await
    .map_err(|error| system_error::throw(&ctx, &error, "open", &path))
}

pub fn write_file_sync<'js>(ctx: Ctx<'js>, path: String, bytes: ObjectBytes<'js>) -> Result<()> {
  std::fs::write(&path, bytes.as_bytes(&ctx)?).map_err(|error| system_error::throw(&ctx, &error, "open", &path))
}
