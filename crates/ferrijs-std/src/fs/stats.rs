// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
#[allow(unused_imports)]
use std::{
  fs::Metadata,
  time::{Duration, SystemTime},
};

use crate::node::system_error;
use crate::utils::result::ResultExt;
use rquickjs::{Ctx, Result};
use tokio::fs;

// The Stats implementation is very much based on Unix. The Windows implementation
// tries its best to mimic the implementation of libuv since it is the standard.
// See: https://github.com/libuv/libuv/blob/90648ea3e55125a5a819b32106da6462da310da6/src/win/fs.c
//
// By comparison, the Deno implementation is very basic and doesn't even try much.
// See: https://github.com/denoland/deno/blob/c9da27e147d0681724dd647593abbaa46417feb7/ext/io/fs.rs#L114-L182
//
// This implementation doesn't handle files created before UNIX_EPOCH.

#[rquickjs::class]
#[derive(rquickjs::class::Trace, rquickjs::JsLifetime)]
pub struct Stats {
  #[qjs(skip_trace)]
  metadata: Metadata,
}

#[rquickjs::methods(rename_all = "camelCase")]
impl Stats {
  /// There for `instanceof`: only this module makes one.
  #[qjs(constructor)]
  pub fn construct(ctx: Ctx<'_>) -> Result<Self> {
    Err(crate::node::coded(
      &ctx,
      "TypeError",
      "ERR_ILLEGAL_CONSTRUCTOR",
      "Illegal constructor",
    ))
  }

  #[qjs(skip)]
  pub fn new(metadata: Metadata) -> Self {
    Self { metadata }
  }

  #[qjs(get, enumerable)]
  pub fn dev(&self) -> u64 {
    #[cfg(unix)]
    {
      self.metadata.dev()
    }
    #[cfg(not(unix))]
    {
      // Unstable feature, see https://github.com/rust-lang/rust/issues/63010
      0
    }
  }

  #[qjs(get, enumerable)]
  pub fn ino(&self) -> u64 {
    #[cfg(unix)]
    {
      self.metadata.ino()
    }
    #[cfg(not(unix))]
    {
      // Unstable feature, see https://github.com/rust-lang/rust/issues/63010
      0
    }
  }

  #[qjs(get, enumerable)]
  pub fn mode(&self) -> u32 {
    #[cfg(unix)]
    {
      self.metadata.mode()
    }
    #[cfg(not(unix))]
    {
      0o666
    }
  }

  #[qjs(get, enumerable)]
  pub fn nlink(&self) -> u64 {
    #[cfg(unix)]
    {
      self.metadata.nlink()
    }
    #[cfg(not(unix))]
    {
      // Unstable feature, see https://github.com/rust-lang/rust/issues/63010
      1
    }
  }

  #[qjs(get, enumerable)]
  pub fn uid(&self) -> u32 {
    #[cfg(unix)]
    {
      self.metadata.uid()
    }
    #[cfg(not(unix))]
    {
      0
    }
  }

  #[qjs(get, enumerable)]
  pub fn gid(&self) -> u32 {
    #[cfg(unix)]
    {
      self.metadata.gid()
    }
    #[cfg(not(unix))]
    {
      0
    }
  }

  #[qjs(get, enumerable)]
  pub fn rdev(&self) -> u64 {
    #[cfg(unix)]
    {
      self.metadata.rdev()
    }
    #[cfg(not(unix))]
    {
      0
    }
  }

  #[qjs(get, enumerable)]
  pub fn size(&self) -> u64 {
    #[cfg(unix)]
    {
      self.metadata.size()
    }
    #[cfg(windows)]
    {
      if self.metadata.is_dir() {
        0
      } else {
        self.metadata.file_size()
      }
    }
    #[cfg(not(any(unix, windows)))]
    {
      0
    }
  }

  #[qjs(get, enumerable)]
  pub fn blksize(&self) -> u64 {
    #[cfg(unix)]
    {
      self.metadata.blksize()
    }
    #[cfg(not(unix))]
    {
      4096
    }
  }

  #[qjs(get, enumerable)]
  pub fn blocks(&self) -> u64 {
    #[cfg(unix)]
    {
      self.metadata.blocks()
    }
    #[cfg(not(unix))]
    {
      0
    }
  }

  #[qjs(get, enumerable)]
  pub fn atime_ms(&self, ctx: Ctx<'_>) -> Result<f64> {
    self.atime(ctx).map(epoch_millis)
  }

  #[qjs(get, enumerable)]
  pub fn mtime_ms(&self, ctx: Ctx<'_>) -> Result<f64> {
    self.mtime(ctx).map(epoch_millis)
  }

  #[qjs(get, enumerable)]
  pub fn ctime_ms(&self, ctx: Ctx<'_>) -> Result<f64> {
    self.ctime(ctx).map(epoch_millis)
  }

  #[qjs(get, enumerable)]
  pub fn birthtime_ms(&self, ctx: Ctx<'_>) -> Result<f64> {
    self.birthtime(ctx).map(epoch_millis)
  }

  #[qjs(get, enumerable)]
  pub fn atime(&self, ctx: Ctx<'_>) -> Result<SystemTime> {
    self.metadata.accessed().or_throw(&ctx)
  }

  #[qjs(get, enumerable)]
  pub fn mtime(&self, ctx: Ctx<'_>) -> Result<SystemTime> {
    self.metadata.modified().or_throw(&ctx)
  }

  #[qjs(get, enumerable)]
  pub fn ctime(&self, ctx: Ctx<'_>) -> Result<SystemTime> {
    #[cfg(unix)]
    {
      let nanos = Duration::from_nanos(self.metadata.ctime_nsec().unsigned_abs());
      let seconds = Duration::from_secs(self.metadata.ctime().unsigned_abs());
      let whole = if self.metadata.ctime() < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(seconds)
      } else {
        SystemTime::UNIX_EPOCH.checked_add(seconds)
      };
      whole
        .and_then(|time| time.checked_add(nanos))
        .or_throw_msg(&ctx, "ctime is out of range")
    }
    #[cfg(not(unix))]
    {
      self.metadata.modified().or_throw(&ctx)
    }
  }

  #[qjs(get, enumerable)]
  pub fn birthtime(&self, ctx: Ctx<'_>) -> Result<SystemTime> {
    self.metadata.created().or_throw(&ctx)
  }

  pub fn is_file(&self) -> bool {
    self.metadata.is_file()
  }

  /// @deprecated Use `is_directory` instead
  pub fn is_dir(&self) -> bool {
    self.metadata.is_dir()
  }

  pub fn is_directory(&self) -> bool {
    self.metadata.is_dir()
  }

  /// @deprecated Use `is_symbolic_link` instead
  pub fn is_symlink(&self) -> bool {
    self.metadata.is_symlink()
  }

  pub fn is_symbolic_link(&self) -> bool {
    self.metadata.is_symlink()
  }

  #[qjs(rename = "isFIFO")]
  pub fn is_fifo(&self) -> bool {
    #[cfg(unix)]
    {
      self.metadata.file_type().is_fifo()
    }
    #[cfg(not(unix))]
    {
      false
    }
  }

  pub fn is_block_device(&self) -> bool {
    #[cfg(unix)]
    {
      self.metadata.file_type().is_block_device()
    }
    #[cfg(not(unix))]
    {
      false
    }
  }

  pub fn is_character_device(&self) -> bool {
    #[cfg(unix)]
    {
      self.metadata.file_type().is_char_device()
    }
    #[cfg(not(unix))]
    {
      false
    }
  }

  pub fn is_socket(&self) -> bool {
    #[cfg(unix)]
    {
      self.metadata.file_type().is_socket()
    }
    #[cfg(not(unix))]
    {
      false
    }
  }
}

pub async fn stat_fn(ctx: Ctx<'_>, path: String) -> Result<Stats> {
  let metadata = fs::metadata(&path)
    .await
    .map_err(|error| system_error::throw(&ctx, &error, "stat", &path))?;

  let stats = Stats::new(metadata);

  Ok(stats)
}

pub fn stat_fn_sync(ctx: Ctx<'_>, path: String) -> Result<Stats> {
  let metadata = std::fs::metadata(&path).map_err(|error| system_error::throw(&ctx, &error, "stat", &path))?;

  let stats = Stats::new(metadata);

  Ok(stats)
}

pub async fn lstat_fn(ctx: Ctx<'_>, path: String) -> Result<Stats> {
  let metadata = fs::symlink_metadata(&path)
    .await
    .map_err(|error| system_error::throw(&ctx, &error, "lstat", &path))?;

  let stats = Stats::new(metadata);

  Ok(stats)
}

pub fn lstat_fn_sync(ctx: Ctx<'_>, path: String) -> Result<Stats> {
  let metadata = std::fs::symlink_metadata(&path).map_err(|error| system_error::throw(&ctx, &error, "lstat", &path))?;

  let stats = Stats::new(metadata);

  Ok(stats)
}

/// Milliseconds since the epoch, with the fraction the file system keeps.
fn epoch_millis(time: SystemTime) -> f64 {
  match time.duration_since(SystemTime::UNIX_EPOCH) {
    Ok(after) => after.as_secs_f64() * 1e3,
    Err(before) => -before.duration().as_secs_f64() * 1e3,
  }
}
