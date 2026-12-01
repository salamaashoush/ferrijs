//! LOCAL DELTA: `unlink` and `copyFile`, which upstream lacks. Packages
//! delete and copy single files through these Node names (`tmp`,
//! download cleanup), not through `rm`.
use crate::utils::result::ResultExt;
use rquickjs::{Ctx, Result};
use tokio::fs;

use super::CONSTANT_COPYFILE_EXCL;

pub async fn unlink(ctx: Ctx<'_>, path: String) -> Result<()> {
    fs::remove_file(&path)
        .await
        .or_throw_msg(&ctx, &["Can't unlink \"", &path, "\""].concat())
}

pub fn unlink_sync(ctx: Ctx<'_>, path: String) -> Result<()> {
    std::fs::remove_file(&path).or_throw_msg(&ctx, &["Can't unlink \"", &path, "\""].concat())
}

pub async fn copy_file(ctx: Ctx<'_>, src: String, dest: String, mode: u32) -> Result<()> {
    if (mode & CONSTANT_COPYFILE_EXCL) != 0 {
        let mut reader = fs::File::open(&src)
            .await
            .or_throw_msg(&ctx, &["Can't copy \"", &src, "\" to \"", &dest, "\""].concat())?;
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .await
            .or_throw_msg(&ctx, &["Can't copy \"", &src, "\" to \"", &dest, "\""].concat())?;
        tokio::io::copy(&mut reader, &mut writer)
            .await
            .map(|_| ())
            .or_throw_msg(&ctx, &["Can't copy \"", &src, "\" to \"", &dest, "\""].concat())
    } else {
        fs::copy(&src, &dest)
            .await
            .map(|_| ())
            .or_throw_msg(&ctx, &["Can't copy \"", &src, "\" to \"", &dest, "\""].concat())
    }
}

pub fn copy_file_sync(ctx: Ctx<'_>, src: String, dest: String, mode: u32) -> Result<()> {
    if (mode & CONSTANT_COPYFILE_EXCL) != 0 {
        let mut reader = std::fs::File::open(&src)
            .or_throw_msg(&ctx, &["Can't copy \"", &src, "\" to \"", &dest, "\""].concat())?;
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .or_throw_msg(&ctx, &["Can't copy \"", &src, "\" to \"", &dest, "\""].concat())?;
        std::io::copy(&mut reader, &mut writer)
            .map(|_| ())
            .or_throw_msg(&ctx, &["Can't copy \"", &src, "\" to \"", &dest, "\""].concat())
    } else {
        std::fs::copy(&src, &dest)
            .map(|_| ())
            .or_throw_msg(&ctx, &["Can't copy \"", &src, "\" to \"", &dest, "\""].concat())
    }
}
