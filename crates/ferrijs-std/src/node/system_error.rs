use std::fmt::Write as _;
use std::io;

use rquickjs::{Array, Ctx, Exception, Result};
#[cfg(feature = "net")]
use rquickjs::{IntoJs as _, Value};

/// Node's name for an operating system error, and what libuv says of it.
const ERRORS: &[(i32, &str, &str)] = &[
  (libc::ENOENT, "ENOENT", "no such file or directory"),
  (libc::EEXIST, "EEXIST", "file already exists"),
  (libc::ENOTDIR, "ENOTDIR", "not a directory"),
  (libc::EISDIR, "EISDIR", "illegal operation on a directory"),
  (libc::ENOTEMPTY, "ENOTEMPTY", "directory not empty"),
  (libc::EACCES, "EACCES", "permission denied"),
  (libc::EPERM, "EPERM", "operation not permitted"),
  (libc::EBADF, "EBADF", "bad file descriptor"),
  (libc::EINVAL, "EINVAL", "invalid argument"),
  (libc::ELOOP, "ELOOP", "too many symbolic links encountered"),
  (libc::EXDEV, "EXDEV", "cross-device link not permitted"),
  (libc::EMFILE, "EMFILE", "too many open files"),
  (libc::EROFS, "EROFS", "read-only file system"),
  (libc::ENOSPC, "ENOSPC", "no space left on device"),
  (libc::EBUSY, "EBUSY", "resource busy or locked"),
  (libc::ENAMETOOLONG, "ENAMETOOLONG", "name too long"),
  (libc::EIO, "EIO", "i/o error"),
  (libc::ENOMEM, "ENOMEM", "not enough memory"),
  (libc::ECONNREFUSED, "ECONNREFUSED", "connection refused"),
  (libc::ECONNRESET, "ECONNRESET", "connection reset by peer"),
  (libc::ECONNABORTED, "ECONNABORTED", "software caused connection abort"),
  (libc::EADDRINUSE, "EADDRINUSE", "address already in use"),
  (libc::EADDRNOTAVAIL, "EADDRNOTAVAIL", "address not available"),
  (libc::EAFNOSUPPORT, "EAFNOSUPPORT", "address family not supported"),
  (libc::EHOSTUNREACH, "EHOSTUNREACH", "host is unreachable"),
  (libc::ENETUNREACH, "ENETUNREACH", "network is unreachable"),
  (libc::ENOTCONN, "ENOTCONN", "socket is not connected"),
  (libc::EPIPE, "EPIPE", "broken pipe"),
  (libc::ETIMEDOUT, "ETIMEDOUT", "connection timed out"),
];

/// `[-errno, [name, message]]` for each error known by name, as
/// `util.getSystemErrorMap` lists them.
pub(crate) fn names<'js>(ctx: &Ctx<'js>) -> Result<Array<'js>> {
  let entries = Array::new(ctx.clone())?;
  for (index, (errno, name, message)) in ERRORS.iter().enumerate() {
    let named = Array::new(ctx.clone())?;
    named.set(0, *name)?;
    named.set(1, *message)?;
    let entry = Array::new(ctx.clone())?;
    entry.set(0, -errno)?;
    entry.set(1, named)?;
    entries.set(index, entry)?;
  }
  Ok(entries)
}

fn describe(error: &io::Error) -> (&'static str, &'static str) {
  // Windows reports errors of its own numbering, which only the kind names.
  let errno = match error.kind() {
    io::ErrorKind::NotFound => libc::ENOENT,
    io::ErrorKind::AlreadyExists => libc::EEXIST,
    io::ErrorKind::NotADirectory => libc::ENOTDIR,
    io::ErrorKind::IsADirectory => libc::EISDIR,
    io::ErrorKind::DirectoryNotEmpty => libc::ENOTEMPTY,
    _ => match error.raw_os_error() {
      Some(errno) if cfg!(unix) => errno,
      _ if error.kind() == io::ErrorKind::PermissionDenied => libc::EPERM,
      _ => 0,
    },
  };
  ERRORS
    .iter()
    .find(|(known, ..)| *known == errno)
    .map_or(("UNKNOWN", "unknown error"), |(_, name, message)| (name, message))
}

/// Throw `error` as Node reports a failed call on a path.
#[must_use]
pub fn throw(ctx: &Ctx<'_>, error: &io::Error, syscall: &str, path: &str) -> rquickjs::Error {
  build(ctx, error, syscall, Some(path), None)
}

/// [`throw`] for a call that takes two paths, as `rename` does.
#[must_use]
pub fn throw_between(ctx: &Ctx<'_>, error: &io::Error, syscall: &str, path: &str, dest: &str) -> rquickjs::Error {
  build(ctx, error, syscall, Some(path), Some(dest))
}

/// [`throw`] for a call on a descriptor, which names no path.
#[must_use]
pub fn throw_call(ctx: &Ctx<'_>, error: &io::Error, syscall: &str) -> rquickjs::Error {
  build(ctx, error, syscall, None, None)
}

fn build(ctx: &Ctx<'_>, error: &io::Error, syscall: &str, path: Option<&str>, dest: Option<&str>) -> rquickjs::Error {
  let (code, reason) = describe(error);
  let mut message = format!("{code}: {reason}, {syscall}");
  if let Some(path) = path {
    let _ = write!(message, " '{path}'");
  }
  if let Some(dest) = dest {
    let _ = write!(message, " -> '{dest}'");
  }
  let built: Result<Exception<'_>> = (|| {
    let exception = Exception::from_message(ctx.clone(), &message)?;
    if let Some(errno) = error.raw_os_error() {
      exception.set("errno", -errno.abs())?;
    }
    exception.set("code", code)?;
    exception.set("syscall", syscall)?;
    if let Some(path) = path {
      exception.set("path", path)?;
    }
    if let Some(dest) = dest {
      exception.set("dest", dest)?;
    }
    Ok(exception)
  })();
  match built {
    Ok(exception) => ctx.throw(exception.into_value()),
    Err(error) => error,
  }
}

#[cfg(feature = "net")]
fn failed<'js>(
  ctx: &Ctx<'js>,
  message: &str,
  errno: i32,
  code: &str,
  syscall: &str,
  more: &[(&str, Value<'js>)],
) -> Result<Value<'js>> {
  let exception = Exception::from_message(ctx.clone(), message)?;
  exception.set("errno", errno)?;
  exception.set("code", code)?;
  exception.set("syscall", syscall)?;
  for (name, value) in more {
    exception.set(*name, value.clone())?;
  }
  Ok(exception.into_value())
}

/// The error of a call on a connected socket, as a value.
#[cfg(feature = "net")]
pub(crate) fn call<'js>(ctx: &Ctx<'js>, error: &io::Error, syscall: &str) -> Result<Value<'js>> {
  let (code, _) = describe(error);
  let errno = -error.raw_os_error().unwrap_or_default();
  failed(ctx, &format!("{syscall} {code}"), errno, code, syscall, &[])
}

/// The error of connecting to an address or listening on one.
#[cfg(feature = "net")]
pub(crate) fn connection<'js>(
  ctx: &Ctx<'js>,
  error: &io::Error,
  syscall: &str,
  address: std::net::SocketAddr,
) -> Result<Value<'js>> {
  let (code, reason) = describe(error);
  let errno = -error.raw_os_error().unwrap_or_default();
  let ip = address.ip().to_string();
  let port = address.port();
  let message = if syscall == "listen" {
    format!("listen {code}: {reason} {ip}:{port}")
  } else {
    format!("{syscall} {code} {ip}:{port}")
  };
  let more = [("address", ip.into_js(ctx)?), ("port", i32::from(port).into_js(ctx)?)];
  failed(ctx, &message, errno, code, syscall, &more)
}

/// The error of a name that has no address.
#[cfg(feature = "net")]
pub(crate) fn not_found<'js>(ctx: &Ctx<'js>, host: &str) -> Result<Value<'js>> {
  // libuv's own number: the system has none for this.
  const ENOTFOUND: i32 = -3008;
  failed(
    ctx,
    &format!("getaddrinfo ENOTFOUND {host}"),
    ENOTFOUND,
    "ENOTFOUND",
    "getaddrinfo",
    &[("hostname", host.into_js(ctx)?)],
  )
}
