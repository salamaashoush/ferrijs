// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use crate::buffer::Buffer;
use crate::node::system_error;
use crate::utils::object::ObjectExt;
use either::Either;
use rquickjs::{Ctx, Error, FromJs, IntoJs, Result, Value, function::Opt};
use tokio::fs;

pub async fn read_file(ctx: Ctx<'_>, path: String, options: Opt<Either<String, ReadFileOptions>>) -> Result<Value<'_>> {
  let bytes = fs::read(&path).await.map_err(|error| read_error(&ctx, &error, &path))?;

  handle_read_file_bytes(&ctx, options, bytes)
}

pub fn read_file_sync(ctx: Ctx<'_>, path: String, options: Opt<Either<String, ReadFileOptions>>) -> Result<Value<'_>> {
  let bytes = std::fs::read(&path).map_err(|error| read_error(&ctx, &error, &path))?;

  handle_read_file_bytes(&ctx, options, bytes)
}

/// A directory opens, and only reading it fails; that call names no path.
fn read_error(ctx: &Ctx<'_>, error: &std::io::Error, path: &str) -> Error {
  if error.raw_os_error() == Some(libc::EISDIR) {
    return system_error::throw_call(ctx, error, "read");
  }
  system_error::throw(ctx, error, "open", path)
}

pub(crate) fn handle_read_file_bytes<'a>(
  ctx: &Ctx<'a>,
  options: Opt<Either<String, ReadFileOptions>>,
  bytes: Vec<u8>,
) -> Result<Value<'a>> {
  let buffer = Buffer(bytes);

  if let Some(options) = options.0 {
    let encoding = match options {
      Either::Left(encoding) => Some(encoding),
      Either::Right(options) => options.encoding,
    };

    if let Some(encoding) = encoding {
      return buffer.to_string(ctx, &encoding).and_then(|s| s.into_js(ctx));
    }
  }

  buffer.into_js(ctx)
}

pub(crate) struct ReadFileOptions {
  pub encoding: Option<String>,
}

impl<'js> FromJs<'js> for ReadFileOptions {
  fn from_js(_ctx: &Ctx<'js>, value: Value<'js>) -> Result<Self> {
    let ty_name = value.type_name();
    let obj = value.as_object().ok_or(Error::new_from_js(ty_name, "Object"))?;

    let encoding = obj.get_optional::<_, String>("encoding")?;

    Ok(Self { encoding })
  }
}
