//! A deliberately small, sandbox-safe `process`, and the `node:process`
//! module form of it.
//!
//! Node's `process` is mostly ambient authority; this exposes only the
//! members that are either inert (platform/version/timing) or supplied by
//! the host (`env`, `cwd`, `argv`). Everything that could escape a sandbox
//! (`binding`, `dlopen`, `chdir`, `kill`, `setuid`, real `exit`) is absent
//! or neutered, and `env` carries exactly the variables the host passes —
//! empty unless it passes some. `exit` reaches the host only through the
//! hook the host installs.
//!
//! The module form is not a second implementation: the object it hands
//! back IS `globalThis.process`, so `import process from 'node:process'`,
//! `require('process')` and the bare global are one object, as in Node.

use std::sync::Arc;
use std::time::Instant;

use rquickjs::function::{Func, Opt, Rest};
use rquickjs::{Ctx, Function, Object, Result, Value};

use super::bundled::Bundled;

static PROCESS: Bundled = Bundled::new("ferrijs:process", include_str!("process.js"));

/// The names the module re-exports. `process` itself is installed by the
/// host; anything it does not set simply does not appear.
pub const PROCESS_MEMBERS: &[&str] = &[
  "arch",
  "argv",
  "argv0",
  "config",
  "cwd",
  "emitWarning",
  "env",
  "execArgv",
  "execPath",
  "exit",
  "exitCode",
  "features",
  "hrtime",
  "memoryUsage",
  "nextTick",
  "permission",
  "pid",
  "platform",
  "release",
  "stderr",
  "stdin",
  "stdout",
  "title",
  "umask",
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
}

impl std::fmt::Debug for ProcessOptions {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ProcessOptions")
      .field("env", &self.env.iter().map(|(name, _)| name).collect::<Vec<_>>())
      .field("cwd", &self.cwd)
      .field("argv", &self.argv)
      .field("argv0", &self.argv0)
      .field("exit", &self.exit.is_some())
      .field("napi_version", &self.napi_version)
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
  build(ctx, options)
}

fn build<'js>(ctx: &Ctx<'js>, options: &ProcessOptions) -> rquickjs::Result<()> {
  let g = ctx.globals();
  // An EventEmitter, as Node's is: libraries register `process.on('exit')`
  // and `process.addListener(...)` when they load. Nothing here emits
  // `exit`; an embedded realm ends without the host process exiting.
  let emitter: Object<'_> = crate::modules::events_namespace(ctx)?.get("prototype")?;
  let p = Object::new(ctx.clone())?;
  p.set_prototype(Some(&emitter))?;
  let identity = crate::identity::get(ctx);

  // -- env: the only sensitive surface, default-deny ----------------
  let env = Object::new(ctx.clone())?;
  for (k, v) in &options.env {
    env.set(k.as_str(), v.as_str())?;
  }
  // Frozen so a script cannot stuff values in and mislead later code
  // into thinking an env var is set.
  freeze(ctx, &env)?;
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
    Some(hook) => p.set(
      "exit",
      // Through a generic fn, as `hrtime.bigint` is, so the `Ctx` and
      // the argument share one `'js`.
      Function::new(ctx.clone(), move |ctx, code| exit(ctx, code, &hook))?
        .with_name("exit")?
        .with_length(1)?,
    )?,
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

  let deps = Object::new(ctx.clone())?;
  deps.set("uptime", Func::from(move || start.elapsed().as_secs_f64()))?;
  deps.set(
    "memoryUsage",
    Function::new(ctx.clone(), memory_usage)?.with_name("memoryUsage")?,
  )?;
  // Both only when something needs them.
  deps.set("stream", Func::from(|ctx| super::stream::stream_namespace(&ctx)))?;
  deps.set(
    "Buffer",
    Func::from(|ctx: Ctx<'js>| ctx.globals().get::<_, Value<'js>>("Buffer")),
  )?;
  let complete: Function<'js> = PROCESS.evaluate(ctx)?.get()?;
  complete.call::<_, ()>((p.clone(), deps))?;

  g.set("process", p)
}

/// The realm's own memory, never the host's: the engine's account of its heap
/// in every field Node has one for.
fn memory_usage(ctx: Ctx<'_>) -> Result<Object<'_>> {
  // SAFETY: the runtime is the live context's own, and the struct is plain
  // counters that the call fills in.
  #[allow(unsafe_code)]
  let usage = unsafe {
    let mut usage = std::mem::zeroed();
    let runtime = rquickjs::qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
    rquickjs::qjs::JS_ComputeMemoryUsage(runtime, &raw mut usage);
    usage
  };
  let memory = Object::new(ctx)?;
  memory.set("rss", usage.malloc_size)?;
  memory.set("heapTotal", usage.malloc_size)?;
  memory.set("heapUsed", usage.memory_used_size)?;
  memory.set("external", usage.binary_object_size)?;
  memory.set("arrayBuffers", usage.binary_object_size)?;
  Ok(memory)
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
  crate::lazy::define(ctx, &["process"], move |ctx| {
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
    return Err(super::coded(
      ctx,
      "TypeError",
      "ERR_INVALID_ARG_TYPE",
      &format!(
        "The \"code\" argument must be of type number. Received {}",
        super::path::received(ctx, &code)
      ),
    ));
  };
  let shown = || {
    code
      .get::<rquickjs::convert::Coerced<String>>()
      .map_or_else(|_| number.to_string(), |text| text.0)
  };
  if !number.is_finite() || number.fract() != 0.0 {
    return Err(super::coded(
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
    return Err(super::coded(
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

/// Replace `process.env` with a fresh frozen object carrying all existing keys
/// overlaid with `extra`, without touching the host OS environment or making
/// JS `Object.freeze` round-trips.
///
/// # Errors
///
/// Propagates property reads/writes if `globalThis.process` is missing or invalid.
pub fn set_env_overlay(ctx: &Ctx<'_>, extra: &[(&str, &str)]) -> rquickjs::Result<()> {
  let process = process_object(ctx)?;
  let next = Object::new(ctx.clone())?;
  if let Ok(existing) = process.get::<_, Object<'_>>("env") {
    for prop in existing.props::<String, String>() {
      let (k, v) = prop?;
      next.set(k.as_str(), v.as_str())?;
    }
  }
  for &(k, v) in extra {
    next.set(k, v)?;
  }
  freeze(ctx, &next)?;
  process.set("env", next)
}

/// `process.nextTick(cb, ...args)`: `cb` called with `args` and an
/// undefined `this` from the microtask queue.
fn next_tick<'js>(ctx: Ctx<'js>, cb: Value<'js>, args: Rest<Value<'js>>) -> rquickjs::Result<()> {
  let Some(cb) = cb.into_function() else {
    return Err(rquickjs::Exception::throw_type(&ctx, "callback required"));
  };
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
