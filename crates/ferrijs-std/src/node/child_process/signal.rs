//! Signals, by name and by number.

use rquickjs::{Ctx, Result, Value};

use crate::node::render::text_of;
use crate::node::{check, coded};

#[cfg(unix)]
const SIGNALS: &[(&str, i32)] = &[
  ("SIGHUP", libc::SIGHUP),
  ("SIGINT", libc::SIGINT),
  ("SIGQUIT", libc::SIGQUIT),
  ("SIGILL", libc::SIGILL),
  ("SIGTRAP", libc::SIGTRAP),
  ("SIGABRT", libc::SIGABRT),
  ("SIGIOT", libc::SIGABRT),
  ("SIGBUS", libc::SIGBUS),
  ("SIGFPE", libc::SIGFPE),
  ("SIGKILL", libc::SIGKILL),
  ("SIGUSR1", libc::SIGUSR1),
  ("SIGSEGV", libc::SIGSEGV),
  ("SIGUSR2", libc::SIGUSR2),
  ("SIGPIPE", libc::SIGPIPE),
  ("SIGALRM", libc::SIGALRM),
  ("SIGTERM", libc::SIGTERM),
  ("SIGCHLD", libc::SIGCHLD),
  ("SIGCONT", libc::SIGCONT),
  ("SIGSTOP", libc::SIGSTOP),
  ("SIGTSTP", libc::SIGTSTP),
  ("SIGTTIN", libc::SIGTTIN),
  ("SIGTTOU", libc::SIGTTOU),
  ("SIGURG", libc::SIGURG),
  ("SIGXCPU", libc::SIGXCPU),
  ("SIGXFSZ", libc::SIGXFSZ),
  ("SIGVTALRM", libc::SIGVTALRM),
  ("SIGPROF", libc::SIGPROF),
  ("SIGWINCH", libc::SIGWINCH),
  ("SIGIO", libc::SIGIO),
  ("SIGSYS", libc::SIGSYS),
];
#[cfg(not(unix))]
const SIGNALS: &[(&str, i32)] = &[
  ("SIGHUP", 1),
  ("SIGINT", 2),
  ("SIGQUIT", 3),
  ("SIGABRT", 6),
  ("SIGKILL", 9),
  ("SIGTERM", 15),
];

/// The number of the signal that goes by exactly this name.
#[cfg(unix)]
pub(in crate::node) fn number(name: &str) -> Option<i32> {
  SIGNALS
    .iter()
    .find(|(known, _)| *known == name)
    .map(|(_, number)| *number)
}

pub(super) const TERMINATE: i32 = 15;

pub(super) fn name(number: i32) -> Option<&'static str> {
  SIGNALS
    .iter()
    .find(|(_, known)| *known == number)
    .map(|(name, _)| *name)
}

/// The number of a signal, which must be one that is known.
pub(super) fn known(ctx: &Ctx<'_>, value: &Value<'_>) -> Result<i32> {
  let found = if value.is_string() {
    let text = text_of(value)?.to_uppercase();
    SIGNALS
      .iter()
      .find(|(name, _)| *name == text)
      .map(|(_, number)| *number)
  } else {
    crate::node::check::int(value).filter(|number| name(*number).is_some())
  };
  if let Some(found) = found {
    return Ok(found);
  }
  let message = format!("Unknown signal: {}", text_of(value).unwrap_or_default());
  Err(coded(ctx, "TypeError", "ERR_UNKNOWN_SIGNAL", &message))
}

/// `killSignal`, where it was given.
pub(super) fn to_kill(ctx: &Ctx<'_>, value: &Value<'_>) -> Result<Option<i32>> {
  if value.is_string() || value.is_number() {
    return known(ctx, value).map(Some);
  }
  if value.is_undefined() || value.is_null() {
    return Ok(None);
  }
  let expected = "one of type string or number";
  Err(check::invalid_type(ctx, "options.killSignal", expected, value))
}
