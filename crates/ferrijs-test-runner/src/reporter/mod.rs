//! Reporter system: event-driven, multiplexed, trait-based.

#[cfg(feature = "reports")]
pub mod allure;
pub mod api;
pub mod base;
#[cfg(feature = "shards")]
pub mod blob;
#[cfg(feature = "reports")]
pub mod ctrf;
pub mod dot;
pub mod empty;
pub mod failures;
pub mod github;
pub mod json;
pub mod junit;
pub mod line;
pub mod list;
#[cfg(feature = "reports")]
pub mod markdown;
#[cfg(feature = "shards")]
pub mod merge;
#[cfg(feature = "reports")]
pub mod perfetto;
pub mod progress;
pub mod rerun;
pub mod secrets;
#[cfg(feature = "shards")]
pub mod stream;
pub mod tap;
pub mod teamcity;
pub mod term;
pub mod tree;

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::model::{StepCategory, StepLocation, TestAnnotation, TestId, TestOutcome};

/// Why a reporter could not finish writing its report.
#[derive(Debug)]
pub struct ReportError(pub String);

impl std::fmt::Display for ReportError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.0)
  }
}

impl std::error::Error for ReportError {}

impl From<std::io::Error> for ReportError {
  fn from(error: std::io::Error) -> Self {
    Self(error.to_string())
  }
}

impl From<serde_json::Error> for ReportError {
  fn from(error: serde_json::Error) -> Self {
    Self(error.to_string())
  }
}

/// What the reports of a run say it was made by. A runner that is built on this one says
/// its own name, once, before it makes any reporter.
#[derive(Debug, Clone, Copy)]
pub struct Product {
  /// `ferrijs`, in reports that name their tool.
  pub name: &'static str,
  pub version: &'static str,
  /// What the environment variables of reporters start with: `FERRIJS`, as in
  /// `FERRIJS_JUNIT_OUTPUT_FILE`.
  pub env: &'static str,
  /// The command that opens a trace, if there is one, which its path is put behind.
  pub show_trace: Option<&'static str>,
  /// The directory, under the root of a config, for what a run leaves to the next.
  pub data_dir: &'static str,
  /// Whether a source file is the runner's own, which a failure raised there is not to be
  /// shown at: `library/src/lib.rs` is, and a file of the suite is not.
  pub is_own_source: fn(&str) -> bool,
  /// The failure that an error of the runner's own makes, for one that knows more than its
  /// message, such as the class of it.
  pub describe_error: fn(ErrorRef<'_>) -> Option<crate::model::TestFailure>,
}

impl Default for Product {
  fn default() -> Self {
    Self {
      name: "ferrijs",
      version: env!("CARGO_PKG_VERSION"),
      env: "FERRIJS",
      show_trace: None,
      data_dir: ".ferrijs-test",
      is_own_source: |_| false,
      describe_error: |_| None,
    }
  }
}

/// An error that failed a test, by whichever way it came.
#[derive(Clone, Copy)]
pub enum ErrorRef<'a> {
  /// What a test or a helper of it returned.
  Value(&'a (dyn std::any::Any + 'static)),
  /// What was in a `Box<dyn Error>`.
  Boxed(&'a (dyn std::error::Error + 'static)),
}

impl<'a> ErrorRef<'a> {
  /// The error, if it is a `T`.
  #[must_use]
  pub fn downcast_ref<T: std::error::Error + 'static>(self) -> Option<&'a T> {
    match self {
      Self::Value(value) => value.downcast_ref(),
      Self::Boxed(error) => error.downcast_ref(),
    }
  }
}

static PRODUCT: std::sync::OnceLock<Product> = std::sync::OnceLock::new();

/// Say what the reports are made by. The first to say so is believed.
pub fn set_product(product: Product) {
  let _ = PRODUCT.set(product);
}

#[must_use]
pub fn product() -> Product {
  PRODUCT.get().copied().unwrap_or_default()
}

// ── Events ──

#[derive(Debug, Clone)]
pub struct StepStartedEvent {
  pub test_id: TestId,
  /// Project the attempt belongs to. Two projects run the same
  /// `test_id` concurrently off one bus, so a consumer that keys live
  /// state by test needs it to tell them apart.
  pub project: String,
  pub step_id: String,
  pub parent_step_id: Option<String>,
  pub title: String,
  pub category: StepCategory,
  /// Where the step happened — its own file, which need not be the
  /// test's: an explicit `test.step(…, { location })` and every BDD
  /// step name one the spec does not.
  pub location: Option<StepLocation>,
  /// See [`crate::model::TestStep::subtitle`].
  pub subtitle: Option<String>,
  /// See [`crate::model::TestStep::params`].
  pub params: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct StepFinishedEvent {
  pub test_id: TestId,
  /// See [`StepStartedEvent::project`].
  pub project: String,
  pub step_id: String,
  pub title: String,
  pub category: StepCategory,
  pub duration: Duration,
  pub error: Option<String>,
  /// Arbitrary metadata attached to this step (e.g. BDD keyword/text).
  pub metadata: Option<serde_json::Value>,
  /// Annotations the step recorded while it ran (`step.skip()`).
  pub annotations: Vec<TestAnnotation>,
}

/// One chunk a test wrote while it ran, delivered as it happens.
#[derive(Debug, Clone)]
pub struct TestOutputEvent {
  pub test_id: TestId,
  /// See [`StepStartedEvent::project`].
  pub project: String,
  /// `true` for stderr, `false` for stdout.
  pub stderr: bool,
  pub text: String,
}

/// How a whole run ended. Mirrors Playwright's `FullResult.status`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunStatus {
  #[default]
  Passed,
  Failed,
  TimedOut,
  Interrupted,
}

impl RunStatus {
  #[must_use]
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Passed => "passed",
      Self::Failed => "failed",
      Self::TimedOut => "timedout",
      Self::Interrupted => "interrupted",
    }
  }

  /// Parse back from [`Self::as_str`]. Anything unrecognised reads as
  /// `passed` — the only statuses a producer emits are these four, and
  /// inventing a failure from a typo would fail a green run.
  #[must_use]
  pub fn parse(s: &str) -> Self {
    match s {
      "failed" => Self::Failed,
      "timedout" | "timedOut" => Self::TimedOut,
      "interrupted" => Self::Interrupted,
      _ => Self::Passed,
    }
  }
}

/// Events emitted during a test run.
#[derive(Debug, Clone)]
pub enum ReporterEvent {
  /// The entire run is starting.
  RunStarted {
    total_tests: usize,
    num_workers: u32,
    /// Arbitrary metadata from config (Playwright's `metadata` field).
    metadata: serde_json::Value,
    /// Wall-clock start of the run — the `stats.startTime` every
    /// serialized report carries.
    start_time: std::time::SystemTime,
    /// The run's `FullConfig` and its whole `Suite` tree — Playwright's
    /// `onConfigure(config)` and `onBegin(suite)` arguments, resolved
    /// once by the runner so every reporter reads the same tree.
    preamble: Arc<api::RunPreamble>,
  },
  /// A worker has been spawned.
  WorkerStarted { worker_id: u32 },
  /// A test is about to execute.
  TestStarted {
    test_id: TestId,
    /// See [`StepStartedEvent::project`].
    project: String,
    attempt: u32,
    /// As the test declares them, with their `@`.
    tags: Vec<String>,
    /// Worker running it. A UI that follows a live trace needs it: the
    /// in-progress trace files live in that worker's artifacts directory.
    worker_id: u32,
  },
  /// A step within a test has started (real-time, emitted during execution).
  StepStarted(Arc<StepStartedEvent>),
  /// A step within a test has finished (real-time, emitted during execution).
  StepFinished(Arc<StepFinishedEvent>),
  /// A test wrote to stdout/stderr. Emitted as the write happens so a
  /// live reporter or UI can stream it; the same text is also replayed
  /// in bulk on [`Self::TestFinished`].
  TestOutput(Arc<TestOutputEvent>),
  /// A test finished (pass, fail, skip, etc.).
  ///
  /// Shared rather than cloned: an outcome carries the attempt's
  /// screenshots and step tree, and the bus hands it to every
  /// subscriber and every reporter within one.
  TestFinished { outcome: Arc<TestOutcome> },
  /// An error that belongs to no single test — a config failure, a
  /// worker that died, a global-setup throw, or a worker fixture teardown
  /// failure. Mirrors Playwright 1.60's `Reporter.onError(error, workerInfo?)`.
  RunError {
    error: Box<crate::model::TestFailure>,
    worker_info: Option<Box<api::WorkerInfo>>,
  },
  /// A hook that belongs to the run rather than to a test, such as a
  /// Cucumber `BeforeAll`, has run on a worker.
  RunHookFinished(Arc<RunHookOutcome>),
  /// A worker has shut down.
  WorkerFinished { worker_id: u32 },
  /// The entire run completed.
  RunFinished {
    total: usize,
    passed: usize,
    failed: usize,
    skipped: usize,
    flaky: usize,
    duration: Duration,
    status: RunStatus,
  },
}

/// How a hook of the run went.
#[derive(Debug, Clone)]
pub struct RunHookOutcome {
  /// Which hook, as [`crate::model::TestPlan::documents`] calls it.
  pub hook_id: String,
  pub project: String,
  pub worker_id: u32,
  pub error: Option<String>,
  pub start_time: std::time::SystemTime,
  pub duration: Duration,
  pub attachments: Vec<crate::model::Attachment>,
}

/// A reporter's edits to the corpus, from Playwright's
/// `Reporter.preprocess({ config, suite, testRun })`. The reporter is
/// handed the whole tree before the run and may drop cases from it or
/// annotate them; `TestRun.skipSharding()` says the reporter has taken
/// sharding over itself.
#[derive(Debug, Default, Clone)]
pub struct TestRunEdits {
  /// Stable case ids to drop from the run (`TestRun.exclude`).
  pub excluded: Vec<String>,
  /// Annotations to apply before a case runs — `TestRun.skip`,
  /// `fixme` and `fail`, keyed by stable case id.
  pub annotations: Vec<(String, TestAnnotation)>,
  /// `TestRun.skipSharding()`: the run's `--shard` is not applied.
  pub skip_sharding: bool,
}

// ── Reporter Trait ──

/// Trait that all reporters implement.
#[async_trait::async_trait]
pub trait Reporter: Send + Sync {
  /// Called for every event.
  async fn on_event(&mut self, event: &ReporterEvent);

  /// Called on run-level or worker-level errors, with the originating
  /// [`api::WorkerInfo`] when the error came from a worker (Playwright 1.60's
  /// `Reporter.onError(error, workerInfo?)`). Default impl is a no-op so
  /// existing reporters remain source-compatible.
  async fn on_error(&mut self, _error: &crate::model::TestFailure, _worker_info: Option<&api::WorkerInfo>) {}

  /// Called after the run to finalize output (write files, close streams).
  async fn finalize(&mut self) -> Result<(), ReportError> {
    Ok(())
  }

  /// Playwright's `Reporter.preprocess`: the reporter sees the corpus
  /// before the run and may edit it. Unlike every other callback, an
  /// error here is NOT swallowed — a half-applied edit must not reach
  /// the workers.
  ///
  /// # Errors
  ///
  /// Whatever the reporter raised, which aborts the run.
  async fn preprocess(&mut self, _preamble: &api::RunPreamble, _edits: &mut TestRunEdits) -> Result<(), String> {
    Ok(())
  }

  /// How this reporter says the run ended, when it says so at all.
  /// Playwright's `onEnd` may return `{ status }`, and its multiplexer
  /// lets that overwrite the run's own verdict — the last reporter to
  /// answer wins. Read once, after [`Self::finalize`].
  fn status_override(&self) -> Option<RunStatus> {
    None
  }

  /// Whether this reporter writes to the terminal. Playwright's
  /// `printsToStdio()`: when nothing in a set does, a line (or dot,
  /// under CI) reporter goes in FRONT of the set so the run is not
  /// silent — first, so a reporter that stalls in its finalize cannot
  /// swallow the output.
  fn prints_to_stdio(&self) -> bool {
    false
  }

  /// Whether it follows the steps of a test while it runs. Every assertion is one, so a
  /// run where nobody does goes without [`ReporterEvent::StepStarted`] and
  /// [`ReporterEvent::StepFinished`]. The steps are in the test's outcome either way.
  fn follows_steps(&self) -> bool {
    true
  }

  /// Whether the steps of an attempt are to have its assertions. A test may make a million,
  /// and to note one down costs many times what it takes to check it.
  fn reads_assertions(&self) -> bool {
    true
  }

  /// Whether it looks at the tests of the [`api::RunPreamble`]. In a run where nobody does,
  /// their tree is not made, and it is empty.
  fn reads_preamble(&self) -> bool {
    true
  }
}

// ── Reporter Set (multiplexer) ──

/// Multiplexes events to multiple reporters.
#[derive(Default)]
pub struct ReporterSet {
  reporters: Vec<Box<dyn Reporter>>,
  /// What is kept from them.
  secrets: crate::redact::Redactor,
}

impl ReporterSet {
  #[must_use]
  pub fn new(reporters: Vec<Box<dyn Reporter>>) -> Self {
    Self {
      reporters,
      ..Self::default()
    }
  }

  /// Keep the values of these `(name, value)` pairs from every reporter.
  #[must_use]
  pub fn without_secrets(mut self, secrets: &[(String, String)]) -> Self {
    self.secrets = crate::redact::Redactor::new(secrets.iter().cloned());
    self
  }

  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.reporters.is_empty()
  }

  /// Whether any of them follows steps as they happen.
  #[must_use]
  pub fn follows_steps(&self) -> bool {
    self.reporters.iter().any(|reporter| reporter.follows_steps())
  }

  #[must_use]
  pub fn reads_assertions(&self) -> bool {
    self.reporters.iter().any(|reporter| reporter.reads_assertions())
  }

  /// Whether a reporter in the set looks at the run's preamble.
  #[must_use]
  pub fn reads_preamble(&self) -> bool {
    self.reporters.iter().any(|reporter| reporter.reads_preamble())
  }

  /// Append an additional reporter (e.g., NAPI `ResultCollector`).
  pub fn add(&mut self, reporter: Box<dyn Reporter>) {
    self.reporters.push(reporter);
  }

  /// Replace all reporters with a new set.
  pub fn replace(&mut self, reporters: Vec<Box<dyn Reporter>>) {
    self.reporters = reporters;
  }

  pub async fn emit(&mut self, event: &ReporterEvent) {
    let event = &*secrets::without_secrets(event, &self.secrets);
    for reporter in &mut self.reporters {
      reporter.on_event(event).await;
      if let ReporterEvent::RunError { error, worker_info } = event {
        reporter.on_error(error, worker_info.as_deref()).await;
      }
    }
  }

  pub async fn finalize(&mut self) {
    for reporter in &mut self.reporters {
      if let Err(e) = reporter.finalize().await {
        tracing::error!("reporter finalize error: {e}");
      }
    }
    base::flush_stdout();
  }

  /// Whether anything in the set writes to the terminal. Playwright's
  /// multiplexer answers the same way — `some`, not `all`.
  #[must_use]
  pub fn prints_to_stdio(&self) -> bool {
    self.reporters.iter().any(|r| r.prints_to_stdio())
  }

  /// Let every reporter edit the corpus before the run. Errors
  /// propagate: Playwright's multiplexer deliberately does not swallow
  /// a `preprocess` throw.
  ///
  /// # Errors
  ///
  /// The first reporter error, verbatim.
  pub async fn preprocess(&mut self, preamble: &api::RunPreamble, edits: &mut TestRunEdits) -> Result<(), String> {
    for reporter in &mut self.reporters {
      reporter.preprocess(preamble, edits).await?;
    }
    Ok(())
  }

  /// The run status the reporters between them decided on, if any.
  /// Playwright's multiplexer overwrites `result.status` with each
  /// reporter's returned one in turn, so the last answer wins.
  #[must_use]
  pub fn status_override(&self) -> Option<RunStatus> {
    self.reporters.iter().filter_map(|r| r.status_override()).next_back()
  }
}

// ── Event Bus ──

/// Builder for constructing an `EventBus` with registered subscribers.
///
/// Register all subscribers before calling `build()`. Once built, the bus
/// is immutable — no new subscribers can be added. This ensures workers
/// (which clone the bus) fan out to a fixed set of consumers.
pub struct EventBusBuilder {
  subscribers: Vec<Subscriber>,
}

struct Subscriber {
  sender: mpsc::UnboundedSender<ReporterEvent>,
  closed: Arc<tokio::sync::Notify>,
  reads: Reads,
}

impl Default for EventBusBuilder {
  fn default() -> Self {
    Self::new()
  }
}

impl EventBusBuilder {
  #[must_use]
  pub fn new() -> Self {
    Self {
      subscribers: Vec::new(),
    }
  }

  /// Register a subscriber. Returns a `Subscription` (the receiving end).
  /// Must be called before `build()`.
  pub fn subscribe(&mut self) -> Subscription {
    let (sender, rx) = mpsc::unbounded_channel();
    let closed = Arc::new(tokio::sync::Notify::new());
    self.subscribers.push(Subscriber {
      sender,
      closed: Arc::clone(&closed),
      reads: Reads {
        steps: true,
        assertions: true,
        preamble: true,
      },
    });
    Subscription { rx, closed }
  }

  /// [`Self::subscribe`] for the reporters of a set, which get the events of steps only
  /// if one of them follows those.
  pub fn subscribe_reporters(&mut self, reporters: &ReporterSet) -> Subscription {
    let (sender, rx) = mpsc::unbounded_channel();
    let closed = Arc::new(tokio::sync::Notify::new());
    self.subscribers.push(Subscriber {
      sender,
      closed: Arc::clone(&closed),
      reads: Reads {
        steps: reporters.follows_steps(),
        assertions: reporters.reads_assertions(),
        preamble: reporters.reads_preamble(),
      },
    });
    Subscription { rx, closed }
  }

  /// Finalize the bus. No more subscribers can be added after this.
  #[must_use]
  pub fn build(self) -> EventBus {
    let has_subscribers = !self.subscribers.is_empty();
    EventBus {
      inner: Arc::new(EventBusInner {
        has_subscribers,
        reads: Reads {
          steps: self.subscribers.iter().any(|subscriber| subscriber.reads.steps),
          assertions: self.subscribers.iter().any(|subscriber| subscriber.reads.assertions),
          preamble: self.subscribers.iter().any(|subscriber| subscriber.reads.preamble),
        },
        subscribers: std::sync::RwLock::new(self.subscribers),
      }),
    }
  }
}

/// The receiving end of a subscriber channel.
pub struct Subscription {
  pub rx: mpsc::UnboundedReceiver<ReporterEvent>,
  /// The bus was closed: nothing comes after what is in `rx`.
  closed: Arc<tokio::sync::Notify>,
}

/// Fan-out event bus. Workers clone this and call `emit()` — events are
/// delivered to all subscribers registered at build time.
///
/// Clone is cheap (Arc internals). All clones share the same subscriber list.
#[derive(Clone)]
pub struct EventBus {
  inner: Arc<EventBusInner>,
}

/// What of a run a subscriber has a use for, beside what all of them do.
#[derive(Clone, Copy)]
struct Reads {
  steps: bool,
  assertions: bool,
  preamble: bool,
}

struct EventBusInner {
  has_subscribers: bool,
  reads: Reads,
  /// Subscriber channels — frozen after build. Read-only during emit (no lock needed).
  /// `close()` swaps to empty Vec via `std::sync::RwLock` (write only on shutdown).
  subscribers: std::sync::RwLock<Vec<Subscriber>>,
}

impl EventBus {
  #[must_use]
  pub fn has_subscribers(&self) -> bool {
    self.inner.has_subscribers
  }

  /// Whether the events of steps go to anybody. To make one costs more than most of the
  /// assertions they are about, so ask first.
  #[must_use]
  pub fn follows_steps(&self) -> bool {
    self.inner.reads.steps
  }

  /// Whether anybody reads the assertions among the steps of an attempt.
  #[must_use]
  pub fn reads_assertions(&self) -> bool {
    self.inner.reads.assertions
  }

  /// The preamble that `make` makes: with the tests, if a reporter looks at them.
  pub(crate) fn preamble(&self, make: impl FnOnce(bool) -> api::RunPreamble) -> Arc<api::RunPreamble> {
    Arc::new(make(self.inner.reads.preamble))
  }

  /// Emit an event to all subscribers. Lock-free read path — `RwLock::read()` never
  /// blocks other readers. Only `close()` takes a write lock (once, at shutdown).
  pub fn emit(&self, event: ReporterEvent) {
    if !self.inner.has_subscribers {
      return;
    }
    // The list is only ever read or cleared whole, so a panic while the
    // lock was held cannot have left it half-written.
    let subs = self
      .inner
      .subscribers
      .read()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    let is_step = matches!(event, ReporterEvent::StepStarted(_) | ReporterEvent::StepFinished(_));
    let mut takers = subs.iter().filter(|subscriber| subscriber.reads.steps || !is_step);
    let Some(mut taker) = takers.next() else {
      return;
    };
    for next in takers {
      let _ = taker.sender.send(event.clone());
      taker = next;
    }
    let _ = taker.sender.send(event);
  }

  /// Explicitly close all sender channels.
  pub fn close(&self) {
    let mut subscribers = self
      .inner
      .subscribers
      .write()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    for subscriber in subscribers.drain(..) {
      subscriber.closed.notify_one();
    }
  }
}

// ── Reporter Driver ──

/// Standalone consumer that drains a `Subscription` and drives a `ReporterSet`.
/// Decoupled from test execution — can run as an independent tokio task.
///
/// Spawn this with `tokio::spawn(driver.run())`. When the event bus is dropped
/// (all senders gone), the subscription channel closes, the driver finalizes
/// all reporters, and returns the `ReporterSet` for potential reuse.
pub struct ReporterDriver {
  reporters: ReporterSet,
  subscription: Subscription,
}

/// How long a run may be ahead of what its reporters show, which nobody sees.
const PAUSE: Duration = Duration::from_millis(10);

impl ReporterDriver {
  #[must_use]
  pub fn new(reporters: ReporterSet, subscription: Subscription) -> Self {
    Self {
      reporters,
      subscription,
    }
  }

  /// Consume events until the channel closes, finalize reporters, return them.
  pub async fn run(mut self) -> ReporterSet {
    while let Some(event) = self.subscription.rx.recv().await {
      self.reporters.emit(&event).await;
      while let Ok(event) = self.subscription.rx.try_recv() {
        self.reporters.emit(&event).await;
      }
      base::flush_stdout();
      if self.subscription.rx.is_closed() {
        continue;
      }
      // Whoever reports to a task that waits has to wake it, which takes longer than a
      // short test does. What comes in the meantime waits in the channel.
      tokio::select! {
        () = tokio::time::sleep(PAUSE) => {},
        () = self.subscription.closed.notified() => {},
      }
    }
    self.reporters.finalize().await;
    self.reporters
  }
}

// ── Host-provided reporters ──

/// Builds a reporter for a name the built-in factory does not answer
/// to. Playwright's `loadReporter`: a reporter description that is not
/// a built-in name is a module path, and the module's default export is
/// the reporter class.
///
/// Registered before the run, so loading — resolving, bundling,
/// compiling, instantiating — happens where it can fail loudly, and
/// [`ReporterFactory::create`] itself is the synchronous hand-off
/// `create_reporters` needs.
pub trait ReporterFactory: Send + Sync {
  /// The reporter `entry` names, or `None` when this factory does not
  /// own the name.
  fn create(
    &self,
    entry: &crate::config::ReporterConfig,
    config: &crate::config::TestConfig,
    mode: ReporterMode,
  ) -> Option<Box<dyn Reporter>>;
}

static REPORTER_FACTORY: std::sync::RwLock<Option<Arc<dyn ReporterFactory>>> = std::sync::RwLock::new(None);

/// Install the factory consulted for every reporter name outside
/// [`REPORTER_NAMES`]. Replaces any previous one.
pub fn set_reporter_factory(factory: Arc<dyn ReporterFactory>) {
  if let Ok(mut slot) = REPORTER_FACTORY.write() {
    *slot = Some(factory);
  }
}

/// The installed factory, if a host registered one.
#[must_use]
pub fn reporter_factory() -> Option<Arc<dyn ReporterFactory>> {
  REPORTER_FACTORY.read().ok().and_then(|slot| slot.clone())
}

/// What a set of reporters is being built for. Playwright's `mode`:
/// only a real run gets a fallback terminal reporter put in front —
/// merging shards prints its own summary and must not gain one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReporterMode {
  #[default]
  Test,
  Merge,
}

// ── Factory ──

/// Unified reporter factory. Creates reporters from `names`, resolving
/// each one's output path and options against `config`.
///
/// `names` is passed separately from `config.reporter` because a caller
/// may run one set of reporters over a config that declares another
/// (the test server drives per-request reporters).
#[must_use]
pub fn create_reporters_pub(
  names: &[crate::config::ReporterConfig],
  config: &crate::config::TestConfig,
) -> ReporterSet {
  create_reporters(names, config)
}

/// [`create_reporters_pub`] for a caller that is not running tests.
#[must_use]
pub fn create_reporters_mode(
  names: &[crate::config::ReporterConfig],
  config: &crate::config::TestConfig,
  mode: ReporterMode,
) -> ReporterSet {
  build_reporters(names, config, mode)
}

/// Every reporter name the factory answers to, with the aliases that
/// map onto it. Used by the factory and by the CLI's `--reporter`
/// validation, so an unknown name is caught with the list in hand
/// rather than silently dropped.
pub const REPORTER_NAMES: &[&str] = &[
  "list",
  "line",
  "dot",
  "failures",
  "json",
  "junit",
  "github",
  "null",
  "tap",
  "tap-flat",
  "teamcity",
  "progress",
  "rerun",
  #[cfg(feature = "reports")]
  "allure",
  #[cfg(feature = "reports")]
  "ctrf",
  #[cfg(feature = "reports")]
  "markdown",
  #[cfg(feature = "reports")]
  "perfetto",
  #[cfg(feature = "shards")]
  "blob",
  #[cfg(feature = "shards")]
  "stream",
];

/// The `shardIndex` / `shardTotal` options a sharded run gives its blob
/// and stream reporters (`--shard` fills them in).
#[cfg(feature = "shards")]
fn shard_option(opts: &std::collections::BTreeMap<String, serde_json::Value>) -> Option<(u32, u32)> {
  let read = |snake: &str, camel: &str| {
    opts
      .get(snake)
      .or_else(|| opts.get(camel))
      .and_then(serde_json::Value::as_u64)
      .and_then(|v| u32::try_from(v).ok())
  };
  Some((read("shard_index", "shardIndex")?, read("shard_total", "shardTotal")?))
}

pub(crate) fn create_reporters(
  names: &[crate::config::ReporterConfig],
  config: &crate::config::TestConfig,
) -> ReporterSet {
  build_reporters(names, config, ReporterMode::Test)
}

/// A built-in reporter that writes to the terminal, or none at all.
fn console_reporter(
  entry: &crate::config::ReporterConfig,
  config: &crate::config::TestConfig,
) -> Option<Box<dyn Reporter>> {
  let term = || term::Term::new(entry, config);
  Some(match entry.name.as_str() {
    "terminal" | "list" | "bdd" | "default" | "" => Box::new(list::ListReporter::configured(entry, config)),
    "line" => Box::new(line::LineReporter::new(term())),
    "dot" => Box::new(dot::DotReporter::new(term())),
    "failures" => Box::new(failures::FailuresReporter::new(term())),
    "null" | "empty" => Box::new(empty::EmptyReporter),
    "github" => {
      // Wraps the list reporter so users see human-readable output AND the
      // CI annotations from a single flag.
      let inner = Box::new(list::ListReporter::configured(entry, config));
      let mut reporter = github::GithubReporter::new(inner, term());
      if let Some(force) = entry.options.get("enabled").and_then(serde_json::Value::as_bool) {
        reporter = reporter.with_enabled(force);
      }
      Box::new(reporter)
    },
    "tap" => Box::new(tap::TapReporter::new(tap::TapStyle::Nested)),
    "tap-flat" => Box::new(tap::TapReporter::new(tap::TapStyle::Flat)),
    "teamcity" => Box::new(teamcity::TeamCityReporter::new()),
    "progress" => Box::new(progress::ProgressReporter::new(term())),
    _ => return None,
  })
}

/// A built-in reporter that writes a document or a stream to a file.
fn document_reporter(
  entry: &crate::config::ReporterConfig,
  config: &crate::config::TestConfig,
) -> Option<Box<dyn Reporter>> {
  let output_dir = config.output_dir.as_path();
  let opts = &entry.options;
  let out = |default_name: &str| base::resolve_output_file(&entry.name, opts, output_dir, default_name);
  Some(match entry.name.as_str() {
    "json" => Box::new(
      json::JsonReporter::new(out("results.json"))
        .with_config(config)
        .with_only_failures(base::bool_option(opts, "json", "onlyFailures")),
    ),
    "junit" => Box::new(
      junit::JUnitReporter::new(out("junit.xml"))
        .with_include_project_in_test_name(base::bool_option(opts, "junit", "includeProjectInTestName"))
        .with_include_retries(base::bool_option(opts, "junit", "includeRetries"))
        .with_strip_ansi(base::bool_option(opts, "junit", "stripANSIControlSequences"))
        .with_omit_tags(base::bool_option(opts, "junit", "omitTags"))
        .with_file_root(base::bool_option(opts, "junit", "addFileAttribute").then(|| {
          let root = std::env::var(format!("{}_JUNIT_FILE_ROOT", product().env)).ok();
          crate::identity::root(config).join(root.or_else(|| base::str_option(opts, "fileRoot")).unwrap_or_default())
        }))
        .with_only_failures(base::bool_option(opts, "junit", "onlyFailures"))
        .with_suite_id(base::str_option(opts, "suiteId").unwrap_or_default())
        .with_suite_name(base::str_option(opts, "suiteName").unwrap_or_default()),
    ),
    #[cfg(feature = "shards")]
    "blob" => {
      // `path` is the historical option name; `outputFile` is the one
      // every other file reporter takes. A shard writes its own file,
      // so shards collected into one directory do not overwrite each
      // other.
      let shard = shard_option(opts);
      let default_name = shard.map_or_else(
        || "report.zip".to_string(),
        |(current, _)| format!("report-{current}.zip"),
      );
      let explicit_file = base::str_option(opts, "path").is_some()
        || base::str_option(opts, "outputFile").is_some()
        || base::str_option(opts, "output_file").is_some();
      let path = base::str_option(opts, "path").map_or_else(|| out(&default_name), std::path::PathBuf::from);
      let mut reporter = blob::BlobReporter::new(path).with_clean_output_dir(!explicit_file && shard.is_none());
      if let Some((current, total)) = shard {
        reporter = reporter.with_shard(current, total);
      }
      Box::new(reporter)
    },
    #[cfg(feature = "shards")]
    "stream" => {
      let target = std::env::var(format!("{}_STREAM_OUTPUT_FILE", product().env))
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| base::str_option(opts, "outputFile"))
        .or_else(|| base::str_option(opts, "output_file"))
        .unwrap_or_default();
      let mut reporter = stream::StreamReporter::new(stream::StreamTarget::parse(&target), output_dir);
      if let Some((current, total)) = shard_option(opts) {
        reporter = reporter.with_shard(current, total);
      }
      Box::new(reporter)
    },
    #[cfg(feature = "reports")]
    "ctrf" => Box::new(ctrf::CtrfReporter::new(out("ctrf-report.json"))),
    #[cfg(feature = "reports")]
    "markdown" => Box::new(markdown::MarkdownReporter::new(out("report.md"))),
    #[cfg(feature = "reports")]
    "perfetto" => Box::new(
      perfetto::PerfettoReporter::new(out("perfetto.json")).with_root_dir(config.test_dir.as_deref().unwrap_or(".")),
    ),
    #[cfg(feature = "reports")]
    "allure" => {
      let dir = base::str_option(opts, "output_dir")
        .or_else(|| base::str_option(opts, "outputDir"))
        .map_or_else(|| output_dir.join("allure-results"), std::path::PathBuf::from);
      let mut reporter = allure::AllureReporter::new(dir);
      if let Some(title) = base::str_option(opts, "suite_title").or_else(|| base::str_option(opts, "suiteTitle")) {
        reporter = reporter.with_suite_title(title);
      }
      Box::new(reporter)
    },
    "rerun" => Box::new(rerun::RerunReporter::new(out("@rerun.txt"))),
    _ => return None,
  })
}

fn build_reporters(
  names: &[crate::config::ReporterConfig],
  config: &crate::config::TestConfig,
  mode: ReporterMode,
) -> ReporterSet {
  let output_dir = config.output_dir.as_path();
  if names.len() == 1 && matches!(names[0].name.as_str(), "none" | "null" | "empty") {
    return ReporterSet::default();
  }

  let factory = reporter_factory();
  let mut reporters: Vec<Box<dyn Reporter>> = Vec::new();

  for entry in names {
    if let Some(reporter) = console_reporter(entry, config)
      .or_else(|| document_reporter(entry, config))
      .or_else(|| factory.as_ref().and_then(|f| f.create(entry, config, mode)))
    {
      reporters.push(reporter);
    } else {
      tracing::warn!(
        "unknown reporter '{}' — known reporters: {}",
        entry.name,
        REPORTER_NAMES.join(", ")
      );
    }
  }

  if reporters.is_empty() {
    let list = crate::config::ReporterConfig::named("list");
    reporters.push(Box::new(list::ListReporter::configured(&list, config)));
  } else if mode == ReporterMode::Test && !reporters.iter().any(|r| r.prints_to_stdio()) {
    // Playwright `runner/reporters.ts::createReporters`: nothing in the
    // set writes to the terminal, so a run would be silent. Line off
    // CI, dot on it, and FIRST — a reporter that stalls in `onEnd`
    // must not be able to swallow the output.
    let ci = std::env::var_os("CI").is_some();
    let entry = crate::config::ReporterConfig::named(if ci { "dot" } else { "line" });
    reporters.splice(0..0, console_reporter(&entry, config));
  }

  // Two reporters drawing on the same terminal produce unreadable output,
  // and `line` in particular rewrites the last line it printed — which
  // another reporter may have replaced. Playwright refuses the same
  // combination; warn rather than drop one, since the user asked for both.
  let stdio: Vec<&str> = names
    .iter()
    .map(|entry| entry.name.as_str())
    .filter(|name| {
      matches!(
        *name,
        "terminal"
          | "list"
          | "bdd"
          | "default"
          | ""
          | "line"
          | "dot"
          | "failures"
          | "progress"
          | "github"
          | "tap"
          | "tap-flat"
      )
    })
    .collect();
  if stdio.len() > 1 {
    tracing::warn!(
      "several reporters write to the terminal ({}) — their output will interleave; keep one and give the others a file",
      stdio.join(", ")
    );
  }

  // Always add the rerun reporter so @rerun.txt is available for --last-failed.
  let has_rerun = names.iter().any(|c| c.name == "rerun");
  if !has_rerun {
    reporters.push(Box::new(rerun::RerunReporter::new(output_dir.join("@rerun.txt"))));
  }

  ReporterSet::new(reporters).without_secrets(&config.secrets)
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;
  use std::sync::Arc;

  use super::*;
  use crate::config::{ReporterConfig, TestConfig};
  use crate::model::{TestId, TestOutcome, TestStatus};

  #[test]
  fn failures_reporter_is_registered_and_writes_to_stdio() {
    assert!(REPORTER_NAMES.contains(&"failures"));
    let cfg = TestConfig::default();
    let entry = ReporterConfig {
      name: "failures".into(),
      options: BTreeMap::new(),
    };
    let set = create_reporters_pub(&[entry], &cfg);
    assert!(set.prints_to_stdio());
  }

  #[tokio::test]
  async fn document_reporters_parse_camel_and_snake_only_failures() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = TestConfig {
      output_dir: dir.path().to_path_buf(),
      ..TestConfig::default()
    };

    let mut json_opts = BTreeMap::new();
    json_opts.insert("onlyFailures".into(), serde_json::json!(true));
    let mut junit_opts = BTreeMap::new();
    junit_opts.insert("only_failures".into(), serde_json::json!(true));

    let mut set = create_reporters_mode(
      &[
        ReporterConfig {
          name: "json".into(),
          options: json_opts,
        },
        ReporterConfig {
          name: "junit".into(),
          options: junit_opts,
        },
      ],
      &cfg,
      ReporterMode::Merge,
    );

    let pass = Arc::new(TestOutcome {
      test_id: TestId {
        file: "a.spec.ts".into(),
        name: "passing test".into(),
        ..Default::default()
      },
      status: TestStatus::Passed,
      ..Default::default()
    });
    let fail = Arc::new(TestOutcome {
      test_id: TestId {
        file: "a.spec.ts".into(),
        name: "failing test".into(),
        ..Default::default()
      },
      status: TestStatus::Failed,
      ..Default::default()
    });
    set.emit(&ReporterEvent::TestFinished { outcome: pass }).await;
    set.emit(&ReporterEvent::TestFinished { outcome: fail }).await;
    set.finalize().await;

    let json_text = std::fs::read_to_string(dir.path().join("results.json")).expect("json");
    assert!(!json_text.contains("passing test"), "{json_text}");
    assert!(json_text.contains("failing test"), "{json_text}");

    let junit_text = std::fs::read_to_string(dir.path().join("junit.xml")).expect("junit");
    assert!(!junit_text.contains("passing test"), "{junit_text}");
    assert!(junit_text.contains("failing test"), "{junit_text}");
  }

  /// A reporter that is content with what a test comes to.
  struct Ends;

  #[async_trait::async_trait]
  impl Reporter for Ends {
    fn follows_steps(&self) -> bool {
      false
    }

    async fn on_event(&mut self, _: &ReporterEvent) {}
  }

  fn step() -> ReporterEvent {
    ReporterEvent::StepFinished(Arc::new(StepFinishedEvent {
      test_id: crate::model::TestInfo::new_anonymous().test_id,
      project: String::new(),
      step_id: "expect@1".into(),
      title: "Expect".into(),
      category: crate::model::StepCategory::Expect,
      duration: Duration::ZERO,
      error: None,
      metadata: None,
      annotations: Vec::new(),
    }))
  }

  #[test]
  fn steps_go_to_those_who_follow_them() {
    let content = ReporterSet::new(vec![Box::new(Ends)]);
    let mut builder = EventBusBuilder::new();
    let mut ends = builder.subscribe_reporters(&content);
    assert!(!builder.build().follows_steps());

    let mut builder = EventBusBuilder::new();
    let (mut first, mut all) = (builder.subscribe_reporters(&content), builder.subscribe());
    let bus = builder.build();
    assert!(bus.follows_steps());
    bus.emit(step());
    bus.emit(ReporterEvent::WorkerStarted { worker_id: 1 });
    assert!(matches!(first.rx.try_recv(), Ok(ReporterEvent::WorkerStarted { .. })));
    assert!(matches!(all.rx.try_recv(), Ok(ReporterEvent::StepFinished(_))));
    assert!(matches!(all.rx.try_recv(), Ok(ReporterEvent::WorkerStarted { .. })));
    assert!(first.rx.try_recv().is_err() && all.rx.try_recv().is_err() && ends.rx.try_recv().is_err());
  }
}
