#[cfg(unix)]
use crate::node::system_error;
use rquickjs::{Ctx, Result};
#[cfg(unix)]
use std::os::unix::prelude::PermissionsExt;

pub(crate) async fn set_mode(ctx: Ctx<'_>, path: &str, mode: u32) -> Result<()> {
  #[cfg(unix)]
  {
    tokio::fs::set_permissions(path, PermissionsExt::from_mode(mode))
      .await
      .map_err(|error| system_error::throw(&ctx, &error, "chmod", path))?;
  }
  #[cfg(not(unix))]
  {
    _ = ctx;
    _ = path;
    _ = mode;
  }
  Ok(())
}

pub(crate) fn set_mode_sync(ctx: Ctx<'_>, path: &str, mode: u32) -> Result<()> {
  #[cfg(unix)]
  {
    std::fs::set_permissions(path, PermissionsExt::from_mode(mode))
      .map_err(|error| system_error::throw(&ctx, &error, "chmod", path))?;
  }
  #[cfg(not(unix))]
  {
    _ = ctx;
    _ = path;
    _ = mode;
  }
  Ok(())
}

pub async fn chmod(ctx: Ctx<'_>, path: String, mode: u32) -> Result<()> {
  set_mode(ctx, &path, mode).await
}

pub fn chmod_sync(ctx: Ctx<'_>, path: String, mode: u32) -> Result<()> {
  set_mode_sync(ctx, &path, mode)
}
