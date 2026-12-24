// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
mod access;
mod chmod;
mod fd;
mod file_handle;
mod guard;
mod mkdir;
mod open;
mod read_dir;
mod read_file;
mod realpath;
mod rename;
mod rm;
mod stats;
mod symlink;
mod unlink;
mod write_file;

use rquickjs::Value;
use rquickjs::{Class, Ctx, Function, Object, Result};
use rquickjs::{
  module::{Declarations, Exports, ModuleDef},
  prelude::{Async, Func},
};

use self::file_handle::FileHandle;
use self::guard::{
  access_guarded, access_sync_guarded, chmod_guarded, chmod_sync_guarded, copy_file_guarded, copy_file_sync_guarded,
  exists_sync_guarded, lstat_guarded, lstat_sync_guarded, mkdir_guarded, mkdir_sync_guarded, mkdtemp_guarded,
  mkdtemp_sync_guarded, open_guarded, read_dir_guarded, read_dir_sync_guarded, read_file_guarded,
  read_file_sync_guarded, realpath_guarded, realpath_sync_guarded, rename_guarded, rename_sync_guarded, rmdir_guarded,
  rmdir_sync_guarded, rmfile_guarded, rmfile_sync_guarded, stat_guarded, stat_sync_guarded, symlink_guarded,
  symlink_sync_guarded, unlink_guarded, unlink_sync_guarded, write_file_guarded, write_file_sync_guarded,
};
use self::read_dir::Dirent;
use self::stats::Stats;
use crate::node::bundled::Bundled;

pub const CONSTANT_F_OK: u32 = 0;
pub const CONSTANT_R_OK: u32 = 4;
pub const CONSTANT_W_OK: u32 = 2;
pub const CONSTANT_X_OK: u32 = 1;
pub const CONSTANT_COPYFILE_EXCL: u32 = 1;
pub const CONSTANT_COPYFILE_FICLONE: u32 = 2;
pub const CONSTANT_COPYFILE_FICLONE_FORCE: u32 = 4;

static FS: Bundled = Bundled::new("ferrijs:fs", include_str!("fs.js"));

const PROMISES_EXPORTS: &[&str] = &[
  "access",
  "appendFile",
  "chmod",
  "chown",
  "constants",
  "copyFile",
  "cp",
  "link",
  "lstat",
  "mkdir",
  "mkdtemp",
  "mkdtempDisposable",
  "open",
  "opendir",
  "readFile",
  "readdir",
  "readlink",
  "realpath",
  "rename",
  "rm",
  "rmdir",
  "stat",
  "symlink",
  "truncate",
  "unlink",
  "utimes",
  "watch",
  "writeFile",
];

const FS_EXPORTS: &[&str] = &[
  "Dir",
  "Dirent",
  "FileReadStream",
  "FileWriteStream",
  "ReadStream",
  "Stats",
  "WriteStream",
  "access",
  "accessSync",
  "appendFile",
  "appendFileSync",
  "chmod",
  "chmodSync",
  "chown",
  "chownSync",
  "close",
  "closeSync",
  "constants",
  "copyFile",
  "copyFileSync",
  "cp",
  "cpSync",
  "createReadStream",
  "createWriteStream",
  "exists",
  "existsSync",
  "fdatasync",
  "fdatasyncSync",
  "fstat",
  "fstatSync",
  "fsync",
  "fsyncSync",
  "ftruncate",
  "ftruncateSync",
  "futimes",
  "futimesSync",
  "link",
  "linkSync",
  "lstat",
  "lstatSync",
  "mkdir",
  "mkdirSync",
  "mkdtemp",
  "mkdtempDisposable",
  "mkdtempDisposableSync",
  "mkdtempSync",
  "open",
  "openAsBlob",
  "openSync",
  "opendir",
  "opendirSync",
  "promises",
  "read",
  "readFile",
  "readFileSync",
  "readSync",
  "readdir",
  "readdirSync",
  "readlink",
  "readlinkSync",
  "readv",
  "readvSync",
  "realpath",
  "realpathSync",
  "rename",
  "renameSync",
  "rm",
  "rmSync",
  "rmdir",
  "rmdirSync",
  "stat",
  "statSync",
  "symlink",
  "symlinkSync",
  "truncate",
  "truncateSync",
  "unlink",
  "unlinkSync",
  "unwatchFile",
  "utimes",
  "utimesSync",
  "watch",
  "watchFile",
  "write",
  "writeFile",
  "writeFileSync",
  "writeSync",
  "writev",
  "writevSync",
];

pub struct FsPromisesModule;

impl ModuleDef for FsPromisesModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    for name in PROMISES_EXPORTS {
      declare.declare(*name)?;
    }
    declare.declare("default")?;

    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    // The VM's ONE `fs/promises` namespace, not a second copy: Node
    // answers the same object for `fs.promises` and for an import of
    // this specifier.
    export_object(exports, &fs_promises_object(ctx)?)
  }
}

pub struct FsModule;

impl ModuleDef for FsModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    for name in FS_EXPORTS {
      declare.declare(*name)?;
    }
    declare.declare("default")?;

    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export_object(exports, &fs_object(ctx)?)
  }
}

/// The `fs` namespace: every sync entry point, `promises`, `constants`.
///
/// Shared with the module definition so an `import fs from "node:fs"` and
/// a host that installs `fs` some other way cannot disagree about what
/// the surface is.
pub fn fill_fs<'js>(ctx: &Ctx<'js>, target: &Object<'js>) -> Result<()> {
  let promises = Object::new(ctx.clone())?;
  export_promises(ctx, &promises)?;
  export_constants(ctx, target)?;

  // Every entry point is the guarded wrapper from
  // `guard.rs`, and `existsSync` lives there
  // too.
  target.set("promises", promises)?;
  target.set("accessSync", Func::from(access_sync_guarded))?;
  target.set("mkdirSync", Func::from(mkdir_sync_guarded))?;
  target.set("mkdtempSync", Func::from(mkdtemp_sync_guarded))?;
  target.set("readdirSync", Func::from(read_dir_sync_guarded))?;
  target.set("readFileSync", Func::from(read_file_sync_guarded))?;
  target.set("realpathSync", Func::from(realpath_sync_guarded))?;
  target.set("existsSync", Func::from(exists_sync_guarded))?;
  target.set("rmdirSync", Func::from(rmdir_sync_guarded))?;
  target.set("rmSync", Func::from(rmfile_sync_guarded))?;
  target.set("unlinkSync", Func::from(unlink_sync_guarded))?;
  target.set("copyFileSync", Func::from(copy_file_sync_guarded))?;
  target.set("statSync", Func::from(stat_sync_guarded))?;
  target.set("lstatSync", Func::from(lstat_sync_guarded))?;
  target.set("writeFileSync", Func::from(write_file_sync_guarded))?;
  target.set("chmodSync", Func::from(chmod_sync_guarded))?;
  target.set("renameSync", Func::from(rename_sync_guarded))?;
  target.set("symlinkSync", Func::from(symlink_sync_guarded))?;

  Ok(())
}

/// The VM's one `fs` namespace object.
///
/// Built once per context and remembered, because Node answers the same
/// object for every spelling: `require("fs") === require("node:fs")`, and
/// the global is that object too. Handing back a fresh one each time
/// would make those comparisons false and give a caller who patched a
/// method a copy nobody else sees.
pub fn fs_object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  cached(ctx, false)
}

/// The VM's one `fs/promises` namespace object.
pub fn fs_promises_object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  cached(ctx, true)
}

struct FsNamespaces {
  fs: rquickjs::Persistent<Object<'static>>,
  promises: rquickjs::Persistent<Object<'static>>,
}

// SAFETY: holds only `Persistent`s, which are lifetime-erased by
// construction.
#[allow(unsafe_code)]
unsafe impl rquickjs::JsLifetime<'_> for FsNamespaces {
  type Changed<'to> = FsNamespaces;
}

fn cached<'js>(ctx: &Ctx<'js>, promises: bool) -> Result<Object<'js>> {
  if let Some(ud) = ctx.userdata::<FsNamespaces>() {
    let held = if promises { ud.promises.clone() } else { ud.fs.clone() };
    if let Ok(obj) = held.restore(ctx) {
      return Ok(obj);
    }
  }
  let fs = Object::new(ctx.clone())?;
  define_classes(&fs)?;
  fill_fs(ctx, &fs)?;
  let promises_obj = Object::new(ctx.clone())?;
  export_promises(ctx, &promises_obj)?;
  // `fs.promises` and the `fs/promises` module are the same object in
  // Node, so the namespace built here is the one `fs` carries.
  fs.set("promises", promises_obj.clone())?;
  extend(ctx, &fs, &promises_obj)?;
  let answer = if promises { promises_obj.clone() } else { fs.clone() };
  let _ = ctx.store_userdata(FsNamespaces {
    fs: rquickjs::Persistent::save(ctx, fs),
    promises: rquickjs::Persistent::save(ctx, promises_obj),
  });
  Ok(answer)
}

/// `Dirent` / `FileHandle` / `Stats` are returned BY these functions, so
/// they have to be defined whichever way the surface was reached. The first
/// and the last are members of `fs`, as in Node; a `FileHandle` is only ever
/// handed out.
fn define_classes(fs: &Object<'_>) -> Result<()> {
  Class::<Dirent>::define(fs)?;
  Class::<Stats>::define(fs)?;
  Class::<FileHandle>::define(fs)?;
  fs.remove("FileHandle")?;
  Ok(())
}

/// Hand the native surface to `fs.js`, which completes it in place.
fn extend<'js>(ctx: &Ctx<'js>, fs: &Object<'js>, promises: &Object<'js>) -> Result<()> {
  let deps = Object::new(ctx.clone())?;
  deps.set("Buffer", ctx.globals().get::<_, Value<'js>>("Buffer")?)?;
  // Both only when something needs them: the streams are a large module.
  deps.set(
    "stream",
    Function::new(ctx.clone(), |ctx: Ctx<'js>| crate::node::stream::stream_namespace(&ctx))?,
  )?;
  deps.set(
    "process",
    Function::new(ctx.clone(), |ctx: Ctx<'js>| crate::node::process::process_object(&ctx))?,
  )?;
  let factory: Function<'js> = FS.evaluate(ctx)?.get()?;
  factory.call((fs.clone(), promises.clone(), fd::natives(ctx)?, deps))
}

fn export_promises<'js>(ctx: &Ctx<'js>, exports: &Object<'js>) -> Result<()> {
  export_constants(ctx, exports)?;

  exports.set("access", Func::from(Async(access_guarded)))?;
  exports.set("open", Func::from(Async(open_guarded)))?;
  exports.set("readFile", Func::from(Async(read_file_guarded)))?;
  exports.set("realpath", Func::from(Async(realpath_guarded)))?;
  exports.set("writeFile", Func::from(Async(write_file_guarded)))?;
  exports.set("rename", Func::from(Async(rename_guarded)))?;
  exports.set("readdir", Func::from(Async(read_dir_guarded)))?;
  exports.set("mkdir", Func::from(Async(mkdir_guarded)))?;
  exports.set("mkdtemp", Func::from(Async(mkdtemp_guarded)))?;
  exports.set("rm", Func::from(Async(rmfile_guarded)))?;
  exports.set("unlink", Func::from(Async(unlink_guarded)))?;
  exports.set("copyFile", Func::from(Async(copy_file_guarded)))?;
  exports.set("rmdir", Func::from(Async(rmdir_guarded)))?;
  exports.set("stat", Func::from(Async(stat_guarded)))?;
  exports.set("lstat", Func::from(Async(lstat_guarded)))?;
  exports.set("chmod", Func::from(Async(chmod_guarded)))?;
  exports.set("symlink", Func::from(Async(symlink_guarded)))?;

  Ok(())
}

fn export_constants<'js>(ctx: &Ctx<'js>, exports: &Object<'js>) -> Result<()> {
  let constants = Object::new(ctx.clone())?;
  constants.set("F_OK", CONSTANT_F_OK)?;
  constants.set("R_OK", CONSTANT_R_OK)?;
  constants.set("W_OK", CONSTANT_W_OK)?;
  constants.set("X_OK", CONSTANT_X_OK)?;
  constants.set("COPYFILE_EXCL", CONSTANT_COPYFILE_EXCL)?;
  constants.set("COPYFILE_FICLONE", CONSTANT_COPYFILE_FICLONE)?;
  constants.set("COPYFILE_FICLONE_FORCE", CONSTANT_COPYFILE_FICLONE_FORCE)?;

  fd::constants(&constants)?;

  exports.set("constants", constants)?;

  Ok(())
}

/// Install `fs` as a global.
///
/// Node has no global `fs`. A host that wants one (a scripting surface
/// where `fs.readFileSync` with no import is the expected ergonomics)
/// opts in here; what it names is this module's own surface — the same
/// object an `import` of `node:fs` answers with, so the two cannot drift.
///
/// # Errors
///
/// Returns an error if the global cannot be defined.
pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  ctx.globals().set("fs", fs_object(ctx)?)
}

/// Export every member of `namespace`, plus `namespace` itself as
/// `default`.
///
/// Unlike `export_default`, the object handed out IS the one passed in,
/// so an import and the global stay the same object.
fn export_object<'js>(exports: &Exports<'js>, namespace: &Object<'js>) -> Result<()> {
  for name in namespace.keys::<String>() {
    let name = name?;
    let value: Value<'js> = namespace.get(&name)?;
    exports.export(name, value)?;
  }
  exports.export("default", namespace.clone())?;
  Ok(())
}
