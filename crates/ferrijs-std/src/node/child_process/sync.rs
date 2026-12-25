//! `spawnSync`, and what `execSync` and `execFileSync` make of it.

use std::io::{Read, Write as _};
use std::process::Stdio;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rquickjs::{Array, Ctx, IntoJs as _, Object, Result, Value};

use super::child::signal_of;
use super::spec::{Spec, errno_of, failure};
use super::stdio::{self, Slot};
use super::{exec, signal};
use crate::buffer::Buffer;
use crate::node::check;
use crate::node::render::text_of;
use crate::utils::native::Call;
use crate::utils::raw::Ref;

/// What a program wrote, as far as it has. Nobody waits for whoever reads it: a
/// program of the program's may have the pipe for as long as it likes.
type Said = Arc<Mutex<Vec<u8>>>;

enum Heard {
  /// One of them has nothing more to say.
  Over,
  /// One said more than may be kept.
  TooMuch,
}

fn listen(mut from: impl Read + Send + 'static, most: Option<usize>, tell: Sender<Heard>) -> Said {
  let said = Said::default();
  let into = Arc::clone(&said);
  std::thread::spawn(move || {
    let mut chunk = vec![0; 64 * 1024];
    loop {
      let count = match from.read(&mut chunk) {
        Ok(0) => break,
        Ok(count) => count,
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
        Err(_) => break,
      };
      let mut said = into.lock().unwrap_or_else(PoisonError::into_inner);
      // The chunk that is too much is kept whole, as Node does.
      said.extend_from_slice(&chunk[..count]);
      if most.is_some_and(|most| said.len() > most) {
        drop(said);
        let _ = tell.send(Heard::TooMuch);
        return;
      }
    }
    let _ = tell.send(Heard::Over);
  });
  said
}

/// How a program was seen out.
struct Outcome {
  status: Option<std::process::ExitStatus>,
  /// Why it was made to end.
  errno: Option<i32>,
}

/// Wait until it has said all it will and has ended, or is made to.
fn see_out(child: &mut std::process::Child, heard: &Receiver<Heard>, speakers: usize, spec: &Spec<'_>) -> Outcome {
  let deadline = spec
    .timeout
    .and_then(|ms| Duration::try_from_secs_f64(ms / 1000.0).ok())
    .and_then(|time| Instant::now().checked_add(time));
  let mut errno = None;
  let mut left = speakers;
  while left > 0 {
    let next = match deadline {
      Some(deadline) => heard.recv_timeout(deadline.saturating_duration_since(Instant::now())),
      None => heard.recv().map_err(|_| RecvTimeoutError::Disconnected),
    };
    match next {
      Ok(Heard::Over) => left -= 1,
      Ok(Heard::TooMuch) => {
        errno = Some(libc::ENOBUFS);
        break;
      },
      Err(RecvTimeoutError::Timeout) => {
        errno = Some(libc::ETIMEDOUT);
        break;
      },
      Err(RecvTimeoutError::Disconnected) => break,
    }
  }
  if errno.is_none()
    && let Some(deadline) = deadline
  {
    // It may close what it writes to long before it ends.
    let mut pause = Duration::from_micros(50);
    loop {
      match child.try_wait() {
        Ok(Some(status)) => {
          return Outcome {
            status: Some(status),
            errno,
          };
        },
        Ok(None) if Instant::now() < deadline => {},
        Ok(None) => break errno = Some(libc::ETIMEDOUT),
        Err(_) => return Outcome { status: None, errno },
      }
      std::thread::sleep(pause.min(deadline.saturating_duration_since(Instant::now())));
      pause = (pause * 2).min(Duration::from_millis(5));
    }
  }
  if errno.is_some() {
    end(child, spec.kill_signal.unwrap_or(signal::TERMINATE));
  }
  Outcome {
    status: child.wait().ok(),
    errno,
  }
}

#[cfg(unix)]
fn end(child: &mut std::process::Child, number: i32) {
  let Ok(pid) = i32::try_from(child.id()) else { return };
  // SAFETY: takes any number; that of the child has not been waited for.
  #[allow(unsafe_code)]
  unsafe {
    libc::kill(pid, number);
  }
}

#[cfg(not(unix))]
fn end(child: &mut std::process::Child, _number: i32) {
  let _ = child.kill();
}

fn input_of<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Option<Vec<u8>>> {
  let input: Value<'js> = options.get("input")?;
  if !check::truthy(&input)? {
    return Ok(None);
  }
  if input.is_string() {
    let from: rquickjs::Function<'js> = ctx.globals().get::<_, Object<'js>>("Buffer")?.get("from")?;
    let encoding: Value<'js> = options.get("encoding")?;
    let encoding = if encoding.is_string() && text_of(&encoding)? != "buffer" {
      encoding
    } else {
      Value::new_undefined(ctx.clone())
    };
    let buffer: Value<'js> = from.call((input, encoding))?;
    return Ok(Some(Ref::of(&buffer).bytes().unwrap_or_default().to_vec()));
  }
  crate::node::bytes::buffer_source_bytes(ctx, &input)
    .map(Some)
    .map_err(|_| {
      ctx.catch();
      let expected = "one of type string or an instance of Buffer, TypedArray, or DataView";
      check::invalid_type(ctx, "options.stdio[0]", expected, &input)
    })
}

/// Run a program and wait for it: `spawnSync(file[, args][, options])`.
pub(super) fn run<'js>(
  ctx: &Ctx<'js>,
  file: &Value<'js>,
  args: &Value<'js>,
  options: &Value<'js>,
) -> Result<Object<'js>> {
  let spec = Spec::read(ctx, file, args, options)?;
  let most = spec.most(ctx)?;
  let mut slots = stdio::read(ctx, &spec.options.get("stdio")?, true)?;
  if let Some(input) = input_of(ctx, &spec.options)? {
    slots[0] = Slot::Input(input);
  }
  crate::permissions::check_run(ctx, &spec.file)?;

  let mut command = spec.command();
  let mut inputs = Vec::new();
  for (at, slot) in slots.into_iter().enumerate().take(3) {
    let theirs = match slot {
      Slot::Pipe | Slot::Input(_) if at > 0 => Stdio::piped(),
      Slot::Input(input) => {
        inputs.push(input);
        Stdio::piped()
      },
      Slot::Pipe | Slot::Ignore | Slot::Channel => Stdio::null(),
      Slot::Inherit(fd) => stdio::own(fd).map_or_else(|_| Stdio::null(), Stdio::from),
      Slot::Other(shared, _) => Stdio::from(shared),
    };
    match at {
      0 => command.stdin(theirs),
      1 => command.stdout(theirs),
      _ => command.stderr(theirs),
    };
  }

  let result = Object::new(ctx.clone())?;
  let null = || Value::new_null(ctx.clone());
  let mut child = match command.spawn() {
    Ok(child) => child,
    Err(error) => {
      result.set(
        "error",
        failure(ctx, errno_of(&error), "spawnSync", &spec.file, &spec.shown(ctx)?)?,
      )?;
      for name in ["status", "signal", "output"] {
        result.set(name, null())?;
      }
      result.set("pid", 0)?;
      for name in ["stdout", "stderr"] {
        result.set(name, null())?;
      }
      return Ok(result);
    },
  };
  if let (Some(mut stdin), Some(input)) = (child.stdin.take(), inputs.pop()) {
    // One that ends before it has read it all gets what it read.
    std::thread::spawn(move || drop(stdin.write_all(&input)));
  }
  let (tell, heard) = channel();
  let stdout = child.stdout.take().map(|pipe| listen(pipe, most, tell.clone()));
  let stderr = child.stderr.take().map(|pipe| listen(pipe, most, tell));
  let speakers = usize::from(stdout.is_some()) + usize::from(stderr.is_some());
  let outcome = see_out(&mut child, &heard, speakers, &spec);

  if let Some(errno) = outcome.errno {
    result.set(
      "error",
      failure(ctx, errno, "spawnSync", &spec.file, &spec.shown(ctx)?)?,
    )?;
  }
  let signal = outcome.status.and_then(signal_of);
  let code = outcome
    .status
    .and_then(|status| status.code())
    .filter(|_| signal.is_none());
  result.set(
    "status",
    code.map_or_else(null, |code| Value::new_int(ctx.clone(), code)),
  )?;
  match signal {
    Some(signal) => result.set("signal", signal)?,
    None => result.set("signal", null())?,
  }
  let encoding: Value<'js> = spec.options.get("encoding")?;
  let encoding = if check::truthy(&encoding)? && text_of(&encoding)? != "buffer" {
    Some(encoding)
  } else {
    None
  };
  let output = Array::new(ctx.clone())?;
  output.set(0, null())?;
  for (at, said) in [stdout, stderr].into_iter().enumerate() {
    let said = match said {
      Some(said) => {
        let bytes = std::mem::take(&mut *said.lock().unwrap_or_else(PoisonError::into_inner));
        let buffer = Buffer(bytes).into_js(ctx)?;
        match &encoding {
          Some(encoding) => {
            let buffer: Object<'js> = buffer.get()?;
            crate::node::net::args::invoke(&buffer, "toString", std::slice::from_ref(encoding))?
          },
          None => buffer,
        }
      },
      None => null(),
    };
    output.set(at + 1, said)?;
  }
  result.set("output", output.clone())?;
  result.set("pid", child.id())?;
  result.set("stdout", output.get::<Value<'js>>(1)?)?;
  result.set("stderr", output.get::<Value<'js>>(2)?)?;
  Ok(result)
}

/// The error of a program that did not end well.
fn error_of<'js>(ctx: &Ctx<'js>, result: &Object<'js>, command: &str) -> Result<Option<Value<'js>>> {
  let mut error: Value<'js> = result.get("error")?;
  if error.is_undefined() {
    let status: Value<'js> = result.get("status")?;
    if status.as_int() == Some(0) {
      return Ok(None);
    }
    let mut message = format!("Command failed: {command}");
    let stderr: Value<'js> = result.get("stderr")?;
    if let Some(stderr) = stderr.as_object()
      && stderr.get::<_, f64>("length")? > 0.0
    {
      message = format!(
        "{message}\n{}",
        text_of(&crate::node::net::args::invoke(stderr, "toString", &[])?)?
      );
    } else if stderr.is_string() && !text_of(&stderr)?.is_empty() {
      message = format!("{message}\n{}", text_of(&stderr)?);
    }
    let class: rquickjs::function::Constructor<'js> = ctx.globals().get("Error")?;
    error = class.construct((message,))?;
  }
  if let Some(error) = error.as_object() {
    for entry in result.props::<String, Value<'js>>() {
      let (name, value) = entry?;
      error.set(name, value)?;
    }
  }
  Ok(Some(error))
}

/// What `execSync` and `execFileSync` answer with: what the program wrote, or
/// they throw.
pub(super) fn answer<'js>(
  ctx: &Ctx<'js>,
  file: &Value<'js>,
  args: &Value<'js>,
  options: &Object<'js>,
  command: &str,
) -> Result<Value<'js>> {
  let shows = !check::truthy(&options.get("stdio")?)?;
  let result = run(ctx, file, args, options.as_value())?;
  let stderr: Value<'js> = result.get("stderr")?;
  if shows && check::truthy(&stderr)? {
    let process = crate::node::process::process_object(ctx)?;
    let own: Value<'js> = process.get("stderr")?;
    let is_empty = match stderr.as_object() {
      Some(stderr) => stderr.get::<_, f64>("length")? <= 0.0,
      None => false,
    };
    if let Some(own) = own.as_object()
      && !is_empty
    {
      crate::node::net::args::invoke(own, "write", &[stderr])?;
    }
  }
  match error_of(ctx, &result, command)? {
    Some(error) => Err(ctx.throw(error)),
    None => result.get("stdout"),
  }
}

pub(super) fn exec_file_sync<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let given = exec::Given::read(ctx, &call.args(0))?;
  let args = given.args.as_array();
  let mut words = vec![text_of(&given.file)?];
  let argv0: Value<'js> = given.options.get("argv0")?;
  if check::truthy(&argv0)? {
    words[0] = text_of(&argv0)?;
  }
  for arg in args.map(Array::iter::<Value<'js>>).into_iter().flatten() {
    words.push(text_of(&arg?)?);
  }
  answer(ctx, &given.file, &given.args, &given.options, &words.join(" "))
}

pub(super) fn exec_sync<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let command = call.arg(0);
  check::string(ctx, &command, "command")?;
  super::spec::whole(ctx, &command, "command")?;
  let options = exec::in_shell(ctx, &call.arg(1))?;
  let none = call.undefined()?;
  answer(ctx, &command, &none, &options, &text_of(&command)?)
}
