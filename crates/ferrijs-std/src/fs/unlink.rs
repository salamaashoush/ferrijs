//! LOCAL DELTA: `unlink` and `copyFile`, which upstream lacks. Packages
//! delete and copy single files through these Node names (`tmp`,
//! download cleanup), not through `rm`.
use crate::utils::result::ResultExt;
use rquickjs::{Ctx, Result};
use tokio::fs;

pub async fn unlink(ctx: Ctx<'_>, path: String) -> Result<()> {
    fs::remove_file(&path)
        .await
        .or_throw_msg(&ctx, &["Can't unlink \"", &path, "\""].concat())
}

pub fn unlink_sync(ctx: Ctx<'_>, path: String) -> Result<()> {
    std::fs::remove_file(&path).or_throw_msg(&ctx, &["Can't unlink \"", &path, "\""].concat())
}

pub async fn copy_file(ctx: Ctx<'_>, src: String, dest: String) -> Result<()> {
    fs::copy(&src, &dest)
        .await
        .map(|_| ())
        .or_throw_msg(&ctx, &["Can't copy \"", &src, "\" to \"", &dest, "\""].concat())
}

pub fn copy_file_sync(ctx: Ctx<'_>, src: String, dest: String) -> Result<()> {
    std::fs::copy(&src, &dest)
        .map(|_| ())
        .or_throw_msg(&ctx, &["Can't copy \"", &src, "\" to \"", &dest, "\""].concat())
}
