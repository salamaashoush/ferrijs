// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use std::io;

use crate::node::system_error;
use crate::pathutil::resolve_path;
use rand::RngExt;
use rquickjs::{Ctx, Object, Result, function::Opt};

/// `mode` is what the directory is created with, so the process's umask
/// narrows it. Setting it afterwards would undo that and leave every
/// directory open to the world.
fn create(path: &str, recursive: bool, mode: u32) -> io::Result<()> {
  let mut builder = std::fs::DirBuilder::new();
  builder.recursive(recursive);
  #[cfg(unix)]
  std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
  #[cfg(not(unix))]
  let _ = mode;
  builder.create(path)
}

pub async fn mkdir<'js>(ctx: Ctx<'js>, path: String, options: Opt<Object<'js>>) -> Result<String> {
  let (recursive, mode, path) = get_params(&path, options)?;
  let target = path.clone();
  tokio::task::spawn_blocking(move || create(&target, recursive, mode))
    .await
    .map_err(io::Error::other)?
    .map_err(|error| system_error::throw(&ctx, &error, "mkdir", &path))?;
  Ok(path)
}

pub fn mkdir_sync<'js>(ctx: Ctx<'js>, path: String, options: Opt<Object<'js>>) -> Result<String> {
  let (recursive, mode, path) = get_params(&path, options)?;
  create(&path, recursive, mode).map_err(|error| system_error::throw(&ctx, &error, "mkdir", &path))?;
  Ok(path)
}

fn get_params(path: &str, options: Opt<Object<'_>>) -> Result<(bool, u32, String)> {
  let mut recursive = false;
  let mut mode = 0o777;

  if let Some(options) = options.0 {
    recursive = options.get("recursive").unwrap_or_default();
    mode = options.get("mode").unwrap_or(0o777);
  }
  let path = resolve_path([path])?;
  Ok((recursive, mode, path))
}

const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

fn random_chars(len: usize) -> String {
  let mut bytes = vec![0u8; len];
  rand::rng().fill(&mut bytes);
  bytes
    .iter()
    .map(|&byte| {
      let idx = (byte as usize) % CHARS.len();
      CHARS[idx] as char
    })
    .collect::<String>()
}

pub async fn mkdtemp(ctx: Ctx<'_>, prefix: String) -> Result<String> {
  mkdtemp_sync(ctx, prefix)
}

/// Only its owner may read a temporary directory, as with `mkdtemp(3)`.
pub fn mkdtemp_sync(ctx: Ctx<'_>, prefix: String) -> Result<String> {
  let path = prefix.clone() + &random_chars(6);
  create(&path, false, 0o700).map_err(|error| system_error::throw(&ctx, &error, "mkdtemp", &(prefix + "XXXXXX")))?;
  Ok(path)
}
