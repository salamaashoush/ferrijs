// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use std::io;

use crate::node::{coded, system_error};
use rquickjs::{Ctx, Object, Result, function::Opt};

#[derive(Clone, Copy)]
struct Options {
  recursive: bool,
  force: bool,
}

impl Options {
  fn read(options: Opt<Object<'_>>) -> Self {
    let flag = |name: &str| {
      options
        .0
        .as_ref()
        .is_some_and(|options| options.get(name).unwrap_or_default())
    };
    Self {
      recursive: flag("recursive"),
      force: flag("force"),
    }
  }
}

fn remove_dir(path: &str, recursive: bool) -> io::Result<()> {
  if recursive {
    std::fs::remove_dir_all(path)
  } else {
    std::fs::remove_dir(path)
  }
}

/// What stopped an `rm`: a call that failed, or a directory nobody said to
/// remove recursively.
enum Refusal {
  Call(&'static str, io::Error),
  Directory,
}

/// The path itself is removed, never what a link at it leads to. `force`
/// forgives a path that is not there and nothing else.
fn remove(path: &str, options: Options) -> std::result::Result<(), Refusal> {
  let metadata = match std::fs::symlink_metadata(path) {
    Ok(metadata) => metadata,
    Err(error) if options.force && error.kind() == io::ErrorKind::NotFound => return Ok(()),
    Err(error) => return Err(Refusal::Call("lstat", error)),
  };
  if !metadata.is_dir() {
    return std::fs::remove_file(path).map_err(|error| Refusal::Call("unlink", error));
  }
  if !options.recursive {
    return Err(Refusal::Directory);
  }
  std::fs::remove_dir_all(path).map_err(|error| Refusal::Call("rm", error))
}

fn report(ctx: &Ctx<'_>, refusal: &Refusal, path: &str) -> rquickjs::Error {
  match refusal {
    Refusal::Call(syscall, error) => system_error::throw(ctx, error, syscall, path),
    Refusal::Directory => coded(
      ctx,
      "Error",
      "ERR_FS_EISDIR",
      &format!("Path is a directory: rm returned EISDIR (is a directory) {path}"),
    ),
  }
}

pub async fn rmdir<'js>(ctx: Ctx<'js>, path: String, options: Opt<Object<'js>>) -> Result<()> {
  let Options { recursive, .. } = Options::read(options);
  let target = path.clone();
  tokio::task::spawn_blocking(move || remove_dir(&target, recursive))
    .await
    .map_err(io::Error::other)?
    .map_err(|error| system_error::throw(&ctx, &error, "rmdir", &path))
}

pub fn rmdir_sync<'js>(ctx: Ctx<'js>, path: String, options: Opt<Object<'js>>) -> Result<()> {
  let Options { recursive, .. } = Options::read(options);
  remove_dir(&path, recursive).map_err(|error| system_error::throw(&ctx, &error, "rmdir", &path))
}

pub async fn rmfile<'js>(ctx: Ctx<'js>, path: String, options: Opt<Object<'js>>) -> Result<()> {
  let options = Options::read(options);
  let target = path.clone();
  tokio::task::spawn_blocking(move || remove(&target, options))
    .await
    .map_err(io::Error::other)?
    .map_err(|refusal| report(&ctx, &refusal, &path))
}

pub fn rmfile_sync<'js>(ctx: Ctx<'js>, path: String, options: Opt<Object<'js>>) -> Result<()> {
  remove(&path, Options::read(options)).map_err(|refusal| report(&ctx, &refusal, &path))
}
