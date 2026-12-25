//! `ChildProcess` and `spawn`.

use std::cell::Cell;
use std::io;
use std::process::{Command, ExitStatus, Stdio};
use std::rc::Rc;

use rquickjs::class::Trace;
use rquickjs::function::This;
use rquickjs::object::Property;
use rquickjs::{Array, Class, Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};

use super::spec::{Spec, errno_of, failure, whole};
use super::stdio::{self, Slot};
use super::{Loaded, ipc, loaded, signal};
use crate::events::event_target::follow_abort;
use crate::node::net::args::{emit, invoke, is, made, once, this};
use crate::node::net::{self, Shared, Stream};
use crate::node::{check, coded};
use crate::uncaught::tick;
use crate::utils::native::{Call, Native, class, methods, native};
use crate::utils::raw::Ref;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
  Running,
  /// It has been waited for, and its number may be another's by now. The script
  /// has not been told, so to signal it is no mistake, and does nothing.
  Over,
  Told,
}

/// A program that was started, until it has ended.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
pub struct Process {
  pid: i32,
  #[qjs(skip_trace)]
  state: Rc<Cell<State>>,
  #[qjs(skip_trace)]
  held: Rc<Shared>,
}

impl Process {
  #[cfg(unix)]
  fn signal(&self, number: i32) -> io::Result<()> {
    match self.state.get() {
      State::Running => {},
      State::Over => return Ok(()),
      State::Told => return Err(crate::node::system_error::of(libc::ESRCH)),
    }
    // SAFETY: takes any number; that of the process has not been waited for.
    #[allow(unsafe_code)]
    if unsafe { libc::kill(self.pid, number) } == 0 {
      Ok(())
    } else {
      Err(io::Error::last_os_error())
    }
  }

  /// There are no signals: each of those that end a program does.
  #[cfg(not(unix))]
  fn signal(&self, number: i32) -> io::Result<()> {
    match self.state.get() {
      State::Running => {},
      State::Over => return Ok(()),
      State::Told => return Err(crate::node::system_error::of(libc::ESRCH)),
    }
    if number == 0 {
      return Ok(());
    }
    terminate(self.pid, number)
  }
}

/// End a program that has not been waited for, whose number is its own as long as
/// that is so. It ends with 1, as libuv has it.
#[cfg(windows)]
fn terminate(pid: i32, _number: i32) -> io::Result<()> {
  use windows_sys::Win32::Foundation::CloseHandle;
  use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

  // SAFETY: a handle that was opened here is used and closed here.
  #[allow(unsafe_code)]
  unsafe {
    let process = OpenProcess(PROCESS_TERMINATE, 0, pid.cast_unsigned());
    if process.is_null() {
      return Err(io::Error::last_os_error());
    }
    let ended = TerminateProcess(process, 1);
    let failed = io::Error::last_os_error();
    CloseHandle(process);
    if ended == 0 { Err(failed) } else { Ok(()) }
  }
}

#[cfg(not(any(unix, windows)))]
fn terminate(_pid: i32, _number: i32) -> io::Result<()> {
  Err(io::ErrorKind::Unsupported.into())
}

#[rquickjs::methods(rename_all = "camelCase")]
impl Process {
  #[qjs(get)]
  pub fn pid(&self) -> i32 {
    self.pid
  }

  #[qjs(rename = "ref")]
  pub fn refer(&self, ctx: Ctx<'_>) {
    self.held.refer(&ctx);
  }

  pub fn unref(&self) {
    self.held.unrefer();
  }

  pub fn has_ref(&self) -> bool {
    self.held.is_referenced()
  }
}

const CHILD: Native = |call| {
  let ctx = call.ctx();
  let loaded = loaded(ctx)?;
  let Some(child) = made(&call, &loaded.child)? else {
    return new_child(ctx).map(Object::into_value);
  };
  crate::utils::native::apply(&loaded.emitter, child.as_value(), &[])?;
  child.set("_closesNeeded", 1)?;
  child.set("_closesGot", 0)?;
  child.set("connected", false)?;
  for name in ["signalCode", "exitCode"] {
    child.set(name, Value::new_null(ctx.clone()))?;
  }
  child.set("killed", false)?;
  child.set("timedOut", false)?;
  for name in ["spawnfile", "_handle"] {
    child.set(name, Value::new_null(ctx.clone()))?;
  }
  Ok(child.into_value())
};

pub(super) fn new_child<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let class: rquickjs::function::Constructor<'js> = loaded(ctx)?.child.get("constructor")?;
  class.construct(())
}

/// Count one more part of it that is closed, and say so once all are.
fn maybe_close(child: &Object<'_>) -> Result<()> {
  let got = child.get::<_, i32>("_closesGot")? + 1;
  child.set("_closesGot", got)?;
  if got == child.get::<_, i32>("_closesNeeded")? {
    let (code, signal): (Value<'_>, Value<'_>) = (child.get("exitCode")?, child.get("signalCode")?);
    emit(child, ("close", code, signal))?;
  }
  Ok(())
}

/// The channel has closed, which was waited for.
pub(super) fn channel_closed(child: &Object<'_>) -> Result<()> {
  maybe_close(child)
}

/// It has ended, or was never there: then `errno` says why.
fn ended<'js>(child: &Object<'js>, status: std::result::Result<ExitStatus, i32>) -> Result<()> {
  let ctx = child.ctx();
  match &status {
    Ok(status) => {
      if let Some(name) = signal_of(*status) {
        child.set("signalCode", name)?;
      } else {
        child.set("exitCode", status.code())?;
      }
    },
    Err(errno) => child.set("exitCode", -errno.abs())?,
  }
  let stdin: Value<'js> = child.get("stdin")?;
  if let Some(stdin) = stdin.as_object() {
    invoke(stdin, "destroy", &[])?;
  }
  child.set("_handle", Value::new_null(ctx.clone()))?;
  // What a listener throws keeps nobody from hearing of the rest.
  let told = match status {
    Ok(_) => {
      let (code, signal): (Value<'js>, Value<'js>) = (child.get("exitCode")?, child.get("signalCode")?);
      emit(child, ("exit", code, signal))
    },
    Err(errno) => {
      let (file, args): (String, Array<'js>) = (child.get("spawnfile")?, child.get("spawnargs")?);
      failure(ctx, errno, "spawn", &file, &args).and_then(|error| emit(child, ("error", error)))
    },
  };
  if let Err(error) = told {
    crate::uncaught::report_error(ctx, &error);
  }
  // Nobody may be reading what it said, and it is not closed until that is.
  tick(
    ctx,
    |ctx, args| {
      let child: Object<'_> = args[0].to_value(ctx).get()?;
      let stdio: Option<Array<'_>> = child.get("stdio")?;
      for stream in stdio
        .into_iter()
        .flat_map(|stdio| stdio.iter::<Value<'_>>().collect::<Vec<_>>())
      {
        if let Some(stream) = stream?.as_object()
          && is(stream, "readable")?
        {
          invoke(stream, "resume", &[])?;
        }
      }
      Ok(())
    },
    &[Ref::of(child.as_value())],
  )?;
  maybe_close(child)
}

#[cfg(unix)]
pub(super) fn signal_of(status: ExitStatus) -> Option<&'static str> {
  use std::os::unix::process::ExitStatusExt as _;

  status.signal().map(|number| signal::name(number).unwrap_or("SIGKILL"))
}

/// Outside Unix a process ends with a code, never a signal.
#[cfg(not(unix))]
pub(super) fn signal_of(_status: ExitStatus) -> Option<&'static str> {
  None
}

/// Descriptors past the three that every program has: each, and its number in
/// the child.
#[cfg(unix)]
type More = Vec<(std::os::fd::OwnedFd, i32)>;

#[cfg(unix)]
fn give(command: &mut Command, more: &More) {
  use std::os::fd::AsRawFd as _;
  use std::os::unix::process::CommandExt as _;

  if more.is_empty() {
    return;
  }
  let moves: Vec<(i32, i32)> = more.iter().map(|(from, to)| (from.as_raw_fd(), *to)).collect();
  let above = moves.iter().map(|(_, to)| *to).max().unwrap_or(0) + 1;
  let mut held = vec![0; moves.len()];
  // SAFETY: between the fork and the program this makes calls that are safe to
  // make there, and nothing it uses is made there.
  #[allow(unsafe_code)]
  unsafe {
    command.pre_exec(move || {
      // First out of the way of each other: one may have another's number.
      for (place, (from, _)) in held.iter_mut().zip(&moves) {
        *place = libc::fcntl(*from, libc::F_DUPFD_CLOEXEC, above);
        if *place < 0 {
          return Err(io::Error::last_os_error());
        }
      }
      for (from, (_, to)) in held.iter().zip(&moves) {
        if libc::dup2(*from, *to) < 0 {
          return Err(io::Error::last_os_error());
        }
      }
      Ok(())
    })
  };
}

#[cfg(unix)]
fn may_wait(fd: &std::os::fd::OwnedFd) -> io::Result<()> {
  use std::os::fd::AsRawFd as _;

  // SAFETY: a live descriptor, whose flags are read and set.
  #[allow(unsafe_code)]
  unsafe {
    let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
    if flags < 0
      || (flags & libc::O_NONBLOCK != 0 && libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) < 0)
    {
      return Err(io::Error::last_os_error());
    }
  }
  Ok(())
}

/// Have as much fit as in one read of ours. Some systems start a pair out with
/// room for a few kilobytes, and a program that writes much waits for each.
#[cfg(unix)]
fn hold_more(end: &std::os::unix::net::UnixStream) {
  use std::os::fd::AsRawFd as _;

  let size: libc::c_int = 256 * 1024;
  for name in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
    // SAFETY: a live descriptor, and an option that is an int, which outlives
    // the call. One that is refused leaves things as they were.
    #[allow(unsafe_code)]
    unsafe {
      libc::setsockopt(
        end.as_raw_fd(),
        libc::SOL_SOCKET,
        name,
        (&raw const size).cast(),
        libc::socklen_t::try_from(size_of::<libc::c_int>()).unwrap_or(4),
      )
    };
  }
}

/// Two ends of a pipe that goes both ways: ours, and the child's.
#[cfg(unix)]
fn pipe() -> io::Result<(Stream, std::os::fd::OwnedFd)> {
  let (own, other) = std::os::unix::net::UnixStream::pair()?;
  own.set_nonblocking(true)?;
  hold_more(&own);
  hold_more(&other);
  Ok((Stream::Unix(tokio::net::UnixStream::from_std(own)?), other.into()))
}

/// What there is of ours for each of the child's descriptors.
struct Started<'js> {
  child: tokio::process::Child,
  ends: Vec<Option<Stream>>,
  /// Sockets the child has now, which are no longer read here.
  given: Vec<Object<'js>>,
}

#[cfg(unix)]
fn start(mut command: Command, slots: Vec<Slot<'_>>) -> io::Result<Started<'_>> {
  let mut ends = Vec::with_capacity(slots.len());
  let mut more: More = Vec::new();
  let mut given = Vec::new();
  for (at, slot) in slots.into_iter().enumerate() {
    let number = i32::try_from(at).unwrap_or(i32::MAX);
    let mut own = None;
    let theirs = match slot {
      Slot::Pipe | Slot::Channel => {
        let (ours, theirs) = pipe()?;
        own = Some(ours);
        Some(theirs)
      },
      Slot::Inherit(fd) => Some(stdio::own(fd)?),
      Slot::Other(shared, socket) => {
        given.extend(socket);
        Some(shared)
      },
      Slot::Ignore | Slot::Input(_) => None,
    };
    ends.push(own);
    if at > 2 {
      more.extend(theirs.map(|theirs| (theirs, number)));
      continue;
    }
    let theirs = match theirs {
      Some(theirs) => {
        // No program expects to be told to come back later by what it was
        // started with, which a socket of ours would do.
        may_wait(&theirs)?;
        Stdio::from(theirs)
      },
      None => Stdio::null(),
    };
    match at {
      0 => command.stdin(theirs),
      1 => command.stdout(theirs),
      _ => command.stderr(theirs),
    };
  }
  give(&mut command, &more);
  let child = tokio::process::Command::from(command).spawn()?;
  Ok(Started { child, ends, given })
}

#[cfg(not(unix))]
fn start(mut command: Command, slots: Vec<Slot<'_>>) -> io::Result<Started<'_>> {
  let mut wanted = [false; 3];
  let mut given = Vec::new();
  let count = slots.len();
  for (at, slot) in slots.into_iter().enumerate() {
    let theirs = match slot {
      Slot::Pipe if at < 3 => {
        wanted[at] = true;
        Stdio::piped()
      },
      Slot::Pipe | Slot::Channel => return Err(io::ErrorKind::Unsupported.into()),
      Slot::Inherit(fd) => stdio::own(fd)?,
      Slot::Other(shared, socket) => {
        given.extend(socket);
        shared
      },
      Slot::Ignore | Slot::Input(_) => Stdio::null(),
    };
    match at {
      0 => drop(command.stdin(theirs)),
      1 => drop(command.stdout(theirs)),
      2 => drop(command.stderr(theirs)),
      _ => {},
    }
  }
  let mut child = tokio::process::Command::from(command).spawn()?;
  let mut ends: Vec<Option<Stream>> = (0..count).map(|_| None).collect();
  if wanted[0] {
    ends[0] = child.stdin.take().map(|end| Stream::Writes(Box::new(end)));
  }
  if wanted[1] {
    ends[1] = child.stdout.take().map(|end| Stream::Reads(Box::new(end)));
  }
  if wanted[2] {
    ends[2] = child.stderr.take().map(|end| Stream::Reads(Box::new(end)));
  }
  Ok(Started { child, ends, given })
}

/// Whether Node tells of a failure with an event rather than a throw.
fn is_told_later(errno: i32) -> bool {
  [libc::EACCES, libc::EAGAIN, libc::EMFILE, libc::ENFILE, libc::ENOENT].contains(&errno)
}

#[derive(Clone, Copy, Default)]
struct How {
  /// Messages to it are serialized as V8 does.
  advanced: bool,
  /// It is meant to outlive us.
  detached: bool,
}

/// A program that ends with the realm that started it, unless the script said that it
/// is to go on, by `detached` or by `unref`.
struct Leashed {
  child: tokio::process::Child,
  detached: bool,
  held: Rc<Shared>,
}

impl Drop for Leashed {
  fn drop(&mut self) {
    if !self.detached && self.held.is_referenced() {
      // One that is gone already cannot be, and is no matter.
      let _ = self.child.start_kill();
    }
  }
}

/// Start what `command` says, and make the streams of `child` out of `slots`.
fn launch<'js>(child: &Object<'js>, mut command: Command, slots: Vec<Slot<'js>>, how: How) -> Result<()> {
  let ctx = child.ctx();
  let kinds: Vec<Kind> = slots.iter().map(Kind::of).collect();
  if let Some(at) = kinds.iter().position(|kind| *kind == Kind::Channel) {
    command.env("NODE_CHANNEL_FD", at.to_string());
    let mode = if how.advanced { "advanced" } else { "json" };
    command.env("NODE_CHANNEL_SERIALIZATION_MODE", mode);
  }
  let mut ends = Vec::new();
  match start(command, slots) {
    Ok(started) => {
      let running = started.child;
      ends = started.ends;
      for socket in started.given {
        invoke(&socket, "pause", &[])?;
        let handle: Value<'js> = socket.get("_handle")?;
        if let Ok(handle) = Class::<net::Handle<'js>>::from_value(&handle) {
          handle.borrow().read(ctx.clone(), false);
        }
      }
      let state = Rc::new(Cell::new(State::Running));
      let held = Shared::held(ctx);
      let pid = running.id().and_then(|pid| i32::try_from(pid).ok()).unwrap_or(0);
      let process = Process {
        pid,
        state: Rc::clone(&state),
        held: Rc::clone(&held),
      };
      child.set("_handle", Class::instance(ctx.clone(), process)?)?;
      child.set("pid", pid)?;
      let own = child.clone();
      let mut running = Leashed {
        child: running,
        detached: how.detached,
        held: Rc::clone(&held),
      };
      crate::background::spawn(ctx, async move {
        let status = running.child.wait().await;
        state.set(State::Over);
        crate::background::turn(own.ctx()).await;
        state.set(State::Told);
        if let Err(error) = ended(&own, status.map_err(|error| errno_of(&error))) {
          crate::uncaught::report_error(own.ctx(), &error);
        }
        held.close();
      });
      tick(
        ctx,
        |ctx, args| emit(&args[0].to_value(ctx).get()?, ("spawn",)),
        &[Ref::of(child.as_value())],
      )?;
    },
    Err(error) => {
      let errno = errno_of(&error);
      if !is_told_later(errno) {
        let thrown = crate::node::system_error::throw_call(ctx, &crate::node::system_error::of(errno), "spawn");
        return Err(thrown);
      }
      let errno = errno.into_js(ctx)?;
      tick(
        ctx,
        |ctx, args| ended(&args[0].to_value(ctx).get()?, Err(args[1].int())),
        &[Ref::of(child.as_value()), Ref::of(&errno)],
      )?;
    },
  }

  let is_running = child.get::<_, Value<'js>>("_handle")?.is_object();
  let mut ends = ends.into_iter();
  let stdio = Array::new(ctx.clone())?;
  for (at, kind) in kinds.iter().enumerate() {
    let end = ends.next().flatten();
    let socket = match kind {
      Kind::Pipe => Some(stream(child, at, end, is_running)?),
      Kind::Channel => {
        if let Some(end) = end {
          let needed: i32 = child.get("_closesNeeded")?;
          child.set("_closesNeeded", needed + 1)?;
          ipc::open(child, end, true)?;
        }
        None
      },
      Kind::None => None,
    };
    let socket = socket.map_or_else(|| Value::new_null(ctx.clone()), Object::into_value);
    if let Some(name) = ["stdin", "stdout", "stderr"].get(at) {
      child.set(*name, socket.clone())?;
    }
    stdio.set(at, socket)?;
  }
  child.set("stdio", stdio)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
  Pipe,
  Channel,
  None,
}

impl Kind {
  fn of(slot: &Slot<'_>) -> Self {
    match slot {
      Slot::Pipe => Self::Pipe,
      Slot::Channel => Self::Channel,
      _ => Self::None,
    }
  }
}

fn stream<'js>(child: &Object<'js>, at: usize, end: Option<Stream>, is_running: bool) -> Result<Object<'js>> {
  let ctx = child.ctx();
  let options = Object::new(ctx.clone())?;
  options.set("readable", at > 0)?;
  let net = net::net(ctx)?;
  let class: rquickjs::function::Constructor<'js> = net.socket.get("constructor")?;
  options.set("manualStart", true)?;
  let socket: Object<'js> = class.construct((options,))?;
  if let Some(end) = end {
    let handle = net::over(ctx, end, net::hears(ctx, &socket)?)?;
    net::adopt(&net, &socket, &handle.into_value())?;
    if at > 0 {
      invoke(&socket, "read", &[0.into_js(ctx)?])?;
    }
  }
  if at > 0 && is_running {
    let needed: i32 = child.get("_closesNeeded")?;
    child.set("_closesNeeded", needed + 1)?;
    let closed = native(ctx, "", 0, &[child.clone().into_value()], |call| {
      maybe_close(&call.held_as(0)?)?;
      call.undefined()
    })?;
    let on: Function<'js> = socket.get("on")?;
    on.call::<_, Value<'js>>((This(socket.clone()), "close", closed))?;
  }
  Ok(socket)
}

// ---- the functions

/// `subprocess.spawn(options)`, which a few libraries call for themselves.
const SPAWN_METHOD: Native = |call| {
  let ctx = call.ctx();
  let child = this(&call)?;
  let options = check::object(ctx, &call.arg(0), "options")?;
  let file: Value<'_> = options.get("file")?;
  let pairs: Value<'_> = options.get("envPairs")?;
  let args: Value<'_> = options.get("args")?;
  let array = |value: &Value<'_>, name: &str| {
    if value.is_undefined() || value.is_array() {
      return Ok(());
    }
    let expected = "an instance of Array";
    Err(check::invalid_type(ctx, name, expected, value))
  };
  let slots = stdio::read(ctx, &options.get("stdio")?, false)?;
  if slots.iter().any(|slot| matches!(slot, Slot::Channel)) {
    array(&pairs, "options.envPairs")?;
  }
  check::string(ctx, &file, "options.file")?;
  array(&args, "options.args")?;
  let program = whole(ctx, &file, "options.file")?;
  let mut command = Command::new(crate::permissions::program(ctx, &program, None)?);
  child.set("spawnfile", program.as_str())?;
  let shown = Array::new(ctx.clone())?;
  if let Some(args) = args.as_array() {
    for (at, arg) in args.iter::<Value<'_>>().enumerate() {
      let arg = arg?;
      if at > 0 {
        command.arg(whole(ctx, &arg, &format!("options.args[{at}]"))?);
      }
      shown.set(at, arg)?;
    }
  }
  child.set("spawnargs", shown)?;
  command.env_clear();
  if let Some(pairs) = pairs.as_array() {
    for pair in pairs.iter::<String>() {
      if let Some((name, value)) = pair?.split_once('=') {
        command.env(name, value);
      }
    }
  }
  launch(&child, command, slots, How::default())?;
  call.answer(0)
};

/// `spawn(file[, args][, options])`
pub(super) fn spawn<'js>(
  ctx: &Ctx<'js>,
  file: &Value<'js>,
  args: &Value<'js>,
  options: &Value<'js>,
) -> Result<Object<'js>> {
  let spec = Spec::read(ctx, file, args, options)?;
  let signal: Option<Object<'js>> = check::abort_signal(ctx, &spec.options.get("signal")?, "options.signal")?;
  let mode: Value<'js> = spec.options.get("serialization")?;
  let mode = if mode.is_undefined() {
    String::from("json")
  } else {
    let text = crate::node::render::text_of(&mode)?;
    if text != "json" && text != "advanced" {
      let reason = "must be one of: undefined, 'json', 'advanced'";
      return Err(check::invalid_value(
        ctx,
        "TypeError",
        "options.serialization",
        &mode,
        reason,
      ));
    }
    text
  };
  let slots = stdio::read(ctx, &spec.options.get("stdio")?, false)?;
  if mode == "advanced" && slots.iter().any(|slot| matches!(slot, Slot::Channel)) {
    let message = "The feature advanced serialization is unavailable on the current platform";
    return Err(coded(ctx, "Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message));
  }
  let command = spec.command(ctx)?;
  let child = new_child(ctx)?;
  child.set("spawnfile", spec.file.as_str())?;
  child.set("spawnargs", spec.shown(ctx)?)?;
  let how = How {
    advanced: mode == "advanced",
    detached: spec.detached,
  };
  launch(&child, command, slots, how)?;

  let kill = spec.kill_signal.map_or_else(
    || Value::new_undefined(ctx.clone()),
    |number| Value::new_int(ctx.clone(), number),
  );
  if let Some(ms) = spec.timeout {
    end_after(&child, ms, kill.clone())?;
  }
  if let Some(signal) = signal {
    end_with(&child, &signal, kill)?;
  }
  Ok(child)
}

fn end_after<'js>(child: &Object<'js>, ms: f64, kill: Value<'js>) -> Result<()> {
  let ctx = child.ctx();
  let late = native(ctx, "", 0, &[child.clone().into_value(), kill], |call| {
    let child: Object<'_> = call.held_as(0)?;
    let killed = invoke(&child, "kill", &[call.held(1)])?;
    child.set("timedOut", killed)?;
    call.undefined()
  })?;
  let set: Function<'js> = ctx.globals().get("setTimeout")?;
  let timer: Value<'js> = set.call((late, ms))?;
  let stop = native(ctx, "", 0, &[timer], |call| {
    let clear: Function<'_> = call.ctx().globals().get("clearTimeout")?;
    clear.call::<_, ()>((call.held(0),))?;
    call.undefined()
  })?;
  once(child, "close", stop)
}

/// Kill it when `signal` is aborted, and say that that is why.
fn end_with<'js>(child: &Object<'js>, signal: &Object<'js>, kill: Value<'js>) -> Result<()> {
  let ctx = child.ctx();
  let held = [child.clone().into_value(), kill, signal.clone().into_value()];
  let abort = native(ctx, "", 0, &held, |call| {
    let child: Object<'_> = call.held_as(0)?;
    if check::truthy(&invoke(&child, "kill", &[call.held(1)])?)? {
      let error = check::abort_error(call.ctx(), call.held(2).as_object())?;
      emit(&child, ("error", error))?;
    }
    call.undefined()
  })?;
  if check::is_aborted(Some(signal))? {
    return crate::uncaught::queue(ctx, &abort, &[]);
  }
  let abort = abort.into_value();
  follow_abort(signal, &abort, true)?;
  let stop = native(ctx, "", 0, &[signal.clone().into_value(), abort], |call| {
    follow_abort(&call.held_as(0)?, &call.held(1), false)?;
    call.undefined()
  })?;
  once(child, "exit", stop)
}

const KILL: Native = |call| {
  let ctx = call.ctx();
  let child = this(&call)?;
  let wanted = call.arg(0);
  let number = match crate::node::check::int(&wanted) {
    Some(0) => 0,
    _ if wanted.is_undefined() => signal::TERMINATE,
    _ => signal::known(ctx, &wanted)?,
  };
  let handle: Value<'_> = child.get("_handle")?;
  let Ok(process) = Class::<Process>::from_value(&handle) else {
    return call.answer(false);
  };
  let sent = process.borrow().signal(number);
  match sent {
    Ok(()) => {
      child.set("killed", true)?;
      call.answer(true)
    },
    Err(error) if crate::node::system_error::number(&error) == Some(libc::ESRCH) => call.answer(false),
    Err(error) => Err(crate::node::system_error::throw_call(ctx, &error, "kill")),
  }
};

const DISPOSE: Native = |call| {
  let child = this(&call)?;
  if !is(&child, "killed")? {
    invoke(&child, "kill", &[])?;
  }
  call.undefined()
};

fn refer<'js>(call: &Call<'_, 'js>, name: &'static str) -> Result<Value<'js>> {
  let handle: Value<'js> = this(call)?.get("_handle")?;
  if let Some(handle) = handle.as_object() {
    invoke(handle, name, &[])?;
  }
  call.undefined()
}

const METHODS: &[(&str, i32, Native)] = &[
  ("spawn", 1, SPAWN_METHOD),
  ("kill", 1, KILL),
  ("ref", 0, |call| refer(&call, "ref")),
  ("unref", 0, |call| refer(&call, "unref")),
];

pub(super) fn define<'js>(ctx: &Ctx<'js>, loaded: &Loaded<'js>) -> Result<Function<'js>> {
  methods(&loaded.child, true, METHODS)?;
  let symbols: Object<'js> = ctx.globals().get("Symbol")?;
  let dispose: Value<'js> = symbols.get("dispose")?;
  if dispose.is_symbol() {
    let body = native(ctx, "[Symbol.dispose]", 0, &[], DISPOSE)?;
    loaded
      .child
      .prop(dispose, Property::from(body).writable().configurable())?;
  }
  let class = class(ctx, "ChildProcess", 0, &loaded.child, &[], CHILD)?;
  class.set_prototype(loaded.emitter.as_object())?;
  Ok(class)
}
