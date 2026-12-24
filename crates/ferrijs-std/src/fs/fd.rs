//! File descriptors, and the path operations `fs.js` builds the rest of
//! `node:fs` from.
//!
//! A descriptor names an entry in a table of the realm's, never one of the
//! process: a script that could name those could write to any file or socket
//! its host has open. The grant is checked when a file is opened, and holding
//! the number is then the capability, as with a `FileHandle`.
//!
//! All of it is synchronous, for `fs.readSync` and its kin have to be. The
//! streams read and write 64 KiB at a time through it.

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

use rquickjs::function::{Func, Opt};
use rquickjs::{Ctx, IntoJs, JsLifetime, Object, Result, Value};

use super::guard::PathLike;
use super::stats::Stats;
use crate::buffer::Buffer;
use crate::node::system_error;
use crate::permissions::{check_read, check_write};
use crate::utils::bytes::ObjectBytes;

/// 0, 1 and 2 are the standard streams everywhere, so files start at 3.
const FIRST: usize = 3;
/// The most one read asks for. A script picks the length, and a failed
/// allocation would end the process.
const MAX_READ: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct Table(RefCell<Vec<Option<File>>>);

// SAFETY: holds files only, no JS value.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Table {
  type Changed<'to> = Table;
}

fn with_file<R>(ctx: &Ctx<'_>, fd: i32, syscall: &str, operation: impl FnOnce(&File) -> io::Result<R>) -> Result<R> {
  let bad = || io::Error::from_raw_os_error(libc::EBADF);
  let outcome = ctx.userdata::<Table>().map_or_else(
    || Err(bad()),
    |table| {
      let files = table.0.borrow();
      let file = usize::try_from(fd)
        .ok()
        .and_then(|fd| fd.checked_sub(FIRST))
        .and_then(|at| files.get(at))
        .and_then(Option::as_ref);
      file.map_or_else(|| Err(bad()), operation)
    },
  );
  outcome.map_err(|error| system_error::throw_call(ctx, &error, syscall))
}

/// What a flag string or an `O_*` mask asks for.
#[allow(clippy::struct_excessive_bools)] // One per flag, as `OpenOptions` takes them.
#[derive(Default)]
struct Flags {
  read: bool,
  write: bool,
  append: bool,
  create: bool,
  exclusive: bool,
  truncate: bool,
}

impl Flags {
  fn parse(ctx: &Ctx<'_>, flags: Option<&Value<'_>>) -> Result<Self> {
    let Some(flags) = flags.filter(|flags| !flags.is_undefined() && !flags.is_null()) else {
      return Ok(Self {
        read: true,
        ..Self::default()
      });
    };
    if let Some(mask) = flags.as_number() {
      #[allow(clippy::cast_possible_truncation)] // An `O_*` mask is an int.
      let mask = mask as i32;
      let access = mask & (libc::O_RDONLY | libc::O_WRONLY | libc::O_RDWR);
      return Ok(Self {
        read: access != libc::O_WRONLY,
        write: access != libc::O_RDONLY,
        append: mask & libc::O_APPEND != 0,
        create: mask & libc::O_CREAT != 0,
        exclusive: mask & libc::O_EXCL != 0,
        truncate: mask & libc::O_TRUNC != 0,
      });
    }
    let text: String = flags.get()?;
    let refused = || {
      crate::node::coded(
        ctx,
        "TypeError",
        "ERR_INVALID_ARG_VALUE",
        &format!("The argument 'flags' is invalid. Received '{text}'"),
      )
    };
    let mut parsed = Self::default();
    match text.chars().next() {
      Some('r') => parsed.read = true,
      Some('w') => (parsed.write, parsed.create, parsed.truncate) = (true, true, true),
      Some('a') => (parsed.write, parsed.create, parsed.append) = (true, true, true),
      _ => return Err(refused()),
    }
    for extra in text.chars().skip(1) {
      match extra {
        '+' => (parsed.read, parsed.write) = (true, true),
        'x' if parsed.create => parsed.exclusive = true,
        's' => {},
        _ => return Err(refused()),
      }
    }
    Ok(parsed)
  }
}

fn open<'js>(ctx: Ctx<'js>, path: PathLike, flags: Opt<Value<'js>>, mode: Opt<Value<'js>>) -> Result<i32> {
  let path = path.0;
  let flags = Flags::parse(&ctx, flags.0.as_ref())?;
  if flags.read {
    check_read(&ctx, Path::new(&path))?;
  }
  if flags.write || flags.create || flags.truncate {
    check_write(&ctx, Path::new(&path))?;
  }
  let mut options = OpenOptions::new();
  options
    .read(flags.read)
    .write(flags.write && !flags.append)
    .append(flags.append)
    .truncate(flags.truncate && !flags.append)
    .create(flags.create && !flags.exclusive)
    .create_new(flags.create && flags.exclusive);
  #[cfg(unix)]
  if let Some(mode) = mode.0.as_ref().and_then(Value::as_number) {
    use std::os::unix::fs::OpenOptionsExt as _;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Permission bits.
    options.mode(mode as u32);
  }
  #[cfg(not(unix))]
  let _ = mode;
  let file = options
    .open(&path)
    .map_err(|error| system_error::throw(&ctx, &error, "open", &path))?;

  if ctx.userdata::<Table>().is_none() {
    let _ = ctx.store_userdata(Table::default());
  }
  let table = ctx.userdata::<Table>().ok_or(rquickjs::Error::Unknown)?;
  let mut files = table.0.borrow_mut();
  let at = files.iter().position(Option::is_none).unwrap_or(files.len());
  if at == files.len() {
    files.push(Some(file));
  } else {
    files[at] = Some(file);
  }
  i32::try_from(at + FIRST).map_err(|_| rquickjs::Error::Unknown)
}

fn close(ctx: Ctx<'_>, fd: i32) -> Result<()> {
  with_file(&ctx, fd, "close", |_| Ok(()))?;
  if let Some(table) = ctx.userdata::<Table>()
    && let Ok(fd) = usize::try_from(fd)
  {
    table.0.borrow_mut()[fd - FIRST] = None;
  }
  Ok(())
}

/// Up to `length` bytes from `position`, or from where the file is.
fn read(ctx: Ctx<'_>, fd: i32, length: usize, position: Option<f64>) -> Result<Value<'_>> {
  let mut bytes = vec![0; length.min(MAX_READ)];
  let count = with_file(&ctx, fd, "read", |mut file| match offset(position) {
    Some(at) => read_at(file, &mut bytes, at),
    None => io::Read::read(&mut file, &mut bytes),
  })?;
  bytes.truncate(count);
  Buffer(bytes).into_js(&ctx)
}

fn write<'js>(ctx: Ctx<'js>, fd: i32, data: ObjectBytes<'js>, position: Option<f64>) -> Result<usize> {
  let data = data.as_bytes(&ctx)?;
  with_file(&ctx, fd, "write", |mut file| match offset(position) {
    Some(at) => write_at(file, data, at),
    None => io::Write::write(&mut file, data),
  })
}

/// A position a script gave: a negative one, like none, means "where it is".
fn offset(position: Option<f64>) -> Option<u64> {
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Checked not to be negative.
  position.filter(|at| *at >= 0.0).map(|at| at as u64)
}

#[cfg(unix)]
fn read_at(file: &File, bytes: &mut [u8], at: u64) -> io::Result<usize> {
  std::os::unix::fs::FileExt::read_at(file, bytes, at)
}
#[cfg(unix)]
fn write_at(file: &File, bytes: &[u8], at: u64) -> io::Result<usize> {
  std::os::unix::fs::FileExt::write_at(file, bytes, at)
}
#[cfg(windows)]
fn read_at(file: &File, bytes: &mut [u8], at: u64) -> io::Result<usize> {
  std::os::windows::fs::FileExt::seek_read(file, bytes, at)
}
#[cfg(windows)]
fn write_at(file: &File, bytes: &[u8], at: u64) -> io::Result<usize> {
  std::os::windows::fs::FileExt::seek_write(file, bytes, at)
}

fn fstat(ctx: Ctx<'_>, fd: i32) -> Result<Stats> {
  with_file(&ctx, fd, "fstat", File::metadata).map(Stats::new)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped to zero first.
fn ftruncate(ctx: Ctx<'_>, fd: i32, length: Opt<f64>) -> Result<()> {
  let length = length.0.unwrap_or(0.0).max(0.0) as u64;
  with_file(&ctx, fd, "ftruncate", |file| file.set_len(length))
}

fn fsync(ctx: Ctx<'_>, fd: i32) -> Result<()> {
  with_file(&ctx, fd, "fsync", File::sync_all)
}

/// Seconds since the epoch, as Node takes times, whole or not.
fn system_time(seconds: f64) -> std::time::SystemTime {
  let span = std::time::Duration::try_from_secs_f64(seconds.abs()).unwrap_or_default();
  if seconds < 0.0 {
    std::time::UNIX_EPOCH - span
  } else {
    std::time::UNIX_EPOCH + span
  }
}

fn times(accessed: f64, modified: f64) -> std::fs::FileTimes {
  std::fs::FileTimes::new()
    .set_accessed(system_time(accessed))
    .set_modified(system_time(modified))
}

fn futimes(ctx: Ctx<'_>, fd: i32, accessed: f64, modified: f64) -> Result<()> {
  with_file(&ctx, fd, "futime", |file| file.set_times(times(accessed, modified)))
}

fn utimes(ctx: Ctx<'_>, path: PathLike, accessed: f64, modified: f64) -> Result<()> {
  check_write(&ctx, Path::new(&path.0))?;
  // A directory opens for reading only, and that is enough to set its times.
  File::open(&path.0)
    .and_then(|file| file.set_times(times(accessed, modified)))
    .map_err(|error| system_error::throw(&ctx, &error, "utime", &path.0))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped to zero first.
fn truncate(ctx: Ctx<'_>, path: PathLike, length: Opt<f64>) -> Result<()> {
  check_write(&ctx, Path::new(&path.0))?;
  let length = length.0.unwrap_or(0.0).max(0.0) as u64;
  OpenOptions::new()
    .write(true)
    .open(&path.0)
    .and_then(|file| file.set_len(length))
    .map_err(|error| system_error::throw(&ctx, &error, "open", &path.0))
}

fn readlink(ctx: Ctx<'_>, path: PathLike) -> Result<String> {
  check_read(&ctx, Path::new(&path.0))?;
  std::fs::read_link(&path.0)
    .map(|target| target.to_string_lossy().into_owned())
    .map_err(|error| system_error::throw(&ctx, &error, "readlink", &path.0))
}

/// A second name reaches everything the first does, so linking needs what
/// using the file under either name would.
fn link(ctx: Ctx<'_>, existing: PathLike, new: PathLike) -> Result<()> {
  check_read(&ctx, Path::new(&existing.0))?;
  check_write(&ctx, Path::new(&existing.0))?;
  check_write(&ctx, Path::new(&new.0))?;
  std::fs::hard_link(&existing.0, &new.0).map_err(|error| system_error::throw(&ctx, &error, "link", &existing.0))
}

#[cfg(unix)]
fn chown(ctx: Ctx<'_>, path: PathLike, user: u32, group: u32) -> Result<()> {
  check_write(&ctx, Path::new(&path.0))?;
  std::os::unix::fs::chown(&path.0, Some(user), Some(group))
    .map_err(|error| system_error::throw(&ctx, &error, "chown", &path.0))
}
#[cfg(not(unix))]
fn chown(ctx: Ctx<'_>, path: PathLike, _user: u32, _group: u32) -> Result<()> {
  // A no-op on Windows, as in Node.
  check_write(&ctx, Path::new(&path.0))
}

/// The functions `fs.js` is handed.
pub(super) fn natives<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let native = Object::new(ctx.clone())?;
  native.set("open", Func::from(open))?;
  native.set("close", Func::from(close))?;
  native.set("read", Func::from(read))?;
  native.set("write", Func::from(write))?;
  native.set("fstat", Func::from(fstat))?;
  native.set("ftruncate", Func::from(ftruncate))?;
  native.set("fsync", Func::from(fsync))?;
  native.set("futimes", Func::from(futimes))?;
  native.set("utimes", Func::from(utimes))?;
  native.set("truncate", Func::from(truncate))?;
  native.set("readlink", Func::from(readlink))?;
  native.set("link", Func::from(link))?;
  native.set("chown", Func::from(chown))?;
  Ok(native)
}

/// The `O_*` and `S_IF*` constants of the platform.
pub(super) fn constants(target: &Object<'_>) -> Result<()> {
  for (name, value) in [
    ("O_RDONLY", libc::O_RDONLY),
    ("O_WRONLY", libc::O_WRONLY),
    ("O_RDWR", libc::O_RDWR),
    ("O_CREAT", libc::O_CREAT),
    ("O_EXCL", libc::O_EXCL),
    ("O_TRUNC", libc::O_TRUNC),
    ("O_APPEND", libc::O_APPEND),
    #[cfg(unix)]
    ("O_NOCTTY", libc::O_NOCTTY),
    #[cfg(unix)]
    ("O_DIRECTORY", libc::O_DIRECTORY),
    #[cfg(unix)]
    ("O_NOFOLLOW", libc::O_NOFOLLOW),
    #[cfg(unix)]
    ("O_SYNC", libc::O_SYNC),
    #[cfg(unix)]
    ("O_DSYNC", libc::O_DSYNC),
    #[cfg(unix)]
    ("O_NONBLOCK", libc::O_NONBLOCK),
    ("S_IFMT", 0o170_000),
    ("S_IFREG", 0o100_000),
    ("S_IFDIR", 0o040_000),
    ("S_IFCHR", 0o020_000),
    ("S_IFBLK", 0o060_000),
    ("S_IFIFO", 0o010_000),
    ("S_IFLNK", 0o120_000),
    ("S_IFSOCK", 0o140_000),
    ("S_IRWXU", 0o700),
    ("S_IRUSR", 0o400),
    ("S_IWUSR", 0o200),
    ("S_IXUSR", 0o100),
    ("S_IRWXG", 0o070),
    ("S_IRGRP", 0o040),
    ("S_IWGRP", 0o020),
    ("S_IXGRP", 0o010),
    ("S_IRWXO", 0o007),
    ("S_IROTH", 0o004),
    ("S_IWOTH", 0o002),
    ("S_IXOTH", 0o001),
    ("UV_FS_SYMLINK_DIR", 1),
    ("UV_FS_SYMLINK_JUNCTION", 2),
    ("UV_DIRENT_UNKNOWN", 0),
    ("UV_DIRENT_FILE", 1),
    ("UV_DIRENT_DIR", 2),
    ("UV_DIRENT_LINK", 3),
    ("UV_FS_COPYFILE_EXCL", 1),
    ("UV_FS_COPYFILE_FICLONE", 2),
    ("UV_FS_COPYFILE_FICLONE_FORCE", 4),
  ] {
    target.set(name, value)?;
  }
  Ok(())
}
