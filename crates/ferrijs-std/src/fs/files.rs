//! File descriptors.
//!
//! A descriptor names an entry in a table of the realm's, never one of the
//! process: a script that could name those could write to any file or socket
//! its host has open. The grant is checked when a file is opened, and holding
//! the number is then the capability, as with a `FileHandle`.

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Arc;

use rquickjs::{Ctx, JsLifetime, Result, Value};

use super::args::is_absent;
use super::work::{Failure, Outcome};
use crate::node::check;
use crate::permissions::{check_read, check_write};

/// 0, 1 and 2 are the standard streams everywhere, so files start at 3.
const FIRST: usize = 3;

#[derive(Default)]
struct Table(RefCell<Vec<Option<Arc<File>>>>);

// SAFETY: holds files only, no JS value.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Table {
  type Changed<'to> = Table;
}

/// The file behind a descriptor, for a thread that may outlive its closing.
pub(super) fn get(ctx: &Ctx<'_>, fd: i32) -> Option<Arc<File>> {
  let at = usize::try_from(fd).ok()?.checked_sub(FIRST)?;
  ctx.userdata::<Table>()?.0.borrow().get(at)?.clone()
}

pub(super) fn add(ctx: &Ctx<'_>, file: File) -> Result<i32> {
  if ctx.userdata::<Table>().is_none() {
    crate::utils::userdata::keep(ctx, Table::default());
  }
  let table = ctx.userdata::<Table>().ok_or(rquickjs::Error::Unknown)?;
  let mut files = table.0.borrow_mut();
  let at = files.iter().position(Option::is_none).unwrap_or(files.len());
  if at == files.len() {
    files.push(Some(Arc::new(file)));
  } else {
    files[at] = Some(Arc::new(file));
  }
  i32::try_from(at + FIRST).map_err(|_| rquickjs::Error::Unknown)
}

pub(super) fn remove(ctx: &Ctx<'_>, fd: i32) -> Option<Arc<File>> {
  let at = usize::try_from(fd).ok()?.checked_sub(FIRST)?;
  ctx.userdata::<Table>()?.0.borrow_mut().get_mut(at)?.take()
}

pub(super) fn bad() -> io::Error {
  crate::node::system_error::of(libc::EBADF)
}

/// Do something with a file, if the descriptor was one.
pub(super) fn with<T>(
  file: Option<Arc<File>>,
  syscall: &'static str,
  body: impl FnOnce(&File) -> io::Result<T>,
) -> Outcome<T> {
  let file = file.ok_or_else(|| Failure::call(bad(), syscall))?;
  body(&file).map_err(|error| Failure::call(error, syscall))
}

/// What a flag string or an `O_*` mask asks for.
#[allow(clippy::struct_excessive_bools)] // One per flag, as `OpenOptions` takes them.
#[derive(Clone, Copy, Default)]
pub(super) struct Flags {
  pub read: bool,
  pub write: bool,
  append: bool,
  create: bool,
  exclusive: bool,
  truncate: bool,
  /// What no field is for.
  #[cfg(unix)]
  more: i32,
}

impl Flags {
  pub fn parse(ctx: &Ctx<'_>, value: &Value<'_>, name: &str, default: &str) -> Result<Self> {
    if value.is_number() {
      let mask = check::between(ctx, value, name, f64::from(i32::MIN), f64::from(i32::MAX))?;
      #[allow(clippy::cast_possible_truncation)] // Within an `i32`, as just checked.
      return Ok(Self::of_mask(mask as i32));
    }
    let refused = || check::invalid_value(ctx, "TypeError", name, value, "is invalid");
    let text = match value.as_string() {
      Some(text) => text.to_string()?,
      None if is_absent(value) => default.to_owned(),
      None => return Err(refused()),
    };
    Self::of_text(&text).ok_or_else(refused)
  }

  fn of_mask(mask: i32) -> Self {
    let access = mask & (libc::O_RDONLY | libc::O_WRONLY | libc::O_RDWR);
    #[cfg(unix)]
    let known = libc::O_WRONLY | libc::O_RDWR | libc::O_APPEND | libc::O_CREAT | libc::O_EXCL | libc::O_TRUNC;
    Self {
      read: access != libc::O_WRONLY,
      write: access != libc::O_RDONLY,
      append: mask & libc::O_APPEND != 0,
      create: mask & libc::O_CREAT != 0,
      exclusive: mask & libc::O_EXCL != 0,
      truncate: mask & libc::O_TRUNC != 0,
      #[cfg(unix)]
      more: mask & !known,
    }
  }

  fn of_text(text: &str) -> Option<Self> {
    let mut flags = Self::default();
    // Node takes the extra letter on either side of the first.
    let (kind, extra) = match text.trim_end_matches('+') {
      "r" => ('r', ' '),
      "rs" | "sr" => ('r', 's'),
      "w" => ('w', ' '),
      "wx" | "xw" => ('w', 'x'),
      "a" => ('a', ' '),
      "ax" | "xa" => ('a', 'x'),
      "as" | "sa" => ('a', 's'),
      _ => return None,
    };
    match kind {
      'r' => flags.read = true,
      'w' => (flags.write, flags.create, flags.truncate) = (true, true, true),
      _ => (flags.write, flags.create, flags.append) = (true, true, true),
    }
    match text.matches('+').count() {
      0 => {},
      1 => (flags.read, flags.write) = (true, true),
      _ => return None,
    }
    flags.exclusive = extra == 'x';
    #[cfg(unix)]
    if extra == 's' {
      flags.more = libc::O_SYNC;
    }
    Some(flags)
  }

  /// See that the realm may open `path` this way.
  pub fn check(self, ctx: &Ctx<'_>, path: &Path) -> Result<()> {
    if self.read {
      check_read(ctx, path)?;
    }
    if self.write || self.create || self.truncate {
      check_write(ctx, path)?;
    }
    Ok(())
  }

  pub fn open(self, path: &Path, mode: u32) -> Outcome<File> {
    let mut options = OpenOptions::new();
    options
      .read(self.read)
      .write(self.write && !self.append)
      .append(self.append)
      .truncate(self.truncate && !self.append)
      .create(self.create && !self.exclusive)
      .create_new(self.create && self.exclusive);
    #[cfg(unix)]
    {
      use std::os::unix::fs::OpenOptionsExt as _;
      options.mode(mode).custom_flags(self.more);
    }
    #[cfg(not(unix))]
    let _ = mode;
    options.open(path).map_err(|error| Failure::on(error, "open", path))
  }
}

/// Up to as many bytes as there is room for, from `position` or from where the
/// file is.
pub(super) fn read(file: &File, bytes: &mut [u8], position: Option<u64>) -> io::Result<usize> {
  loop {
    let read = match position {
      Some(at) => read_at(file, bytes, at),
      None => io::Read::read(&mut &*file, bytes),
    };
    match read {
      Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
      read => return read,
    }
  }
}

pub(super) fn write(file: &File, bytes: &[u8], position: Option<u64>) -> io::Result<usize> {
  loop {
    let written = match position {
      Some(at) => write_at(file, bytes, at),
      None => io::Write::write(&mut &*file, bytes),
    };
    match written {
      Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
      written => return written,
    }
  }
}

pub(super) fn write_all(file: &File, mut bytes: &[u8], mut position: Option<u64>) -> io::Result<()> {
  while !bytes.is_empty() {
    let written = write(file, bytes, position)?;
    if written == 0 {
      return Err(io::ErrorKind::WriteZero.into());
    }
    bytes = &bytes[written..];
    position = position.map(|at| at + written as u64);
  }
  Ok(())
}

/// All there is from where the file is. The size it gives is where to begin: a
/// pipe has none, and a file may be longer by now.
pub(super) fn read_all(file: &File, given_up: Option<&std::sync::atomic::AtomicBool>) -> Outcome<Vec<u8>> {
  let size = file.metadata().map_err(|error| Failure::call(error, "fstat"))?.len();
  if size > MOST {
    return Err(Failure::Coded {
      kind: "RangeError",
      code: "ERR_FS_FILE_TOO_LARGE",
      message: format!("File size ({size}) is greater than 2 GiB"),
      of: None,
    });
  }
  let mut bytes = Vec::new();
  let failed = |error| Failure::call(error, "read");
  // One more than there should be, to find the end without growing.
  bytes
    .try_reserve_exact(usize::try_from(size).unwrap_or(0) + 1)
    .map_err(|_| failed(io::ErrorKind::OutOfMemory.into()))?;
  let Some(given_up) = given_up else {
    io::Read::read_to_end(&mut &*file, &mut bytes).map_err(failed)?;
    return Ok(bytes);
  };
  while !given_up.load(std::sync::atomic::Ordering::Relaxed) {
    let mut part = io::Read::take(file, 512 * 1024);
    if io::Read::read_to_end(&mut part, &mut bytes).map_err(failed)? == 0 {
      break;
    }
  }
  Ok(bytes)
}

/// The most of a file Node reads in one go.
const MOST: u64 = (1 << 31) - 1;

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
