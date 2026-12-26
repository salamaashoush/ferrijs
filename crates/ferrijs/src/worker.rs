//! `Worker` of `node:worker_threads`: whether a realm may have any, and the threads
//! they run on.
//!
//! A worker is a realm like the one that started it, made from the same [`Config`]. What
//! that realm may do at the moment, the worker may at most: its policy is a copy, which
//! either narrows from then on without the other. It gets the same extensions, unless
//! the host says otherwise. It ends with the realm that started it.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use ferrijs_std::node::worker_threads::{Entry, Events, Order, OwnInput, Running, Seed, Threads};
use tokio::sync::Notify;

use crate::console::ConsoleSink;
use crate::console_fmt::ConsoleSlot;
use crate::error::{ScriptError, ScriptErrorKind};
use crate::limits::{Deadline, RunOptions};
use crate::modules::ModuleRegistry;
use crate::result::{ConsoleEntry, ConsoleLevel};
use crate::runtime::{Builder, Config, Runtime};
use crate::source_map::CompiledModule;

/// What a [`Loader`] answers with: `None` for a file that the realm is to load itself.
pub type Loading = Pin<Box<dyn Future<Output = Result<Option<CompiledModule>, ScriptError>> + Send>>;

/// Makes a module of the file a worker is to run: a bundler, for one in TypeScript.
pub type Loader = Arc<dyn Fn(PathBuf, Arc<ModuleRegistry>) -> Loading + Send + Sync>;

type Configure = Arc<dyn Fn(Builder) -> Builder + Send + Sync>;

/// The workers a realm may have. See [`Builder::workers`].
///
/// A clone counts with the one it is of, so that a host may set one limit for many realms.
#[derive(Clone)]
pub struct Workers(Arc<Allowed>);

#[derive(Clone)]
struct Allowed {
  most: usize,
  live: Arc<AtomicUsize>,
  loader: Option<Loader>,
  configure: Option<Configure>,
}

impl std::fmt::Debug for Workers {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Workers")
      .field("most", &self.0.most)
      .field("live", &self.live())
      .finish_non_exhaustive()
  }
}

impl Workers {
  /// As many as `most` at a time, those of workers among them. Each has a thread, and
  /// memory of its own up to the [`Limits::memory`](crate::Limits::memory) of the realm.
  #[must_use]
  pub fn up_to(most: usize) -> Self {
    Self(Arc::new(Allowed {
      most,
      live: Arc::default(),
      loader: None,
      configure: None,
    }))
  }

  /// Have `loader` asked for the file of each. Without one, and where it answers `None`,
  /// a file is loaded as `require` loads it.
  #[must_use]
  pub fn loading(mut self, loader: Loader) -> Self {
    Arc::make_mut(&mut self.0).loader = Some(loader);
    self
  }

  /// Have `configure` change what each is built from: to leave out an extension that is
  /// for one realm alone, say.
  #[must_use]
  pub fn configured(mut self, configure: impl Fn(Builder) -> Builder + Send + Sync + 'static) -> Self {
    Arc::make_mut(&mut self.0).configure = Some(Arc::new(configure));
    self
  }

  /// How many there are now.
  #[must_use]
  pub fn live(&self) -> usize {
    self.0.live.load(Ordering::Relaxed)
  }
}

/// What a worker has from the one that started it, and no other realm.
pub(crate) struct Birth {
  /// All of `process.env`, in place of what the realm was granted.
  pub env: Vec<(String, String)>,
  /// What `process.stdin` reads.
  pub input: Option<OwnInput>,
  seed: Mutex<Option<Seed>>,
}

impl Birth {
  /// There is one, for the one realm.
  pub fn seed(&self) -> Option<Seed> {
    self.seed.lock().unwrap_or_else(PoisonError::into_inner).take()
  }
}

/// Starts workers for one realm.
pub(crate) struct Starter {
  pub config: Config,
  pub workers: Workers,
  /// Where the realm prints.
  pub console: Arc<ConsoleSlot>,
}

impl Threads for Starter {
  fn start(&self, order: Order) -> Result<Arc<dyn Running>, String> {
    let (most, live) = (self.workers.0.most, &self.workers.0.live);
    let taken = live.try_update(Ordering::Relaxed, Ordering::Relaxed, |live| {
      (live < most).then_some(live + 1)
    });
    if taken.is_err() {
      return Err(format!("this runtime allows no more than {most} at a time"));
    }
    let seat = Seat {
      live: Arc::clone(live),
      events: order.events.clone(),
      code: AtomicI32::new(1),
    };
    let stop = Arc::new(Stop::default());
    let (config, own) = (self.config.clone(), Arc::clone(&stop));
    let (console, workers) = (Arc::clone(&self.console), self.workers.clone());
    let stack = config.limits.stack.saturating_add(1024 * 1024).max(2 * 1024 * 1024);
    std::thread::Builder::new()
      .name("ferrijs-worker".to_owned())
      .stack_size(stack)
      .spawn(move || work(config, workers, console, order, &own, &seat))
      .map_err(|error| error.to_string())?;
    Ok(stop)
  }
}

/// A worker's place among those there may be, until its thread is done.
struct Seat {
  live: Arc<AtomicUsize>,
  events: Events,
  code: AtomicI32,
}

impl Drop for Seat {
  fn drop(&mut self) {
    // Before it is told of: whoever hears of the end may start another at once.
    self.live.fetch_sub(1, Ordering::Relaxed);
    self.events.exit(self.code.load(Ordering::Relaxed));
  }
}

/// How a worker is ended from outside.
#[derive(Default)]
struct Stop {
  asked: AtomicBool,
  told: Notify,
  /// The clock that halts its scripts, once there is a realm.
  deadline: OnceLock<Deadline>,
}

impl Running for Stop {
  fn stop(&self) {
    self.asked.store(true, Ordering::SeqCst);
    if let Some(deadline) = self.deadline.get() {
      deadline.0.cancelled.store(true, Ordering::SeqCst);
    }
    self.told.notify_one();
  }
}

impl Stop {
  /// Let `deadline` be halted. It is at once when it was asked for already.
  fn watch(&self, deadline: Deadline) {
    let _ = self.deadline.set(deadline);
    if self.is_asked() {
      self.stop();
    }
  }

  fn is_asked(&self) -> bool {
    self.asked.load(Ordering::SeqCst)
  }

  async fn asked(&self) {
    while !self.is_asked() {
      self.told.notified().await;
    }
  }
}

fn work(config: Config, workers: Workers, console: Arc<ConsoleSlot>, order: Order, stop: &Stop, seat: &Seat) {
  let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
  match runtime {
    Ok(runtime) => {
      let code = runtime.block_on(live(config, workers, console, order, stop));
      seat.code.store(code, Ordering::Relaxed);
      // Whatever still reads its input would be waited for until it has some.
      runtime.shutdown_background();
    },
    Err(error) => seat.events.failed("Error", &error.to_string(), None, None),
  }
}

/// The whole of a worker's life. The answer is what it ends with.
async fn live(config: Config, workers: Workers, console: Arc<ConsoleSlot>, order: Order, stop: &Stop) -> i32 {
  let events = order.events.clone();
  let loader = workers.0.loader.clone();
  let exited = Arc::new(OnceLock::new());
  let (entry, builder) = realm(config, &workers, console, order, &exited);
  let realm = match builder.build().await {
    Ok(realm) => realm,
    Err(error) => {
      events.failed("Error", &error.message, error.stack, None);
      return 1;
    },
  };
  stop.watch(realm.deadline());
  events.online();
  let code = tokio::select! {
    biased;
    () = stop.asked() => 1,
    code = run(&realm, entry, loader, &events, &exited) => code,
  };
  let is_stopped = stop.is_asked();
  realm.close().await;
  if is_stopped { 1 } else { code }
}

/// Run its script to the end, and tell its `process` of that.
async fn run(realm: &Runtime, entry: Entry, loader: Option<Loader>, events: &Events, exited: &OnceLock<i32>) -> i32 {
  let done = match entry {
    Entry::File(file) => run_file(realm, file, loader).await,
    Entry::Script(source) => run_script(realm, &source).await,
    Entry::Module(source) => {
      let run = realm.eval_module_source("[worker eval]", &source, &[], RunOptions::default().until_idle());
      run.await.result.map(drop)
    },
  };
  let ended = match done {
    Ok(()) => realm.leave().await,
    Err(error) => Err(error),
  };
  // `process.exit` stops the script with an error that is nobody's.
  if let Some(code) = exited.get() {
    return *code;
  }
  match ended {
    Ok(code) => code,
    Err(error) => {
      // Whatever a script threw was told of as it was thrown.
      let (message, code) = if error.kind == ScriptErrorKind::MemoryLimit {
        (
          "Worker terminated due to reaching memory limit: JS heap out of memory",
          Some("ERR_WORKER_OUT_OF_MEMORY"),
        )
      } else {
        (error.message.as_str(), None)
      };
      events.failed(
        error.name.as_deref().unwrap_or("Error"),
        message,
        error.stack.clone(),
        code,
      );
      1
    },
  }
}

async fn run_script(realm: &Runtime, source: &str) -> Result<(), ScriptError> {
  realm.with_sync(|ctx| name(ctx, Path::new(EVAL))).await??;
  let run = realm.eval_script(source, &[], RunOptions::default().until_idle());
  run.await.result.map(drop)
}

/// What stands for the file of a worker that has none.
const EVAL: &str = "[worker eval]";

fn name(ctx: &rquickjs::Ctx<'_>, file: &Path) -> Result<(), ScriptError> {
  crate::program::name_script(ctx, file).map_err(|error| {
    let caught = rquickjs::CaughtError::from_error(ctx, error);
    ScriptError::from_caught(ctx, caught, "")
  })
}

async fn run_file(realm: &Runtime, file: PathBuf, loader: Option<Loader>) -> Result<(), ScriptError> {
  let file = ferrijs_std::node::require_resolve::real_path(&file);
  let asked = file.clone();
  // The loader reads with the authority of the process, so the policy is asked first.
  let admitted = realm.with_sync(move |ctx| {
    crate::modules::admit(ctx, &asked).map_err(|error| {
      let caught = rquickjs::CaughtError::from_error(ctx, error);
      ScriptError::from_caught(ctx, caught, "")
    })
  });
  admitted.await??;
  if let Some(loader) = loader
    && let Some(module) = loader(file.clone(), Arc::clone(realm.registry())).await?
  {
    let run = realm.eval_module(&module, &[], RunOptions::default().until_idle());
    return run.await.result.map(drop);
  }
  let run = realm.run(
    RunOptions::default().until_idle(),
    Box::new(move |ctx| {
      Box::pin(async move {
        let ran = match crate::modules::run_file(&ctx, &file) {
          Ok(ran) => ran.into_future::<rquickjs::Value<'_>>().await.map(drop),
          Err(error) => Err(error),
        };
        ran.map_err(|error| {
          let caught = rquickjs::CaughtError::from_error(&ctx, error);
          ScriptError::from_caught(&ctx, caught, "")
        })
      })
    }),
  );
  run.await.result
}

/// What the realm of a worker is built from.
fn realm(
  mut config: Config,
  workers: &Workers,
  console: Arc<ConsoleSlot>,
  order: Order,
  exited: &Arc<OnceLock<i32>>,
) -> (Entry, Builder) {
  // It lives for as long as it is wanted, and is halted from outside.
  config.limits.timeout = None;
  if let Some(memory) = order.memory {
    config.limits.memory = least(config.limits.memory, memory);
  }
  if let Some(stack) = order.stack {
    config.limits.stack = least(config.limits.stack, stack);
  }
  config.permissions = Arc::new(config.permissions.fork());

  let file = match &order.entry {
    Entry::File(file) => file.to_string_lossy().into_owned(),
    _ => EVAL.to_owned(),
  };
  let process = &mut config.process;
  process.argv = std::iter::once(file).chain(order.argv).collect();
  if let Some(exec_argv) = order.exec_argv {
    process.exec_argv = exec_argv;
  }
  process.stdin = order.input.is_some();
  process.signals = false;
  process.channel = None;

  let captures = order.captures;
  if captures != [false; 2] || process.output.is_some() {
    let (own, events) = (process.output.take(), order.events.clone());
    let level = Arc::clone(&console);
    process.output = Some(ferrijs_std::node::process::Output {
      write: Arc::new(move |to, bytes| {
        if captures[usize::from(to == 2)] {
          events.output(to, bytes);
        } else if let Some(own) = &own {
          (own.write)(to, bytes);
        } else {
          let text = String::from_utf8_lossy(bytes);
          let of = if to == 2 {
            ConsoleLevel::Error
          } else {
            ConsoleLevel::Log
          };
          level.push(of, text.trim_end_matches('\n'));
        }
      }),
      terminals: [false; 2],
    });
  }
  if !config.console.disabled {
    config.console.sink = Some(Arc::new(Printed {
      own: config.console.sink.take(),
      console,
      captures,
      events: order.events.clone(),
    }));
  }

  let exited = Arc::clone(exited);
  config.on_exit = Some(Arc::new(move |code| {
    let _ = exited.set(code);
  }));
  config.fail_on_unhandled_rejection = true;
  config.on_uncaught = None;
  config.birth = Some(Arc::new(Birth {
    env: order.env,
    input: order.input.map(OwnInput::new),
    seed: Mutex::new(Some(order.seed)),
  }));
  config.workers = Some(workers.clone());
  let builder = Builder::from_config(config);
  let builder = match &workers.0.configure {
    Some(configure) => configure(builder),
    None => builder,
  };
  (order.entry, builder)
}

/// The lesser of two limits, of which 0 is none.
fn least(known: usize, asked: usize) -> usize {
  if known == 0 { asked } else { known.min(asked) }
}

/// Where the console of a worker goes: to whoever started it, or where that one prints.
struct Printed {
  own: Option<Arc<dyn ConsoleSink>>,
  console: Arc<ConsoleSlot>,
  captures: [bool; 2],
  events: Events,
}

impl std::fmt::Debug for Printed {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Printed")
      .field("captures", &self.captures)
      .finish_non_exhaustive()
  }
}

fn is_error(level: ConsoleLevel) -> bool {
  matches!(level, ConsoleLevel::Warn | ConsoleLevel::Error | ConsoleLevel::Trace)
}

impl ConsoleSink for Printed {
  fn emit(&self, entry: &ConsoleEntry) {
    let is_error = is_error(entry.level);
    if self.captures[usize::from(is_error)] {
      let line = format!("{}\n", entry.message);
      self.events.output(if is_error { 2 } else { 1 }, line.as_bytes());
    } else if let Some(own) = &self.own {
      own.emit(entry);
    } else {
      self.console.push(entry.level, &entry.message);
    }
  }

  fn styled_for(&self, level: ConsoleLevel) -> bool {
    let own = self
      .own
      .as_ref()
      .filter(|_| !self.captures[usize::from(is_error(level))]);
    own.is_some_and(|own| own.styled_for(level))
  }
}

/// How long a realm has to let go of what it holds, before its thread ends all the same.
pub(crate) const PARTING: Duration = Duration::from_secs(2);
