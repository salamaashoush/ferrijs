use crate::node::system_error;
use rquickjs::{Ctx, Result};

pub async fn rename(ctx: Ctx<'_>, old_path: String, new_path: String) -> Result<()> {
  tokio::fs::rename(&old_path, &new_path)
    .await
    .map_err(|error| system_error::throw_between(&ctx, &error, "rename", &old_path, &new_path))
}

pub fn rename_sync(ctx: Ctx<'_>, old_path: String, new_path: String) -> Result<()> {
  std::fs::rename(&old_path, &new_path)
    .map_err(|error| system_error::throw_between(&ctx, &error, "rename", &old_path, &new_path))
}
