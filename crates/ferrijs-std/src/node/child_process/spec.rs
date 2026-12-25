//! What is to be run, read and checked as Node's `normalizeSpawnArguments` does.

use std::path::PathBuf;
use std::process::Command;

use rquickjs::{Array, Ctx, Object, Result, Value};

use super::signal;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::spread;

pub(super) struct Spec<'js> {
  pub file: String,
  /// Its own name first.
  pub args: Vec<String>,
  pub cwd: Option<PathBuf>,
  pub env: Vec<(String, String)>,
  pub detached: bool,
  #[cfg(unix)]
  pub uid: Option<u32>,
  #[cfg(unix)]
  pub gid: Option<u32>,
  /// The arguments go onto the command line as written, which `cmd.exe` needs
  /// to read a command.
  #[cfg_attr(not(windows), allow(dead_code))] // Only Windows has a line to write.
  pub verbatim: bool,
  pub timeout: Option<f64>,
  pub kill_signal: Option<i32>,
  /// Everything that was given.
  pub options: Object<'js>,
}

/// A text without a zero byte in it, which would end it early for the system.
pub(super) fn whole<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<String> {
  let text = text_of(value)?;
  if text.contains('\0') {
    let reason = "must be a string without null bytes";
    return Err(check::invalid_value(ctx, "TypeError", name, value, reason));
  }
  Ok(text)
}

fn is_absent(value: &Value<'_>) -> bool {
  value.is_undefined() || value.is_null()
}

fn is_cmd(file: &str) -> bool {
  let name = file.rsplit('\\').next().unwrap_or(file).to_ascii_lowercase();
  name == "cmd" || name == "cmd.exe"
}

/// The variables of `env`, those it inherits among them, as Node's `for in` has
/// it.
fn variables<'js>(ctx: &Ctx<'js>, env: &Object<'js>, is_given: bool) -> Result<Vec<(String, String)>> {
  let mut found: Vec<(String, String)> = Vec::new();
  let mut line = Some(env.clone());
  while let Some(object) = line {
    for name in object.keys::<String>() {
      let name = name?;
      if found.iter().any(|(known, _)| *known == name) {
        continue;
      }
      let value: Value<'js> = env.get(name.as_str())?;
      if value.is_undefined() {
        continue;
      }
      let text = if is_given {
        let shown = format!("options.env['{name}']");
        if name.contains('\0') {
          let name = rquickjs::String::from_str(ctx.clone(), &name)?.into_value();
          whole(ctx, &name, &shown)?;
        }
        whole(ctx, &value, &shown)?
      } else {
        text_of(&value)?
      };
      found.push((name, text));
    }
    line = object.get_prototype().filter(|_| is_given);
  }
  Ok(found)
}

impl<'js> Spec<'js> {
  /// Of `(file[, args][, options])`.
  pub fn read(ctx: &Ctx<'js>, file: &Value<'js>, args: &Value<'js>, options: &Value<'js>) -> Result<Self> {
    check::string(ctx, file, "file")?;
    let mut program = whole(ctx, file, "file")?;
    if program.is_empty() {
      return Err(check::invalid_value(ctx, "TypeError", "file", file, "cannot be empty"));
    }
    let mut options = options.clone();
    let mut given = Vec::new();
    if let Some(list) = args.as_array() {
      for (at, arg) in list.iter::<Value<'js>>().enumerate() {
        given.push(whole(ctx, &arg?, &format!("args[{at}]"))?);
      }
    } else if !is_absent(args) {
      if !args.is_object() || args.is_function() {
        return Err(check::invalid_type(ctx, "args", "of type object", args));
      }
      options = args.clone();
    }
    let options = match check::options(ctx, &options, "options")? {
      Some(options) => spread(ctx, options.as_value())?,
      None => Object::new(ctx.clone())?,
    };
    let read = |name: &str| options.get::<_, Value<'js>>(name);
    let cwd = read("cwd")?;
    let cwd = if is_absent(&cwd) {
      None
    } else {
      Some(crate::fs::path_of(ctx, &cwd, "options.cwd")?)
    };
    let flag = |name: &str| -> Result<bool> {
      let value = read(name)?;
      if is_absent(&value) {
        return Ok(false);
      }
      check::boolean(ctx, &value, &format!("options.{name}"))
    };
    let id = |name: &str| -> Result<Option<u32>> {
      let value = read(name)?;
      if is_absent(&value) {
        return Ok(None);
      }
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Checked to fit; -1 is nobody.
      check::between(
        ctx,
        &value,
        &format!("options.{name}"),
        -2_147_483_648.0,
        2_147_483_647.0,
      )
      .map(|id| Some(id as i32 as u32))
    };
    let detached = flag("detached")?;
    let (uid, gid) = (id("uid")?, id("gid")?);
    if cfg!(not(unix)) && (uid.is_some() || gid.is_some()) {
      let error = std::io::Error::from_raw_os_error(libc::ENOSYS);
      return Err(crate::node::system_error::throw_call(ctx, &error, "spawn"));
    }
    let shell = read("shell")?;
    if !is_absent(&shell) && !shell.is_bool() && !shell.is_string() {
      let expected = "one of type boolean or string";
      return Err(check::invalid_type(ctx, "options.shell", expected, &shell));
    }
    let argv0 = read("argv0")?;
    if !is_absent(&argv0) {
      check::string(ctx, &argv0, "options.argv0")?;
      whole(ctx, &argv0, "options.argv0")?;
    }
    flag("windowsHide")?;
    let mut verbatim = flag("windowsVerbatimArguments")?;
    if check::truthy(&shell)? {
      if !given.is_empty() {
        crate::node::util::warn_once(
          ctx,
          "DEP0190",
          "Passing args to a child process with shell option true can lead to security vulnerabilities, as the \
           arguments are not escaped, only concatenated.",
        )?;
      }
      let command = std::iter::once(program).chain(given).collect::<Vec<_>>().join(" ");
      let named = if shell.is_string() {
        Some(whole(ctx, &shell, "options.shell")?)
      } else {
        None
      };
      program = named.unwrap_or_else(|| if cfg!(windows) { "cmd.exe" } else { "/bin/sh" }.to_owned());
      given = if cfg!(windows) && is_cmd(&program) {
        // It reads its own command line, so the line goes to it as written,
        // quotes and all.
        verbatim = true;
        vec![
          "/d".to_owned(),
          "/s".to_owned(),
          "/c".to_owned(),
          format!("\"{command}\""),
        ]
      } else {
        vec!["-c".to_owned(), command]
      };
    }
    let name = if argv0.is_string() {
      text_of(&argv0)?
    } else {
      program.clone()
    };
    given.insert(0, name);

    let env = read("env")?;
    let env = if let Some(env) = env.as_object() {
      variables(ctx, env, true)?
    } else {
      let process = crate::node::process::process_object(ctx)?;
      match process.get::<_, Option<Object<'js>>>("env")? {
        Some(env) => variables(ctx, &env, false)?,
        None => Vec::new(),
      }
    };
    let timeout = read("timeout")?;
    let timeout = if is_absent(&timeout) {
      None
    } else {
      Some(check::integer(ctx, &timeout, "timeout", 0.0)?).filter(|ms| *ms > 0.0)
    };
    Ok(Self {
      file: program,
      args: given,
      cwd,
      env,
      detached,
      #[cfg(unix)]
      uid,
      #[cfg(unix)]
      gid,
      verbatim,
      timeout,
      kill_signal: signal::to_kill(ctx, &read("killSignal")?)?,
      options,
    })
  }

  /// `maxBuffer`, a megabyte where none is given.
  pub fn most(&self, ctx: &Ctx<'js>) -> Result<Option<usize>> {
    most(ctx, &self.options)
  }

  /// The program to start, if the realm may start it.
  pub fn command(&self, ctx: &Ctx<'js>) -> Result<Command> {
    let program = crate::permissions::program(ctx, &self.file, self.cwd.as_deref().map(std::path::Path::new))?;
    let mut command = Command::new(program);
    #[cfg(windows)]
    if self.verbatim {
      for arg in &self.args[1..] {
        std::os::windows::process::CommandExt::raw_arg(&mut command, arg);
      }
    } else {
      command.args(&self.args[1..]);
    }
    #[cfg(not(windows))]
    command.args(&self.args[1..]);
    if let Some(cwd) = &self.cwd {
      command.current_dir(cwd);
    }
    #[cfg(windows)]
    if self.detached {
      use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};

      std::os::windows::process::CommandExt::creation_flags(&mut command, DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command.env_clear();
    command.envs(self.env.iter().map(|(name, value)| (name, value)));
    #[cfg(unix)]
    {
      use std::os::unix::process::CommandExt as _;

      command.arg0(&self.args[0]);
      if let Some(gid) = self.gid {
        command.gid(gid);
      }
      if let Some(uid) = self.uid {
        command.uid(uid);
      }
      if self.detached {
        // SAFETY: between the fork and the program this makes one call, which
        // is safe to make there.
        #[allow(unsafe_code)]
        unsafe {
          command.pre_exec(|| {
            libc::setsid();
            Ok(())
          })
        };
      }
    }
    Ok(command)
  }

  /// What `spawnargs` shows.
  pub fn shown(&self, ctx: &Ctx<'js>) -> Result<Array<'js>> {
    let shown = Array::new(ctx.clone())?;
    for (at, arg) in self.args.iter().enumerate() {
      shown.set(at, arg.as_str())?;
    }
    Ok(shown)
  }
}

pub(super) fn most<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Option<usize>> {
  const USUAL: usize = 1024 * 1024;
  let most: Value<'js> = options.get("maxBuffer")?;
  if is_absent(&most) {
    return Ok(Some(USUAL));
  }
  let most = check::number(ctx, &most, "options.maxBuffer", 0.0)?;
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It saturates.
  Ok(most.is_finite().then_some(most as usize))
}

/// The error of a program that was not started, or did not end as it should:
/// `spawn name CODE`.
pub(super) fn failure<'js>(
  ctx: &Ctx<'js>,
  errno: i32,
  call: &str,
  file: &str,
  args: &Array<'js>,
) -> Result<Object<'js>> {
  let (code, _) = crate::node::system_error::known(-errno.abs()).unwrap_or(("UNKNOWN", ""));
  let syscall = format!("{call} {file}");
  let thrown = coded(ctx, "Error", code, &format!("{syscall} {code}"));
  let error: Object<'js> = crate::utils::native::caught(ctx, thrown)?.get()?;
  error.set("errno", -errno.abs())?;
  error.set("code", code)?;
  error.set("syscall", syscall)?;
  error.set("path", file)?;
  let shown = Array::new(ctx.clone())?;
  for (at, arg) in args.iter::<Value<'js>>().skip(1).enumerate() {
    shown.set(at, arg?)?;
  }
  error.set("spawnargs", shown)?;
  Ok(error)
}

pub(super) fn errno_of(error: &std::io::Error) -> i32 {
  error.raw_os_error().unwrap_or(match error.kind() {
    std::io::ErrorKind::NotFound => libc::ENOENT,
    std::io::ErrorKind::PermissionDenied => libc::EACCES,
    std::io::ErrorKind::InvalidInput => libc::EINVAL,
    _ => libc::EIO,
  })
}
