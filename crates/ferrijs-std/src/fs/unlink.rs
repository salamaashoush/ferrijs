//! `unlink` and `copyFile`. Packages
//! delete and copy single files through these Node names (`tmp`,
//! download cleanup), not through `rm`.
use crate::node::system_error;
use rquickjs::{Ctx, Result};
use tokio::fs;

use super::CONSTANT_COPYFILE_EXCL;

pub async fn unlink(ctx: Ctx<'_>, path: String) -> Result<()> {
  fs::remove_file(&path)
    .await
    .map_err(|error| system_error::throw(&ctx, &error, "unlink", &path))
}

pub fn unlink_sync(ctx: Ctx<'_>, path: String) -> Result<()> {
  std::fs::remove_file(&path).map_err(|error| system_error::throw(&ctx, &error, "unlink", &path))
}

pub async fn copy_file(ctx: Ctx<'_>, src: String, dest: String, mode: u32) -> Result<()> {
  let failed = |error: std::io::Error| system_error::throw_between(&ctx, &error, "copyfile", &src, &dest);
  if (mode & CONSTANT_COPYFILE_EXCL) != 0 {
    let mut reader = fs::File::open(&src).await.map_err(failed)?;
    let mut writer = fs::OpenOptions::new()
      .write(true)
      .create_new(true)
      .open(&dest)
      .await
      .map_err(failed)?;
    tokio::io::copy(&mut reader, &mut writer)
      .await
      .map(|_| ())
      .map_err(failed)
  } else {
    fs::copy(&src, &dest).await.map(|_| ()).map_err(failed)
  }
}

pub fn copy_file_sync(ctx: Ctx<'_>, src: String, dest: String, mode: u32) -> Result<()> {
  let failed = |error: std::io::Error| system_error::throw_between(&ctx, &error, "copyfile", &src, &dest);
  if (mode & CONSTANT_COPYFILE_EXCL) != 0 {
    let mut reader = std::fs::File::open(&src).map_err(failed)?;
    let mut writer = std::fs::OpenOptions::new()
      .write(true)
      .create_new(true)
      .open(&dest)
      .map_err(failed)?;
    std::io::copy(&mut reader, &mut writer).map(|_| ()).map_err(failed)
  } else {
    std::fs::copy(&src, &dest).map(|_| ()).map_err(failed)
  }
}
