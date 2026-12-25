//! The operations on paths and descriptors that move no data.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use rquickjs::{Ctx, IntoJs as _, Object, Result, Value};

use super::args::{Encoding, Given, Time, answer_name, is_absent, path, time};
use super::files::{self, Flags, with};
use super::stats;
use super::work::{Failure, Outcome, Work, done, plain, value};
use crate::node::check;
use crate::permissions::{check_read, check_write};
use crate::utils::raw::Ref;

/// What a call on one path came to.
fn on<T>(result: io::Result<T>, syscall: &'static str, path: &Path) -> Outcome<T> {
  result.map_err(|error| Failure::on(error, syscall, path))
}

#[cfg(unix)]
fn c_path(path: &Path) -> io::Result<std::ffi::CString> {
  use std::os::unix::ffi::OsStrExt as _;
  Ok(std::ffi::CString::new(path.as_os_str().as_bytes())?)
}

#[cfg(unix)]
fn checked(code: libc::c_int) -> io::Result<()> {
  if code == 0 {
    Ok(())
  } else {
    Err(io::Error::last_os_error())
  }
}

/// What `access` is asked about, which every system numbers alike.
mod asked {
  use crate::fs::{CONSTANT_R_OK, CONSTANT_W_OK, CONSTANT_X_OK};

  pub const READ: i32 = CONSTANT_R_OK.cast_signed();
  pub const WRITE: i32 = CONSTANT_W_OK.cast_signed();
  pub const RUN: i32 = CONSTANT_X_OK.cast_signed();
}

pub(super) fn access<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let path = given.path(0)?;
  let mode = given.at(1);
  #[allow(clippy::cast_possible_truncation)] // Within 0 to 7.
  let mode = if is_absent(&mode) {
    0
  } else {
    check::between(ctx, &mode, "mode", 0.0, 7.0)? as i32
  };
  if mode & asked::WRITE != 0 {
    check_write(ctx, &path)?;
  }
  if mode & (asked::READ | asked::RUN) != 0 || mode & asked::WRITE == 0 {
    check_read(ctx, &path)?;
  }
  Ok(plain(move || on(may(&path, mode), "access", &path)))
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn may(path: &Path, mode: i32) -> io::Result<()> {
  let path = c_path(path)?;
  // SAFETY: a path that ends in a zero.
  checked(unsafe { libc::access(path.as_ptr(), mode) })
}
#[cfg(not(unix))]
fn may(path: &Path, mode: i32) -> io::Result<()> {
  let readonly = std::fs::metadata(path)?.permissions().readonly();
  if mode & asked::WRITE != 0 && readonly {
    return Err(crate::node::system_error::of(libc::EACCES));
  }
  Ok(())
}

/// Whether a file exists is a fact about the file system: without a grant to
/// read it the answer is the `false` of a missing file, never an error that
/// confirms the path.
pub(super) fn exists<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let path = path(ctx, &given.at(0), "path").and_then(|path| check_read(ctx, &path).map(|()| path));
  if let Ok(path) = path {
    Ok(value(move || Ok(may(&path, 0).is_ok()), |ctx, is| is.into_js(ctx)))
  } else {
    ctx.catch();
    Ok(done(vec![false.into_js(ctx)?]))
  }
}

pub(super) fn open<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let flags = Flags::parse(ctx, &given.at(1), "flags", "r")?;
  let mode = given.mode(2, Some(0o666))?;
  let path = given.path(0)?;
  flags.check(ctx, &path)?;
  Ok(value(
    move || flags.open(&path, mode),
    |ctx, file| files::add(ctx, file)?.into_js(ctx),
  ))
}

pub(super) fn close<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let file = files::remove(&given.ctx, given.fd(0)?);
  Ok(plain(move || with(file, "close", |_| Ok(()))))
}

/// The three that make a file's content or its size safe.
macro_rules! synced {
  ($($name:ident: $syscall:literal, $call:path;)*) => {$(
    pub(super) fn $name<'js>(given: &Given<'js>) -> Result<Work<'js>> {
      let file = files::get(&given.ctx, given.fd(0)?);
      Ok(plain(move || with(file, $syscall, $call)))
    }
  )*};
}
synced! {
  fsync: "fsync", File::sync_all;
  fdatasync: "fdatasync", File::sync_data;
}

fn length(given: &Given<'_>, index: usize) -> Result<u64> {
  let length = given.at(index);
  if length.is_undefined() {
    return Ok(0);
  }
  let length = check::integer(&given.ctx, &length, "len", -9_007_199_254_740_991.0)?;
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and made no less than nothing.
  Ok(length.max(0.0) as u64)
}

pub(super) fn ftruncate<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let fd = given.fd(0)?;
  let length = length(given, 1)?;
  let file = files::get(&given.ctx, fd);
  Ok(plain(move || with(file, "ftruncate", |file| file.set_len(length))))
}

pub(super) fn truncate<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  if given.at(0).is_number() {
    return ftruncate(given);
  }
  let path = given.path(0)?;
  let length = length(given, 1)?;
  check_write(&given.ctx, &path)?;
  Ok(plain(move || {
    let file = on(std::fs::OpenOptions::new().write(true).open(&path), "open", &path)?;
    file.set_len(length).map_err(|error| Failure::call(error, "ftruncate"))
  }))
}

macro_rules! stat {
  ($($name:ident: $syscall:literal, $call:path;)*) => {$(
    pub(super) fn $name<'js>(given: &Given<'js>) -> Result<Work<'js>> {
      let path = given.path(0)?;
      let options = given.options(1)?;
      let bigint = options.truthy("bigint")?;
      let forgiving = options.get("throwIfNoEntry")?.as_bool() == Some(false);
      check_read(&given.ctx, &path)?;
      Ok(value(
        move || match $call(&path) {
          Ok(metadata) => Ok(Some(metadata)),
          Err(error) if forgiving && is_missing(&error) => Ok(None),
          Err(error) => Err(Failure::on(error, $syscall, &path)),
        },
        move |ctx, metadata| match metadata {
          Some(metadata) => stats::stats(ctx, &metadata, bigint),
          None => Ok(Value::new_undefined(ctx.clone())),
        },
      ))
    }
  )*};
}
stat! {
  stat: "stat", std::fs::metadata;
  lstat: "lstat", std::fs::symlink_metadata;
}

pub(super) fn is_missing(error: &io::Error) -> bool {
  matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

pub(super) fn fstat<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let fd = given.fd(0)?;
  let bigint = given.options(1)?.truthy("bigint")?;
  let file = files::get(&given.ctx, fd);
  Ok(value(
    move || with(file, "fstat", File::metadata),
    move |ctx, metadata| stats::stats(ctx, &metadata, bigint),
  ))
}

pub(super) fn statfs<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let path = given.path(0)?;
  let bigint = given.options(1)?.truthy("bigint")?;
  check_read(&given.ctx, &path)?;
  Ok(value(
    move || on(stats::space(&path), "statfs", &path),
    move |ctx, space| stats::statfs(ctx, &space, bigint),
  ))
}

#[cfg(unix)]
fn permissions(mode: u32) -> std::fs::Permissions {
  std::os::unix::fs::PermissionsExt::from_mode(mode)
}

#[cfg(unix)]
fn change_mode(path: &Path, mode: u32) -> io::Result<()> {
  std::fs::set_permissions(path, permissions(mode))
}
#[cfg(not(unix))]
fn change_mode(path: &Path, mode: u32) -> io::Result<()> {
  let mut permissions = std::fs::metadata(path)?.permissions();
  permissions.set_readonly(mode & 0o200 == 0);
  std::fs::set_permissions(path, permissions)
}

pub(super) fn chmod<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let path = given.path(0)?;
  let mode = given.mode(1, None)?;
  check_write(&given.ctx, &path)?;
  Ok(plain(move || on(change_mode(&path, mode), "chmod", &path)))
}

/// Only macOS can change the mode of a link itself.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub(super) fn lchmod<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  unsafe extern "C" {
    fn lchmod(path: *const libc::c_char, mode: libc::mode_t) -> libc::c_int;
  }
  let path = given.path(0)?;
  let mode = given.mode(1, None)?;
  check_write(&given.ctx, &path)?;
  Ok(plain(move || {
    #[allow(clippy::cast_possible_truncation)] // The bits there are.
    // SAFETY: a path that ends in a zero.
    let changed = c_path(&path).and_then(|path| checked(unsafe { lchmod(path.as_ptr(), mode as libc::mode_t) }));
    on(changed, "lchmod", &path)
  }))
}

pub(super) fn fchmod<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let fd = given.fd(0)?;
  let mode = given.mode(1, None)?;
  let file = files::get(&given.ctx, fd);
  Ok(plain(move || {
    with(file, "fchmod", |file| {
      #[cfg(unix)]
      return file.set_permissions(permissions(mode));
      #[cfg(not(unix))]
      {
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(mode & 0o200 == 0);
        file.set_permissions(permissions)
      }
    })
  }))
}

/// A user or group: -1 leaves what there is.
fn owner(given: &Given<'_>, index: usize, name: &str) -> Result<Option<u32>> {
  let id = check::between(&given.ctx, &given.at(index), name, -1.0, f64::from(u32::MAX))?;
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within a `u32` where it is not -1.
  Ok((id >= 0.0 && id < f64::from(u32::MAX)).then_some(id as u32))
}

#[cfg(unix)]
use std::os::unix::fs::{chown as change_owner, fchown as change_owner_of, lchown as change_link_owner};
// A no-op on Windows, as in Node.
#[cfg(not(unix))]
fn change_owner(_: &Path, _: Option<u32>, _: Option<u32>) -> io::Result<()> {
  Ok(())
}
#[cfg(not(unix))]
use change_owner as change_link_owner;
#[cfg(not(unix))]
fn change_owner_of(_: &File, _: Option<u32>, _: Option<u32>) -> io::Result<()> {
  Ok(())
}

pub(super) fn chown<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let path = given.path(0)?;
  let (user, group) = (owner(given, 1, "uid")?, owner(given, 2, "gid")?);
  check_write(&given.ctx, &path)?;
  Ok(plain(move || on(change_owner(&path, user, group), "chown", &path)))
}

pub(super) fn lchown<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let path = given.path(0)?;
  let (user, group) = (owner(given, 1, "uid")?, owner(given, 2, "gid")?);
  check_write(&given.ctx, &path)?;
  Ok(plain(move || {
    on(change_link_owner(&path, user, group), "lchown", &path)
  }))
}

pub(super) fn fchown<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let fd = given.fd(0)?;
  let (user, group) = (owner(given, 1, "uid")?, owner(given, 2, "gid")?);
  let file = files::get(&given.ctx, fd);
  Ok(plain(move || {
    with(file, "fchown", |file| change_owner_of(file, user, group))
  }))
}

#[cfg(unix)]
type Times = [libc::timespec; 2];

#[cfg(unix)]
fn times(accessed: &Time, modified: &Time) -> Times {
  let spec = |time: &Time| {
    let (seconds, nanos) = match time {
      Time::Now => (0.0, libc::UTIME_NOW),
      Time::Omit => (0.0, libc::UTIME_OMIT),
      Time::At(seconds) => {
        let whole = seconds.floor();
        // To the microsecond: a double has no more to give for times of now.
        #[allow(clippy::cast_possible_truncation)] // Less than a second.
        let micros = ((seconds - whole) * 1e6).round() as i64;
        (whole, micros.min(999_999) * 1000)
      },
    };
    #[allow(clippy::cast_possible_truncation, clippy::unnecessary_cast, trivial_numeric_casts)]
    // Of other widths on other systems.
    libc::timespec {
      tv_sec: seconds as _,
      tv_nsec: nanos as _,
    }
  };
  [spec(accessed), spec(modified)]
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn set_times(path: &Path, times: &Times, follow: bool) -> io::Result<()> {
  let path = c_path(path)?;
  let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
  // SAFETY: a path that ends in a zero, and two times.
  checked(unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), flags) })
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn set_times_of(file: &File, times: &Times) -> io::Result<()> {
  use std::os::fd::AsRawFd as _;
  // SAFETY: an open file, and two times.
  checked(unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) })
}

#[cfg(not(unix))]
type Times = std::fs::FileTimes;

#[cfg(not(unix))]
fn times(accessed: &Time, modified: &Time) -> Times {
  use std::time::{Duration, SystemTime};
  let at = |time: &Time| match time {
    Time::Omit => None,
    Time::Now => Some(SystemTime::now()),
    Time::At(seconds) => {
      let span = Duration::try_from_secs_f64(seconds.abs()).unwrap_or_default();
      Some(if *seconds < 0.0 {
        SystemTime::UNIX_EPOCH - span
      } else {
        SystemTime::UNIX_EPOCH + span
      })
    },
  };
  let mut times = Times::new();
  if let Some(at) = at(accessed) {
    times = times.set_accessed(at);
  }
  if let Some(at) = at(modified) {
    times = times.set_modified(at);
  }
  times
}

#[cfg(not(unix))]
fn set_times(path: &Path, times: &Times, _: bool) -> io::Result<()> {
  std::fs::OpenOptions::new().write(true).open(path)?.set_times(*times)
}

#[cfg(not(unix))]
fn set_times_of(file: &File, times: &Times) -> io::Result<()> {
  file.set_times(*times)
}

fn on_times<'js>(given: &Given<'js>, syscall: &'static str, follow: bool) -> Result<Work<'js>> {
  let path = given.path(0)?;
  let accessed = time(&given.ctx, &given.at(1), "time")?;
  let modified = time(&given.ctx, &given.at(2), "time")?;
  check_write(&given.ctx, &path)?;
  let times = times(&accessed, &modified);
  Ok(plain(move || on(set_times(&path, &times, follow), syscall, &path)))
}

pub(super) fn utimes<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  on_times(given, "utime", true)
}

pub(super) fn lutimes<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  on_times(given, "lutime", false)
}

pub(super) fn futimes<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let accessed = time(&given.ctx, &given.at(1), "atime")?;
  let modified = time(&given.ctx, &given.at(2), "mtime")?;
  let file = files::get(&given.ctx, given.fd(0)?);
  let times = times(&accessed, &modified);
  Ok(plain(move || with(file, "futime", |file| set_times_of(file, &times))))
}

pub(super) fn mkdir<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let options = given.at(1);
  let (mut mode, mut recursive) = (0o777, false);
  if options.is_number() || options.is_string() {
    mode = given.mode(1, None)?;
  } else if let Some(options) = options.as_object() {
    let given: Value<'js> = options.get("recursive")?;
    if !given.is_undefined() {
      recursive = check::boolean(ctx, &given, "options.recursive")?;
    }
    let given: Value<'js> = options.get("mode")?;
    if !given.is_undefined() {
      mode = super::args::mode(ctx, &given, "options.mode", None)?;
    }
  }
  let path = given.path(0)?;
  check_write(ctx, &path)?;
  Ok(value(
    move || {
      let first = if recursive { first_missing(&path) } else { None };
      on(create_dir(&path, recursive, mode), "mkdir", &path)?;
      Ok(first)
    },
    // Of a recursive one, the first directory that was not there.
    |ctx, first| match first {
      Some(first) => answer_name(ctx, first.as_os_str(), None),
      None => Ok(Value::new_undefined(ctx.clone())),
    },
  ))
}

fn first_missing(path: &Path) -> Option<PathBuf> {
  path
    .ancestors()
    .take_while(|path| !path.as_os_str().is_empty() && !path.exists())
    .last()
    .map(Path::to_owned)
}

/// `mode` is what the directory is created with, so the process's umask
/// narrows it. Setting it afterwards would undo that and leave every
/// directory open to the world.
pub(super) fn create_dir(path: &Path, recursive: bool, mode: u32) -> io::Result<()> {
  if recursive && std::fs::metadata(path).is_ok_and(|found| !found.is_dir()) {
    return Err(crate::node::system_error::of(libc::EEXIST));
  }
  let mut builder = std::fs::DirBuilder::new();
  builder.recursive(recursive);
  #[cfg(unix)]
  std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
  #[cfg(not(unix))]
  let _ = mode;
  builder.create(path)
}

/// `prefix` with an end nobody guesses, for `make` to make unless it is taken.
fn make_unguessed<T>(
  prefix: &Path,
  syscall: &'static str,
  make: impl Fn(&Path) -> io::Result<T>,
) -> Outcome<(OsString, T)> {
  const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
  use rand::RngExt as _;
  let mut last: io::Error = io::ErrorKind::AlreadyExists.into();
  for _ in 0..16 {
    let mut random = [0_u8; 6];
    rand::rng().fill(&mut random);
    let end: String = random
      .iter()
      .map(|byte| char::from(LETTERS[usize::from(*byte) % LETTERS.len()]))
      .collect();
    let mut path = prefix.as_os_str().to_owned();
    path.push(end);
    match make(Path::new(&path)) {
      Ok(made) => return Ok((path, made)),
      Err(error) => {
        let taken = error.kind() == io::ErrorKind::AlreadyExists;
        last = error;
        if !taken {
          break;
        }
      },
    }
  }
  let mut template = prefix.as_os_str().to_owned();
  template.push("XXXXXX");
  Err(Failure::on(last, syscall, Path::new(&template)))
}

/// `mkdtemp(3)`: a directory only its owner may read.
fn make_temporary(prefix: &Path) -> Outcome<OsString> {
  let make = |path: &Path| create_dir(path, false, 0o700);
  make_unguessed(prefix, "mkdtemp", make).map(|(path, ())| path)
}

/// `mkstemp(3)`: the same, a file and open.
fn make_temporary_file(prefix: &Path) -> Outcome<(OsString, File)> {
  make_unguessed(prefix, "mkstemp", |path| {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
  })
}

pub(super) fn mkstemp<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  opened_temporary(given, |ctx, file| files::add(ctx, file)?.into_js(ctx), "fd")
}

/// `{ path, [name]: what `open` makes of the file }`
pub(super) fn opened_temporary<'js>(
  given: &Given<'js>,
  open: impl FnOnce(&Ctx<'js>, File) -> Result<Value<'js>> + 'js,
  name: &'static str,
) -> Result<Work<'js>> {
  let (prefix, encoding) = temporary(given)?;
  check_read(&given.ctx, &prefix)?;
  Ok(value(
    move || make_temporary_file(&prefix),
    move |ctx, (path, file)| {
      let made = Object::new(ctx.clone())?;
      made.set("path", answer_name(ctx, &path, encoding.as_ref())?)?;
      made.set(name, open(ctx, file)?)?;
      Ok(made.into_value())
    },
  ))
}

fn temporary(given: &Given<'_>) -> Result<(PathBuf, Option<Encoding>)> {
  let options = given.options(1)?;
  let prefix = given.at(0);
  let encoding = if Ref::of(&prefix).bytes().is_some() {
    Some(Encoding::Buffer)
  } else {
    options.encoding
  };
  let prefix = path(&given.ctx, &prefix, "prefix")?;
  check_write(&given.ctx, &prefix)?;
  Ok((prefix, encoding))
}

pub(super) fn mkdtemp<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let (prefix, encoding) = temporary(given)?;
  Ok(value(
    move || make_temporary(&prefix),
    move |ctx, path| answer_name(ctx, &path, encoding.as_ref()),
  ))
}

/// A temporary directory that is removed as it goes out of scope.
pub(super) fn mkdtemp_disposable<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  disposable(given, false)
}

pub(super) fn mkdtemp_disposable_async<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  disposable(given, true)
}

fn disposable<'js>(given: &Given<'js>, later: bool) -> Result<Work<'js>> {
  use crate::utils::native::native;
  let (prefix, encoding) = temporary(given)?;
  Ok(value(
    move || {
      let made = make_temporary(&prefix)?;
      // Where it is stays so when the process goes elsewhere.
      Ok((
        std::path::absolute(&made).unwrap_or_else(|_| PathBuf::from(&made)),
        made,
      ))
    },
    move |ctx, (whole, path)| {
      let made = Object::new(ctx.clone())?;
      let whole = answer_name(ctx, whole.as_os_str(), None)?;
      let options = Object::new(ctx.clone())?;
      options.set("recursive", true)?;
      options.set("force", true)?;
      let held = [whole, options.into_value()];
      let (symbol, remove) = if later {
        let remove = native(ctx, "remove", 0, &held, |call| {
          let args = vec![call.held(0), call.held(1)];
          super::work::promise(call.ctx(), args, rm)
        })?;
        ("asyncDispose", remove)
      } else {
        let remove = native(ctx, "remove", 0, &held, |call| {
          let given = Given::new(call.ctx(), vec![call.held(0), call.held(1)]);
          rm(&given)?.now(call.ctx())?;
          call.undefined()
        })?;
        ("dispose", remove)
      };
      made.set("path", answer_name(ctx, &path, encoding.as_ref())?)?;
      made.set("remove", remove.clone())?;
      let symbol: Value<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get(symbol)?;
      if symbol.is_symbol() {
        made.set(symbol, remove)?;
      }
      Ok(made.into_value())
    },
  ))
}

/// What `rm` and `rmdir` are told, which must be an object if it is anything.
fn removing<'js>(given: &Given<'js>) -> Result<Option<Object<'js>>> {
  check::options(&given.ctx, &given.at(1), "options")
}

pub(super) fn rmdir<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let options = given.at(1);
  if let Some(options) = options.as_object() {
    let recursive: Value<'js> = options.get("recursive")?;
    if !recursive.is_undefined() {
      let reason = "is no longer supported";
      let name = "options.recursive";
      return Err(check::invalid_value(&given.ctx, "TypeError", name, &recursive, reason));
    }
  }
  let path = given.path(0)?;
  removing(given)?;
  check_write(&given.ctx, &path)?;
  Ok(plain(move || on(std::fs::remove_dir(&path), "rmdir", &path)))
}

pub(super) fn rm<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let path = given.path(0)?;
  let options = removing(given)?;
  let flag = |name: &str| -> Result<bool> {
    let Some(options) = &options else {
      return Ok(false);
    };
    let value: Value<'js> = options.get(name)?;
    if value.is_undefined() {
      return Ok(false);
    }
    check::boolean(ctx, &value, &format!("options.{name}"))
  };
  let (force, recursive) = (flag("force")?, flag("recursive")?);
  let mut retries = (0, 100);
  if let Some(options) = &options {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the ranges just checked.
    for (name, most, into) in [
      ("retryDelay", f64::from(i32::MAX), &mut retries.1),
      ("maxRetries", f64::from(u32::MAX), &mut retries.0),
    ] {
      let value: Value<'js> = options.get(name)?;
      if !value.is_undefined() {
        *into = check::between(ctx, &value, &format!("options.{name}"), 0.0, most)? as u64;
      }
    }
  }
  check_write(ctx, &path)?;
  Ok(plain(move || remove(&path, force, recursive, retries)))
}

/// The path itself is removed, never what a link at it leads to. `force`
/// forgives a path that is not there and nothing else.
fn remove(path: &Path, force: bool, recursive: bool, (most, delay): (u64, u64)) -> Outcome<()> {
  let metadata = match std::fs::symlink_metadata(path) {
    Ok(metadata) => metadata,
    Err(error) if force && error.kind() == io::ErrorKind::NotFound => return Ok(()),
    Err(error) => return Err(Failure::on(error, "lstat", path)),
  };
  if metadata.is_dir() && !recursive {
    let what = format!(
      "Path is a directory: rm returned EISDIR (is a directory) {}",
      path.display()
    );
    return Err(Failure::refused("ERR_FS_EISDIR", what, "rm", path));
  }
  let mut tried = 0;
  loop {
    let removed = if metadata.is_dir() {
      std::fs::remove_dir_all(path).map_err(|error| (error, "rm"))
    } else {
      std::fs::remove_file(path).map_err(|error| (error, "unlink"))
    };
    let Err((error, syscall)) = removed else {
      return Ok(());
    };
    let passing = matches!(
      crate::node::system_error::number(&error),
      Some(libc::EBUSY | libc::EMFILE | libc::ENFILE | libc::ENOTEMPTY | libc::EPERM)
    );
    if !passing || tried >= most {
      return Err(Failure::on(error, syscall, path));
    }
    tried += 1;
    std::thread::sleep(std::time::Duration::from_millis(delay.saturating_mul(tried)));
  }
}

pub(super) fn unlink<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let path = given.path(0)?;
  check_write(&given.ctx, &path)?;
  Ok(plain(move || on(std::fs::remove_file(&path), "unlink", &path)))
}

fn two_paths(ctx: &Ctx<'_>, given: &Given<'_>, names: [&str; 2]) -> Result<(PathBuf, PathBuf)> {
  Ok((path(ctx, &given.at(0), names[0])?, path(ctx, &given.at(1), names[1])?))
}

pub(super) fn rename<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let (from, to) = two_paths(ctx, given, ["oldPath", "newPath"])?;
  check_write(ctx, &from)?;
  check_write(ctx, &to)?;
  Ok(plain(move || {
    std::fs::rename(&from, &to).map_err(|error| Failure::between(error, "rename", &from, &to))
  }))
}

/// A second name reaches everything the first does, so linking needs what
/// using the file under either name would.
pub(super) fn link<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let (existing, new) = two_paths(ctx, given, ["existingPath", "newPath"])?;
  check_read(ctx, &existing)?;
  check_write(ctx, &existing)?;
  check_write(ctx, &new)?;
  Ok(plain(move || {
    std::fs::hard_link(&existing, &new).map_err(|error| Failure::between(error, "link", &existing, &new))
  }))
}

pub(super) fn symlink<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let kind = given.at(2);
  let named = match kind.as_string() {
    Some(name) => Some(name.to_string()?),
    None if is_absent(&kind) => None,
    None => Some(String::new()),
  };
  if let Some(name) = &named
    && !["dir", "file", "junction"].contains(&name.as_str())
  {
    let reason = "must be one of: 'dir', 'file', 'junction', null, undefined";
    return Err(check::invalid_value(ctx, "TypeError", "type", &kind, reason));
  }
  let (target, path) = two_paths(ctx, given, ["target", "path"])?;
  check_write(ctx, &path)?;
  Ok(plain(move || {
    make_link(&target, &path, named.as_deref()).map_err(|error| Failure::between(error, "symlink", &target, &path))
  }))
}

#[cfg(unix)]
pub(super) fn make_link(target: &Path, path: &Path, _: Option<&str>) -> io::Result<()> {
  std::os::unix::fs::symlink(target, path)
}
#[cfg(windows)]
pub(super) fn make_link(target: &Path, path: &Path, kind: Option<&str>) -> io::Result<()> {
  let kind = kind.unwrap_or_else(|| if target.is_dir() { "dir" } else { "file" });
  match kind {
    "junction" => junction::create(target, path),
    "dir" => std::os::windows::fs::symlink_dir(target, path),
    _ => std::os::windows::fs::symlink_file(target, path),
  }
}

pub(super) fn readlink<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let encoding = given.options(1)?.encoding;
  let path = given.path(0)?;
  check_read(&given.ctx, &path)?;
  Ok(value(
    move || on(std::fs::read_link(&path), "readlink", &path),
    move |ctx, target| answer_name(ctx, target.as_os_str(), encoding.as_ref()),
  ))
}

/// The path is resolved the way the operating system resolves it, every
/// symlink followed and every `.` and `..` folded, which is also how the
/// read grant in front of it is decided: the answer names nothing the
/// caller could not already have read through the path it gave.
fn real<'js>(given: &Given<'js>, syscall: &'static str) -> Result<Work<'js>> {
  let encoding = given.options(1)?.encoding;
  let path = given.path(0)?;
  check_read(&given.ctx, &path)?;
  Ok(value(
    move || on(std::fs::canonicalize(&path), syscall, &path),
    move |ctx, real| {
      // Windows answers in its `\\?\` form, which names the same file.
      answer_name(ctx, dunce::simplified(&real).as_os_str(), encoding.as_ref())
    },
  ))
}

/// Node's own walks the path, and so fails in its `lstat`.
pub(super) fn realpath<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  real(given, "lstat")
}

pub(super) fn realpath_native<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  real(given, "realpath")
}

pub(super) fn copy_file<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let (from, to) = two_paths(ctx, given, ["src", "dest"])?;
  let mode = given.at(2);
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within 0 to 7.
  let mode = if is_absent(&mode) {
    0
  } else {
    check::between(ctx, &mode, "mode", 0.0, 7.0)? as u32
  };
  check_read(ctx, &from)?;
  check_write(ctx, &to)?;
  Ok(plain(move || {
    copy(&from, &to, mode & super::CONSTANT_COPYFILE_EXCL != 0)
      .map_err(|error| Failure::between(error, "copyfile", &from, &to))
  }))
}

pub(super) fn copy(from: &Path, to: &Path, exclusive: bool) -> io::Result<()> {
  if !exclusive {
    return std::fs::copy(from, to).map(drop);
  }
  let mut source = File::open(from)?;
  let metadata = source.metadata()?;
  if metadata.is_dir() {
    return Err(crate::node::system_error::of(libc::EISDIR));
  }
  let mut target = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
  io::copy(&mut source, &mut target)?;
  target.set_permissions(metadata.permissions())
}
