//! A deliberately small, sandbox-safe `process`, and the `node:process`
//! module form of it.
//!
//! Node's `process` is mostly ambient authority; this exposes only the
//! members that are either inert (platform/version/timing) or supplied by
//! the host (`env`, `cwd`, `argv`). Everything that could escape a sandbox
//! (`binding`, `dlopen`, `chdir`, `setuid`, real `exit`) is absent or
//! neutered, what tells of the user or the machine or signals a process takes
//! the grant for it, and `env` carries exactly the variables the host passes —
//! empty unless it passes some. `exit` reaches the host only through the
//! hook the host installs.
//!
//! The module form is not a second implementation: the object it hands
//! back IS `globalThis.process`, so `import process from 'node:process'`,
//! `require('process')` and the bare global are one object, as in Node.

mod capture;
#[cfg(unix)]
mod signals;
pub(super) mod system;

pub(crate) use capture::is_captured;

use std::sync::Arc;
use std::time::Instant;

use rquickjs::atom::PredefinedAtom;
use rquickjs::function::{Func, Opt, Rest};
use rquickjs::{Ctx, Function, Object, Result, Value};

use super::render::{text_of, with_text};
use super::{coded, path::received};
use crate::utils::bytes::ObjectBytes;
use crate::utils::native::{Call, Native, accessor, getter, methods, native};

/// The names the module re-exports. `process` itself is installed by the
/// host; anything it does not set simply does not appear.
pub const PROCESS_MEMBERS: &[&str] = &[
  "abort",
  "addUncaughtExceptionCaptureCallback",
  "arch",
  "argv",
  "argv0",
  "availableMemory",
  "chdir",
  "config",
  "constrainedMemory",
  "cpuUsage",
  "cwd",
  "emitWarning",
  "env",
  "execArgv",
  "execPath",
  "exit",
  "exitCode",
  "features",
  "getegid",
  "geteuid",
  "getgid",
  "getgroups",
  "getuid",
  "hasUncaughtExceptionCaptureCallback",
  "hrtime",
  "kill",
  "loadEnvFile",
  "memoryUsage",
  "nextTick",
  "permission",
  "pid",
  "platform",
  "ppid",
  "ref",
  "release",
  "resourceUsage",
  "setUncaughtExceptionCaptureCallback",
  "stderr",
  "stdin",
  "stdout",
  "title",
  "umask",
  "unref",
  "uptime",
  "version",
  "versions",
];

/// What `process.exit(code)` calls, with the code, in place of refusing.
/// See [`ProcessOptions::exit`].
pub type ExitHook = Arc<dyn Fn(i32) + Send + Sync>;

/// What the host supplies to [`install`].
#[derive(Clone, Default)]
pub struct ProcessOptions {
  /// `process.env`, already reduced to what the script may see. The
  /// permission model's `env` grant decides what goes in here; this
  /// module never reads the real environment itself.
  pub env: Vec<(String, String)>,
  /// What `process.cwd()` answers. A sandbox root rather than the real
  /// working directory, so a script learns nothing about where the host
  /// runs from.
  pub cwd: String,
  /// `process.argv` after the runtime name, so `argv[1..]`. Empty by
  /// default: a script takes its inputs from the host, not from the
  /// command line the host was started with.
  pub argv: Vec<String>,
  /// `process.argv[0]` and `process.argv0`. `None` answers the runtime's
  /// name from [`crate::identity`].
  pub argv0: Option<String>,
  /// Called by `process.exit(code)`. Without one, `exit` throws an
  /// ordinary error saying it is not available, since an embedded realm
  /// must not end its host. With one, the hook hears the code and `exit`
  /// then throws an error no `try` can catch, so the script stops there
  /// as it would under Node; the run fails with that error unless the
  /// hook never returns.
  ///
  /// The code is Node's: the argument, or `process.exitCode` when there
  /// is none, or 0; an integer string counts as its number. It is wrapped
  /// to an `i32` as an exit status would be, which keeps the low eight
  /// bits a parent process sees.
  pub exit: Option<ExitHook>,
  /// Node-API version reported as `process.versions.napi`, when the host
  /// installs N-API addon support.
  pub napi_version: Option<&'static str>,
  /// `process.execPath`: the program that `child_process.fork` starts another
  /// of. `None` answers what `argv0` does.
  pub exec_path: Option<String>,
  /// `process.execArgv`: what goes before the script in a fork's arguments.
  pub exec_argv: Vec<String>,
  /// Whether `process.stdin` is this process's own. It is a stream that has
  /// ended otherwise: nothing is typed at an embedded script.
  pub stdin: bool,
  /// What `process.stdin` reads in place of this process's own, in a worker.
  pub input: Option<super::worker_threads::OwnInput>,
  /// Whether the script hears the signals this process is sent, as it asks to with
  /// `process.on('SIGINT')`. An embedded one asks in vain, since they are for its
  /// host.
  pub signals: bool,
  /// Where `process.stdout` and `process.stderr` write, byte for byte. `None`
  /// has them write a line to the console, which is the host's to route.
  pub output: Option<Output>,
  /// The end of a channel to the program that forked this one, which gives the
  /// script `process.send` and its `message` events.
  pub channel: Option<Channel>,
}

/// See [`Output::write`].
pub type OutputHook = Arc<dyn Fn(i32, &[u8]) + Send + Sync>;

/// What takes the bytes a script writes to its output, for a host whose own that
/// is. They pass by the console, and by what the host would keep out of it.
#[derive(Clone)]
pub struct Output {
  /// Called with 1 or 2, as a descriptor has it, and the bytes.
  pub write: OutputHook,
  /// Whether each of the two is a terminal.
  pub terminals: [bool; 2],
}

impl std::fmt::Debug for Output {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Output")
      .field("terminals", &self.terminals)
      .finish_non_exhaustive()
  }
}

// SAFETY: holds no value of the engine's.
#[allow(unsafe_code)]
unsafe impl rquickjs::JsLifetime<'_> for Output {
  type Changed<'to> = Output;
}

/// One end of the channel between a program and one it forked. The first realm
/// that is built with it has it.
#[derive(Clone)]
pub struct Channel {
  #[cfg(unix)]
  own: Arc<std::sync::Mutex<Option<std::os::fd::OwnedFd>>>,
  /// Whether messages are in V8's format, and not JSON.
  #[cfg(unix)]
  advanced: bool,
}

impl Channel {
  /// The one that whoever started this process left for it, by the name Node
  /// has for that. It is there to be had once; a host that starts programs of
  /// its own should ask before it does.
  #[must_use]
  pub fn from_env() -> Option<Self> {
    #[cfg(unix)]
    {
      use std::os::fd::{AsFd as _, FromRawFd as _};
      use std::sync::atomic::{AtomicBool, Ordering};

      static TAKEN: AtomicBool = AtomicBool::new(false);
      let fd: i32 = std::env::var(CHANNEL).ok()?.parse().ok()?;
      let mut about = std::mem::MaybeUninit::<libc::stat>::uninit();
      // SAFETY: fills in what it is given room for, or fails.
      #[allow(unsafe_code)]
      let is_socket = unsafe {
        libc::fstat(fd, about.as_mut_ptr()) == 0 && about.assume_init().st_mode & libc::S_IFMT == libc::S_IFSOCK
      };
      if fd < 3 || !is_socket || TAKEN.swap(true, Ordering::Relaxed) {
        return None;
      }
      // SAFETY: an open socket that was left for this process to have, which
      // is taken this once.
      #[allow(unsafe_code)]
      let own = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
      // No program this one starts is to have it as well.
      let own = own.as_fd().try_clone_to_owned().ok()?;
      Some(Self {
        own: Arc::new(std::sync::Mutex::new(Some(own))),
        advanced: std::env::var("NODE_CHANNEL_SERIALIZATION_MODE").is_ok_and(|mode| mode == "advanced"),
      })
    }
    #[cfg(not(unix))]
    None
  }

  #[cfg(unix)]
  fn open(&self, process: &Object<'_>) -> Result<()> {
    let taken = self
      .own
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .take();
    let Some(own) = taken else { return Ok(()) };
    let stream = std::os::unix::net::UnixStream::from(own);
    stream.set_nonblocking(true)?;
    let stream = super::net::Stream::Unix(tokio::net::UnixStream::from_std(stream)?);
    super::child_process::ipc::open(process, stream, false, self.advanced)
  }

  #[cfg(not(unix))]
  #[allow(clippy::unnecessary_wraps, clippy::unused_self)] // As elsewhere, where there is one.
  fn open(&self, _process: &Object<'_>) -> Result<()> {
    Ok(())
  }
}

impl std::fmt::Debug for Channel {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("Channel")
  }
}

#[cfg(unix)]
const CHANNEL: &str = "NODE_CHANNEL_FD";

impl std::fmt::Debug for ProcessOptions {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ProcessOptions")
      .field("env", &self.env.iter().map(|(name, _)| name).collect::<Vec<_>>())
      .field("cwd", &self.cwd)
      .field("argv", &self.argv)
      .field("argv0", &self.argv0)
      .field("exit", &self.exit.is_some())
      .field("napi_version", &self.napi_version)
      .field("exec_path", &self.exec_path)
      .field("exec_argv", &self.exec_argv)
      .field("stdin", &self.stdin)
      .field("input", &self.input.is_some())
      .field("signals", &self.signals)
      .field("output", &self.output)
      .field("channel", &self.channel.is_some())
      .finish()
  }
}

/// `globalThis.process`.
///
/// # Errors
///
/// When the host installed no `process` global.
pub fn process_object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  ctx.globals().get("process")
}

/// Install `globalThis.process`. Called once per realm (the values are
/// realm-stable: `env` is the host's resolved allow-list, `cwd` its
/// sandbox root, and the monotonic clock anchors here). The runtime's
/// name and version come from [`crate::identity`].
///
/// # Errors
///
/// Propagates the property writes.
pub fn install(ctx: &Ctx<'_>, options: &ProcessOptions) -> rquickjs::Result<()> {
  prepare(ctx, options)?;
  build(ctx, options)?;
  crate::lazy::hide(ctx, &["process"])
}

fn build(ctx: &Ctx<'_>, options: &ProcessOptions) -> rquickjs::Result<()> {
  let g = ctx.globals();
  // An EventEmitter, as Node's is: libraries register `process.on('exit')`
  // and `process.addListener(...)` when they load. Nothing here emits
  // `exit`; an embedded realm ends without the host process exiting.
  let emitter: Object<'_> = crate::modules::events_namespace(ctx)?.get("prototype")?;
  let prototype = Object::new_proto(ctx.clone(), Some(&emitter))?;
  crate::utils::native::class(ctx, "process", 0, &prototype, &[], |call| call.undefined())?;
  let p = Object::new_proto(ctx.clone(), Some(&prototype))?;
  p.prop(
    PredefinedAtom::SymbolToStringTag,
    rquickjs::object::Property::from("process").writable(),
  )?;
  let identity = crate::identity::get(ctx);

  // -- env: the only sensitive surface, default-deny ----------------
  // What is ours to know of the channel is no business of a program the script
  // starts, which would take it for its own.
  let is_ours = |name: &str| options.channel.is_some() && name.starts_with("NODE_CHANNEL_");
  let granted = options.env.iter().filter(|(name, _)| !is_ours(name)).cloned();
  let env = super::environment::new(ctx, granted.collect())?;
  p.set("env", env)?;

  // -- inert platform identity --------------------------------------
  // Node's spelling, not Rust's: a suite branching on `process.platform
  // === 'darwin'` (or comparing it to `os.platform()`) must see one
  // answer, so both read the same constants.
  p.set("platform", crate::utils::sysinfo::PLATFORM)?;
  p.set("arch", crate::utils::sysinfo::ARCH)?;
  // The Node release followed, for version gates; the runtime's own name
  // and version are in `release.name` and `versions` (see `identity`).
  p.set("version", format!("v{}", crate::identity::NODE_VERSION))?;
  let versions = Object::new(ctx.clone())?;
  versions.set("node", crate::identity::NODE_VERSION)?;
  versions.set(identity.name.as_str(), identity.version.as_str())?;
  versions.set("ferrijs", env!("CARGO_PKG_VERSION"))?;
  versions.set("quickjs", crate::identity::quickjs_version())?;
  // What a Node that is built on a relative of BoringSSL says, as this one is; which
  // one it is, `process.features.openssl_is_boringssl` has.
  #[cfg(feature = "crypto")]
  versions.set("openssl", "0.0.0")?;
  if let Some(napi) = options.napi_version {
    versions.set("napi", napi)?;
  }
  freeze(ctx, &versions)?;
  p.set("versions", versions)?;
  let release = Object::new(ctx.clone())?;
  release.set("name", identity.name.as_str())?;
  freeze(ctx, &release)?;
  p.set("release", release)?;

  // argv: `[argv0, ...host-supplied]`. Node's own layout is
  // `[node, script, ...args]`; the host decides whether a script name
  // belongs there, since only it knows whether one exists.
  let argv0 = options.argv0.as_deref().unwrap_or(identity.name.as_str());
  let argv = rquickjs::Array::new(ctx.clone())?;
  argv.set(0, argv0)?;
  for (i, arg) in options.argv.iter().enumerate() {
    argv.set(i + 1, arg.as_str())?;
  }
  p.set("argv", argv)?;
  p.set("argv0", argv0)?;
  p.set("pid", i64::from(std::process::id()))?;

  // cwd(): the sandbox root, never the real process cwd (no path leak).
  // `node:path` reads the same value straight from the realm rather
  // than calling back through here on every `resolve`.
  let root = options.cwd.clone();
  p.set("cwd", Func::from(move || root.clone()))?;

  // nextTick -> microtask through the realm's own `queueMicrotask`, which
  // the host installs and which carries its callback policy. Native, so a
  // realm build compiles no source for it.
  p.set("nextTick", Function::new(ctx.clone(), next_tick)?.with_length(1)?)?;

  // hrtime([prev]) -> [seconds, nanos], monotonic from session start;
  // hrtime.bigint() -> BigInt nanoseconds (Node parity).
  //
  // The SAME base `performance.now()` counts from, so the two clocks
  // line up: Node derives both from one libuv hrtime, and a script that
  // takes an hrtime reading and a `performance.now()` reading of the
  // same moment expects them to agree on how far apart two moments are.
  // A second `Instant::now()` here would start a few hundred
  // microseconds later and put a constant, invisible skew between them.
  let start = crate::web::performance::monotonic_base();
  let hrtime = rquickjs::Function::new(ctx.clone(), move |prev: Rest<Value<'_>>| -> Vec<i64> {
    let now = start.elapsed();
    let (mut s, mut n) = (
      i64::try_from(now.as_secs()).unwrap_or(i64::MAX),
      i64::from(now.subsec_nanos()),
    );
    if let Some(arr) = prev.0.first().and_then(|v| v.as_array()) {
      let before_secs = arr.get::<i64>(0).unwrap_or(0);
      let before_nanos = arr.get::<i64>(1).unwrap_or(0);
      s -= before_secs;
      n -= before_nanos;
      if n < 0 {
        s -= 1;
        n += 1_000_000_000;
      }
    }
    vec![s, n]
  })?;
  // Forward into a generic fn so the `Ctx` and the returned `Value`
  // share one `'js` (an inline closure gives each its own lifetime).
  let bigint = rquickjs::Function::new(ctx.clone(), move |c| hrtime_bigint(c, start))?;
  hrtime.set("bigint", bigint)?;
  p.set("hrtime", hrtime)?;

  // exit(): never kill the host — surface intent as an error so a
  // script that relies on it fails loudly instead of silently no-oping,
  // unless the host takes the exit itself.
  match options.exit.clone() {
    Some(hook) => {
      p.set(
        "exit",
        // Through a generic fn, as `hrtime.bigint` is, so the `Ctx` and
        // the argument share one `'js`.
        Function::new(ctx.clone(), move |ctx, code| exit(ctx, code, &hook))?
          .with_name("exit")?
          .with_length(1)?,
      )?;
      // As ending the process is the script's own to do, so is this.
      methods(&p, true, &[("abort", 0, |_| std::process::abort())])?;
    },
    None => p.set(
      "exit",
      Func::from(|code: Rest<Value<'_>>| -> rquickjs::Result<()> {
        let c = code.0.first().and_then(rquickjs::Value::as_int).unwrap_or(0);
        Err(rquickjs::Error::new_from_js_message(
          "process.exit",
          "Error",
          format!("process.exit({c}) is not available: this runtime is embedded in a host process"),
        ))
      }),
    )?,
  }

  // permission: Node's `process.permission.has(scope, reference)`, plus
  // `drop`, which only ever narrows. The scopes are this runtime's
  // (`read`, `write`, `net`, `env`, `sys`), not Node's `fs.read`
  // spellings: a script that reads them can see exactly the model it is
  // running under.
  let permission = Object::new(ctx.clone())?;
  permission.set(
    "has",
    Func::from(
      |ctx: Ctx<'_>, scope: String, reference: Rest<Value<'_>>| -> rquickjs::Result<bool> {
        let reference = reference
          .0
          .first()
          .and_then(|v| v.as_string())
          .and_then(|s| s.to_string().ok());
        crate::permissions::has(&ctx, &scope, reference.as_deref())
      },
    ),
  )?;
  permission.set(
    "drop",
    Func::from(
      |ctx: Ctx<'_>, scope: String, reference: Rest<Value<'_>>| -> rquickjs::Result<()> {
        let reference = reference
          .0
          .first()
          .and_then(|v| v.as_string())
          .and_then(|s| s.to_string().ok());
        crate::permissions::drop(&ctx, &scope, reference.as_deref())
      },
    ),
  )?;
  freeze(ctx, &permission)?;
  p.set("permission", permission)?;

  let memory = Function::new(ctx.clone(), system::memory_usage)?.with_name("memoryUsage")?;
  memory.set(
    "rss",
    native(ctx, "rss", 0, &[], |call| {
      system::memory_usage(call.ctx().clone())?.get("rss")
    })?,
  )?;
  p.set("title", argv0)?;
  p.set("execPath", options.exec_path.as_deref().unwrap_or(argv0))?;
  p.set("execArgv", options.exec_argv.clone())?;
  exit_code_of(&p)?;
  let config = Object::new(ctx.clone())?;
  for part in ["target_defaults", "variables"] {
    let inner = Object::new(ctx.clone())?;
    freeze(ctx, &inner)?;
    config.set(part, inner)?;
  }
  freeze(ctx, &config)?;
  p.set("config", config)?;
  p.set("features", features(ctx)?)?;
  p.set("stdout", output(ctx, &emitter, "log", 1)?)?;
  p.set("stderr", output(ctx, &emitter, "error", 2)?)?;
  p.set("memoryUsage", memory)?;
  p.set(
    "uptime",
    Function::new(ctx.clone(), move || start.elapsed().as_secs_f64())?.with_name("uptime")?,
  )?;
  methods(
    &p,
    true,
    &[
      ("emitWarning", 4, emit_warning),
      // The real one can only be read by changing it, for every thread of the
      // host. This is what nearly every system has.
      ("umask", 1, |call| call.answer(0o022)),
    ],
  )?;
  system::install(&p)?;
  capture::install(&p)?;
  // Made when it is first read, since that takes `node:stream`.
  getter(&p, true, "stdin", |call| {
    let stdin = if call.ctx().userdata::<OwnInput>().is_some() {
      own_input(call.ctx())?
    } else {
      ended_input(call.ctx())?
    };
    if let Some(process) = call.this().as_object() {
      process.prop(
        "stdin",
        rquickjs::object::Property::from(stdin.clone())
          .configurable()
          .enumerable(),
      )?;
    }
    call.answer(stdin)
  })?;

  if options.stdin {
    crate::utils::userdata::keep(ctx, OwnInput(options.input.clone()));
  }
  if let Some(output) = &options.output {
    for (name, is_terminal) in ["stdout", "stderr"].into_iter().zip(output.terminals) {
      p.get::<_, Object<'_>>(name)?.set("isTTY", is_terminal)?;
    }
    crate::utils::userdata::keep(ctx, output.clone());
  }
  #[cfg(unix)]
  if options.signals {
    signals::install(ctx, &p)?;
  }
  g.set("process", p.clone())?;
  match &options.channel {
    Some(channel) => channel.open(&p),
    None => Ok(()),
  }
}

/// Whether a script may read what this process does.
struct OwnInput(Option<super::worker_threads::OwnInput>);

// SAFETY: holds no value of a script's.
#[allow(unsafe_code)]
unsafe impl rquickjs::JsLifetime<'_> for OwnInput {
  type Changed<'to> = OwnInput;
}

/// This process's own input, which is read once somebody wants it.
fn own_input<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  use std::io::IsTerminal as _;

  super::net::namespace(ctx)?;
  let net = super::net::net(ctx)?;
  let options = Object::new(ctx.clone())?;
  options.set("manualStart", true)?;
  options.set("writable", false)?;
  let class: rquickjs::function::Constructor<'js> = net.socket.get("constructor")?;
  let stdin: Object<'js> = class.construct((options,))?;
  let given = ctx.userdata::<OwnInput>().and_then(|own| own.0.clone());
  let is_terminal = given.is_none() && std::io::stdin().is_terminal();
  let own = super::net::Stream::Reads(match given.and_then(|given| given.take()) {
    Some(given) => Box::new(given),
    None => Box::new(tokio::io::stdin()),
  });
  let handle = super::net::over(ctx, own, super::net::hears(ctx, &stdin)?)?;
  super::net::adopt(&net, &stdin, &handle.into_value())?;
  stdin.set("fd", 0)?;
  stdin.set("isTTY", is_terminal)?;
  Ok(stdin)
}

fn features<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let features = Object::new(ctx.clone())?;
  for (name, has) in [("inspector", false), ("debug", false), ("uv", false), ("ipv6", true)] {
    features.set(name, has)?;
  }
  features.set("require_module", true)?;
  for name in ["tls", "tls_alpn", "tls_sni", "tls_ocsp"] {
    features.set(name, cfg!(feature = "tls"))?;
  }
  features.set("openssl_is_boringssl", cfg!(feature = "crypto"))?;
  features.set("dtls", false)?;
  features.set("quic", false)?;
  features.set("cached_builtins", true)?;
  features.set("typescript", "strip")?;
  Ok(features)
}

/// Nothing is ever typed at an embedded script: a stream that has ended.
fn ended_input<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let options = Object::new(ctx.clone())?;
  options.set(
    "read",
    native(ctx, "read", 0, &[], |call| {
      let this: Object<'_> = call.this().get()?;
      let push: Function<'_> = this.get("push")?;
      push.call((rquickjs::function::This(this), rquickjs::Null))
    })?,
  )?;
  let readable: rquickjs::function::Constructor<'js> = super::stream::stream_namespace(ctx)?.get("Readable")?;
  let stdin: Object<'js> = readable.construct((options,))?;
  stdin.set("fd", 0)?;
  stdin.set("isTTY", false)?;
  Ok(stdin)
}

/// `process.stdout` and `process.stderr`, each an emitter of its own. They
/// write to the console rather than to a descriptor: what a script prints is
/// its host's to route.
fn output<'js>(ctx: &Ctx<'js>, emitter: &Object<'js>, level: &str, fd: i32) -> Result<Object<'js>> {
  let output = Object::new_proto(ctx.clone(), Some(emitter))?;
  output.set("fd", fd)?;
  output.set("isTTY", false)?;
  output.set("writable", true)?;
  output.set("writableLength", 0)?;
  let level = rquickjs::String::from_str(ctx.clone(), level)?.into_value();
  let held = [
    native(ctx, "write", 3, &[level], write)?.into_value(),
    Value::new_bool(ctx.clone(), fd == 2),
  ];
  accessor(
    &output,
    true,
    "write",
    &held,
    |call| {
      let own = own_write(call.ctx(), call.held_ref(1).is_true());
      Ok(own.map_or_else(|| call.held(0), |(_, write)| write.into_value()))
    },
    Some(|call| {
      let given = call.arg(0);
      let own = given.as_function().filter(|_| given != call.held(0)).cloned();
      let own = own
        .zip(call.this().into_object())
        .map(|(write, stream)| (stream, write));
      if call.ctx().userdata::<Taken<'_>>().is_none() {
        crate::utils::userdata::keep(call.ctx(), Taken::default());
      }
      if let Some(taken) = call.ctx().userdata::<Taken<'_>>() {
        taken.0.borrow_mut()[usize::from(call.held_ref(1).is_true())] = own;
      }
      call.undefined()
    }),
  )?;
  methods(&output, true, OUTPUT)?;
  Ok(output)
}

/// What a script has in the place of `write`, of each output with that.
#[derive(Default)]
struct Taken<'js>(std::cell::RefCell<[Option<(Object<'js>, Function<'js>)>; 2]>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> rquickjs::JsLifetime<'js> for Taken<'js> {
  type Changed<'to> = Taken<'to>;
}

/// `process.stdout`, or `stderr`, and its `write`, where a script put one of its own there.
#[must_use]
pub fn own_write<'js>(ctx: &Ctx<'js>, is_error: bool) -> Option<(Object<'js>, Function<'js>)> {
  let taken = ctx.userdata::<Taken<'js>>()?;
  taken.0.borrow()[usize::from(is_error)].clone()
}

const OUTPUT: &[(&str, i32, Native)] = &[
  ("end", 3, |call| {
    let (mut chunk, mut callback) = (call.arg(0), call.arg(2));
    if call.arg(1).is_function() {
      callback = call.arg(1);
    }
    if chunk.is_function() {
      callback = std::mem::replace(&mut chunk, call.undefined()?);
    }
    let this: Object<'_> = call.this().get()?;
    if !chunk.is_undefined() && !chunk.is_null() {
      let write: Function<'_> = this.get("write")?;
      write.call::<_, Value<'_>>((rquickjs::function::This(this.clone()), chunk))?;
    }
    if callback.is_function() {
      next_tick(call.ctx().clone(), callback, Rest(vec![]))?;
    }
    call.answer(this)
  }),
  ("cork", 0, |call| call.undefined()),
  ("uncork", 0, |call| call.undefined()),
  ("getColorDepth", 0, |call| call.answer(1)),
  ("hasColors", 0, |call| call.answer(false)),
];

fn write<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let (ctx, chunk) = (call.ctx(), call.arg(0));
  let bytes = if chunk.is_string() {
    with_text(&chunk, <[u8]>::to_vec)?
  } else {
    let bytes = match chunk.as_object() {
      Some(object) if object.contains_key("byteOffset")? => ObjectBytes::from_array_buffer(object)?,
      _ => None,
    };
    let Some(bytes) = bytes else {
      let message = format!(
        "The \"chunk\" argument must be of type string or an instance of Buffer, TypedArray, or DataView. Received {}",
        received(ctx, &chunk)
      );
      return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message));
    };
    bytes.as_bytes_opt().unwrap_or_default().to_vec()
  };
  let level = text_of(&call.held(0))?;
  let output = ctx.userdata::<Output>().map(|output| output.clone());
  if let Some(output) = output {
    (output.write)(if level == "error" { 2 } else { 1 }, &bytes);
  } else {
    let text = String::from_utf8_lossy(&bytes);
    // The last newline is the console's own to add.
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let console: Object<'js> = ctx.globals().get("console")?;
    let print: Function<'js> = console.get(level)?;
    print.call::<_, Value<'js>>((rquickjs::function::This(console), text))?;
  }
  let callback = if call.arg(1).is_function() {
    call.arg(1)
  } else {
    call.arg(2)
  };
  if callback.is_function() {
    next_tick(ctx.clone(), callback, Rest(vec![Value::new_null(ctx.clone())]))?;
  }
  call.answer(true)
}

/// `process.emitWarning(warning[, type[, code]])`, or with an object of those
/// and a `detail`.
fn emit_warning<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let nothing = call.undefined()?;
  let (given, mut kind, mut code, mut detail) = (call.arg(0), call.arg(1), call.arg(2), nothing.clone());
  if kind.is_function() {
    kind = nothing.clone();
    code = nothing.clone();
  } else if let Some(options) = kind.clone().as_object().filter(|_| !kind.is_array()) {
    (kind, code, detail) = (options.get("type")?, options.get("code")?, options.get("detail")?);
  } else if code.is_function() {
    code = nothing.clone();
  }
  let is_text = |value: &Value<'js>, name: &str| {
    if value.is_undefined() || value.is_string() {
      return Ok(());
    }
    let message = format!(
      "The \"{name}\" argument must be of type string. Received {}",
      received(ctx, value)
    );
    Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message))
  };
  is_text(&kind, "type")?;
  is_text(&code, "code")?;
  let warning = if given.is_string() {
    let class: rquickjs::function::Constructor<'js> = ctx.globals().get("Error")?;
    let warning: Object<'js> = class.construct((given,))?;
    let named = kind.is_string() && !text_of(&kind)?.is_empty();
    if named {
      warning.set("name", kind)?;
    } else {
      warning.set("name", "Warning")?;
    }
    if !code.is_undefined() {
      warning.set("code", code)?;
    }
    if detail.is_string() {
      warning.set("detail", detail)?;
    }
    warning
  } else if let Some(warning) = given.as_object().filter(|given| given.is_error()) {
    warning.clone()
  } else {
    let message = format!(
      "The \"warning\" argument must be of type string or an instance of Error. Received {}",
      received(ctx, &given)
    );
    return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message));
  };
  if text_of(&warning.get("name")?)? == "DeprecationWarning" {
    let process = process_object(ctx)?;
    let asks = |name: &str| Ok::<_, rquickjs::Error>(process.get::<_, rquickjs::Coerced<bool>>(name)?.0);
    if asks("noDeprecation")? {
      return call.undefined();
    }
    if asks("throwDeprecation")? {
      let throw = native(ctx, "", 0, &[warning.into_value()], |call| {
        Err(call.ctx().throw(call.held(0)))
      })?;
      next_tick(ctx.clone(), throw.into_value(), Rest(vec![]))?;
      return call.undefined();
    }
  }
  let tell = native(ctx, "", 0, &[warning.into_value()], |call| {
    let warning: Object<'_> = call.held_as(0)?;
    let part = |name: &str| -> Result<Option<String>> {
      let value: Value<'_> = warning.get(name)?;
      Ok(if value.is_undefined() {
        None
      } else {
        Some(text_of(&value)?)
      })
    };
    if let Some(console) = call.ctx().globals().get::<_, Option<Object<'_>>>("console")? {
      let code = part("code")?.map_or_default(|code| format!("[{code}] "));
      let detail = part("detail")?.map_or_default(|detail| format!("\n{detail}"));
      let (name, message) = (part("name")?.unwrap_or_default(), part("message")?.unwrap_or_default());
      let warn: Function<'_> = console.get("warn")?;
      warn.call::<_, Value<'_>>((
        rquickjs::function::This(console),
        format!("{code}{name}: {message}{detail}"),
      ))?;
    }
    let process = process_object(call.ctx())?;
    let emit: Function<'_> = process.get("emit")?;
    emit.call((rquickjs::function::This(process), "warning", warning))
  })?;
  next_tick(ctx.clone(), tell.into_value(), Rest(vec![]))?;
  call.undefined()
}

/// What a realm needs of [`install`] before anything reads `process`.
fn prepare(ctx: &Ctx<'_>, options: &ProcessOptions) -> rquickjs::Result<()> {
  crate::node::path::set_cwd(ctx, &options.cwd);
  // Node's own name for the global object, which older libraries and
  // polyfills (`setimmediate`, `util.inherits`-era code) still read.
  let globals = ctx.globals();
  globals.set("global", globals.clone())
}

/// [`install`], put off until something reads `process`. `finish` is what the
/// host adds to it.
///
/// # Errors
///
/// Propagates the property writes.
pub fn install_lazy(
  ctx: &Ctx<'_>,
  options: ProcessOptions,
  finish: impl FnOnce(&Ctx<'_>) -> Result<()> + 'static,
) -> Result<()> {
  prepare(ctx, &options)?;
  crate::lazy::define_platform(ctx, &["process"], move |ctx| {
    build(ctx, &options)?;
    finish(ctx)
  })
}

/// `process.exit` with the host's hook installed.
fn exit<'js>(ctx: Ctx<'js>, code: Opt<Value<'js>>, hook: &ExitHook) -> rquickjs::Result<()> {
  let code = exit_code(&ctx, code.0)?;
  let process = process_object(&ctx)?;
  // Once: a listener that calls `exit` itself is already being told.
  if !process.get::<_, bool>("_exiting").unwrap_or(false) {
    process.set("_exiting", true)?;
    let emit: Function<'js> = process.get("emit")?;
    emit.call::<_, ()>((rquickjs::function::This(process.clone()), "exit", code))?;
  }
  // A listener may have changed it, as Node lets one.
  let code = exit_code(&ctx, None)?;
  hook(code);
  Err(uncatchable_exit(&ctx, code))
}

/// `process.exitCode`, which takes only what a process can end with.
fn exit_code_of(process: &Object<'_>) -> Result<()> {
  crate::utils::userdata::keep(process.ctx(), ExitCode::default());
  accessor(
    process,
    true,
    "exitCode",
    &[],
    |call| match call
      .ctx()
      .userdata::<ExitCode<'_>>()
      .and_then(|code| code.0.borrow().clone())
    {
      Some(code) => Ok(code),
      None => call.undefined(),
    },
    Some(|call| {
      let code = call.arg(0);
      let status = as_status(call.ctx(), &code)?;
      // One that is text is kept as the number it says.
      let code = if code.is_string() {
        Some(call.answer(status)?)
      } else {
        Some(code).filter(|code| !code.is_null())
      };
      if let Some(kept) = call.ctx().userdata::<ExitCode<'_>>() {
        kept.0.replace(code);
      }
      call.undefined()
    }),
  )
}

#[derive(Default)]
struct ExitCode<'js>(std::cell::RefCell<Option<Value<'js>>>);

// SAFETY: the value is of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> rquickjs::JsLifetime<'js> for ExitCode<'js> {
  type Changed<'to> = ExitCode<'to>;
}

/// The code `process.exit` ends with, validated as Node's `exitCode`
/// setter validates it, and recorded there as Node records it.
fn exit_code<'js>(ctx: &Ctx<'js>, code: Option<Value<'js>>) -> rquickjs::Result<i32> {
  let process = process_object(ctx)?;
  let code = match code {
    Some(code) if !code.is_undefined() => {
      process.set("exitCode", code.clone())?;
      code
    },
    _ => process.get("exitCode")?,
  };
  as_status(ctx, &code)
}

/// The status that a code comes to.
fn as_status<'js>(ctx: &Ctx<'js>, code: &Value<'js>) -> rquickjs::Result<i32> {
  if code.is_undefined() || code.is_null() {
    return Ok(0);
  }
  let number = match code.as_string() {
    Some(text) => {
      let text = text.to_string()?;
      text
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|n| !text.is_empty() && n.fract() == 0.0)
    },
    None => code.as_number(),
  };
  let Some(number) = number else {
    return Err(coded(
      ctx,
      "TypeError",
      "ERR_INVALID_ARG_TYPE",
      &format!(
        "The \"code\" argument must be of type number. Received {}",
        received(ctx, code)
      ),
    ));
  };
  let shown = || {
    code
      .get::<rquickjs::convert::Coerced<String>>()
      .map_or_else(|_| number.to_string(), |text| text.0)
  };
  if !number.is_finite() || number.fract() != 0.0 {
    return Err(coded(
      ctx,
      "RangeError",
      "ERR_OUT_OF_RANGE",
      &format!(
        "The value of \"code\" is out of range. It must be an integer. Received {}",
        shown()
      ),
    ));
  }
  const SAFE: f64 = 9_007_199_254_740_991.0;
  if !(-SAFE..=SAFE).contains(&number) {
    return Err(coded(
      ctx,
      "RangeError",
      "ERR_OUT_OF_RANGE",
      &format!(
        "The value of \"code\" is out of range. It must be >= -9007199254740991 && <= 9007199254740991. Received {}",
        shown()
      ),
    ));
  }
  // An exit status keeps its low bits; wrapping is what makes `-1` and
  // `255` the same status, as they are to a parent process.
  Ok(number as i64 as i32)
}

/// That `process.exit` was called.
struct Exiting;

// SAFETY: it holds nothing.
#[allow(unsafe_code)]
unsafe impl rquickjs::JsLifetime<'_> for Exiting {
  type Changed<'to> = Exiting;
}

pub(crate) fn is_exiting(ctx: &Ctx<'_>) -> bool {
  ctx.userdata::<Exiting>().is_some()
}

/// The error `process.exit` stops the script with once the host's hook
/// has returned. Uncatchable, as the engine's own interrupt is: a `try`
/// around the call, or around an `await` it rejects, does not stop it.
///
/// It is also reported as uncaught, which is what ends a run whose exit
/// came from inside an async function: the engine settles no promise
/// with an uncatchable error, so the run would otherwise wait on one
/// that never resolves.
fn uncatchable_exit(ctx: &Ctx<'_>, code: i32) -> rquickjs::Error {
  let built = (|| -> rquickjs::Result<Value<'_>> {
    let ctor: rquickjs::function::Constructor<'_> = ctx.globals().get("Error")?;
    let error: Object<'_> = ctor.construct((format!("process.exit({code})"),))?;
    error.set("code", code)?;
    Ok(error.into_value())
  })();
  let error = match built {
    Ok(error) => error,
    Err(error) => return error,
  };
  // SAFETY: `error` is a live `Error` object of this context, and the
  // call only sets a flag on it.
  unsafe { rquickjs::qjs::JS_SetUncatchableError(ctx.as_raw().as_ptr(), error.as_raw()) };
  crate::utils::userdata::keep(ctx, Exiting);
  crate::uncaught::report(ctx, error.clone());
  ctx.throw(error)
}

/// `process.hrtime.bigint()` — nanoseconds since session start as a
/// JS `BigInt`. Free fn so the closure's `Ctx`/return share `'js`.
fn hrtime_bigint(ctx: Ctx<'_>, start: Instant) -> rquickjs::Result<Value<'_>> {
  let nanos = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
  Ok(rquickjs::BigInt::from_u64(ctx, nanos)?.into_value())
}

fn freeze<'js>(ctx: &Ctx<'js>, obj: &Object<'js>) -> rquickjs::Result<()> {
  // SAFETY: `obj` is a live JS object belonging to `ctx`. Calling QuickJS's
  // `JS_FreezeObject` directly avoids looking up and invoking JS `Object.freeze`
  // four times on every realm startup.
  #[allow(unsafe_code)]
  let rc = unsafe { rquickjs::qjs::JS_FreezeObject(ctx.as_raw().as_ptr(), obj.as_raw()) };
  if rc < 0 {
    return Err(rquickjs::Error::Exception);
  }
  Ok(())
}

/// Set variables of a realm's `process.env`, over any that the script set itself.
/// The host's own environment is not touched.
///
/// # Errors
///
/// Propagates property reads/writes if `globalThis.process` is missing or invalid.
pub fn set_env_overlay(ctx: &Ctx<'_>, extra: &[(&str, &str)]) -> rquickjs::Result<()> {
  let env: Object<'_> = process_object(ctx)?.get("env")?;
  for &(name, value) in extra {
    env.set(name, value)?;
  }
  Ok(())
}

/// `process.nextTick(cb, ...args)`: `cb` called with `args` and an
/// undefined `this` from the microtask queue.
pub(crate) fn next_tick<'js>(ctx: Ctx<'js>, cb: Value<'js>, args: Rest<Value<'js>>) -> rquickjs::Result<()> {
  super::check::function(&ctx, &cb, "callback")?;
  let cb: Function<'js> = cb.get()?;
  if super::async_context::frame(&ctx).is_undefined() {
    return crate::uncaught::queue(&ctx, &cb, &args.0);
  }
  let queue: Function<'js> = ctx.globals().get("queueMicrotask")?;
  if args.0.is_empty() {
    return queue.call((cb,));
  }
  let bind: Function<'js> = cb.get("bind")?;
  let mut bind_args = rquickjs::function::Args::new(ctx.clone(), args.0.len() + 1);
  bind_args.this(cb)?;
  bind_args.push_arg(rquickjs::Undefined)?;
  bind_args.push_args(args.0)?;
  let bound: Function<'js> = bind.call_arg(bind_args)?;
  queue.call((bound,))
}
