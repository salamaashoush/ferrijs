use std::fmt::Write as _;
use std::io;

use rquickjs::{Array, Ctx, IntoJs as _, Object, Result, Value};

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

/// What libuv has beside: errors a script asks about by number, and that no call
/// of ours is likely to fail with.
#[cfg(unix)]
const RARE: &[(i32, &str, &str)] = &[
  (libc::E2BIG, "E2BIG", "argument list too long"),
  (libc::EAGAIN, "EAGAIN", "resource temporarily unavailable"),
  (libc::EALREADY, "EALREADY", "connection already in progress"),
  (libc::ECANCELED, "ECANCELED", "operation canceled"),
  (libc::EDESTADDRREQ, "EDESTADDRREQ", "destination address required"),
  (libc::EFAULT, "EFAULT", "bad address in system call argument"),
  (libc::EFBIG, "EFBIG", "file too large"),
  (libc::EHOSTDOWN, "EHOSTDOWN", "host is down"),
  (libc::EILSEQ, "EILSEQ", "illegal byte sequence"),
  (libc::EINTR, "EINTR", "interrupted system call"),
  (libc::EISCONN, "EISCONN", "socket is already connected"),
  (libc::EMLINK, "EMLINK", "too many links"),
  (libc::EMSGSIZE, "EMSGSIZE", "message too long"),
  (libc::ENETDOWN, "ENETDOWN", "network is down"),
  (libc::ENFILE, "ENFILE", "file table overflow"),
  (libc::ENOBUFS, "ENOBUFS", "no buffer space available"),
  (libc::ENODATA, "ENODATA", "no data available"),
  (libc::ENODEV, "ENODEV", "no such device"),
  (libc::ENOPROTOOPT, "ENOPROTOOPT", "protocol not available"),
  (libc::ENOSYS, "ENOSYS", "function not implemented"),
  (libc::ENOTSOCK, "ENOTSOCK", "socket operation on non-socket"),
  (libc::ENOTSUP, "ENOTSUP", "operation not supported on socket"),
  (libc::ENOTTY, "ENOTTY", "inappropriate ioctl for device"),
  (libc::ENXIO, "ENXIO", "no such device or address"),
  (libc::EOVERFLOW, "EOVERFLOW", "value too large for defined data type"),
  (libc::EPROTO, "EPROTO", "protocol error"),
  (libc::EPROTONOSUPPORT, "EPROTONOSUPPORT", "protocol not supported"),
  (libc::EPROTOTYPE, "EPROTOTYPE", "protocol wrong type for socket"),
  (libc::ERANGE, "ERANGE", "result too large"),
  (
    libc::ESHUTDOWN,
    "ESHUTDOWN",
    "cannot send after transport endpoint shutdown",
  ),
  (libc::ESOCKTNOSUPPORT, "ESOCKTNOSUPPORT", "socket type not supported"),
  (libc::ESPIPE, "ESPIPE", "invalid seek"),
  (libc::ESRCH, "ESRCH", "no such process"),
  (libc::ETXTBSY, "ETXTBSY", "text file is busy"),
  (3000, "EAI_ADDRFAMILY", "address family not supported"),
  (3001, "EAI_AGAIN", "temporary failure"),
  (3002, "EAI_BADFLAGS", "bad ai_flags value"),
  (3003, "EAI_CANCELED", "request canceled"),
  (3004, "EAI_FAIL", "permanent failure"),
  (3005, "EAI_FAMILY", "ai_family not supported"),
  (3006, "EAI_MEMORY", "out of memory"),
  (3007, "EAI_NODATA", "no address"),
  (3008, "EAI_NONAME", "unknown node or service"),
  (3009, "EAI_OVERFLOW", "argument buffer overflow"),
  (3010, "EAI_SERVICE", "service not available for socket type"),
  (3011, "EAI_SOCKTYPE", "socket type not supported"),
  (3013, "EAI_BADHINTS", "invalid value for hints"),
  (3014, "EAI_PROTOCOL", "resolved protocol is unknown"),
  (4080, "ECHARSET", "invalid Unicode character"),
  (4094, "UNKNOWN", "unknown error"),
  (4095, "EOF", "end of file"),
];
#[cfg(not(unix))]
const RARE: &[(i32, &str, &str)] = &[
  (libc::ESRCH, "ESRCH", "no such process"),
  (libc::ENOSYS, "ENOSYS", "function not implemented"),
  (libc::EAGAIN, "EAGAIN", "resource temporarily unavailable"),
  (libc::EALREADY, "EALREADY", "connection already in progress"),
  (libc::ECANCELED, "ECANCELED", "operation canceled"),
  (libc::EFAULT, "EFAULT", "bad address in system call argument"),
  (libc::EISCONN, "EISCONN", "socket is already connected"),
  (libc::EMSGSIZE, "EMSGSIZE", "message too long"),
  (libc::ENOBUFS, "ENOBUFS", "no buffer space available"),
  (libc::ENOTSOCK, "ENOTSOCK", "socket operation on non-socket"),
  (libc::ENOTSUP, "ENOTSUP", "operation not supported on socket"),
  (libc::EPROTONOSUPPORT, "EPROTONOSUPPORT", "protocol not supported"),
  (libc::E2BIG, "E2BIG", "argument list too long"),
];

/// What Windows and its sockets number their errors, as libuv takes them.
#[cfg(windows)]
const WINDOWS: &[(i32, &[i32])] = &[
  (libc::ENOENT, &[2, 3, 15, 123, 126, 161, 203, 267, 4392, 11001, 11004]),
  (libc::EEXIST, &[80, 183]),
  (libc::EISDIR, &[1]),
  (libc::ENOTEMPTY, &[145]),
  (libc::EACCES, &[740, 1920, 10013]),
  (libc::EPERM, &[5, 1314]),
  (libc::EBADF, &[6, 1004]),
  (libc::EINVAL, &[13, 87, 122, 1464, 10022, 10046]),
  (libc::ELOOP, &[1921]),
  (libc::EXDEV, &[17]),
  (libc::EMFILE, &[4, 10024]),
  (libc::EROFS, &[19]),
  (libc::ENOSPC, &[39, 82, 112, 277, 1129]),
  (libc::EBUSY, &[32, 33, 231]),
  (libc::ENAMETOOLONG, &[206]),
  (libc::EIO, &[23, 31, 110, 1117]),
  (libc::ENOMEM, &[8, 14]),
  (libc::ECONNREFUSED, &[1225, 10061]),
  (libc::ECONNRESET, &[64, 10054]),
  (libc::ECONNABORTED, &[1236, 10053]),
  (libc::EADDRINUSE, &[1227, 10048]),
  (libc::EADDRNOTAVAIL, &[10049]),
  (libc::EAFNOSUPPORT, &[10047]),
  (libc::EHOSTUNREACH, &[1232, 10065]),
  (libc::ENETUNREACH, &[1231, 10051]),
  (libc::ENOTCONN, &[2250, 10057]),
  (libc::EPIPE, &[109, 230, 232, 233, 10058]),
  (libc::ETIMEDOUT, &[121, 10060]),
  (libc::EAGAIN, &[10035]),
  (libc::EALREADY, &[10037]),
  (libc::ECANCELED, &[995, 10004]),
  (libc::EFAULT, &[998, 10014]),
  (libc::EISCONN, &[10056]),
  (libc::EMSGSIZE, &[10040]),
  (libc::ENOBUFS, &[10055]),
  (libc::ENOTSOCK, &[10038]),
  (libc::ENOTSUP, &[50, 10045]),
  (libc::EPROTONOSUPPORT, &[10043]),
  (libc::E2BIG, &[208]),
];

/// The system's error of this number, for what fails without the system being asked.
/// Windows has other numbers, so there it is told from its own by its sign.
pub(crate) fn of(errno: i32) -> io::Error {
  io::Error::from_raw_os_error(if cfg!(windows) { -errno } else { errno })
}

/// The number of an error by the names of C, on every system.
pub(crate) fn number(error: &io::Error) -> Option<i32> {
  let raw = error.raw_os_error()?;
  #[cfg(windows)]
  if raw >= 0 {
    return WINDOWS
      .iter()
      .find(|(_, theirs)| theirs.contains(&raw))
      .map(|(errno, _)| *errno);
  }
  Some(raw.abs())
}

/// The name and the message of the error Node numbers `number`.
pub(crate) fn known(number: i32) -> Option<(&'static str, &'static str)> {
  let found = ERRORS.iter().chain(RARE).find(|(errno, ..)| *errno == -number);
  found.map(|(_, name, message)| (*name, *message))
}

/// `[-errno, [name, message]]` for each error known by name, as
/// `util.getSystemErrorMap` lists them.
pub(crate) fn names<'js>(ctx: &Ctx<'js>) -> Result<Array<'js>> {
  let entries = Array::new(ctx.clone())?;
  for (index, (errno, name, message)) in ERRORS.iter().chain(RARE).enumerate() {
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

/// The number of an error, or 0, its name and what is said of it.
fn describe(error: &io::Error) -> (i32, &'static str, &'static str) {
  let errno = number(error).unwrap_or(match error.kind() {
    io::ErrorKind::NotFound => libc::ENOENT,
    io::ErrorKind::AlreadyExists => libc::EEXIST,
    io::ErrorKind::NotADirectory => libc::ENOTDIR,
    io::ErrorKind::IsADirectory => libc::EISDIR,
    io::ErrorKind::DirectoryNotEmpty => libc::ENOTEMPTY,
    io::ErrorKind::InvalidInput => libc::EINVAL,
    io::ErrorKind::PermissionDenied => libc::EPERM,
    _ => 0,
  });
  let (name, message) = known(-errno).unwrap_or(("UNKNOWN", "unknown error"));
  (errno, name, message)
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

/// An `Error` as `new Error(message)` makes it. That of the engine's binding has a message
/// that is listed among its members, and so ends up in every copy of them.
#[allow(unsafe_code)]
pub(crate) fn blank<'js>(ctx: &Ctx<'js>, message: &str) -> Result<Object<'js>> {
  // SAFETY: a live context, and what the engine makes is owned here.
  let error = unsafe {
    let made = rquickjs::qjs::JS_NewError(ctx.as_raw().as_ptr());
    if rquickjs::qjs::JS_IsException(made) {
      return Err(rquickjs::Error::Exception);
    }
    Value::from_raw(ctx.clone(), made)
  };
  let error: Object<'js> = error.get()?;
  let message = rquickjs::object::Property::from(message).writable().configurable();
  error.prop(rquickjs::atom::PredefinedAtom::Message, message)?;
  Ok(error)
}

fn build(ctx: &Ctx<'_>, error: &io::Error, syscall: &str, path: Option<&str>, dest: Option<&str>) -> rquickjs::Error {
  let (errno, code, reason) = describe(error);
  let mut message = format!("{code}: {reason}, {syscall}");
  if let Some(path) = path {
    let _ = write!(message, " '{path}'");
  }
  if let Some(dest) = dest {
    let _ = write!(message, " -> '{dest}'");
  }
  let built: Result<Object<'_>> = (|| {
    let exception = blank(ctx, &message)?;
    if errno != 0 {
      exception.set("errno", -errno)?;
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

fn failed<'js>(
  ctx: &Ctx<'js>,
  message: &str,
  errno: i32,
  code: &str,
  syscall: &str,
  more: &[(&str, Value<'js>)],
) -> Result<Value<'js>> {
  let exception = blank(ctx, message)?;
  exception.set("errno", errno)?;
  exception.set("code", code)?;
  exception.set("syscall", syscall)?;
  for (name, value) in more {
    exception.set(*name, value.clone())?;
  }
  Ok(exception.into_value())
}

/// The error of a call on a connected socket, as a value.
pub(crate) fn call<'js>(ctx: &Ctx<'js>, error: &io::Error, syscall: &str) -> Result<Value<'js>> {
  let (errno, code, _) = describe(error);
  failed(ctx, &format!("{syscall} {code}"), -errno, code, syscall, &[])
}

/// The error of connecting to an address or listening on one.
pub(crate) fn connection<'js>(
  ctx: &Ctx<'js>,
  error: &io::Error,
  syscall: &str,
  address: std::net::SocketAddr,
) -> Result<Value<'js>> {
  let (errno, code, reason) = describe(error);
  let ip = address.ip().to_string();
  let port = address.port();
  let message = if syscall == "listen" {
    format!("listen {code}: {reason} {ip}:{port}")
  } else {
    format!("{syscall} {code} {ip}:{port}")
  };
  let more = [("address", ip.into_js(ctx)?), ("port", i32::from(port).into_js(ctx)?)];
  failed(ctx, &message, -errno, code, syscall, &more)
}

/// The error of connecting to a socket that is a file or listening on one.
pub(crate) fn on_file<'js>(ctx: &Ctx<'js>, error: &io::Error, syscall: &str, path: &str) -> Result<Value<'js>> {
  let (errno, code, reason) = describe(error);
  let message = if syscall == "listen" {
    format!("listen {code}: {reason} {path}")
  } else {
    format!("{syscall} {code} {path}")
  };
  failed(ctx, &message, -errno, code, syscall, &[("address", path.into_js(ctx)?)])
}

/// The error of a name that has no address.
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
