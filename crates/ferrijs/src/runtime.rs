//! One sandboxed realm: a `QuickJS` runtime, its context, the event loop
//! that owns them, and the policy they run under.
//!
//! A [`Runtime`] is built once and run many times. `globalThis` state
//! survives between runs REPL-style (a `globalThis.x =` persists; a
//! script's own top-level declarations are scoped to that run), while the
//! runtime's own globals (`console`, `args`) are refreshed every run so
//! they always reflect the current call. A run that is force-halted
//! (timeout) or hits an allocation fault leaves the heap untrustworthy;
//! the runtime reports it as [`Run::poisoned`] and the host discards
//! the realm and builds a fresh one.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ferrijs_permissions::{Container, Permissions};
use rquickjs::context::intrinsic;
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, Ctx, Module, Value};

use crate::cancel::{Asked, Cancel};
use crate::cluster::VmCluster;
use crate::console::{ConsoleCapture, ConsoleSink};
use crate::console_fmt::{ConsoleSlot, install_console_slot};
use crate::error::{ScriptError, ScriptErrorKind};
use crate::extension::Extension;
use crate::limits::{AppliedLimits, Budget, Deadline, Limits, NeverParked, PauseClock, RunOptions, TimeoutState};
use crate::modules::{
  BoxLoader, BoxResolver, FileLoader, FileResolver, LoaderChain, ModulePolicy, ModuleRegistry, RequireHook,
  ResolverChain, StagedLoader, StagedResolver,
};
use crate::realm::RealmOptions;
use crate::redact::Redactor;
use crate::result::ConsoleEntry;
use crate::source_map::{CompiledModule, SourceMapper};
use ferrijs_std::utils::weight::Weight;

use crate::vm::{VmHandle, VmShutdown, drive_vm_loop, spawn_vm_loop_with_capacity, vm_channel_pair};
use crate::vm_with;

/// Default console-capture limits.
pub const DEFAULT_MAX_CONSOLE_ENTRIES: usize = 1_000;
pub const DEFAULT_MAX_CONSOLE_BYTES: usize = 1_048_576;
pub const DEFAULT_MAX_CONSOLE_ENTRY_BYTES: usize = 8_192;

/// How `console.*` output is kept.
#[derive(Clone)]
pub struct ConsoleOptions {
  pub max_entries: usize,
  pub max_bytes: usize,
  pub max_entry_bytes: usize,
  /// When set, `console.*` calls stream to this sink as they happen and
  /// [`Run::console`] stays empty. `None` (the default) keeps the
  /// buffered form every machine consumer reads.
  ///
  /// A streaming realm installs its console once and keeps it, so
  /// `ConsoleEntry::ts_ms` counts from when the realm was built rather
  /// than from the start of the run the entry belongs to: one clock for
  /// the realm's whole life, which is what a session's event stream
  /// wants anyway.
  pub sink: Option<Arc<dyn ConsoleSink>>,
  /// Skip console capture and per-run console retargeting altogether.
  /// `console.*` calls become no-ops (unless a specific run supplies
  /// [`RunOptions::console_sink`]) and [`Run::console`] is always empty.
  pub disabled: bool,
}

impl ConsoleOptions {
  /// Disable console capture and per-run console retargeting for maximum
  /// single-run throughput when log output is not needed.
  #[must_use]
  pub fn disabled() -> Self {
    Self {
      disabled: true,
      ..Self::default()
    }
  }
}

impl Default for ConsoleOptions {
  fn default() -> Self {
    Self {
      max_entries: DEFAULT_MAX_CONSOLE_ENTRIES,
      max_bytes: DEFAULT_MAX_CONSOLE_BYTES,
      max_entry_bytes: DEFAULT_MAX_CONSOLE_ENTRY_BYTES,
      sink: None,
      disabled: false,
    }
  }
}

impl std::fmt::Debug for ConsoleOptions {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ConsoleOptions")
      .field("max_entries", &self.max_entries)
      .field("max_bytes", &self.max_bytes)
      .field("max_entry_bytes", &self.max_entry_bytes)
      .field("sink", &self.sink.is_some())
      .field("disabled", &self.disabled)
      .finish()
  }
}

/// What `process` reports about itself.
///
/// `process.argv` follows Node's layout: `argv[0]` names the runtime (the
/// [`Builder::identity`] name unless `argv0` says otherwise) and the host
/// puts the script, when there is one, first in `argv`.
#[derive(Debug, Clone, Default)]
pub struct ProcessOptions {
  /// What `process.cwd()` answers. Defaults to the module root.
  pub cwd: Option<String>,
  /// `process.argv[1..]`.
  pub argv: Vec<String>,
  /// `process.argv[0]` and `process.argv0`, in place of the identity's
  /// name: the path of the binary, say, as Node reports its own.
  pub argv0: Option<String>,
  /// `process.execPath`: the program that `child_process.fork` starts another
  /// of.
  pub exec_path: Option<String>,
  /// `process.execArgv`: what goes before the script in a fork's arguments.
  pub exec_argv: Vec<String>,
  /// Whether `process.stdin` reads what this process does. Off, it is a stream
  /// that has ended.
  pub stdin: bool,
  /// Whether the script hears the signals this process is sent. See
  /// [`ferrijs_std::node::process::ProcessOptions::signals`].
  pub signals: bool,
  /// Where `process.stdout` and `process.stderr` write, byte for byte, rather
  /// than a line to the console. What the redactor keeps out of that is not
  /// kept out of this.
  pub output: Option<ferrijs_std::node::process::Output>,
  /// The channel to the program that forked this process; see
  /// [`Channel::from_env`](ferrijs_std::node::process::Channel::from_env).
  pub channel: Option<ferrijs_std::node::process::Channel>,
  /// Extra `process.env` entries merged on top of the realm's granted
  /// environment snapshot (useful for host-injected variables like a base URL
  /// without mutating the process environment).
  pub extra_env: Vec<(String, String)>,
}

/// Everything a [`Runtime`] is built from. Assembled by [`Builder`].
// Independent feature/global toggles built incrementally via `Builder`.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone)]
pub struct Config {
  pub limits: Limits,
  pub console: ConsoleOptions,
  pub realm: RealmOptions,
  pub modules: ModulePolicy,
  pub process: ProcessOptions,
  pub identity: ferrijs_std::identity::Identity,
  pub permissions: Arc<Container>,
  pub redactor: Option<Arc<dyn Redactor>>,
  pub pause_clock: Arc<dyn PauseClock>,
  /// Install `globalThis.fs`, the way a scripting host does. Node has no
  /// such global, so it is off unless asked for.
  pub fs_global: bool,
  /// Install the timer globals (`setTimeout` and the rest). On unless a
  /// host installs timers of its own through an extension.
  pub timers: bool,
  /// Install the Node-compatible `process` global. Turn off for minimal
  /// stateless realms that don't need `process.*`.
  pub install_process: bool,
  /// Install the CommonJS `require` global. Turn off for pure ESM or minimal
  /// script realms.
  pub install_require: bool,
  /// How many compiled scripts the realm keeps, so a repeated
  /// [`Runtime::eval_script`] is not re-parsed. Zero turns it off. See
  /// [`crate::script_cache`].
  pub script_cache: usize,
  /// Maximum queued and running host jobs, including callback dispatch.
  pub vm_capacity: usize,
  /// What `fetch` sends through. `None` installs no `fetch` at all; the
  /// default is the standalone [`crate::fetch::Client`].
  #[cfg(feature = "fetch")]
  pub fetch: Option<Arc<dyn crate::fetch::FetchBackend>>,
  /// What the realm's `Intl` starts from: its default locale and time
  /// zone. `None` installs no `Intl`, and leaves the engine's own
  /// `localeCompare` and `toLocaleString`, which know no locale.
  #[cfg(feature = "intl")]
  pub intl: Option<ferrijs_intl::IntlOptions>,
  /// Whether native Node-API `.node` addons (and `process.dlopen`) are enabled
  /// for this realm. Actual loading is still gated by the realm's `ffi` grant.
  #[cfg(feature = "napi")]
  pub napi: bool,
  /// Whether scripts have `WebAssembly`.
  #[cfg(feature = "webassembly")]
  pub webassembly: bool,
  pub extensions: Vec<Arc<dyn Extension>>,
  /// Hears an uncaught exception that no run was there to fail. See
  /// [`crate::uncaught`].
  pub on_uncaught: Option<crate::uncaught::UncaughtHook>,
  /// Whether a promise rejected with nobody listening is an uncaught exception.
  /// See [`Builder::fail_on_unhandled_rejection`].
  pub fail_on_unhandled_rejection: bool,
  /// What `process.exit(code)` calls. See [`Builder::on_exit`].
  pub on_exit: Option<ferrijs_std::node::process::ExitHook>,
  /// The workers a script may start. See [`Builder::workers`].
  pub workers: Option<crate::worker::Workers>,
  /// What makes the realm that of a worker.
  pub(crate) birth: Option<Arc<crate::worker::Birth>>,
}

impl std::fmt::Debug for Config {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Config")
      .field("limits", &self.limits)
      .field("console", &self.console)
      .field("realm", &self.realm)
      .field("modules", &self.modules)
      .field("process", &self.process)
      .field("identity", &self.identity)
      .field("permissions", &self.permissions)
      .field("fs_global", &self.fs_global)
      .field("timers", &self.timers)
      .field("script_cache", &self.script_cache)
      .field("vm_capacity", &self.vm_capacity)
      .field(
        "extensions",
        &self.extensions.iter().map(|e| e.name().to_string()).collect::<Vec<_>>(),
      )
      .finish_non_exhaustive()
  }
}

#[cfg(feature = "fetch")]
enum FetchChoice {
  Default,
  Custom(Arc<dyn crate::fetch::FetchBackend>),
  Disabled,
}

/// Builds a [`Runtime`]. Every setting has a default; the defaults
/// grant nothing.
pub struct Builder {
  config: Config,
  /// The policy the host chose, if it chose one. The default anchors at
  /// the working directory, and asking the OS for that costs a few
  /// microseconds a realm, so it is not asked for a host that names its
  /// own root.
  modules: Option<ModulePolicy>,
  /// Deferred so a host calling `.fetch(...)` or `.without_fetch()` never
  /// allocates the default `Client` and its cookie jar only to drop it.
  #[cfg(feature = "fetch")]
  fetch: FetchChoice,
  /// Optional pinned thread-per-core cluster on which to create and drive
  /// this realm.
  cluster: Option<VmCluster>,
}

impl Default for Builder {
  fn default() -> Self {
    Self {
      config: Config {
        limits: Limits::default(),
        console: ConsoleOptions::default(),
        realm: RealmOptions::default(),
        modules: ModulePolicy::new(std::path::PathBuf::new()),
        process: ProcessOptions::default(),
        identity: ferrijs_std::identity::Identity::default(),
        permissions: Arc::new(Container::new(Permissions::none())),
        redactor: None,
        pause_clock: Arc::new(NeverParked),
        fs_global: false,
        timers: true,
        install_process: true,
        install_require: true,
        script_cache: crate::script_cache::DEFAULT_SCRIPT_CACHE,
        vm_capacity: crate::vm::DEFAULT_VM_CAPACITY,
        #[cfg(feature = "fetch")]
        fetch: None,
        #[cfg(feature = "intl")]
        intl: Some(ferrijs_intl::IntlOptions::default()),
        #[cfg(feature = "napi")]
        napi: true,
        #[cfg(feature = "webassembly")]
        webassembly: true,
        extensions: Vec::new(),
        on_uncaught: None,
        fail_on_unhandled_rejection: false,
        on_exit: None,
        workers: None,
        birth: None,
      },
      modules: None,
      #[cfg(feature = "fetch")]
      fetch: FetchChoice::Default,
      cluster: None,
    }
  }
}

impl Builder {
  pub(crate) fn from_config(config: Config) -> Self {
    Self {
      modules: Some(config.modules.clone()),
      #[cfg(feature = "fetch")]
      fetch: match &config.fetch {
        Some(backend) => FetchChoice::Custom(Arc::clone(backend)),
        None => FetchChoice::Disabled,
      },
      cluster: None,
      config,
    }
  }

  /// Let the script start workers, with `Worker` of `node:worker_threads`. Without this
  /// one is refused.
  ///
  /// A worker is a realm built as this one is, on a thread of its own, with what this
  /// one may do at that moment and no more. It ends with this one.
  #[must_use]
  pub fn workers(mut self, workers: crate::worker::Workers) -> Self {
    self.config.workers = Some(workers);
    self
  }

  #[must_use]
  pub fn limits(mut self, limits: Limits) -> Self {
    self.config.limits = limits;
    self
  }

  #[must_use]
  pub fn console(mut self, console: ConsoleOptions) -> Self {
    self.config.console = console;
    self
  }

  /// Where [`Self::console`] sends what is printed, for one that is to stand before it.
  #[must_use]
  pub fn console_sink(&self) -> Option<Arc<dyn ConsoleSink>> {
    self.config.console.sink.clone()
  }

  #[must_use]
  pub fn realm(mut self, realm: RealmOptions) -> Self {
    self.config.realm = realm;
    self
  }

  #[must_use]
  pub fn modules(mut self, policy: ModulePolicy) -> Self {
    self.modules = Some(policy);
    self
  }

  #[must_use]
  pub fn process(mut self, process: ProcessOptions) -> Self {
    self.config.process = process;
    self
  }

  #[must_use]
  pub fn identity(mut self, identity: ferrijs_std::identity::Identity) -> Self {
    self.config.identity = identity;
    self
  }

  /// The realm's policy. Replaces any container set before.
  #[must_use]
  pub fn permissions(mut self, permissions: Permissions) -> Self {
    self.config.permissions = Arc::new(Container::new(permissions));
    self
  }

  /// The realm's policy with a hook and/or audit attached.
  #[must_use]
  pub fn permission_container(mut self, container: Container) -> Self {
    self.config.permissions = Arc::new(container);
    self
  }

  #[must_use]
  pub fn redactor(mut self, redactor: Arc<dyn Redactor>) -> Self {
    self.config.redactor = Some(redactor);
    self
  }

  #[must_use]
  pub fn pause_clock(mut self, clock: Arc<dyn PauseClock>) -> Self {
    self.config.pause_clock = clock;
    self
  }

  #[must_use]
  pub fn fs_global(mut self, on: bool) -> Self {
    self.config.fs_global = on;
    self
  }

  /// Whether the runtime installs the timer globals. A host that turns
  /// this off installs its own through an extension.
  #[must_use]
  pub fn timers(mut self, on: bool) -> Self {
    self.config.timers = on;
    self
  }

  /// Omit the Node-compatible `process` global (and `process.dlopen`) for
  /// faster realm startup and lower memory usage.
  #[must_use]
  pub fn without_process(mut self) -> Self {
    self.config.install_process = false;
    self
  }

  /// Omit the CommonJS `require` global for pure ESM or lightweight script
  /// realms.
  #[must_use]
  pub fn without_require(mut self) -> Self {
    self.config.install_require = false;
    self
  }

  /// Pin this realm to a shard thread of `cluster`, giving it a dedicated
  /// per-realm mimalloc heap (`MiRealmAllocator`) and zero cross-thread
  /// migration.
  #[must_use]
  pub fn on_cluster(mut self, cluster: VmCluster) -> Self {
    self.cluster = Some(cluster);
    self
  }

  /// Minimal-footprint realm preset for high-density stateless scripting:
  /// disables console capture, timers, `process`, `require`,
  /// `fetch`, `Intl`, and N-API. Individual features can still be re-enabled
  /// after calling `.minimal()`.
  #[must_use]
  pub fn minimal(mut self) -> Self {
    self.config.realm = RealmOptions::minimal();
    self.config.console = ConsoleOptions::disabled();
    self.config.timers = false;
    self.config.install_process = false;
    self.config.install_require = false;
    #[cfg(feature = "fetch")]
    {
      self.fetch = FetchChoice::Disabled;
    }
    #[cfg(feature = "intl")]
    {
      self.config.intl = None;
    }
    #[cfg(feature = "napi")]
    {
      self.config.napi = false;
    }
    #[cfg(feature = "webassembly")]
    {
      self.config.webassembly = false;
    }
    self
  }

  /// A realm for a script that is not trusted: it can compute, print and call what the
  /// host's extensions add, and nothing more.
  ///
  /// Nothing is granted, no module of the standard library and no file is served, and
  /// there is no `process`, `require`, `fetch`, `WebSocket`, `WebAssembly` or native addon. `eval` and
  /// its like are refused, what the language has is frozen, and clocks move in whole
  /// milliseconds. What a call after this one sets, holds.
  ///
  /// The [`Limits`] stay as they are. A host that knows its scripts sets tighter ones,
  /// with [`Limits::cpu`] among them. It is no boundary of a process, as
  /// `docs/SANDBOX.md` says.
  #[must_use]
  pub fn strict(mut self) -> Self {
    self.config.realm = RealmOptions::strict();
    self.config.permissions = Arc::new(Container::new(Permissions::none()));
    self.config.fs_global = false;
    self.config.install_process = false;
    self.config.install_require = false;
    self.config.workers = None;
    self.modules = Some(ModulePolicy::new(std::path::PathBuf::new()).no_builtins().no_files());
    #[cfg(feature = "fetch")]
    {
      self.fetch = FetchChoice::Disabled;
    }
    #[cfg(feature = "napi")]
    {
      self.config.napi = false;
    }
    #[cfg(feature = "webassembly")]
    {
      self.config.webassembly = false;
    }
    self
  }

  /// How many compiled scripts the realm keeps so a repeated
  /// [`Runtime::eval_script`] skips the parse. Zero turns it off, for a
  /// host that runs every script exactly once and would rather not hold
  /// the function objects.
  #[must_use]
  pub fn script_cache(mut self, entries: usize) -> Self {
    self.config.script_cache = entries;
    self
  }

  /// Limit queued plus active host jobs. Full realms reject submissions
  /// immediately, including reentrant callbacks, rather than deadlocking
  /// while waiting for work that needs the same realm. Defaults to 1024.
  #[must_use]
  pub fn vm_capacity(mut self, jobs: usize) -> Self {
    self.config.vm_capacity = jobs;
    self
  }

  /// What `fetch` sends through, replacing the default client. A host
  /// with its own HTTP stack installs it here; the realm's `net` grant
  /// applies to it unchanged.
  #[cfg(feature = "fetch")]
  #[must_use]
  pub fn fetch(mut self, backend: Arc<dyn crate::fetch::FetchBackend>) -> Self {
    self.fetch = FetchChoice::Custom(backend);
    self
  }

  /// No `fetch` global at all: for a realm that must have no network
  /// entry point whatever its grants say. A build without the `fetch`
  /// feature has none anyway.
  #[must_use]
  #[cfg_attr(not(feature = "fetch"), allow(unused_mut))] // Set only where there is one.
  pub fn without_fetch(mut self) -> Self {
    #[cfg(feature = "fetch")]
    {
      self.fetch = FetchChoice::Disabled;
    }
    self
  }

  /// The default locale and time zone the realm's `Intl` resolves to,
  /// in place of the host's own.
  #[cfg(feature = "intl")]
  #[must_use]
  pub fn intl(mut self, options: ferrijs_intl::IntlOptions) -> Self {
    self.config.intl = Some(options);
    self
  }

  /// No `Intl` global, and the engine's own locale-blind
  /// `localeCompare` and `toLocaleString`.
  #[cfg(feature = "intl")]
  #[must_use]
  pub fn without_intl(mut self) -> Self {
    self.config.intl = None;
    self
  }

  /// No `WebAssembly` in the realm.
  #[cfg(feature = "webassembly")]
  #[must_use]
  pub fn without_webassembly(mut self) -> Self {
    self.config.webassembly = false;
    self
  }

  /// Disable Node-API `.node` addon loading and omit `process.dlopen` /
  /// `process.versions.napi`, regardless of the realm's `ffi` grant.
  #[cfg(feature = "napi")]
  #[must_use]
  pub fn without_napi(mut self) -> Self {
    self.config.napi = false;
    self
  }

  #[must_use]
  pub fn extension(mut self, extension: impl Extension + 'static) -> Self {
    self.config.extensions.push(Arc::new(extension));
    self
  }

  #[must_use]
  pub fn extension_arc(mut self, extension: Arc<dyn Extension>) -> Self {
    self.config.extensions.push(extension);
    self
  }

  /// Hear an uncaught exception (a throwing timer or queued callback)
  /// that no run was there to fail. During a run the
  /// first one fails the run instead. Without a hook these are logged.
  pub fn on_uncaught(mut self, hook: impl Fn(ScriptError) + Send + Sync + 'static) -> Self {
    self.config.on_uncaught = Some(Arc::new(hook));
    self
  }

  /// The hook that [`Self::on_uncaught`] set, for one that is to stand before it.
  #[must_use]
  pub fn uncaught_hook(&self) -> Option<crate::uncaught::UncaughtHook> {
    self.config.on_uncaught.clone()
  }

  /// Take a promise that is rejected with nobody listening for an uncaught
  /// exception, as Node does. `process.on('unhandledRejection')` hears of it
  /// first in any case. Off unless asked for, since a script that was fine with a
  /// promise it forgot would fail its run.
  #[must_use]
  pub fn fail_on_unhandled_rejection(mut self, fail: bool) -> Self {
    self.config.fail_on_unhandled_rejection = fail;
    self
  }

  /// Let `process.exit(code)` reach the host: `hook` is called with the
  /// code (the argument, else `process.exitCode`, else 0), and the script
  /// then stops with an error no `try` catches, failing the run unless
  /// the hook never returns. A host that is the process the script was
  /// started as ends it there; one that is not records the code and
  /// reads the failed run as the script's exit.
  ///
  /// Without a hook `process.exit` throws an ordinary error saying it is
  /// not available, since an embedded realm must not end its host.
  #[must_use]
  pub fn on_exit(mut self, hook: impl Fn(i32) + Send + Sync + 'static) -> Self {
    self.config.on_exit = Some(Arc::new(hook));
    self
  }

  /// Build the realm: runtime, limits, loader, context, event loop, and
  /// the one-time install of the standard library and every extension.
  ///
  /// # Errors
  ///
  /// When the engine cannot be created, an extension's modules clash,
  /// or an install fails.
  pub async fn build(mut self) -> Result<Runtime, ScriptError> {
    self.config.modules = self.modules.unwrap_or_default();
    #[cfg(feature = "fetch")]
    {
      self.config.fetch = match self.fetch {
        FetchChoice::Default => Some(Arc::new(crate::fetch::Client::new())),
        FetchChoice::Custom(backend) => Some(backend),
        FetchChoice::Disabled => None,
      };
    }
    // Boxed so a host's future holds a pointer rather than the whole
    // install state machine: one allocation against a realm's worth of
    // work, and every caller's task stays small.
    Box::pin(Runtime::create(self.config, self.cluster)).await
  }
}

#[cfg(feature = "napi")]
fn process_dlopen<'js>(
  ctx: Ctx<'js>,
  module: rquickjs::Object<'js>,
  filename: String,
  flags: rquickjs::function::Opt<i32>,
) -> rquickjs::Result<()> {
  ferrijs_napi::dlopen(&ctx, &module, std::path::Path::new(&filename), flags.0.unwrap_or(0))
}

#[cfg(feature = "napi")]
fn install_process_dlopen(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  let process: rquickjs::Object<'_> = ctx.globals().get("process")?;
  let dlopen = rquickjs::Function::new(ctx.clone(), process_dlopen)?.with_name("dlopen")?;
  process.set("dlopen", dlopen)
}

/// `process.getBuiltinModule`, over the modules this realm serves.
fn install_builtin_lookup(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  let process: rquickjs::Object<'_> = ctx.globals().get("process")?;
  let lookup = rquickjs::Function::new(ctx.clone(), builtin_module)?.with_name("getBuiltinModule")?;
  process.set("getBuiltinModule", lookup)
}

fn builtin_module(ctx: Ctx<'_>, id: String) -> rquickjs::Result<Value<'_>> {
  Ok(
    crate::modules::require::builtin(&ctx, &id)?
      .map_or_else(|| Value::new_undefined(ctx), rquickjs::Object::into_value),
  )
}

/// The realm's event-loop handle, stashed as context userdata so a
/// binding that needs to dispatch back into the VM from another task
/// can find it.
struct VmHandleUd(VmHandle);

// SAFETY: holds only an owned channel handle (`'static`; no borrowed
// JS values), so re-stating the unused `'js` lifetime is sound.
#[allow(unsafe_code)]
unsafe impl rquickjs::JsLifetime<'_> for VmHandleUd {
  type Changed<'to> = VmHandleUd;
}

/// The realm's event-loop handle, from inside a binding.
#[must_use]
pub fn vm_handle(ctx: &Ctx<'_>) -> Option<VmHandle> {
  ctx.userdata::<VmHandleUd>().map(|ud| ud.0.clone())
}

/// The realm's module registry, from inside a binding.
struct RegistryUd(Arc<ModuleRegistry>);

// SAFETY: owned `Arc` only.
#[allow(unsafe_code)]
unsafe impl rquickjs::JsLifetime<'_> for RegistryUd {
  type Changed<'to> = RegistryUd;
}

/// The realm's module registry, from inside a binding.
#[must_use]
pub fn registry(ctx: &Ctx<'_>) -> Option<Arc<ModuleRegistry>> {
  ctx.userdata::<RegistryUd>().map(|ud| Arc::clone(&ud.0))
}

/// How a run came to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
  /// By itself, with a value or an error.
  Finished,
  /// It was asked to stop, and did within its [grace](RunOptions::grace). The realm
  /// goes on.
  Stopped,
  /// It had to be stopped, wherever it was. The realm is poisoned.
  Halted,
}

/// Outcome of one [`Runtime::run`]: the value or failure, what the run
/// logged, how long it took, and whether the realm must be discarded.
#[derive(Debug)]
pub struct Run<T> {
  pub result: Result<T, ScriptError>,
  pub duration_ms: u64,
  pub console: Vec<ConsoleEntry>,
  /// The interpreter was force-halted mid-run (timeout) or hit an
  /// allocation fault: the heap cannot be trusted, so the host must not
  /// run anything else on this realm. A plain JS `throw` is NOT
  /// poisoning.
  pub poisoned: bool,
  pub ended: Ended,
}

impl<T> Run<T> {
  #[must_use]
  pub fn is_ok(&self) -> bool {
    self.result.is_ok()
  }

  /// The failure, if any.
  #[must_use]
  pub fn err(&self) -> Option<&ScriptError> {
    self.result.as_ref().err()
  }

  pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Run<U> {
    Run {
      result: self.result.map(f),
      duration_ms: self.duration_ms,
      console: self.console,
      poisoned: self.poisoned,
      ended: self.ended,
    }
  }
}

impl Run<serde_json::Value> {
  /// The run as the wire-shaped [`crate::result::ScriptResult`].
  #[must_use]
  pub fn into_result(self) -> crate::result::ScriptResult {
    match self.result {
      Ok(value) => crate::result::ScriptResult::ok(value, self.duration_ms, self.console),
      Err(error) => crate::result::ScriptResult::err(error, self.duration_ms, self.console),
    }
  }
}

/// A body handed to [`Runtime::run`]: runs on the VM loop with the
/// context in scope, and answers the run's value.
///
/// The future it returns is `!Send` (it holds JS values); the runtime
/// drives it only on the VM loop, under the engine lock.
pub type RunBody<T> =
  Box<dyn for<'js> FnOnce(Ctx<'js>) -> Pin<Box<dyn Future<Output = Result<T, ScriptError>> + 'js>> + Send>;

/// One sandboxed realm.
pub struct Runtime {
  /// Owned directly for ambient-Tokio realms; `None` for `VmCluster`-pinned
  /// realms where the shard thread exclusively owns and drops `AsyncRuntime`
  /// (and its per-realm `MiRealmAllocator`) on its pinned OS thread.
  engine: Option<AsyncRuntime>,
  /// Submission handle to the realm's single VM event loop (see
  /// [`crate::vm`]): one persistent `async_with` owns the runtime's
  /// scheduler for the realm's whole life; every run and every
  /// cross-task dispatch runs as a job `ctx.spawn`ed by that loop.
  /// Nothing else may create an `async_with` against this runtime -- a
  /// transient one steals the scheduler's single wake-queue slot and
  /// dies with it, silently losing every later external wake.
  vm: VmHandle,
  /// Dropping this with the runtime ends the VM event loop, which
  /// releases the engine on the loop's own task.
  _vm_shutdown: VmShutdown,
  config: Config,
  registry: Arc<ModuleRegistry>,
  applied: AppliedLimits,
  /// What the realm holds beside the engine's own memory, under the same limit.
  weight: Arc<Weight>,
  timeout: Arc<TimeoutState>,
  poisoned: AtomicBool,
  /// Streaming-only capture installed when the realm was built (`None` when
  /// buffered, so `console_slot` holds the sole reference between runs and
  /// single-flight runs reuse it in place without allocating a new `Arc`).
  streaming_console: Option<Arc<ConsoleCapture>>,
  /// The realm's one `console`, built once. A run points it at its own
  /// capture rather than rebuilding two dozen native closures.
  console_slot: Arc<ConsoleSlot>,
  /// Reusable `Parked` signal for single-flight runs (avoids `Arc::new` per
  /// `Runtime::run`). Overlapping runs allocate their own.
  parked_slot: Arc<crate::vm::Parked>,
  parked_busy: AtomicBool,
  /// Where the realm's uncaught exceptions find the run in progress.
  uncaught: Arc<crate::uncaught::Watch>,
}

struct ParkedLease<'a> {
  parked: Arc<crate::vm::Parked>,
  busy: Option<&'a AtomicBool>,
}

impl Drop for ParkedLease<'_> {
  fn drop(&mut self) {
    if let Some(busy) = self.busy
      && Arc::strong_count(&self.parked) == 2
    {
      busy.store(false, Ordering::Release);
    }
  }
}

/// What the loop answers with, around what the body does.
type Outcome<T> = Result<Result<T, ScriptError>, ScriptError>;

/// How a run is asked to stop.
struct Asking {
  timeout: Option<Duration>,
  grace: Duration,
  cancel: Option<Cancel>,
}

struct RunGuard<'a> {
  runtime: &'a Runtime,
  /// The run's budget, when it has one.
  token: Option<crate::limits::ArmToken>,
  cpu: Option<crate::limits::CpuToken>,
  /// It has none, and nothing is to halt it.
  unbounded: Option<crate::limits::Begun>,
  /// Restores the realm's previous console capture when a per-run
  /// `RunOptions::console_sink` override ends.
  console_override: Option<crate::console_fmt::ConsoleOverrideGuard>,
  /// Until the run settles. A guard dropped while this is set belongs to
  /// a run whose future was dropped mid-flight.
  pending: bool,
}

impl RunGuard<'_> {
  fn settle(&mut self) {
    self.pending = false;
    if let Some(token) = self.token.take() {
      self.runtime.timeout.disarm(token);
    }
    if let Some(token) = self.cpu.take() {
      self.runtime.timeout.disarm_cpu(token);
    }
    if let Some(begun) = self.unbounded.take() {
      self.runtime.timeout.end_unbounded(begun);
    }
    self.console_override.take();
  }
}

impl Drop for RunGuard<'_> {
  fn drop(&mut self) {
    if self.pending {
      // A dropped Rust future does not revoke JS continuations already
      // scheduled by the body. They must never resume an abandoned run.
      self.runtime.poisoned.store(true, Ordering::Relaxed);
      self.runtime.timeout.cancel();
      self.settle();
    }
  }
}

/// A run that is handed to a task when it is dropped before its end.
struct ToEnd<F: Future<Output: Send> + Send + 'static> {
  run: Option<Pin<Box<F>>>,
  has_begun: bool,
}

impl<F: Future<Output: Send> + Send + 'static> Future for ToEnd<F> {
  type Output = F::Output;

  fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<F::Output> {
    self.has_begun = true;
    // As a fused future is once it has answered.
    let Some(run) = self.run.as_mut() else {
      return std::task::Poll::Pending;
    };
    let done = std::task::ready!(run.as_mut().poll(cx));
    self.run = None;
    std::task::Poll::Ready(done)
  }
}

impl<F: Future<Output: Send> + Send + 'static> Drop for ToEnd<F> {
  fn drop(&mut self) {
    if self.has_begun
      && let Some(run) = self.run.take()
      && let Ok(tokio) = tokio::runtime::Handle::try_current()
    {
      tokio.spawn(run);
    }
  }
}

impl std::fmt::Debug for Runtime {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Runtime")
      .field("config", &self.config)
      .field("poisoned", &self.poisoned())
      .finish_non_exhaustive()
  }
}

impl Runtime {
  #[must_use]
  pub fn builder() -> Builder {
    Builder::default()
  }

  async fn create(config: Config, cluster: Option<VmCluster>) -> Result<Self, ScriptError> {
    if config.vm_capacity == 0 {
      return Err(ScriptError::internal("VM capacity must be positive"));
    }

    // One interrupt handler for the realm's lifetime, reading the shared
    // deadline cell. Installing per run and never disarming would let a
    // stale deadline force-halt a callback entering the interpreter
    // between runs.
    let timeout = Arc::new(TimeoutState::new(
      Arc::clone(&config.pause_clock),
      config.limits.timeout,
    ));

    // The module table: the standard library plus every extension's
    // modules, gathered BEFORE the loader is set, because `QuickJS`
    // resolves a module graph eagerly at declare time.
    // The module table: the standard library, minus whatever the policy
    // withholds. A module that is not served is absent -- `require` and
    // `import` fail to resolve it -- rather than present and refusing,
    // which is the difference between a capability and a check.
    let mut resolvers: Vec<BoxResolver> = Vec::new();
    let mut loaders: Vec<BoxLoader> = Vec::new();
    let mut require_hooks: Vec<Arc<dyn RequireHook>> = Vec::new();
    let mut config = config;
    config.extensions = crate::extension::ordered(&config.extensions).map_err(ScriptError::internal)?;
    let registry = if config.extensions.is_empty() && matches!(config.modules.builtins, ferrijs_permissions::Allow::All)
    {
      Arc::clone(ModuleRegistry::std_arc())
    } else {
      let mut registry = ModuleRegistry::with_std();
      // What the bundler writes a call of is no capability, and a script's own code is not
      // there without it.
      registry.retain(|name| name == ferrijs_std::lowered::SPECIFIER || config.modules.serves_builtin(name));
      for extension in &config.extensions {
        extension
          .modules(&mut registry)
          .map_err(|e| ScriptError::internal(format!("extension `{}`: {e}", extension.name())))?;
        for (resolver, loader) in extension.loaders() {
          resolvers.push(resolver);
          loaders.push(loader);
        }
        if let Some(hook) = extension.require_hook() {
          require_hooks.push(hook);
        }
      }
      Arc::new(registry)
    };
    let (native_resolver, native_loader) = registry.loader();
    let file_loader = {
      let loader = FileLoader::new(&config.modules);
      #[cfg(feature = "napi")]
      let loader = loader.with_napi(config.napi);
      loader
    };
    let file_resolver = FileResolver::new(config.modules.clone());
    let memory_limit = config.limits.memory;
    let stack_limit = config.limits.stack;
    let gc_threshold = config.limits.gc_threshold;
    let vm_capacity = config.vm_capacity;

    let (engine, vm, vm_shutdown) = if let Some(cluster) = cluster {
      let (init_tx, init_rx) = tokio::sync::oneshot::channel::<Result<(VmHandle, VmShutdown), ScriptError>>();
      let shard_timeout = Arc::clone(&timeout);
      let loop_timeout = Arc::clone(&timeout);
      cluster.submit_realm(move |shard_guard| async move {
        let _guard = shard_guard;
        // SAFETY: `runtime`, `ctx`, and `drive_vm_loop` live and drop
        // exclusively on this pinned `VmCluster` shard OS thread, upholding
        // `MiRealmAllocator`'s single-thread affinity contract.
        #[allow(unsafe_code)]
        let alloc = unsafe { crate::alloc::MiRealmAllocator::new_pinned() };
        let runtime = match AsyncRuntime::new_with_alloc(alloc) {
          Ok(rt) => rt,
          Err(e) => {
            let _ = init_tx.send(Err(ScriptError::internal(format!("rquickjs runtime init: {e}"))));
            return;
          },
        };
        runtime.set_memory_limit(memory_limit).await;
        runtime.set_max_stack_size(stack_limit).await;
        runtime.set_gc_threshold(gc_threshold).await;
        runtime
          .set_interrupt_handler(Some(Box::new(move || shard_timeout.halts())))
          .await;
        runtime
          .set_loader(
            (native_resolver, StagedResolver, ResolverChain(resolvers), file_resolver),
            (native_loader, StagedLoader, LoaderChain(loaders), file_loader),
          )
          .await;
        let ctx = match AsyncContext::custom::<(
          intrinsic::Date,
          intrinsic::Eval,
          intrinsic::RegExp,
          intrinsic::Json,
          intrinsic::Proxy,
          intrinsic::MapSet,
          intrinsic::TypedArrays,
          intrinsic::Promise,
          intrinsic::WeakRef,
        )>(&runtime)
        .await
        {
          Ok(c) => c,
          Err(e) => {
            let _ = init_tx.send(Err(ScriptError::internal(format!("rquickjs context init: {e}"))));
            return;
          },
        };
        let (handle, shutdown, rx, shutdown_rx) = vm_channel_pair(vm_capacity);
        let ended = handle.ended();
        let turns = Arc::clone(&loop_timeout);
        if init_tx.send(Ok((handle, shutdown))).is_err() {
          drop(ctx);
          drop(runtime);
          return;
        }
        drive_vm_loop(ctx, rx, shutdown_rx, turns, ended).await;
        // Explicitly drop `runtime` here on the shard thread after `ctx` has
        // been dropped inside `drive_vm_loop`, so `JS_FreeRuntime` and
        // `mi_heap_delete` execute on the owning OS thread.
        drop(runtime);
      })?;
      let (vm, vm_shutdown) = init_rx
        .await
        .map_err(|_| ScriptError::internal("VmCluster shard dropped before initializing realm"))??;
      (None, vm, vm_shutdown)
    } else {
      let runtime = AsyncRuntime::new_with_alloc(crate::alloc::MiAllocator)
        .map_err(|e| ScriptError::internal(format!("rquickjs runtime init: {e}")))?;

      runtime.set_memory_limit(memory_limit).await;
      runtime.set_max_stack_size(stack_limit).await;
      runtime.set_gc_threshold(gc_threshold).await;

      {
        let state = Arc::clone(&timeout);
        runtime
          .set_interrupt_handler(Some(Box::new(move || state.halts())))
          .await;
      }

      runtime
        .set_loader(
          (native_resolver, StagedResolver, ResolverChain(resolvers), file_resolver),
          (native_loader, StagedLoader, LoaderChain(loaders), file_loader),
        )
        .await;

      // `JS_NewContext` less `atob`, `btoa` and `performance`: the standard
      // library installs its own of all three, so the engine's were built
      // only to be overwritten and then collected with the realm.
      let ctx = AsyncContext::custom::<(
        intrinsic::Date,
        intrinsic::Eval,
        intrinsic::RegExp,
        intrinsic::Json,
        intrinsic::Proxy,
        intrinsic::MapSet,
        intrinsic::TypedArrays,
        intrinsic::Promise,
        intrinsic::WeakRef,
      )>(&runtime)
      .await
      .map_err(|e| ScriptError::internal(format!("rquickjs context init: {e}")))?;

      #[cfg(feature = "napi")]
      let may_load_addons =
        config.napi && !matches!(config.permissions.permissions().ffi, ferrijs_permissions::Allow::None);
      #[cfg(not(feature = "napi"))]
      let may_load_addons = false;
      let (vm, vm_shutdown) = spawn_vm_loop_with_capacity(&ctx, vm_capacity, may_load_addons, Arc::clone(&timeout));
      (Some(runtime), vm, vm_shutdown)
    };

    let base_console = Arc::new(Self::console_capture(&config, Instant::now()));
    let streaming_console = config.console.sink.is_some().then(|| Arc::clone(&base_console));
    let install_console_capture =
      (!config.extensions.is_empty() && !config.console.disabled).then(|| Arc::clone(&base_console));
    let console_slot = Arc::new(ConsoleSlot::with_enabled(base_console, !config.console.disabled));
    let install_slot = Arc::clone(&console_slot);
    let install_registry = Arc::clone(&registry);
    let ud_vm = vm.clone();
    let permissions = Arc::clone(&config.permissions);
    let identity = config.identity.clone();
    #[cfg(feature = "napi")]
    let napi_enabled = config.napi;
    let birth = config.birth.clone();
    let mut env = match &birth {
      Some(birth) => birth.env.clone(),
      None => permissions.permissions().env_snapshot(),
    };
    for (k, v) in &config.process.extra_env {
      if let Some(entry) = env.iter_mut().find(|(ek, _)| ek == k) {
        entry.1.clone_from(v);
      } else {
        env.push((k.clone(), v.clone()));
      }
    }
    let process = ferrijs_std::node::process::ProcessOptions {
      env,
      cwd: config
        .process
        .cwd
        .clone()
        .unwrap_or_else(|| config.modules.root.to_string_lossy().into_owned()),
      argv: config.process.argv.clone(),
      argv0: config.process.argv0.clone(),
      exec_path: config.process.exec_path.clone(),
      exec_argv: config.process.exec_argv.clone(),
      stdin: config.process.stdin,
      input: birth.as_ref().and_then(|birth| birth.input.clone()),
      signals: config.process.signals,
      output: config.process.output.clone(),
      channel: config.process.channel.clone(),
      exit: config.on_exit.clone(),
      napi_version: {
        #[cfg(feature = "napi")]
        {
          napi_enabled.then_some("10")
        }
        #[cfg(not(feature = "napi"))]
        {
          None
        }
      },
    };
    #[cfg(feature = "node")]
    let fs_global = config.fs_global;
    let timers = config.timers;
    let install_process = config.install_process;
    let install_require = config.install_require;
    let require_policy = config.modules.clone();
    let script_cache = config.script_cache;
    #[cfg(feature = "fetch")]
    let fetch_backend = config.fetch.clone();
    #[cfg(feature = "intl")]
    let intl = config.intl.clone();
    #[cfg(feature = "webassembly")]
    let webassembly = config.webassembly;
    let realm = config.realm.clone();
    let extensions = config.extensions.clone();
    let uncaught = Arc::new(crate::uncaught::Watch::new(Arc::clone(&timeout)));
    let install_uncaught = Arc::clone(&uncaught);
    let on_uncaught = config.on_uncaught.clone();
    let uncaught_redactor = config.redactor.clone();
    let fail_on_unhandled_rejection = config.fail_on_unhandled_rejection;

    let weight = Weight::new(memory_limit);
    let install_weight = Arc::clone(&weight);
    let threads = config.workers.clone().map(|workers| {
      let mut config = config.clone();
      config.birth = None;
      Arc::new(crate::worker::Starter {
        config,
        workers,
        console: Arc::clone(&console_slot),
      })
    });
    let halts = Arc::clone(&timeout);
    let blocks = ferrijs_std::utils::loose::Blocks(crate::alloc::free_block);

    let installed: Result<Result<(), ScriptError>, ScriptError> = vm_with!(vm => |ctx| {
      ferrijs_std::utils::userdata::keep(&ctx, VmHandleUd(ud_vm));
      install_weight.install(&ctx);
      ferrijs_std::utils::userdata::keep(&ctx, blocks);
      ferrijs_std::utils::userdata::keep(&ctx, ferrijs_std::web::shared::Halts(Arc::new(move || halts.halts())));
      ferrijs_std::utils::userdata::keep(&ctx, RegistryUd(Arc::clone(&install_registry)));
      #[allow(unsafe_code)]
      {
        let raw_ctx = ctx.as_raw().as_ptr();
        let atom = unsafe { rquickjs::qjs::JS_NewAtomLen(raw_ctx, c"args".as_ptr(), 4) };
        if atom != rquickjs::qjs::JS_ATOM_NULL {
          let rt = unsafe { rquickjs::qjs::JS_GetRuntime(raw_ctx) };
          ferrijs_std::utils::userdata::keep(&ctx, ArgsAtomUd { rt, atom });
        }
      }
      let language = realm.only_globals.is_some().then(|| crate::realm::own_names(&ctx)).transpose();
      crate::host::prepare(&ctx);
      ferrijs_std::permissions::install(&ctx, permissions);
      if let Some(seed) = birth.and_then(|birth| birth.seed()) {
        seed.install(&ctx);
      }
      if let Some(threads) = threads {
        ferrijs_std::node::worker_threads::allow(&ctx, threads);
      }
      ferrijs_std::identity::set(&ctx, identity);
      crate::script_cache::install(&ctx, script_cache);
      crate::uncaught::install(&ctx, install_uncaught, on_uncaught, uncaught_redactor);
      ferrijs_std::uncaught::rejections::track(&ctx, fail_on_unhandled_rejection);

      let fail =
        |what: &str, e: rquickjs::Error| ScriptError::internal(format!("failed to install {what}: {}", thrown(&ctx, e)));
      if realm.lazy_globals {
        ferrijs_std::init_lazy(&ctx)
      } else {
        ferrijs_std::init(&ctx)
      }
      .map_err(|e| fail("the standard library", e))?;
      if timers {
        crate::timers::install(&ctx).map_err(|e| fail("timers", e))?;
      }
      if install_process {
        let finish = move |ctx: &Ctx<'_>| {
          #[cfg(feature = "napi")]
          if napi_enabled {
            install_process_dlopen(ctx)?;
          }
          install_builtin_lookup(ctx)
        };
        if realm.lazy_globals {
          ferrijs_std::node::process::install_lazy(&ctx, process, finish)
        } else {
          ferrijs_std::node::process::install(&ctx, &process).and_then(|()| finish(&ctx))
        }
        .map_err(|e| fail("process", e))?;
      }
      #[cfg(feature = "node")]
      if fs_global {
        ferrijs_std::fs::init(&ctx).map_err(|e| fail("fs", e))?;
      }
      if install_require {
        crate::modules::require::install_with_policy(
          &ctx,
          install_registry,
          require_hooks,
          &require_policy,
          #[cfg(feature = "napi")]
          napi_enabled,
        )
        .map_err(|e| fail("require", e))?;
      }
      #[cfg(feature = "fetch")]
      if let Some(backend) = fetch_backend {
        if realm.lazy_globals {
          crate::fetch::install_lazy(&ctx, backend)
        } else {
          crate::fetch::install(&ctx, backend)
        }
        .map_err(|e| fail("fetch", e))?;
      }
      #[cfg(feature = "intl")]
      if let Some(options) = &intl {
        ferrijs_intl::install(&ctx, options).map_err(|e| fail("Intl", e))?;
      }
      #[cfg(feature = "webassembly")]
      if webassembly {
        let install = |ctx: &Ctx<'_>| {
          // SAFETY: a live context, which gets its globals here for the first time.
          #[allow(unsafe_code)]
          let failed = unsafe { rquickjs::qjs::JS_AddIntrinsicWebAssembly(ctx.as_raw().as_ptr()) } != 0;
          if failed { Err(rquickjs::Error::Exception) } else { Ok(()) }
        };
        ferrijs_std::lazy::define_platform(&ctx, &["WebAssembly"], install).map_err(|e| fail("WebAssembly", e))?;
      }
      // A console from the start, so an extension's top-level
      // `console.log` has somewhere to go; each run retargets it at its
      // own capture. When lazy globals are enabled, defer building its ~22
      // native closures until the first read of `console`.
      if realm.lazy_globals {
        ferrijs_std::lazy::define_platform(&ctx, &["console"], move |ctx| {
          install_console_slot(ctx, &install_slot)
        })
      } else {
        install_console_slot(&ctx, &install_slot).and_then(|()| ferrijs_std::lazy::hide(&ctx, &["console"]))
      }
      .map_err(|e| fail("console", e))?;

      for extension in &extensions {
        let mut globals = crate::extension::Globals::default();
        extension.globals(&mut globals);
        globals.install(&ctx).map_err(|e| fail(&format!("the globals of `{}`", extension.name()), e))?;
        extension
          .install_async(ctx.clone())
          .await
          .map_err(|e| {
            ScriptError::internal(format!(
              "extension `{}` failed to install: {}",
              extension.name(),
              thrown(&ctx, e)
            ))
          })?;
      }
      // What an extension logged at its top level, when no sink is
      // taking it live: forwarded to tracing rather than left in a
      // buffer nothing drains.
      if let Some(capture) = install_console_capture {
        for entry in capture.drain() {
          tracing::info!(target: "ferrijs::extensions", "{}", entry.message);
        }
      }

      // An eager realm is eager for an extension's lazy groups too, so
      // the option means one thing: everything installed before any
      // script runs.
      if !realm.lazy_globals {
        ferrijs_std::lazy::ensure_all(&ctx).map_err(|e| fail("the lazy globals", e))?;
      }
      if let (Some(language), Some(only)) = (language.map_err(|e| fail("the globals", e))?, &realm.only_globals) {
        crate::realm::keep_only(&ctx, &language, only).map_err(|e| fail("the globals", e))?;
      }
      crate::realm::lockdown(&ctx, &realm).map_err(|e| fail("the realm lockdown", e))?;
      Ok(())
    })
    .await;
    installed??;

    let applied = AppliedLimits::new(&config.limits);
    Ok(Self {
      engine,
      vm,
      _vm_shutdown: vm_shutdown,
      config,
      registry,
      applied,
      weight,
      timeout,
      poisoned: AtomicBool::new(false),
      streaming_console,
      console_slot,
      parked_slot: Arc::new(crate::vm::Parked::default()),
      parked_busy: AtomicBool::new(false),
      uncaught,
    })
  }

  fn console_capture(config: &Config, started: Instant) -> ConsoleCapture {
    let capture = ConsoleCapture::starting_at(
      config.console.max_entries,
      config.console.max_bytes,
      config.console.max_entry_bytes,
      started,
    );
    let capture = match &config.redactor {
      Some(redactor) => capture.with_redactor(Arc::clone(redactor)),
      None => capture,
    };
    match &config.console.sink {
      Some(sink) => capture.with_sink(Arc::clone(sink)),
      None => capture,
    }
  }

  /// End the realm, and wait until it has let go of all that it held.
  pub async fn close(self) {
    let vm = self.vm.clone();
    drop(self);
    let _ = tokio::time::timeout(crate::worker::PARTING, vm.closed()).await;
  }

  /// The realm's event-loop handle. Cloneable; a host keeps one to
  /// dispatch into the VM from its own tasks.
  #[must_use]
  pub fn handle(&self) -> VmHandle {
    self.vm.clone()
  }

  #[must_use]
  pub fn config(&self) -> &Config {
    &self.config
  }

  #[must_use]
  pub fn registry(&self) -> &Arc<ModuleRegistry> {
    &self.registry
  }

  #[must_use]
  pub fn permissions(&self) -> &Arc<Container> {
    &self.config.permissions
  }

  /// Whether a run left the heap untrustworthy. Once set it stays set;
  /// the host discards the realm.
  #[must_use]
  pub fn poisoned(&self) -> bool {
    // A callback was halted outside any run, or the loop ended under one.
    self.poisoned.load(Ordering::Relaxed) || self.timeout.timed_out.load(Ordering::Relaxed) || self.vm.is_closed()
  }

  /// A cloneable handle to the run deadline, for a host that re-arms it
  /// from somewhere the runtime itself cannot be held.
  #[must_use]
  pub fn deadline(&self) -> Deadline {
    Deadline(Arc::clone(&self.timeout))
  }

  /// Run `f` on the VM loop with the context in scope, outside any run
  /// bracket: no deadline, no console capture, no poison detection.
  /// For installs and lookups, not for user code.
  ///
  /// # Errors
  ///
  /// Only when the loop is gone (the realm was dropped).
  pub async fn with<R, F>(&self, f: F) -> Result<R, ScriptError>
  where
    R: Send + 'static,
    F: for<'js> FnOnce(Ctx<'js>) -> Pin<Box<dyn Future<Output = R> + Send + 'js>> + Send + 'static,
  {
    self.vm.with(f).await
  }

  /// Synchronous fast path for [`Self::with`]: runs `f` inline on the VM loop
  /// without allocating an inner `Pin<Box<dyn Future>>`.
  ///
  /// # Errors
  ///
  /// Only when the loop is gone (the realm was dropped) or at job capacity.
  pub async fn with_sync<R, F>(&self, f: F) -> Result<R, ScriptError>
  where
    R: Send + 'static,
    F: for<'js> FnOnce(&Ctx<'js>) -> R + Send + 'static,
  {
    self.vm.with_sync(f).await
  }

  /// Push resource limits to the engine, skipping any setter whose
  /// value is unchanged since the last run.
  async fn apply_limits(&self, memory: usize, stack: usize, gc: usize) {
    // Loads first: a run almost always asks for what the last one did,
    // and a load is cheaper than the swap that records a change.
    let mem_changed = self.applied.memory.load(Ordering::Relaxed) != memory;
    let stack_changed = self.applied.stack.load(Ordering::Relaxed) != stack;
    let gc_changed = self.applied.gc.load(Ordering::Relaxed) != gc;
    if !mem_changed && !stack_changed && !gc_changed {
      return;
    }
    if mem_changed {
      self.applied.memory.store(memory, Ordering::Relaxed);
    }
    if stack_changed {
      self.applied.stack.store(stack, Ordering::Relaxed);
    }
    if gc_changed {
      self.applied.gc.store(gc, Ordering::Relaxed);
    }
    if let Some(engine) = &self.engine {
      if mem_changed {
        engine.set_memory_limit(self.weight.set_limit(memory)).await;
      }
      if stack_changed {
        engine.set_max_stack_size(stack).await;
      }
      if gc_changed {
        engine.set_gc_threshold(gc).await;
      }
    } else {
      let memory = if mem_changed {
        self.weight.set_limit(memory)
      } else {
        memory
      };
      let _ = self
        .vm
        .with_sync(move |ctx| {
          // SAFETY: `ctx` is live under the VM loop's lock; `JS_GetRuntime`
          // returns its owning `JSRuntime` and the three setters mutate
          // plain scalar fields on it.
          #[allow(unsafe_code)]
          unsafe {
            let rt = rquickjs::qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
            if mem_changed {
              rquickjs::qjs::JS_SetMemoryLimit(rt, memory as _);
            }
            if stack_changed {
              rquickjs::qjs::JS_SetMaxStackSize(rt, stack as _);
            }
            if gc_changed {
              rquickjs::qjs::JS_SetGCThreshold(rt, gc as _);
            }
          }
        })
        .await;
    }
  }

  async fn apply_run_options(&self, options: &RunOptions) -> Option<Duration> {
    let limits = &self.config.limits;
    self
      .apply_limits(
        options.memory.unwrap_or(limits.memory),
        options.stack.unwrap_or(limits.stack),
        options.gc_threshold.unwrap_or(limits.gc_threshold),
      )
      .await;
    options.timeout.or(limits.timeout)
  }

  /// Run `body` under the run bracket: limits applied, the deadline
  /// armed, a fresh `console` capture installed, the backstop watching,
  /// and the outcome classified (a force-halt or an allocation fault
  /// poisons the realm; a throw does not).
  ///
  /// The body sees the context with `console` already refreshed. Its
  /// value and failure are redacted before they are handed back.
  pub async fn run<T: Send + 'static>(&self, options: RunOptions, body: RunBody<T>) -> Run<T> {
    let started = Instant::now();
    if self.poisoned() {
      return Run {
        result: Err(poisoned_error()),
        duration_ms: 0,
        console: Vec::new(),
        poisoned: true,
        ended: Ended::Finished,
      };
    }
    let reservation = match self.vm.reserve() {
      Ok(reservation) => reservation,
      Err(error) => {
        return Run {
          result: Err(error),
          duration_ms: elapsed_ms(started),
          console: Vec::new(),
          poisoned: false,
          ended: Ended::Finished,
        };
      },
    };
    let timeout = self.apply_run_options(&options).await;
    let cpu = options.cpu.or(self.config.limits.cpu);
    // Per-run sink override takes precedence, restoring the previous console
    // capture on `RunGuard` drop. When console capture is disabled and no
    // per-run sink is provided, skip locking or retargeting `console_slot`
    // altogether.
    let (console, console_override) = if let Some(sink) = options.console_sink {
      let mut cap = ConsoleCapture::starting_at(
        self.config.console.max_entries,
        self.config.console.max_bytes,
        self.config.console.max_entry_bytes,
        started,
      );
      if let Some(redactor) = &self.config.redactor {
        cap = cap.with_redactor(Arc::clone(redactor));
      }
      let cap = Arc::new(cap.with_sink(sink));
      let override_guard = self.console_slot.override_for_run(Arc::clone(&cap));
      (Some(cap), Some(override_guard))
    } else if self.config.console.disabled {
      (None, None)
    } else if let Some(base) = &self.streaming_console {
      (Some(Arc::clone(base)), None)
    } else {
      let cap = self
        .console_slot
        .acquire_for_run(started, || Self::console_capture(&self.config, started));
      (Some(cap), None)
    };
    // A budget no `Instant` can hold is no budget, rather than a panic.
    let grace = match (options.grace, &options.cancel) {
      (Some(grace), _) => Some(grace),
      (None, Some(_)) => Some(self.config.limits.backstop_grace),
      (None, None) => None,
    };
    let deadline = timeout.and_then(|limit| started.checked_add(limit.saturating_add(grace.unwrap_or_default())));
    let mut guard = RunGuard {
      runtime: self,
      token: deadline.map(|deadline| self.timeout.arm(deadline)),
      cpu: cpu.map(|limit| self.timeout.arm_cpu(limit)),
      unbounded: deadline.is_none().then(|| self.timeout.begin_unbounded()),
      console_override,
      pending: true,
    };

    let parked_lease = if self
      .parked_busy
      .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
      .is_ok()
    {
      self.parked_slot.reset();
      ParkedLease {
        parked: Arc::clone(&self.parked_slot),
        busy: Some(&self.parked_busy),
      }
    } else {
      ParkedLease {
        parked: Arc::new(crate::vm::Parked::default()),
        busy: None,
      }
    };
    let parked = &parked_lease.parked;
    let watch = Arc::clone(&self.uncaught);
    let fut = crate::vm::vm_with_parked!(reservation, Arc::clone(parked) => |ctx| {
      if watch.is_halted() {
        // Something was halted while this waited for its turn.
        return Err(poisoned_error());
      }
      crate::uncaught::guard(watch, body(ctx)).await
    });
    let mut fut = std::pin::pin!(fut);
    let mut passed = std::pin::pin!(cpu.map(|_| self.timeout.cpu_passed()));
    let fut = std::future::poll_fn(|cx| {
      let done = fut.as_mut().poll(cx);
      if done.is_pending()
        && let Some(passed) = passed.as_mut().as_pin_mut()
        && (passed.poll(cx).is_ready() || self.timeout.cpu_error().is_some())
        && let Some(error) = self.timeout.cpu_error()
      {
        return std::task::Poll::Ready(Err(error));
      }
      done
    });

    let backstop = timeout
      .map(|limit| (limit, limit.saturating_add(self.config.limits.backstop_grace)))
      .filter(|(_, backstop)| started.checked_add(*backstop).is_some());
    crate::uncaught::begin(&self.uncaught);
    if let Some(grace) = grace {
      let asking = Asking {
        timeout,
        grace,
        cancel: options.cancel,
      };
      let done = self.run_asking(fut, started, asking).await;
      drop(parked_lease);
      return self.finish_asked(done, guard, started, console.as_deref(), timeout);
    }
    let raced = match backstop {
      Some((limit, backstop)) => Budget::starting_at(self.timeout.clock(), backstop, started)
        .run_once_parked(parked, fut)
        .await
        .map_err(|_| limit),
      None => Ok(fut.await),
    };
    drop(parked_lease);
    let raced = if options.until_idle && matches!(raced, Ok(Ok(Ok(_)))) && !Box::pin(self.idle(timeout, started)).await
    {
      Err(timeout.unwrap_or_default())
    } else {
      raced
    };
    let outcome = match raced {
      Ok(r) => {
        let outcome = r.and_then(|inner| inner);
        if crate::uncaught::end(&self.uncaught)
          && let Some(error) = self.uncaught.take()
        {
          Err(error)
        } else {
          outcome
        }
      },
      Err(limit) => {
        crate::uncaught::end(&self.uncaught);
        guard.settle();
        return self.finish_backstop(started, console.as_deref(), limit);
      },
    };
    guard.settle();
    self.finish(outcome, started, console.as_deref(), timeout)
  }

  /// [`run`](Self::run) for a caller that may stop waiting, as one that answers a client
  /// that can hang up.
  ///
  /// A run whose future is dropped poisons the realm, for what it left behind cannot be
  /// told. This one goes on without its caller, inside the same limits, and nobody has its
  /// answer. Until then it costs no task of its own.
  ///
  /// Dropped outside a Tokio runtime there is nothing to go on in, and it is as `run` is.
  pub fn run_to_end<T: Send + 'static>(
    self: Arc<Self>,
    options: RunOptions,
    body: RunBody<T>,
  ) -> impl Future<Output = Run<T>> + Send + 'static {
    ToEnd {
      run: Some(Box::pin(async move { self.run(options, body).await })),
      has_begun: false,
    }
  }

  /// Drive a run that is asked to stop before it is made to.
  async fn run_asking<F: Future>(
    &self,
    fut: F,
    started: Instant,
    asking: Asking,
  ) -> (Option<F::Output>, Option<Asked>) {
    let mut fut = std::pin::pin!(fut);
    let clock = self.timeout.clock();
    let expired = async {
      match asking.timeout.filter(|limit| started.checked_add(*limit).is_some()) {
        Some(limit) => Budget::starting_at(clock, limit, started).run_out().await,
        None => std::future::pending().await,
      }
    };
    let cancelled = async {
      match &asking.cancel {
        Some(cancel) => cancel.asked().await,
        None => std::future::pending().await,
      }
    };
    let why = tokio::select! {
      biased;
      // The script may hear of it, and be done, before this does.
      done = &mut fut => return (Some(done), asking.cancel.as_ref().and_then(Cancel::why)),
      () = cancelled => Asked::Cancelled,
      () = expired => Asked::Expired,
    };
    if let Some(cancel) = &asking.cancel {
      cancel.ask(why);
    }
    // A script that waits for nothing is halted by this, one that waits by the other.
    let asked = Instant::now();
    let token = asked.checked_add(asking.grace).map(|end| self.timeout.arm(end));
    let done = Budget::starting_at(clock, asking.grace, asked).run(fut).await.ok();
    if let Some(token) = token {
      self.timeout.disarm(token);
    }
    (done, Some(why))
  }

  fn finish_asked<T>(
    &self,
    (done, asked): (Option<Outcome<T>>, Option<Asked>),
    mut guard: RunGuard<'_>,
    started: Instant,
    console: Option<&ConsoleCapture>,
    timeout: Option<Duration>,
  ) -> Run<T> {
    let uncaught = crate::uncaught::end(&self.uncaught)
      .then(|| self.uncaught.take())
      .flatten();
    guard.settle();
    let Some(why) = asked else {
      let outcome = done.map_or_else(
        || Err(ScriptError::internal("the run has no outcome")),
        |done| done.and_then(|inner| inner),
      );
      return self.finish(uncaught.map_or(outcome, Err), started, console, timeout);
    };
    let is_halted = done.is_none() || self.timeout.timed_out.load(Ordering::Relaxed) || self.vm.is_closed();
    if is_halted {
      // What the script still waits for must not wake it.
      self.poisoned.store(true, Ordering::Relaxed);
      self.timeout.cancel();
    }
    let duration_ms = elapsed_ms(started);
    let limit_ms = timeout.map_or(duration_ms, |limit| limit.as_millis().try_into().unwrap_or(u64::MAX));
    Run {
      result: Err(match why {
        Asked::Cancelled => ScriptError::cancelled(),
        Asked::Expired => ScriptError::timeout(duration_ms, limit_ms),
      }),
      duration_ms,
      console: console.map_or_else(Vec::new, ConsoleCapture::drain),
      poisoned: is_halted,
      ended: if is_halted { Ended::Halted } else { Ended::Stopped },
    }
  }

  /// Whether nothing in the realm is pending: no timer, no request, no queued job.
  pub async fn is_idle(&self) -> bool {
    let asked = self.vm.with_sync(|ctx| !crate::vm::is_busy(ctx)).await;
    asked.unwrap_or_else(|_| self.vm.is_closed())
  }

  /// Wait until nothing in the realm is pending, or something was thrown that
  /// nothing caught. `false` when the budget ran out or the realm was halted first.
  async fn idle(&self, limit: Option<Duration>, started: Instant) -> bool {
    let idle = async {
      tokio::select! {
        biased;
        is_idle = self.vm.idle(Arc::clone(&self.uncaught)) => is_idle,
        () = self.timeout.cancelled() => false,
      }
    };
    match limit.filter(|limit| started.checked_add(*limit).is_some()) {
      Some(limit) => Budget::starting_at(self.timeout.clock(), limit, started)
        .run(idle)
        .await
        .unwrap_or(false),
      None => idle.await,
    }
  }

  /// Build the `Run` from an outcome, applying the poison rule.
  fn finish<T>(
    &self,
    outcome: Result<T, ScriptError>,
    started: Instant,
    console: Option<&ConsoleCapture>,
    timeout: Option<Duration>,
  ) -> Run<T> {
    let duration_ms = elapsed_ms(started);
    let drained = console.map_or_else(Vec::new, ConsoleCapture::drain);
    match outcome {
      Ok(value) => Run {
        result: Ok(value),
        duration_ms,
        console: drained,
        // A callback may have been halted while this run waited for its turn.
        poisoned: self.poisoned.load(Ordering::Relaxed) || self.timeout.timed_out.load(Ordering::Relaxed),
        ended: Ended::Finished,
      },
      Err(mut err) => {
        // It never began, and keeps the error that says so.
        let refused = err.message == POISONED;
        let timed_out = !refused && self.timeout.timed_out.load(Ordering::Relaxed);
        let oom = is_oom(&err);
        let poisoned = refused || timed_out || oom || self.vm.is_closed();
        if timed_out {
          // A run with no budget of its own was halted by the host's
          // deadline, whose length is the host's to know: the run's own
          // duration is the best account of it.
          let limit_ms = timeout.map_or(duration_ms, |limit| limit.as_millis().try_into().unwrap_or(u64::MAX));
          err = self
            .timeout
            .cpu_error()
            .unwrap_or_else(|| ScriptError::timeout(duration_ms, limit_ms));
        } else if oom {
          err.kind = ScriptErrorKind::MemoryLimit;
        }
        if let Some(redactor) = &self.config.redactor {
          err.redact(redactor.as_ref());
        }
        if poisoned {
          self.poisoned.store(true, Ordering::Relaxed);
        }
        Run {
          result: Err(err),
          duration_ms,
          console: drained,
          poisoned,
          ended: if timed_out { Ended::Halted } else { Ended::Finished },
        }
      },
    }
  }

  /// The `Run` for a backstop fire: the run was parked on a native
  /// await past the deadline, so the interrupt handler never got a
  /// chance to halt it. The future was dropped mid-flight, so by default
  /// the realm is poisoned -- see [`crate::Limits::backstop_poisons`]
  /// for the host that chooses otherwise.
  fn finish_backstop<T>(&self, started: Instant, console: Option<&ConsoleCapture>, timeout: Duration) -> Run<T> {
    let poisoned = self.config.limits.backstop_poisons || self.timeout.timed_out.load(Ordering::Relaxed);
    if poisoned {
      self.poisoned.store(true, Ordering::Relaxed);
    }
    let duration_ms = elapsed_ms(started);
    Run {
      result: Err(
        self
          .timeout
          .cpu_error()
          .unwrap_or_else(|| ScriptError::timeout(duration_ms, timeout.as_millis().try_into().unwrap_or(u64::MAX))),
      ),
      duration_ms,
      console: console.map_or_else(Vec::new, ConsoleCapture::drain),
      poisoned,
      ended: Ended::Halted,
    }
  }

  /// Evaluate a script with `args` bound as the `args` global, and
  /// answer its top-level `return` value as JSON.
  ///
  /// The source is wrapped in an async IIFE, so `await` works at the top
  /// level and `return <value>` surfaces as the result. `args` is never
  /// interpolated into the source. For an ES module (`import` /
  /// `export`, TypeScript) bundle it and use [`Self::eval_module`].
  pub async fn eval_script(
    &self,
    source: &str,
    args: &[serde_json::Value],
    options: RunOptions,
  ) -> Run<serde_json::Value> {
    let source = source.to_string();
    let args = args.to_vec();
    let run = self
      .run(
        options,
        Box::new(move |ctx| Box::pin(async move { script_body(&ctx, &source, &args).await })),
      )
      .await;
    self.redact_run(run)
  }

  /// [`Self::eval_script`] for a program that was written for Node: without strict mode,
  /// unless it asks for that itself. An assignment to a name nobody declared makes a
  /// global, for one. It is compiled anew each time.
  pub async fn eval_program(
    &self,
    source: &str,
    args: &[serde_json::Value],
    options: RunOptions,
  ) -> Run<serde_json::Value> {
    let source = source.to_string();
    let args = args.to_vec();
    let run = self
      .run(
        options,
        Box::new(move |ctx| Box::pin(async move { evaluate(&ctx, &source, &args, false).await })),
      )
      .await;
    self.redact_run(run)
  }

  /// Evaluate a precompiled ES module with `args` bound as the `args`
  /// global. A module cannot use top-level `return`, so the run's value
  /// is the module's `default` export (`null` when it has none). Error
  /// positions are remapped through the module's source map.
  ///
  /// # A realm can only evaluate so many modules
  ///
  /// `QuickJS` appends every declared module to the context's module
  /// list and frees it only when the context dies: there is no unload,
  /// and the engine exposes no API to remove one. Each evaluation
  /// therefore retains roughly 1.8 KiB that nothing reclaims, so a
  /// long-lived realm that evaluates modules in a loop will eventually
  /// hit its memory limit, and an allocation fault poisons the realm.
  ///
  /// At the 256 MiB default that is on the order of a hundred thousand
  /// evaluations, which no interactive host reaches; a batch one that
  /// might should build a realm per unit of work (`build_run_drop` in
  /// the benchmarks costs about 230 us) or recycle the realm on a
  /// count. [`Self::eval_script`] does not have this property -- a
  /// script is not a module and is collected normally.
  pub async fn eval_module(
    &self,
    module: &CompiledModule,
    args: &[serde_json::Value],
    options: RunOptions,
  ) -> Run<serde_json::Value> {
    let bytecode = Arc::clone(&module.bytecode);
    let mapper = module.mapper();
    let graph = module.graph.clone();
    let args = args.to_vec();
    let run = self
      .run(
        options,
        Box::new(move |ctx| {
          Box::pin(async move {
            if let Some(graph) = &graph {
              crate::modules::stage_graph(&ctx, graph);
            }
            module_body(&ctx, &bytecode, mapper, &args).await
          })
        }),
      )
      .await;
    let run = run.map_err_pos(|e| {
      if let Some(line) = e.line
        && let Some((src, sl, sc)) = module.remap(line, e.column.unwrap_or(1))
      {
        e.message = format!("{} (at {src}:{sl}:{sc})", e.message);
      }
    });
    self.redact_run(run)
  }

  /// Replace redacted values in a JSON document the way the runtime
  /// does for its own results, for a host body that builds one.
  pub fn redact_value(&self, value: &mut serde_json::Value) {
    if let Some(redactor) = &self.config.redactor {
      crate::redact::redact_json(redactor.as_ref(), value);
    }
  }

  fn redact_run(&self, mut run: Run<serde_json::Value>) -> Run<serde_json::Value> {
    // Console entries were redacted as they were pushed and the error in
    // `finish`; the returned value has never been through a chokepoint
    // until now.
    if let Ok(value) = &mut run.result {
      self.redact_value(value);
    }
    run
  }

  /// Declare and evaluate an ES module from source, under `name`, with
  /// `args` bound. For a host without a bundler, or a test.
  ///
  /// Retains a module per call for the realm's life, like
  /// [`Self::eval_module`]; see the note there. Re-using one `name`
  /// does not reuse the module either -- the engine keys instances by
  /// name at RESOLVE time but appends unconditionally at declare time,
  /// so a later `import` of that name links to the first instance while
  /// the rest accumulate.
  pub async fn eval_module_source(
    &self,
    name: &str,
    source: &str,
    args: &[serde_json::Value],
    options: RunOptions,
  ) -> Run<serde_json::Value> {
    let name = name.to_string();
    let source = source.to_string();
    let args = args.to_vec();
    let run = self
      .run(
        options,
        Box::new(move |ctx| {
          Box::pin(async move {
            install_args(&ctx, &args)?;
            let declared = match Module::declare(ctx.clone(), name.as_str(), source.as_bytes()).catch(&ctx) {
              Ok(m) => m,
              Err(e) => return Err(ScriptError::from_caught(&ctx, e, &source)),
            };
            let (evaluated, promise) = match declared.eval().catch(&ctx) {
              Ok(v) => v,
              Err(e) => return Err(ScriptError::from_caught(&ctx, e, &source)),
            };
            if let Err(e) = promise.into_future::<()>().await.catch(&ctx) {
              return Err(ScriptError::from_caught(&ctx, e, &source));
            }
            let default = evaluated
              .namespace()
              .and_then(|ns| ns.get::<_, Value<'_>>("default"))
              .unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
            Ok(crate::value::value_to_json(&ctx, default).unwrap_or(serde_json::Value::Null))
          })
        }),
      )
      .await;
    self.redact_run(run)
  }
}

/// The body of [`Runtime::eval_script`], for a host running it under
/// its own [`Runtime::run`] bracket with globals of its own installed
/// first: bind `args`, wrap `source` in an IIFE, evaluate, and answer the
/// `return` value as JSON.
///
/// The wrapper is `async` only when the source mentions `await`. An
/// async function makes a promise, its resolving functions and a frame
/// state on every call, which a script that never awaits does not need;
/// what it returns is settled the way an async function would settle it
/// instead (a promise awaited, a thenable adopted), so both wrappers
/// answer the same. A false positive (`await` in a string) only costs the
/// async path.
///
/// # Errors
///
/// The script's own failure, positioned in the user's source.
pub async fn script_body(
  ctx: &Ctx<'_>,
  source: &str,
  args: &[serde_json::Value],
) -> Result<serde_json::Value, ScriptError> {
  evaluate(ctx, source, args, true).await
}

/// [`script_body`], or the same without strict mode, which is not kept for another run.
#[allow(unsafe_code)]
async fn evaluate(
  ctx: &Ctx<'_>,
  source: &str,
  args: &[serde_json::Value],
  is_strict: bool,
) -> Result<serde_json::Value, ScriptError> {
  install_args(ctx, args)?;
  let caught = |e| ScriptError::from_caught_offset(ctx, rquickjs::CaughtError::from_error(ctx, e), source, 1);
  let known = if is_strict {
    crate::script_cache::get(ctx, source)
  } else {
    None
  };
  let body = if let Some(f) = known {
    f
  } else {
    // One line of wrapper before the user's source, so a reported
    // position is offset by one. The arrow is compiled but not called,
    // so the same function serves every later run.
    let head = if source.contains("await") {
      "(async () => {\n"
    } else {
      "(() => {\n"
    };
    let mut wrapped = String::with_capacity(source.len() + 24);
    wrapped.push_str(head);
    wrapped.push_str(source);
    wrapped.push_str("\n})");
    let mut options = rquickjs::context::EvalOptions::default();
    options.strict = is_strict;
    let f: rquickjs::Function<'_> = ctx.eval_with_options(wrapped.as_bytes(), options).map_err(caught)?;
    if is_strict {
      crate::script_cache::put(ctx, source, &f);
    }
    f
  };
  // Call the zero-argument wrapper directly via `JS_Call` so synchronous
  // primitive returns bypass `rquickjs::Args`, `Value` wrapping, promise
  // probing, and the full JSON walker.
  let raw_ctx = ctx.as_raw().as_ptr();
  let raw_ret = unsafe {
    rquickjs::qjs::JS_Call(
      raw_ctx,
      body.as_raw(),
      rquickjs::qjs::JS_UNDEFINED,
      0,
      std::ptr::null_mut(),
    )
  };
  let tag = unsafe { rquickjs::qjs::JS_VALUE_GET_NORM_TAG(raw_ret) };
  match tag {
    rquickjs::qjs::JS_TAG_EXCEPTION => return Err(caught(rquickjs::Error::Exception)),
    rquickjs::qjs::JS_TAG_INT => {
      return Ok(serde_json::Value::from(i64::from(unsafe {
        rquickjs::qjs::JS_VALUE_GET_INT(raw_ret)
      })));
    },
    rquickjs::qjs::JS_TAG_BOOL => {
      return Ok(serde_json::Value::Bool(unsafe {
        rquickjs::qjs::JS_VALUE_GET_BOOL(raw_ret)
      }));
    },
    rquickjs::qjs::JS_TAG_NULL | rquickjs::qjs::JS_TAG_UNDEFINED => {
      return Ok(serde_json::Value::Null);
    },
    _ => {},
  }
  let returned = unsafe { Value::from_raw(ctx.clone(), raw_ret) };
  let value = if tag == rquickjs::qjs::JS_TAG_OBJECT {
    match pending(ctx, returned).map_err(caught)? {
      Ok(value) => value,
      Err(promise) => promise.into_future::<Value<'_>>().await.map_err(caught)?,
    }
  } else {
    returned
  };
  Ok(crate::value::value_to_json(ctx, value).unwrap_or(serde_json::Value::Null))
}

/// What an async function would make of returning `value`: the value
/// itself, or the promise to wait on for a promise or a thenable, which
/// it adopts. Synchronous, so the script body keeps its one await.
fn pending<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Result<Value<'js>, rquickjs::Promise<'js>>> {
  let value = match value.try_into_promise() {
    Ok(promise) => return Ok(Err(promise)),
    Err(value) => value,
  };
  if let Some(object) = value.as_object()
    && object.get::<_, Value<'js>>("then")?.is_function()
  {
    let (promise, resolve, _reject) = ctx.promise()?;
    resolve.call::<_, ()>((value,))?;
    return Ok(Err(promise));
  }
  Ok(Ok(value))
}

/// The body of [`Runtime::eval_module`]: register the module's source
/// map, bind `args`, load and evaluate the bytecode, and answer the
/// `default` export as JSON.
///
/// # Errors
///
/// A load, link or evaluation failure, labelled with the module name.
pub async fn module_body(
  ctx: &Ctx<'_>,
  bytecode: &[u8],
  mapper: SourceMapper,
  args: &[serde_json::Value],
) -> Result<serde_json::Value, ScriptError> {
  let label = mapper.module_name.clone();
  crate::source_map::register_bundle(ctx, mapper);
  install_args(ctx, args)?;
  let evaluated = eval_bytecode(ctx, bytecode, &label).await?;
  let default = evaluated
    .namespace()
    .and_then(|ns| ns.get::<_, Value<'_>>("default"))
    .unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
  Ok(crate::value::value_to_json(ctx, default).unwrap_or(serde_json::Value::Null))
}

/// Load `bytecode` as a module named `label`, evaluate it and await its
/// top level. The evaluated module is handed back for a caller that
/// reads its namespace.
///
/// # Errors
///
/// A load, link or evaluation failure, labelled with `label`.
pub async fn eval_bytecode<'js>(
  ctx: &Ctx<'js>,
  bytecode: &[u8],
  label: &str,
) -> Result<Module<'js, rquickjs::module::Evaluated>, ScriptError> {
  // SAFETY: `bytecode` was produced by `Module::write` by this exact
  // rquickjs/QuickJS build with native endianness -- either in this
  // process or restored from a bytecode cache whose ABI tag guarantees
  // an ABI-identical toolchain wrote it. That contract is the bundle
  // crate's to keep.
  #[allow(unsafe_code)]
  let declared = match (unsafe { Module::load(ctx.clone(), bytecode) }).catch(ctx) {
    Ok(m) => m,
    Err(e) => return Err(ScriptError::from_caught(ctx, e, label)),
  };
  let (evaluated, promise) = match declared.eval().catch(ctx) {
    Ok(v) => v,
    Err(e) => return Err(ScriptError::from_caught(ctx, e, label)),
  };
  if let Err(e) = promise.into_future::<()>().await.catch(ctx) {
    return Err(ScriptError::from_caught(ctx, e, label));
  }
  Ok(evaluated)
}

impl<T> Run<T> {
  fn map_err_pos(mut self, f: impl FnOnce(&mut ScriptError)) -> Self {
    if let Err(e) = &mut self.result {
      f(e);
    }
    self
  }
}

/// Bind `args` as the `args` global: the JS array is built directly from
/// the serde values -- no JSON string, no JS-side `JSON.parse`, and
/// immune to a script reassigning `globalThis.JSON` in a persistent
/// realm.
///
/// # Errors
///
/// Propagates the conversion.
/// Cached `"args"` atom per realm so `install_args` writes `globalThis.args`
/// without re-interning `"args"` on every `eval_script` call.
struct ArgsAtomUd {
  rt: *mut rquickjs::qjs::JSRuntime,
  atom: rquickjs::qjs::JSAtom,
}

#[allow(unsafe_code)]
impl Drop for ArgsAtomUd {
  fn drop(&mut self) {
    unsafe { rquickjs::qjs::JS_FreeAtomRT(self.rt, self.atom) };
  }
}

#[allow(unsafe_code)]
unsafe impl rquickjs::JsLifetime<'_> for ArgsAtomUd {
  type Changed<'to> = ArgsAtomUd;
}

pub fn install_args(ctx: &Ctx<'_>, args: &[serde_json::Value]) -> Result<(), ScriptError> {
  #[allow(unsafe_code)]
  unsafe {
    let raw_ctx = ctx.as_raw().as_ptr();
    let arr = crate::from_json::convert_slice(ctx, args).map_err(|error| {
      let mut error = ScriptError::from_caught(ctx, rquickjs::CaughtError::from_error(ctx, error), "");
      error.message = format!("args: {}", error.message);
      error
    })?;
    let global = rquickjs::qjs::JS_GetGlobalObject(raw_ctx);
    let rc = if let Some(ud) = ctx.userdata::<ArgsAtomUd>() {
      rquickjs::qjs::JS_SetProperty(raw_ctx, global, ud.atom, arr)
    } else {
      rquickjs::qjs::JS_SetPropertyStr(raw_ctx, global, c"args".as_ptr(), arr)
    };
    rquickjs::qjs::JS_FreeValue(raw_ctx, global);
    if rc < 0 {
      return Err(ScriptError::internal("args: failed to set globalThis.args"));
    }
  }
  Ok(())
}

/// `QuickJS` raises an `out of memory` error when an allocation fails
/// after the runtime memory limit is hit. The allocation site is
/// arbitrary, so the heap cannot be trusted afterwards.
fn is_oom(err: &ScriptError) -> bool {
  err.kind == ScriptErrorKind::MemoryLimit || err.message.to_ascii_lowercase().contains("out of memory")
}

const POISONED: &str =
  "this realm is poisoned by an earlier cancellation, timeout or allocation fault; build a new one";

fn poisoned_error() -> ScriptError {
  ScriptError::internal(POISONED)
}

fn elapsed_ms(started: Instant) -> u64 {
  u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// What a failed install step reports. An error it threw is pending in
/// the realm, and `rquickjs::Error` alone renders that as "Exception
/// generated by QuickJS"; the exception's own name and message are what
/// the host needs to see.
fn thrown(ctx: &rquickjs::Ctx<'_>, error: rquickjs::Error) -> String {
  let caught = ScriptError::from_caught(ctx, rquickjs::CaughtError::from_error(ctx, error), "");
  match caught.name {
    Some(name) => format!("{name}: {}", caught.message),
    None => caught.message,
  }
}
