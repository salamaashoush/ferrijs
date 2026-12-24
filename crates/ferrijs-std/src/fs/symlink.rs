// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::io;

use crate::node::system_error;
use rquickjs::{Ctx, Result, function::Opt};

fn symlink_blocking(target: &str, path: &str, type_value: Option<String>) -> io::Result<()> {
  #[cfg(unix)]
  {
    _ = type_value;
    std::os::unix::fs::symlink(target, path)
  }
  #[cfg(windows)]
  {
    let type_str = match type_value.as_deref() {
      Some(t @ ("file" | "dir" | "junction")) => t,
      _ => {
        if std::fs::metadata(target).map(|m| m.is_dir()).unwrap_or(false) {
          "dir"
        } else {
          "file"
        }
      },
    };
    match type_str {
      "junction" => junction::create(target, path),
      "dir" => std::os::windows::fs::symlink_dir(target, path),
      _ => std::os::windows::fs::symlink_file(target, path),
    }
  }
}

pub async fn symlink(ctx: Ctx<'_>, target: String, path: String, type_value: Opt<String>) -> Result<()> {
  let names = (target.clone(), path.clone());

  tokio::task::spawn_blocking(move || symlink_blocking(&names.0, &names.1, type_value.0))
    .await
    .map_err(io::Error::other)?
    .map_err(|error| system_error::throw_between(&ctx, &error, "symlink", &target, &path))
}

pub fn symlink_sync(ctx: Ctx<'_>, target: String, path: String, type_value: Opt<String>) -> Result<()> {
  symlink_blocking(&target, &path, type_value.0)
    .map_err(|error| system_error::throw_between(&ctx, &error, "symlink", &target, &path))
}
