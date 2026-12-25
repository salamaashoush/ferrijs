//! `os.constants`: the platform's errno and signal numbers and libuv's
//! priority levels, under the names Node gives them. Packages read these
//! at load (`tmp` takes `os.constants.errno.ENOENT` to recognise a missing
//! file), so they come from the platform's own headers rather than a table
//! that would be right on one OS only.

use rquickjs::{Ctx, Object, Result};

macro_rules! numbers {
    ($target:expr, $($name:ident),* $(,)?) => {
        $( $target.set(stringify!($name), libc::$name)?; )*
    };
}

fn errno<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let errno = Object::new(ctx.clone())?;
  #[cfg(unix)]
  numbers!(
    errno,
    E2BIG,
    EACCES,
    EADDRINUSE,
    EADDRNOTAVAIL,
    EAFNOSUPPORT,
    EAGAIN,
    EALREADY,
    EBADF,
    EBADMSG,
    EBUSY,
    ECANCELED,
    ECHILD,
    ECONNABORTED,
    ECONNREFUSED,
    ECONNRESET,
    EDEADLK,
    EDESTADDRREQ,
    EDOM,
    EDQUOT,
    EEXIST,
    EFAULT,
    EFBIG,
    EHOSTUNREACH,
    EIDRM,
    EILSEQ,
    EINPROGRESS,
    EINTR,
    EINVAL,
    EIO,
    EISCONN,
    EISDIR,
    ELOOP,
    EMFILE,
    EMLINK,
    EMSGSIZE,
    EMULTIHOP,
    ENAMETOOLONG,
    ENETDOWN,
    ENETRESET,
    ENETUNREACH,
    ENFILE,
    ENOBUFS,
    ENODATA,
    ENODEV,
    ENOENT,
    ENOEXEC,
    ENOLCK,
    ENOLINK,
    ENOMEM,
    ENOMSG,
    ENOPROTOOPT,
    ENOSPC,
    ENOSR,
    ENOSTR,
    ENOSYS,
    ENOTCONN,
    ENOTDIR,
    ENOTEMPTY,
    ENOTSOCK,
    ENOTSUP,
    ENOTTY,
    ENXIO,
    EOPNOTSUPP,
    EOVERFLOW,
    EPERM,
    EPIPE,
    EPROTO,
    EPROTONOSUPPORT,
    EPROTOTYPE,
    ERANGE,
    EROFS,
    ESPIPE,
    ESRCH,
    ESTALE,
    ETIME,
    ETIMEDOUT,
    ETXTBSY,
    EWOULDBLOCK,
    EXDEV,
  );
  #[cfg(windows)]
  numbers!(
    errno,
    E2BIG,
    EACCES,
    EADDRINUSE,
    EADDRNOTAVAIL,
    EAFNOSUPPORT,
    EAGAIN,
    EALREADY,
    EBADF,
    EBUSY,
    ECANCELED,
    ECHILD,
    ECONNABORTED,
    ECONNREFUSED,
    ECONNRESET,
    EDEADLK,
    EDOM,
    EEXIST,
    EFAULT,
    EFBIG,
    EHOSTUNREACH,
    EILSEQ,
    EINPROGRESS,
    EINTR,
    EINVAL,
    EIO,
    EISCONN,
    EISDIR,
    ELOOP,
    EMFILE,
    EMLINK,
    EMSGSIZE,
    ENAMETOOLONG,
    ENETDOWN,
    ENETRESET,
    ENETUNREACH,
    ENFILE,
    ENOBUFS,
    ENODEV,
    ENOENT,
    ENOEXEC,
    ENOLCK,
    ENOMEM,
    ENOSPC,
    ENOSYS,
    ENOTCONN,
    ENOTDIR,
    ENOTEMPTY,
    ENOTSOCK,
    ENOTSUP,
    ENOTTY,
    ENXIO,
    EOPNOTSUPP,
    EPERM,
    EPIPE,
    ERANGE,
    EROFS,
    ESPIPE,
    ESRCH,
    ETIMEDOUT,
    EWOULDBLOCK,
    EXDEV,
  );
  Ok(errno)
}

pub(crate) fn signals<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let signals = Object::new(ctx.clone())?;
  #[cfg(unix)]
  numbers!(
    signals, SIGHUP, SIGINT, SIGQUIT, SIGILL, SIGTRAP, SIGABRT, SIGIOT, SIGBUS, SIGFPE, SIGKILL, SIGUSR1, SIGSEGV,
    SIGUSR2, SIGPIPE, SIGALRM, SIGTERM, SIGCHLD, SIGCONT, SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU, SIGURG, SIGXCPU, SIGXFSZ,
    SIGVTALRM, SIGPROF, SIGWINCH, SIGIO, SIGSYS,
  );
  #[cfg(windows)]
  numbers!(signals, SIGINT, SIGILL, SIGABRT, SIGFPE, SIGSEGV, SIGTERM);
  Ok(signals)
}

fn priority<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let priority = Object::new(ctx.clone())?;
  for (name, value) in [
    ("PRIORITY_LOW", 19),
    ("PRIORITY_BELOW_NORMAL", 10),
    ("PRIORITY_NORMAL", 0),
    ("PRIORITY_ABOVE_NORMAL", -7),
    ("PRIORITY_HIGH", -14),
    ("PRIORITY_HIGHEST", -20),
  ] {
    priority.set(name, value)?;
  }
  Ok(priority)
}

pub fn constants<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let constants = Object::new(ctx.clone())?;
  constants.set("errno", errno(ctx)?)?;
  constants.set("signals", signals(ctx)?)?;
  constants.set("priority", priority(ctx)?)?;
  let dlopen = Object::new(ctx.clone())?;
  #[cfg(unix)]
  numbers!(dlopen, RTLD_LAZY, RTLD_NOW, RTLD_GLOBAL, RTLD_LOCAL);
  constants.set("dlopen", dlopen)?;
  Ok(constants)
}
