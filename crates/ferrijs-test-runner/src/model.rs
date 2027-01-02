//! Core test model types: `TestId`, `TestCase`, `TestSuite`, `TestPlan`, `TestOutcome`,
//! `TestInfo`, `TestStep`, `SuiteMode`.

use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::Mutex;

use crate::fixture::FixturePool;
use crate::reporter::EventBus;
pub use crate::scope::{EachHook, Grouping, Hooks, ScopeLifetime, SuiteScope};

// ── Test Identity ──

/// Where a test stands that a test file has from a module it imports.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Origin {
  /// The module. [`TestId::line`] and [`TestId::column`] are in it.
  pub file: String,
  /// The line and the column where the test file calls the function that declares the test.
  /// `None` for a test at the top of the module.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub called_at: Option<(usize, usize)>,
}

/// Globally unique test identifier.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct TestId {
  pub repeat_each_index: u32,
  pub file: String,
  pub suite: Option<String>,
  pub name: String,
  /// Source line number (used by rerun reporter for `file:line` output).
  pub line: Option<usize>,
  /// Source column, when the discovery layer parsed one. Reporters that
  /// mirror Playwright's JSON report emit `{file, line, column}` triples.
  pub column: Option<usize>,
  /// `file` relative to the config root, `/`-separated. `file` is
  /// relative to the working directory, which differs between machines
  /// and invocations, so identity ([`Self::stable_id`]) hashes this
  /// instead. `None` until [`TestPlan::anchor`] has run.
  pub root_path: Option<String>,
  /// Where it stands, if not in `file`.
  pub origin: Option<Arc<Origin>>,
}

impl TestId {
  /// The file that [`Self::line`] is in. [`Self::file`] is the one the test belongs to.
  #[must_use]
  pub fn source_file(&self) -> &str {
    self.origin.as_ref().map_or(&self.file, |origin| &origin.file)
  }

  /// Stable full name for display.
  ///
  /// Rendered from [`Self::title_path`], so what a reporter prints and
  /// what a step's title path continues can never disagree: one nested
  /// `describe` per segment, joined for display with ` > `.
  #[must_use]
  pub fn full_name(&self) -> String {
    let mut name =
      String::with_capacity(self.file.len() + self.suite.as_ref().map_or(0, String::len) + self.name.len() + 8);
    for (index, title) in self.titles().enumerate() {
      if index > 0 {
        name.push_str(" > ");
      }
      name.push_str(title);
    }
    name
  }

  #[must_use]
  pub fn execution_key(&self) -> String {
    let name = self.full_name();
    if self.repeat_each_index == 0 {
      name
    } else {
      format!("{name} (repeat:{})", self.repeat_each_index)
    }
  }

  /// File path with optional line number (e.g., `features/login.feature:15`).
  #[must_use]
  pub fn file_location(&self) -> String {
    match self.line {
      Some(line) => format!("{}:{}", self.source_file(), line),
      None => self.source_file().to_owned(),
    }
  }

  /// The title path a UI shows: file, then each enclosing suite, then the
  /// test's own name.
  ///
  /// The ONE derivation. `testInfo.titlePath`, `stepInfo.titlePath`,
  /// [`Self::full_name`] and [`Self::stable_id`] all read it, so a
  /// nested `describe` is one segment for every consumer. A suite id is
  /// `file::outer::inner`; a file-level suite carries the file itself,
  /// which would otherwise print twice.
  #[must_use]
  pub fn title_path(&self) -> Vec<String> {
    self.titles().map(ToOwned::to_owned).collect()
  }

  /// [`Self::title_path`] without a copy of it.
  pub fn titles(&self) -> impl Iterator<Item = &str> {
    let suites = self.suite.as_deref().filter(|suite| *suite != self.file).map(|suite| {
      let inside = suite
        .strip_prefix(self.file.as_str())
        .and_then(|rest| rest.strip_prefix("::"));
      inside.unwrap_or(suite).split("::")
    });
    std::iter::once(self.file.as_str())
      .chain(suites.into_iter().flatten())
      .chain(std::iter::once(self.name.as_str()))
  }

  /// The file as identity sees it: relative to the config root once the
  /// plan is anchored, the working-directory path before.
  #[must_use]
  pub fn anchored_file(&self) -> &str {
    self.root_path.as_deref().unwrap_or(&self.file)
  }

  /// Short, stable, filesystem- and URL-safe identity for this test in
  /// `project`.
  ///
  /// Shaped exactly like Playwright's
  /// (`suiteUtils.ts::bindFileSuiteToProject`): the file's hash, a dash,
  /// then the hash of the project-qualified title path. Two things
  /// depend on it being this and not a display name — a live trace is
  /// found on disk by `<testId>.json`, and a UI asks to run tests by id.
  #[must_use]
  pub fn stable_id(&self, project: &str) -> String {
    let file = self.anchored_file();
    let file_id = file_digest(file);
    let mut expression = format!("[project={project}]{file}");
    for title in self.titles().skip(1) {
      expression.push('\u{1e}');
      expression.push_str(title);
    }
    if self.repeat_each_index > 0 {
      use std::fmt::Write;
      let _ = write!(expression, " (repeat:{})", self.repeat_each_index);
    }
    let test_id = crate::identity::sha1_hex(expression.as_bytes());
    format!("{}-{}", hex_prefix(&file_id, 20), hex_prefix(&test_id, 20))
  }
}

/// The digest of a file's name. The tests of a file come one after the other, so the
/// last one is most often it again.
fn file_digest(file: &str) -> String {
  thread_local! {
    static LAST: std::cell::RefCell<(String, String)> = const { std::cell::RefCell::new((String::new(), String::new())) };
  }
  LAST.with_borrow_mut(|(name, digest)| {
    if name != file || digest.is_empty() {
      file.clone_into(name);
      *digest = crate::identity::sha1_hex(file.as_bytes());
    }
    digest.clone()
  })
}

/// The first `len` characters of a hex digest, or all of it when shorter.
#[must_use]
pub fn hex_prefix(digest: &str, len: usize) -> &str {
  digest.get(..len).unwrap_or(digest)
}

impl fmt::Display for TestId {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.full_name())
  }
}

// ── Test Function ──

/// The async test body: takes a fixture pool, returns success or failure.
/// Uses `Arc` so tests can be re-dispatched for retries and repeatEach.
pub type TestFn =
  Arc<dyn Fn(FixturePool) -> Pin<Box<dyn Future<Output = Result<(), TestFailure>> + Send>> + Send + Sync>;

// ── Test Case ──

/// Work of a frontend's own around a test's hooks, on the test's time. Its test-scoped
/// fixtures' teardowns undo it.
#[derive(Clone)]
pub struct Prepare {
  /// Before the first `beforeEach` hook. A failure here, or a skip, keeps the hooks from
  /// running.
  pub before_hooks: TestFn,
  /// After the last of them.
  pub before_body: Option<TestFn>,
}

impl TestCase {
  /// A test that says nothing but what it is and does.
  #[must_use]
  pub fn new<F>(id: TestId, body: impl Fn(FixturePool) -> F + Send + Sync + 'static) -> Self
  where
    F: Future<Output = Result<(), TestFailure>> + Send + 'static,
  {
    Self {
      id,
      declared: 0,
      test_fn: Arc::new(move |pool| Box::pin(body(pool))),
      prepare: None,
      fixture_requests: Vec::new(),
      annotations: Vec::new(),
      timeout: None,
      retries: None,
      expected_status: ExpectedStatus::Pass,
      use_options: None,
      metadata: None,
    }
  }

  /// Those of its own `use` options that are among `keys`, which only a worker made with
  /// them can give it.
  #[must_use]
  pub fn worker_options(&self, keys: &[&str]) -> Option<serde_json::Value> {
    let used = self.use_options.as_ref()?.as_object()?;
    let options: serde_json::Map<_, _> = keys
      .iter()
      .filter_map(|key| Some(((*key).to_owned(), used.get(*key)?.clone())))
      .collect();
    (!options.is_empty()).then_some(serde_json::Value::Object(options))
  }
}

/// A single test case with metadata and body.
#[derive(Clone)]
pub struct TestCase {
  pub id: TestId,
  /// Its place among the tests of the plan as they are written, which is the order that
  /// those of one group run in. Set by [`TestPlanBuilder`].
  pub declared: usize,
  pub test_fn: TestFn,
  /// What its host does for the body before it runs.
  pub prepare: Option<Prepare>,
  /// Fixture names this test requests (drives DAG resolution).
  pub fixture_requests: Vec<String>,
  /// Annotations: skip, slow, fixme, tags.
  pub annotations: Vec<TestAnnotation>,
  /// Per-test timeout override.
  pub timeout: Option<Duration>,
  /// Per-test retry override.
  pub retries: Option<crate::config::Retries>,
  /// Expected status (for `test.fail()` annotation).
  pub expected_status: ExpectedStatus,
  /// Per-test fixture overrides from `test.use()`. Merged with global config by the worker.
  pub use_options: Option<serde_json::Value>,
  /// Arbitrary metadata for a domain the core does not model — the same
  /// role [`TestStep::metadata`] plays for a step. A BDD scenario
  /// carries its Gherkin source here (keywords, descriptions, tag
  /// lines) so the cucumber-json reporter can quote them without the
  /// runner learning what Gherkin is.
  pub metadata: Option<serde_json::Value>,
}

// ── Test Suite ──

/// How tests within a suite are scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SuiteMode {
  /// Tests run in parallel (default for fullyParallel, or `test.describe.parallel()`).
  #[default]
  Parallel,
  /// Tests run sequentially in one worker. If one fails, rest are skipped.
  /// Maps to `test.describe.serial()`.
  Serial,
  /// Tests run in order in one worker, and a failure does not skip the
  /// rest: Playwright's `default` mode.
  Ordered,
}

/// A group of tests (maps to `test.describe` / `#[cfg(test)] mod`).
#[derive(Clone)]
pub struct TestSuite {
  pub name: String,
  pub file: String,
  pub tests: Vec<TestCase>,
  /// Suite-level annotations (applied to all children).
  pub annotations: Vec<TestAnnotation>,
  /// What its tests are declared in, with the hooks around them.
  pub scope: Arc<SuiteScope>,
  /// Who runs its tests, where that is not this process. See [`TestPlan::add_remote`].
  pub remote: Option<Arc<dyn crate::remote::RemoteTests>>,
}

impl TestSuite {
  /// The name of the group its tests run in under `project`, the same on every machine:
  /// the file relative to the config root, then the scope. `None` where any worker may
  /// run any of them.
  #[must_use]
  pub fn group_key(&self, project: &str, fully_parallel: bool) -> Option<String> {
    let label = match self.scope.grouping(fully_parallel) {
      Grouping::File => "",
      Grouping::Scope(scope) => &scope.label,
      Grouping::SharedHooks | Grouping::Alone => return None,
    };
    let file = self
      .tests
      .first()
      .map_or(self.file.as_str(), |test| test.id.anchored_file());
    let mut key = String::new();
    if !project.is_empty() {
      use std::fmt::Write as _;
      let _ = write!(key, "[{project}] ");
    }
    key.push_str(file);
    if !label.is_empty() {
      key.push_str(" > ");
      key.push_str(label);
    }
    Some(key)
  }
}

/// Suite-scoped hook (`before_all` / `after_all`). Receives only the fixture pool.
/// Runs once per suite per worker, no test context available.
pub type SuiteHookFn =
  Arc<dyn Fn(FixturePool) -> Pin<Box<dyn Future<Output = Result<(), TestFailure>> + Send>> + Send + Sync>;

/// Test-scoped hook (`before_each` / `after_each`). Receives fixture pool + `TestInfo`.
/// `TestInfo` provides access to test tags, name, step API, and event bus.
pub type HookFn = Arc<
  dyn Fn(FixturePool, Arc<TestInfo>) -> Pin<Box<dyn Future<Output = Result<(), TestFailure>> + Send>> + Send + Sync,
>;

/// Programmatic suite-level hooks supplied by the test author at runtime.
///
/// Lives separately from `TestConfig` because the closure types close over
/// runtime fixture and failure values defined in this crate, which cannot be
/// expressed in the data-only config schema.
#[derive(Clone, Default)]
pub struct TestHooks {
  /// Hooks invoked once before any tests run, per worker.
  pub global_setup_fns: Vec<SuiteHookFn>,
  /// Hooks invoked once after all tests finish, per worker.
  pub global_teardown_fns: Vec<SuiteHookFn>,
}

impl std::fmt::Debug for TestHooks {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("TestHooks")
      .field("global_setup_fns", &format!("[{} fn(s)]", self.global_setup_fns.len()))
      .field(
        "global_teardown_fns",
        &format!("[{} fn(s)]", self.global_teardown_fns.len()),
      )
      .finish()
  }
}

// ── Test Plan ──

/// The full test plan after discovery + filtering + sharding.
#[derive(Clone, Default)]
pub struct TestPlan {
  /// Cloned and filtered execution plans must not expand repetitions again.
  pub repetitions_expanded: bool,
  pub suites: Vec<TestSuite>,
  /// Total test count (after filtering, before retry expansion).
  pub total_tests: usize,
  /// What the tests were made of, where a front-end's reporters ask for it, as Cucumber's
  /// ask for the messages of its features. Plans that share it share the `Arc`.
  pub documents: Arc<[serde_json::Value]>,
  /// Shard info if sharding is active.
  pub shard: Option<ShardInfo>,
  /// Whether tests of one file may run at once where nothing says otherwise.
  pub fully_parallel: bool,
  /// Whether tests are to start in the order they have here, one that a user asked for, and
  /// not the longest first. A shuffled run has an order of its own.
  pub keeps_order: bool,
}

impl TestPlan {
  /// Record every test's file relative to `root`, the config root, so
  /// its stable id and group key are the same from any working directory
  /// and on any machine. Front-ends call this once on the plan they build.
  pub fn anchor(&mut self, root: &std::path::Path) {
    let root = crate::identity::comparable_path(root);
    let mut paths = crate::identity::ComparablePaths::default();
    // Each file is looked up on the disk once, not for each of its tests.
    let mut known: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for test in self.suites.iter_mut().flat_map(|suite| &mut suite.tests) {
      if !known.contains_key(&test.id.file) {
        let relative = crate::identity::below(&root, &paths.of(std::path::Path::new(&test.id.file)));
        known.insert(test.id.file.clone(), relative);
      }
      test.id.root_path = known.get(&test.id.file).cloned();
    }
  }

  pub(crate) fn expand_repetitions(&mut self, count: u32) {
    if self.repetitions_expanded {
      return;
    }
    self.repetitions_expanded = true;
    let count = count.max(1);
    let original_suites = self.suites.len();
    for repeat_each_index in 1..count {
      for index in 0..original_suites {
        let mut suite = self.suites[index].clone();
        for test in &mut suite.tests {
          test.id.repeat_each_index = repeat_each_index;
        }
        self.suites.push(suite);
      }
    }
    self.total_tests = self.suites.iter().map(|suite| suite.tests.len()).sum();
  }
}

#[derive(Debug, Clone)]
pub struct ShardInfo {
  pub current: u32,
  pub total: u32,
}

// ── Plan Builder ──

/// Suite metadata for plan building.
#[derive(Default)]
pub struct SuiteDef {
  /// Suite ID (e.g. `"file::SuiteName"`), which its tests and hooks name.
  pub id: String,
  /// The ID of the suite around it, which is defined before it.
  pub parent: Option<String>,
  pub name: String,
  /// The titles of its `describe` blocks, empty for a file.
  pub label: String,
  pub file: String,
  /// Where it declares one.
  pub mode: Option<SuiteMode>,
}

/// Hook registration for plan building.
pub struct HookDef {
  /// Suite ID this hook belongs to. Empty string = root/default suite.
  pub suite_id: String,
  pub kind: HookKind,
}

/// Generic lifecycle phase shared across all front-end hook syntaxes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPhase {
  Before,
  After,
}

/// Generic lifecycle scope shared across E2E and BDD hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookScope {
  Suite,
  Scenario,
  Step,
}

/// Where a hook attaches in the runner model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOwner {
  Root,
  Suite(String),
}

/// Unified hook registration metadata used by adapters before execution hooks are built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookRegistration {
  pub phase: HookPhase,
  pub scope: HookScope,
  pub owner: HookOwner,
  pub tags: Option<String>,
  pub requested_fixtures: Vec<String>,
}

/// Hook kind with the associated callback.
pub enum HookKind {
  BeforeAll(SuiteHookFn),
  AfterAll(SuiteHookFn),
  BeforeEach(HookFn),
  AfterEach(HookFn),
}

/// Builds a `TestPlan` from flat test cases, suite definitions, and hooks.
#[derive(Default)]
pub struct TestPlanBuilder {
  tests: Vec<(String, TestCase)>,
  suites: Vec<SuiteDef>,
  hooks: Vec<HookDef>,
}

impl TestPlanBuilder {
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// Add a test to the suite its `id.suite` names.
  pub fn add_test(&mut self, test: TestCase) {
    self.add_test_in(test.id.suite.clone().unwrap_or_default(), test);
  }

  /// Add a test to a suite whose ID is not what the test shows of it.
  pub fn add_test_in(&mut self, suite: impl Into<String>, test: TestCase) {
    self.tests.push((suite.into(), test));
  }

  pub fn add_suite(&mut self, suite: SuiteDef) {
    self.suites.push(suite);
  }

  pub fn add_hook(&mut self, hook: HookDef) {
    self.hooks.push(hook);
  }

  /// Consume the builder and produce a `TestPlan`. Suites come in the order their first
  /// test was added. A suite that is only named is one of its own, which says nothing.
  #[must_use]
  pub fn build(self) -> TestPlan {
    use rustc_hash::FxHashMap;

    let mut hooks: FxHashMap<String, Hooks> = FxHashMap::default();
    for hook in self.hooks {
      let of_suite = hooks.entry(hook.suite_id).or_default();
      match hook.kind {
        HookKind::BeforeAll(call) => of_suite.before_all.push(call),
        HookKind::AfterAll(call) => of_suite.after_all.push(call),
        HookKind::BeforeEach(call) => of_suite.before_each.push(call.into()),
        HookKind::AfterEach(call) => of_suite.after_each.push(call.into()),
      }
    }

    let mut defined: FxHashMap<String, (String, String, Arc<SuiteScope>)> = FxHashMap::default();
    for suite in self.suites {
      let parent = suite.parent.as_ref().and_then(|id| defined.get(id));
      let scope = Arc::new(SuiteScope {
        parent: parent.map(|(.., scope)| Arc::clone(scope)),
        hooks: hooks.remove(&suite.id).unwrap_or_default(),
        key: suite.id.clone(),
        label: suite.label,
        mode: suite.mode,
        ..SuiteScope::default()
      });
      defined.insert(suite.id, (suite.name, suite.file, scope));
    }

    let mut suites: Vec<TestSuite> = Vec::new();
    let mut position: FxHashMap<String, usize> = FxHashMap::default();
    let total_tests = self.tests.len();
    for (declared, (key, mut test)) in self.tests.into_iter().enumerate() {
      test.declared = declared;
      let index = if let Some(index) = position.get(&key) {
        *index
      } else {
        let (name, file, scope) = defined.get(&key).cloned().unwrap_or_else(|| {
          let name = if key.is_empty() { "tests" } else { key.as_str() };
          let scope = SuiteScope {
            hooks: hooks.remove(&key).unwrap_or_default(),
            key: key.clone(),
            label: key.clone(),
            ..SuiteScope::default()
          };
          (name.to_owned(), test.id.file.clone(), Arc::new(scope))
        });
        suites.push(TestSuite {
          name,
          file,
          tests: Vec::new(),
          annotations: Vec::new(),
          scope,
          remote: None,
        });
        position.insert(key, suites.len() - 1);
        suites.len() - 1
      };
      suites[index].tests.push(test);
    }
    TestPlan {
      suites,
      total_tests,
      ..TestPlan::default()
    }
  }
}

// ── Test Info (runtime context available during test execution) ──

/// Runtime test information accessible during test execution.
/// Mirrors Playwright's `TestInfo` interface.
#[derive(Clone)]
pub struct TestInfo {
  /// Test ID.
  pub test_id: TestId,
  /// Title path: `["suite", "subsuite", "test name"]`.
  pub title_path: Vec<String>,
  /// Current retry attempt (0-indexed).
  pub retry: u32,
  /// Worker index (0-based).
  pub worker_index: u32,
  /// Parallel index (same as `worker_index` for now).
  pub parallel_index: u32,
  /// repeatEach index (0-based).
  pub repeat_each_index: u32,
  /// Output directory for this test's artifacts.
  pub output_dir: PathBuf,
  /// Snapshot directory for this test.
  pub snapshot_dir: PathBuf,
  /// Snapshot path template (e.g. `{testDir}/__snapshots__/{testFilePath}/{arg}{ext}`).
  pub snapshot_path_template: Option<String>,
  /// Snapshot update mode.
  pub update_snapshots: crate::config::UpdateSnapshotsMode,
  /// When true, every snapshot comparison short-circuits to a pass.
  /// Mirrors Playwright's `--ignore-snapshots` CLI flag.
  pub ignore_snapshots: bool,
  /// Collected attachments, those of snapshot comparisons included. A plain mutex: a
  /// matcher records from where it cannot await.
  pub attachments: Arc<std::sync::Mutex<Vec<Attachment>>>,
  /// Every snapshot comparison the test made, in order.
  pub snapshots: Arc<std::sync::Mutex<Vec<crate::snapshot_record::SnapshotComparison>>>,
  /// Collected test steps. A plain mutex: a browser call opens and
  /// closes its step from an action observer, which cannot await.
  pub steps: Arc<std::sync::Mutex<Vec<TestStep>>>,
  /// Set when the attempt failed in a way a retry cannot fix
  /// (Playwright's `_hasNonRetriableError`).
  pub non_retriable: Arc<std::sync::atomic::AtomicBool>,
  /// Playwright's `testInfo.errors`: what hooks and the body threw and the failures of soft
  /// assertions, in the order they came.
  pub errors: Arc<std::sync::Mutex<Vec<TestFailure>>>,
  /// Whether one of them is of a soft assertion, which fails a test that throws nothing.
  pub(crate) has_soft_errors: Arc<AtomicBool>,
  /// Optional suffix used to differentiate snapshot files between
  /// configurations. Mirrors Playwright's `testInfo.snapshotSuffix`.
  pub snapshot_suffix: Arc<Mutex<String>>,
  /// The column the test is declared at, where its frontend knows it: Playwright's
  /// `testInfo.column`.
  pub column: Option<u32>,
  /// Snapshot of the project entry the test belongs to. Each test in
  /// a multi-project run sees its own project; single-project runs
  /// see `None` since there's no per-project context.
  pub project: Option<crate::config::ProjectConfig>,
  /// Snapshot of the active `TestConfig`. Cloned at test-info
  /// construction time so the `testInfo.config` accessor is cheap.
  pub config_snapshot: Option<Arc<crate::config::TestConfig>>,
  /// The same as the document a script and a reporter see, which a worker makes once for
  /// all of its tests, when the first of them is asked for it.
  pub config_document: Arc<std::sync::OnceLock<Arc<serde_json::Value>>>,
  /// `testInfo.project`, likewise.
  pub project_document: Arc<std::sync::OnceLock<Arc<serde_json::Value>>>,
  /// The `expect` block this test runs under, already resolved against
  /// its project (`TestConfig::resolved_expect`). Matchers start from
  /// these and layer their per-call options on top.
  pub expect: Arc<crate::config::ExpectConfig>,
  /// Directory of the config file the run resolved from — what a
  /// relative `snapshotPathTemplate` is relative TO (Playwright's
  /// `configDir`). Empty means the working directory.
  pub config_dir: PathBuf,
  /// The project's `testDir`: `{testDir}` in a template, and what a
  /// spec's path is made relative to for `{testFilePath}`.
  pub test_dir: PathBuf,
  /// Snapshot-name indices for this test, so two anonymous snapshots or
  /// two calls with the same name do not overwrite each other. Aria
  /// snapshots count separately, exactly as upstream.
  pub snapshot_names: Arc<std::sync::Mutex<crate::snapshot_path::SnapshotNames>>,
  pub aria_snapshot_names: Arc<std::sync::Mutex<crate::snapshot_path::SnapshotNames>>,
  /// Test timeout.
  pub timeout: Duration,
  /// Tags from annotations.
  pub tags: Vec<String>,
  /// The locks that the test and its suites declare, whether they are held or not.
  pub locks: Vec<String>,
  /// Test start time.
  pub start_time: Instant,
  /// Event bus for real-time step event emission (set by worker).
  pub event_bus: Option<EventBus>,
  /// Runtime annotations added via `test_info.annotate()`.
  pub annotations: Arc<Mutex<Vec<TestAnnotation>>>,
  /// Where the test's steps are mirrored as they open and close, when the
  /// host records them somewhere of its own (a trace). Set by the host's
  /// fixtures; `None` mirrors nothing.
  pub step_tracer: Arc<std::sync::Mutex<Option<Arc<dyn StepTracer>>>>,
  /// Steps opened and not yet ended — where a nested step finds its
  /// parent, its title path and the box it inherits.
  pub open_steps: Arc<std::sync::Mutex<OpenSteps>>,
  /// What the test itself printed. A spec's `console.log` belongs to the
  /// test that ran it, not to the process — reporters, the HTML report
  /// and the UI's terminal all read it back off the outcome. A plain
  /// mutex: the writer is a console sink running on the script VM's
  /// thread, with no async context to await in.
  pub output: Arc<std::sync::Mutex<TestOutput>>,
  /// How far the attempt has come.
  pub progress: Arc<AttemptProgress>,
}

/// What the runner tells an attempt's hooks and host of it, and what the host tells back.
#[derive(Debug, Default)]
pub struct AttemptProgress {
  status: std::sync::Mutex<Option<TestStatus>>,
  /// When the phase that is running began, and the time it has. Zero is no limit.
  phase: std::sync::Mutex<Option<Phase>>,
  sets_up_fixtures: AtomicBool,
  retires_worker: AtomicBool,
}

#[derive(Debug, Clone, Copy)]
struct Phase {
  began: Instant,
  parked_before: Duration,
  limit: Duration,
}

impl AttemptProgress {
  /// How the test ended, once its body has.
  #[must_use]
  pub fn status(&self) -> Option<TestStatus> {
    *lock(&self.status)
  }

  pub(crate) fn set_status(&self, status: TestStatus) {
    *lock(&self.status) = Some(status);
  }

  pub(crate) fn start_phase(&self, limit: Duration) {
    *lock(&self.phase) = Some(Phase {
      began: Instant::now(),
      parked_before: crate::pause::parked(),
      limit,
    });
  }

  /// The test has asked for another limit while the phase runs.
  pub(crate) fn extend_phase(&self, limit: Duration) {
    if let Some(phase) = lock(&self.phase).as_mut() {
      phase.limit = limit;
    }
  }

  /// What is left of the time of the phase that is running, `None` where it has no limit.
  #[must_use]
  pub fn remaining(&self) -> Option<Duration> {
    let phase = lock(&self.phase).filter(|phase| !phase.limit.is_zero())?;
    let held = crate::pause::parked().saturating_sub(phase.parked_before);
    Some(phase.limit.saturating_sub(phase.began.elapsed().saturating_sub(held)))
  }

  /// Say that fixtures are being set up, or no longer, for a host that does so within
  /// the body: a timeout then names that.
  pub fn set_up_fixtures(&self, does: bool) {
    self.sets_up_fixtures.store(does, Ordering::Relaxed);
  }

  pub(crate) fn sets_up_fixtures(&self) -> bool {
    self.sets_up_fixtures.load(Ordering::Relaxed)
  }

  /// What the test ran in cannot be trusted with another.
  pub fn retire_worker(&self) {
    self.retires_worker.store(true, Ordering::Relaxed);
  }

  pub(crate) fn retires_worker(&self) -> bool {
    self.retires_worker.load(Ordering::Relaxed)
  }
}

/// Output a test produced while it ran, kept apart by stream.
#[derive(Debug, Default, Clone)]
pub struct TestOutput {
  pub stdout: String,
  pub stderr: String,
}

impl TestOutput {
  /// Append one line, adding the newline the writer left off.
  pub fn push_line(&mut self, stderr: bool, text: &str) {
    let target = if stderr { &mut self.stderr } else { &mut self.stdout };
    target.push_str(text);
    if !text.ends_with('\n') {
      target.push('\n');
    }
  }
}

/// A soft assertion records into the test it was raised in.
///
/// The rule that a soft failure is recorded rather than raised lives in
/// `ferrijs_expect::soft`; this is only where the failures land.
impl ferrijs_expect::SoftSink for TestInfo {
  fn record(&self, failure: &ferrijs_expect::AssertionFailure) {
    self.add_soft_error(TestFailure {
      name: None,
      message: failure.message.clone(),
      stack: failure.location.map(|l| l.to_string()),
      diff: failure.diff.clone(),
      snippet: None,
      screenshot: None,
      error_context: failure.error_context.clone(),
    });
  }

  fn forbid_retry(&self) {
    TestInfo::forbid_retry(self);
  }
}

impl TestInfo {
  /// Who issued this attempt's calls, for a host that files its calls by
  /// owner. The worker index keeps two projects running the same test
  /// apart.
  #[must_use]
  pub fn call_owner(&self) -> String {
    format!("worker {}: {}", self.worker_index, self.test_id.execution_key())
  }

  /// Create a minimal `TestInfo` for non-test-runner contexts (MCP, standalone).
  #[must_use]
  pub fn new_anonymous() -> Self {
    Self {
      test_id: TestId {
        root_path: None,
        origin: None,
        repeat_each_index: 0,
        file: String::new(),
        suite: None,
        name: "anonymous".into(),
        line: None,
        column: None,
      },
      title_path: Vec::new(),
      retry: 0,
      worker_index: 0,
      parallel_index: 0,
      repeat_each_index: 0,
      output_dir: PathBuf::new(),
      snapshot_dir: PathBuf::new(),
      snapshot_path_template: None,
      update_snapshots: crate::config::UpdateSnapshotsMode::default(),
      ignore_snapshots: false,
      attachments: Arc::default(),
      snapshots: Arc::default(),
      steps: Arc::default(),
      has_soft_errors: Arc::default(),
      non_retriable: Arc::new(std::sync::atomic::AtomicBool::new(false)),
      errors: Arc::default(),
      snapshot_suffix: Arc::new(Mutex::new(String::new())),
      column: None,
      project: None,
      config_snapshot: None,
      config_document: Arc::default(),
      project_document: Arc::default(),
      expect: Arc::new(crate::config::ExpectConfig::default()),
      config_dir: PathBuf::default(),
      test_dir: PathBuf::default(),
      snapshot_names: Arc::default(),
      aria_snapshot_names: Arc::default(),
      timeout: Duration::from_secs(30),
      tags: Vec::new(),
      locks: Vec::new(),
      start_time: Instant::now(),
      event_bus: None,
      annotations: Arc::new(Mutex::new(Vec::new())),
      step_tracer: Arc::new(std::sync::Mutex::new(None)),
      open_steps: Arc::default(),
      output: Arc::new(std::sync::Mutex::new(TestOutput::default())),
      progress: Arc::default(),
    }
  }

  /// Whether an assertion becomes one of the steps: where somebody reads them, or the host
  /// traces what the test does.
  #[must_use]
  pub fn records_assertions(&self) -> bool {
    let is_read = self
      .event_bus
      .as_ref()
      .is_none_or(crate::reporter::EventBus::reads_assertions);
    is_read || lock(&self.step_tracer).is_some()
  }

  /// Record one line the test printed and, when a bus is attached,
  /// publish it live. A reporter that streams output (`line`, a UI's
  /// terminal) shows it while the test is still running; the same text
  /// is replayed in bulk on the outcome for reporters that do not.
  pub fn emit_output(&self, stderr: bool, text: &str) {
    if let Ok(mut held) = self.output.lock() {
      held.push_line(stderr, text);
    }
    if let Some(bus) = &self.event_bus {
      bus.emit(crate::reporter::ReporterEvent::TestOutput(Arc::new(
        crate::reporter::TestOutputEvent {
          test_id: self.test_id.clone(),
          project: self.project_name().unwrap_or_default(),
          stderr,
          text: text.to_string(),
        },
      )));
    }
  }

  /// Record an annotation the test body pushed, keeping a modifier
  /// (`skip`, `fixme`, `fail`, `slow`) typed and a missing description
  /// absent, as Playwright's `testInfo.annotations` does.
  pub async fn annotate_runtime(&self, type_name: String, description: Option<String>) {
    let annotation = match type_name.as_str() {
      "skip" => TestAnnotation::Skip {
        reason: description,
        condition: None,
      },
      "fixme" => TestAnnotation::Fixme {
        reason: description,
        condition: None,
      },
      "fail" => TestAnnotation::Fail {
        reason: description,
        condition: None,
      },
      "slow" => TestAnnotation::Slow {
        reason: description,
        condition: None,
      },
      _ => TestAnnotation::Info {
        type_name,
        description: description.unwrap_or_default(),
      },
    };
    self.annotations.lock().await.push(annotation);
  }

  /// Add a structured annotation at runtime.
  pub async fn annotate(&self, type_name: impl Into<String>, description: impl Into<String>) {
    let mut annotations = self.annotations.lock().await;
    annotations.push(TestAnnotation::Info {
      type_name: type_name.into(),
      description: description.into(),
    });
  }

  /// Get all runtime annotations.
  pub async fn get_annotations(&self) -> Vec<TestAnnotation> {
    let annotations = self.annotations.lock().await;
    annotations.clone()
  }
  /// Playwright: `testInfo.attach(name, { body?, contentType?, path? })`.
  /// `body` is bytes or text (`Vec<u8>`, `&[u8]`, `String`, `&str`) or a
  /// file to copy (`PathBuf`, `&Path`).
  ///
  /// ```ignore
  /// test_info.attach("after-delete", "image/png", page.screenshot().await?);
  /// test_info.attach("log", "text/plain", "ok");
  /// ```
  pub fn attach(&self, name: impl Into<String>, content_type: impl Into<String>, body: impl Into<AttachmentBody>) {
    self.attach_to_step(name.into(), content_type.into(), body.into(), None);
  }

  /// [`Self::attach`] from inside a step (`stepInfo.attach`), so a
  /// report can show the attachment under the step that produced it.
  pub fn attach_to_step(&self, name: String, content_type: String, body: AttachmentBody, step_id: Option<String>) {
    lock(&self.attachments).push(Attachment {
      name,
      content_type,
      body,
      step_id,
    });
  }

  /// The id of the step that runs, under which a step opened now would go: what
  /// [`Self::attach_to_step`] takes for what the code of a step attaches.
  #[must_use]
  pub fn running_step(&self) -> Option<String> {
    lock(&self.open_steps).parent()
  }

  /// Keep what a snapshot matcher compared and attached, and hand back
  /// its verdict.
  ///
  /// # Errors
  ///
  /// The matcher's own failure.
  pub fn record_snapshot(&self, judged: crate::snapshot::Judged) -> Result<Option<String>, TestFailure> {
    if let Some(comparison) = judged.comparison {
      self
        .snapshots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(comparison);
    }
    lock(&self.attachments).extend(judged.attachments);
    judged.result
  }

  /// Record a soft assertion error (test continues, fails at end).
  ///
  /// Synchronous on purpose: a soft failure is recorded from inside a
  /// matcher, and the value matchers have no `await` to spend.
  pub fn add_soft_error(&self, error: TestFailure) {
    self.has_soft_errors.store(true, Ordering::Relaxed);
    self.add_error(error);
  }

  /// Keep this test from being retried after this attempt.
  pub fn forbid_retry(&self) {
    self.non_retriable.store(true, std::sync::atomic::Ordering::Relaxed);
  }

  /// Whether a soft assertion has failed.
  #[must_use]
  pub fn has_soft_errors(&self) -> bool {
    self.has_soft_errors.load(Ordering::Relaxed)
  }

  /// Keep an error that a hook or the body threw, for whoever looks at `testInfo.errors`.
  pub fn add_error(&self, error: TestFailure) {
    lock(&self.errors).push(error);
  }

  #[must_use]
  pub(crate) fn drain_errors(&self) -> Vec<TestFailure> {
    std::mem::take(&mut *lock(&self.errors))
  }

  /// Every error so far.
  #[must_use]
  pub fn all_errors(&self) -> Vec<TestFailure> {
    lock(&self.errors).clone()
  }

  /// How many errors there are so far, without a copy of them.
  #[must_use]
  pub fn count_errors(&self) -> usize {
    lock(&self.errors).len()
  }

  /// The last of [`Self::all_errors`].
  #[must_use]
  pub fn last_error(&self) -> Option<TestFailure> {
    lock(&self.errors).last().cloned()
  }

  /// Record a test step.
  pub fn push_step(&self, step: TestStep) {
    lock(&self.steps).push(step);
  }

  /// Get elapsed time since test start.
  #[must_use]
  pub fn elapsed(&self) -> Duration {
    self.start_time.elapsed()
  }

  /// Begin a new step with real-time event emission.
  ///
  /// Returns a `StepHandle` that must be completed via `handle.end()`.
  /// Emits `ReporterEvent::StepStarted` immediately if an event bus is available.
  pub async fn begin_step(&self, title: impl Into<String>, category: StepCategory) -> StepHandle {
    self.begin_step_at(title, category, None).await
  }

  /// [`Self::begin_step`] with the step's source location (a BDD step's
  /// `.feature` file line, a `test.step` call site). The location flows
  /// into the step's trace span as its stack frame — the viewer's
  /// Source tab — and into the recorded [`TestStep::location`].
  pub fn begin_step_at(
    &self,
    title: impl Into<String>,
    category: StepCategory,
    location: Option<StepLocation>,
  ) -> impl std::future::Future<Output = StepHandle> {
    std::future::ready(self.open_handle_step(title, category, None, location))
  }

  /// Begin a nested step (child of a parent step).
  pub fn begin_child_step(
    &self,
    title: impl Into<String>,
    category: StepCategory,
    parent_step_id: &str,
  ) -> impl std::future::Future<Output = StepHandle> {
    std::future::ready(self.open_handle_step(title, category, Some(parent_step_id), None))
  }

  /// [`Self::begin_child_step`] with the child's own source location.
  pub fn begin_child_step_at(
    &self,
    title: impl Into<String>,
    category: StepCategory,
    parent_step_id: &str,
    location: Option<StepLocation>,
  ) -> impl std::future::Future<Output = StepHandle> {
    std::future::ready(self.open_handle_step(title, category, Some(parent_step_id), location))
  }

  /// A step its opener holds and ends itself (a hook, a BDD step). While
  /// it is open, steps opened through [`Self::open_step_now`] with no
  /// scoped step inside it belong to it — Playwright's
  /// `_findLastPredefinedStep`.
  fn open_handle_step(
    &self,
    title: impl Into<String>,
    category: StepCategory,
    parent_step_id: Option<&str>,
    location: Option<StepLocation>,
  ) -> StepHandle {
    let details = StepDetails {
      nests: true,
      ..StepDetails::default()
    };
    let mut handle = self.open_step(title, category, parent_step_id, location, details);
    lock(&self.open_steps).held.push((handle.step_id.clone(), handle.start));
    handle.held_in = Some(Arc::clone(&self.open_steps));
    handle
  }

  /// Where the events of steps go, if anybody follows them.
  fn step_bus(&self) -> Option<&EventBus> {
    self.event_bus.as_ref().filter(|bus| bus.follows_steps())
  }

  /// The one place a live step is opened: allocates the id, streams
  /// `StepStarted` (with the location, which reporters and the
  /// test-server protocol carry) and opens the mirrored trace span.
  fn open_step(
    &self,
    title: impl Into<String>,
    category: StepCategory,
    parent_step_id: Option<&str>,
    location: Option<StepLocation>,
    details: StepDetails,
  ) -> StepHandle {
    let title = title.into();
    let step_id = format!("{}@{}", category, STEP_ID_COUNTER.fetch_add(1, Ordering::Relaxed));

    let news = self.step_bus().map(|bus| StepNews {
      bus: bus.clone(),
      test_id: self.test_id.clone(),
      project: self.project_name().unwrap_or_default(),
    });
    if let Some(news) = &news {
      news.bus.emit(crate::reporter::ReporterEvent::StepStarted(Arc::new(
        crate::reporter::StepStartedEvent {
          test_id: news.test_id.clone(),
          project: news.project.clone(),
          step_id: step_id.clone(),
          parent_step_id: parent_step_id.map(ToString::to_string),
          title: title.clone(),
          category: category.clone(),
          location: location.clone(),
          subtitle: details.subtitle.clone(),
          params: details.params.as_ref().map(crate::step::StepParams::to_value),
        },
      )));
    }

    let trace_span = self.open_step_span(&TracedStep {
      step_id: &step_id,
      title: &title,
      category: &category,
      parent_step_id,
      backdate: Duration::ZERO,
      location: location.as_ref(),
      nests: details.nests,
      subtitle: details.subtitle.as_deref(),
    });
    StepHandle {
      step_id,
      title,
      category,
      parent_step_id: parent_step_id.map(ToString::to_string),
      start: Instant::now(),
      started_at: SystemTime::now(),
      subtitle: details.subtitle,
      params: details.params,
      metadata: None,
      location,
      annotations: Vec::new(),
      news,
      steps: Arc::clone(&self.steps),
      held_in: None,
      trace_span,
    }
  }

  /// Record a step that already executed elsewhere but still needs to flow
  /// through reporter events and the stored step tree.
  pub fn record_step(&self, step: RecordedStep) {
    let RecordedStep {
      title,
      category,
      status,
      duration,
      error,
      metadata,
    } = step;
    let step_id = format!("{}@{}", category, STEP_ID_COUNTER.fetch_add(1, Ordering::Relaxed));

    if let Some(bus) = self.step_bus() {
      bus.emit(crate::reporter::ReporterEvent::StepStarted(Arc::new(
        crate::reporter::StepStartedEvent {
          test_id: self.test_id.clone(),
          project: self.project_name().unwrap_or_default(),
          step_id: step_id.clone(),
          parent_step_id: None,
          title: title.clone(),
          category: category.clone(),
          location: None,
          subtitle: None,
          params: None,
        },
      )));
      bus.emit(crate::reporter::ReporterEvent::StepFinished(Arc::new(
        crate::reporter::StepFinishedEvent {
          test_id: self.test_id.clone(),
          project: self.project_name().unwrap_or_default(),
          step_id: step_id.clone(),
          title: title.clone(),
          category: category.clone(),
          duration,
          error: error.clone(),
          metadata: metadata.clone(),
          annotations: Vec::new(),
        },
      )));
    }

    let traced = TracedStep {
      step_id: &step_id,
      title: &title,
      category: &category,
      parent_step_id: None,
      backdate: duration,
      location: None,
      nests: true,
      subtitle: None,
    };
    if let Some(span) = self.open_step_span(&traced) {
      span.close(error.clone());
    }

    lock(&self.steps).push(TestStep {
      step_id,
      title,
      category,
      duration,
      subtitle: None,
      params: None,
      start_time: SystemTime::now()
        .checked_sub(duration)
        .unwrap_or(SystemTime::UNIX_EPOCH),
      status,
      error,
      location: None,
      annotations: Vec::new(),
      parent_step_id: None,
      metadata,
      steps: Vec::new(),
    });
  }

  /// Mirror a starting step into the host's [`StepTracer`], when one is
  /// installed.
  fn open_step_span(&self, step: &TracedStep<'_>) -> Option<Box<dyn StepSpan>> {
    let tracer = self
      .step_tracer
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .clone()?;
    tracer.open(step)
  }
}

/// A host's record of a test's steps beyond the reporters, such as a
/// trace viewer's action tree.
pub trait StepTracer: Send + Sync {
  /// A step opened. The span returned is closed when the step ends.
  fn open(&self, step: &TracedStep<'_>) -> Option<Box<dyn StepSpan>>;
}

/// An open step in a [`StepTracer`]'s record.
pub trait StepSpan: Send + Sync {
  /// The step ended, with its error when it failed.
  fn close(self: Box<Self>, error: Option<String>);
}

/// The step a [`StepTracer`] is told about.
#[derive(Debug, Clone, Copy)]
pub struct TracedStep<'a> {
  pub step_id: &'a str,
  pub title: &'a str,
  pub category: &'a StepCategory,
  pub parent_step_id: Option<&'a str>,
  /// How long ago the step started, for one recorded after it ran.
  pub backdate: Duration,
  pub location: Option<&'a StepLocation>,
  /// Whether it runs a body, whose steps belong under it. An assertion or a call of the
  /// host's does not, and a host that records those itself has nothing to open for it.
  pub nests: bool,
  /// What the step is about, such as the locator of an assertion.
  pub subtitle: Option<&'a str>,
}

/// Source location of a step (`file` + 1-based `line`), e.g. the BDD
/// step's `.feature` line or a `test.step` call site.
///
/// The file is the step's own, not its test's: an explicit
/// `test.step(title, body, { location })` and every BDD step name a
/// file the spec does not.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StepLocation {
  pub file: String,
  pub line: u32,
  #[serde(default)]
  pub column: u32,
}

impl StepLocation {
  #[must_use]
  pub fn new(file: impl Into<String>, line: u32) -> Self {
    Self {
      file: file.into(),
      line,
      column: 0,
    }
  }

  /// Read back the `file:line` form older blob reports stored, so a
  /// merge across a version boundary keeps the location it has.
  #[must_use]
  pub fn parse(text: &str) -> Option<Self> {
    let (file, line) = text.rsplit_once(':')?;
    Some(Self::new(file, line.parse().ok()?))
  }
}

impl fmt::Display for StepLocation {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    if self.column > 0 {
      write!(f, "{}:{}:{}", self.file, self.line, self.column)
    } else {
      write!(f, "{}:{}", self.file, self.line)
    }
  }
}

/// A step that is open right now.
pub struct OpenStep {
  handle: StepHandle,
  title: String,
  /// Frames an error raised inside it is re-attributed to, inherited by
  /// every step opened while it is open.
  boxed_stack: Vec<StepLocation>,
}

/// The steps of a test that are open right now.
#[derive(Default)]
pub struct OpenSteps {
  /// Steps that run a body (`test.step`, a fixture, `toPass`), outermost
  /// first. A step opened while one is open nests under the innermost.
  scoped: Vec<OpenStep>,
  /// Steps that run no code of the test's own (a browser call, a built-in
  /// matcher), so nothing can nest under them. Kept off the stack: two
  /// of them in flight at once (`Promise.all`) are siblings, and a stack
  /// would nest the second under the first.
  leaves: rustc_hash::FxHashMap<String, StepHandle>,
  /// Steps their opener holds a [`StepHandle`] to, by id and start, in
  /// the order they opened.
  held: Vec<(String, Instant)>,
}

impl OpenSteps {
  /// Where a step opened now belongs: the innermost open step that runs
  /// a body, or the latest held one if that opened after it.
  fn parent(&self) -> Option<String> {
    let scoped = self.scoped.last().map(|s| (&s.handle.step_id, s.handle.start));
    let held = self.held.last().map(|(id, start)| (id, *start));
    match (scoped, held) {
      (Some(scoped), Some(held)) if held.1 > scoped.1 => Some(held.0.clone()),
      (Some(scoped), _) => Some(scoped.0.clone()),
      (None, held) => held.map(|(id, _)| id.clone()),
    }
  }
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
  mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl TestInfo {
  /// Open a step now. `nests` says whether steps opened while it is open
  /// belong under it: true for one that runs a body, false for a leaf
  /// (see `OpenSteps::leaves`).
  ///
  /// The one place a step's parent, location and title path are decided,
  /// for every host and for the runner's own action observer.
  #[must_use]
  pub fn open_step_now(&self, spec: crate::step::StepSpec, nests: bool) -> crate::step::StepStarted {
    let frames: Vec<StepLocation> = spec
      .frames
      .iter()
      .filter_map(|f| match f {
        // Host coordinates only reach here unresolved when the host
        // has no source map for them; they name nothing on disk.
        crate::step::StepFrame::Host { .. } => None,
        crate::step::StepFrame::Source(loc) => Some(loc.clone()),
      })
      .collect();
    let mut open = lock(&self.open_steps);
    let parent_boxed = open.scoped.last().map_or_default(|s| s.boxed_stack.clone());
    let (location, boxed_stack) = crate::step::resolve_location(&spec.options, &frames, &parent_boxed);

    let parent = open.parent();
    let details = StepDetails {
      subtitle: spec.options.subtitle,
      params: spec.options.params,
      nests,
    };
    let mut title_path = Vec::new();
    if nests {
      title_path.clone_from(&self.title_path);
      title_path.extend(open.scoped.iter().map(|s| s.title.clone()));
      title_path.push(spec.title.clone());
    }
    let shown_at = location.clone();
    let mut handle = self.open_step(spec.title.clone(), spec.category, parent.as_deref(), location, details);
    handle.metadata = spec.metadata;
    let location = shown_at;
    let started = crate::step::StepStarted {
      step_id: handle.step_id.clone(),
      location,
      boxed_stack: boxed_stack.clone(),
      title_path,
    };
    if nests {
      open.scoped.push(OpenStep {
        handle,
        title: spec.title,
        boxed_stack,
      });
    } else {
      open.leaves.insert(started.step_id.clone(), handle);
    }
    started
  }

  /// Close a step [`Self::open_step_now`] opened. Closing one that is
  /// not open (already closed by [`Self::close_open_steps`]) does nothing.
  pub fn close_step_now(&self, step_id: &str, outcome: crate::step::StepOutcome) {
    let handle = {
      let mut open = lock(&self.open_steps);
      match open.scoped.iter().position(|s| s.handle.step_id == step_id) {
        Some(at) => Some(open.scoped.remove(at).handle),
        None => open.leaves.remove(step_id),
      }
    };
    let Some(mut handle) = handle else { return };
    handle.annotations = outcome.annotations;
    handle.finish_with_status(outcome.status, outcome.error);
  }
}

/// The runner is the step driver: Rust tests reach it directly, and JS
/// hosts reach it through the bridge, so one set
/// of rules decides every step's id, parent, location and title path.
impl crate::step::StepDriver for TestInfo {
  fn begin_step(&self, spec: crate::step::StepSpec) -> crate::step::StepFuture<'_, crate::step::StepStarted> {
    Box::pin(async move { self.open_step_now(spec, true) })
  }

  fn end_step(&self, step_id: String, outcome: crate::step::StepOutcome) -> crate::step::StepFuture<'_, ()> {
    Box::pin(async move { self.close_step_now(&step_id, outcome) })
  }
}

impl TestInfo {
  /// The project this test belongs to, by name.
  ///
  /// The worker carries the project as its MERGED config (that is what
  /// `merge_project` renames), so a plan that snapshotted the project
  /// entry is not the only source — `testInfo.project` and every
  /// `{projectName}` in a snapshot template read this.
  #[must_use]
  pub fn project_name(&self) -> Option<String> {
    self
      .project
      .as_ref()
      .map(|p| p.name.clone())
      .or_else(|| self.config_snapshot.as_ref().and_then(|c| c.name.clone()))
      .filter(|name| !name.is_empty())
  }

  /// What a template can name for THIS test.
  #[must_use]
  pub fn snapshot_context(&self) -> crate::snapshot_path::SnapshotPathContext {
    let config_dir = if self.config_dir.as_os_str().is_empty() {
      std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
      self.config_dir.clone()
    };
    let template_for = |kind| {
      let config = self.config_snapshot.as_ref()?;
      config.host.host()?.snapshot_template(config, kind)
    };
    crate::snapshot_path::SnapshotPathContext {
      // An unset `testDir` is the config's own directory, as
      // Playwright's `project.testDir` defaults — otherwise a spec's
      // path is relative to nothing and `{testFileDir}` renders the
      // absolute one.
      test_dir: if self.test_dir.as_os_str().is_empty() {
        config_dir.clone()
      } else {
        self.test_dir.clone()
      },
      config_dir,
      snapshot_dir: self.snapshot_dir.clone(),
      project_name: self.project_name().unwrap_or_default(),
      // Absolute, so `strip_prefix(testDir)` actually strips: a plan
      // file is relative to the working directory, a `testDir` is
      // anchored to its config file.
      test_file: {
        let file = PathBuf::from(&self.test_id.file);
        if file.is_absolute() {
          file
        } else {
          std::env::current_dir().unwrap_or_default().join(file)
        }
      },
      title_path: self.title_path.clone(),
      snapshot_suffix: self.snapshot_suffix.try_lock().map_or_default(|s| s.clone()),
      screenshot_template: template_for(crate::snapshot_path::SnapshotKind::Screenshot),
      aria_template: template_for(crate::snapshot_path::SnapshotKind::Aria),
      config_template: self.snapshot_path_template.clone(),
    }
  }

  /// Where a snapshot of `kind` called `name` lives, and what to call
  /// the `-actual` / `-diff` files beside it.
  ///
  /// The ONE resolver: a matcher and `testInfo.snapshotPath()` must
  /// answer with the same string, which is the entire point of the
  /// template. `update_index` is Playwright's
  /// `'updateSnapshotIndex'` — a matcher consumes an index, a lookup
  /// only reads one.
  #[must_use]
  pub fn resolve_snapshot_paths(
    &self,
    kind: crate::snapshot_path::SnapshotKind,
    name: &crate::snapshot_path::SnapshotName,
    update_index: bool,
  ) -> crate::snapshot_path::ResolvedSnapshotPaths {
    self.resolve_snapshot_paths_with_extension(kind, name, update_index, None)
  }

  /// [`Self::resolve_snapshot_paths`] with the extension an unnamed
  /// snapshot takes from its value.
  pub fn resolve_snapshot_paths_with_extension(
    &self,
    kind: crate::snapshot_path::SnapshotKind,
    name: &crate::snapshot_path::SnapshotName,
    update_index: bool,
    anonymous_extension: Option<&str>,
  ) -> crate::snapshot_path::ResolvedSnapshotPaths {
    let counters = if kind == crate::snapshot_path::SnapshotKind::Aria {
      &self.aria_snapshot_names
    } else {
      &self.snapshot_names
    };
    let mut guard = counters.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::snapshot_path::resolve_snapshot_paths(
      &self.snapshot_context(),
      kind,
      name,
      &mut guard,
      update_index,
      anonymous_extension,
    )
  }

  /// Close every step still open, so a body that failed mid-step leaves
  /// no dangling reporter event or trace span behind. Leaves go first: a
  /// browser call cut short by a timeout never reports its own end, and
  /// it ended before the step it ran in.
  pub fn close_open_steps(&self, reason: &str) {
    let (scoped, leaves) = {
      let mut open = lock(&self.open_steps);
      let scoped = std::mem::take(&mut open.scoped);
      let mut leaves: Vec<StepHandle> = open.leaves.drain().map(|(_, handle)| handle).collect();
      leaves.sort_by_key(|handle| handle.start);
      (scoped, leaves)
    };
    for handle in leaves {
      handle.finish_with_status(StepStatus::Failed, Some(reason.to_string()));
    }
    for step in scoped.into_iter().rev() {
      step
        .handle
        .finish_with_status(StepStatus::Failed, Some(reason.to_string()));
    }
  }
}

/// An already-executed step handed to [`TestInfo::record_step`]. Its
/// mirrored trace span is backdated by `duration` (the step ends at
/// report time).
pub struct RecordedStep {
  pub title: String,
  pub category: StepCategory,
  pub status: StepStatus,
  pub duration: Duration,
  pub error: Option<String>,
  pub metadata: Option<serde_json::Value>,
}

/// Global step ID counter for unique step identification.
static STEP_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// What a step says about itself beyond its title, as
/// `test.step(…, { subtitle, params })` gives it.
#[derive(Debug, Clone, Default)]
struct StepDetails {
  subtitle: Option<String>,
  params: Option<crate::step::StepParams>,
  /// See [`TracedStep::nests`].
  nests: bool,
}

/// Handle to an in-progress step. Must be completed via `end()`.
///
/// On `end()`:
/// - Emits `ReporterEvent::StepFinished` for real-time reporting
/// - Pushes a `TestStep` to the test's step list for batch reporting
pub struct StepHandle {
  pub step_id: String,
  pub title: String,
  pub category: StepCategory,
  pub parent_step_id: Option<String>,
  pub start: Instant,
  /// Wall-clock twin of [`Self::start`], recorded into [`TestStep::start_time`].
  pub started_at: SystemTime,
  /// Recorded into [`TestStep::subtitle`].
  pub subtitle: Option<String>,
  /// Recorded into [`TestStep::params`].
  pub params: Option<crate::step::StepParams>,
  /// Arbitrary metadata attached to this step (set before calling `end()`).
  pub metadata: Option<serde_json::Value>,
  /// Source location recorded into [`TestStep::location`].
  pub location: Option<StepLocation>,
  /// Annotations recorded into [`TestStep::annotations`].
  pub annotations: Vec<TestAnnotation>,
  news: Option<StepNews>,
  steps: Arc<std::sync::Mutex<Vec<TestStep>>>,
  /// The open-step registry that lists this step until it ends, for a
  /// step its opener holds.
  held_in: Option<Arc<std::sync::Mutex<OpenSteps>>>,
  /// The host's record of the step, open while the step runs.
  trace_span: Option<Box<dyn StepSpan>>,
}

/// What it takes to tell of a step, where anybody follows it.
struct StepNews {
  bus: EventBus,
  test_id: TestId,
  /// See [`crate::reporter::StepStartedEvent::project`].
  project: String,
}

impl StepHandle {
  /// Complete this step. Pass `None` for success, `Some(msg)` for failure.
  pub fn end(self, error: Option<String>) {
    let status = if error.is_some() {
      StepStatus::Failed
    } else {
      StepStatus::Passed
    };
    self.finish_with_status(status, error);
  }

  /// Complete this step as skipped.
  pub fn skip(self, reason: Option<String>) {
    self.finish_with_status(StepStatus::Skipped, reason);
  }

  /// Complete this step as pending (not yet implemented).
  pub fn pending(self, reason: Option<String>) {
    self.finish_with_status(StepStatus::Pending, reason);
  }

  fn finish_with_status(self, status: StepStatus, error: Option<String>) {
    let duration = self.start.elapsed();
    if let Some(registry) = &self.held_in {
      lock(registry).held.retain(|(id, _)| *id != self.step_id);
    }
    if let Some(span) = self.trace_span {
      span.close(error.clone());
    }

    if let Some(news) = self.news {
      news.bus.emit(crate::reporter::ReporterEvent::StepFinished(Arc::new(
        crate::reporter::StepFinishedEvent {
          test_id: news.test_id,
          project: news.project,
          step_id: self.step_id.clone(),
          title: self.title.clone(),
          category: self.category.clone(),
          duration,
          error: error.clone(),
          metadata: self.metadata.clone(),
          annotations: self.annotations.clone(),
        },
      )));
    }

    let step = TestStep {
      step_id: self.step_id,
      title: self.title,
      category: self.category,
      duration,
      subtitle: self.subtitle,
      params: self.params,
      start_time: self.started_at,
      status,
      error,
      location: self.location,
      annotations: self.annotations,
      parent_step_id: self.parent_step_id,
      metadata: self.metadata,
      steps: Vec::new(),
    };
    lock(&self.steps).push(step);
  }
}

// ── Test Step ──

/// A structured test step (maps to Playwright's `test.step()`).
#[derive(Debug, Clone)]
pub struct TestStep {
  /// Unique step identifier (for parent/child tracking and reporter correlation).
  pub step_id: String,
  pub title: String,
  pub category: StepCategory,
  pub duration: Duration,
  /// Playwright's `TestStep.subtitle`: what complements the title, as
  /// `test.step(…, { subtitle })` gave it.
  pub subtitle: Option<String>,
  /// Playwright's `TestStep.params`: the parameters the test author
  /// passed as `test.step(…, { params })`.
  pub params: Option<crate::step::StepParams>,
  /// Wall-clock start, which places the step on a timeline. The epoch
  /// when it was never recorded (a report merged from an older blob).
  pub start_time: SystemTime,
  /// Step completion status.
  pub status: StepStatus,
  pub error: Option<String>,
  /// Where the step happened — its own file, which need not be the
  /// test's (`test.step(…, { location })`, a `.feature` line).
  pub location: Option<StepLocation>,
  /// Annotations the step recorded while it ran (`step.skip()`).
  pub annotations: Vec<TestAnnotation>,
  /// Parent step ID for nesting.
  pub parent_step_id: Option<String>,
  /// Arbitrary metadata for domain-specific extensions (e.g., BDD keyword, tags).
  /// Reporters can use this for custom rendering without the core needing domain knowledge.
  pub metadata: Option<serde_json::Value>,
  pub steps: Vec<TestStep>,
}

/// The steps of an attempt as the tree its reporters walk.
///
/// The runner records each step as it finishes, in one list, with the
/// id of the step it ran inside: a child therefore precedes its parent.
/// Every report reads [`TestStep::steps`] instead, in the order the
/// steps started, which is Playwright's `TestResult.steps`.
#[must_use]
pub fn nest_steps(finished: Vec<TestStep>) -> Vec<TestStep> {
  let known: rustc_hash::FxHashSet<String> = finished.iter().map(|step| step.step_id.clone()).collect();
  let mut waiting: rustc_hash::FxHashMap<String, Vec<TestStep>> = rustc_hash::FxHashMap::default();
  let mut roots = Vec::new();
  for mut step in finished {
    if let Some(mut children) = waiting.remove(&step.step_id) {
      children.sort_by_key(|child| child.start_time);
      step.steps.extend(children);
    }
    match step.parent_step_id.clone().filter(|parent| known.contains(parent)) {
      Some(parent) => waiting.entry(parent).or_default().push(step),
      None => roots.push(step),
    }
  }
  // A step still waiting names a parent that finished before it did,
  // which only a step outliving its own body does: it is kept, at the top.
  roots.extend(waiting.into_values().flatten());
  roots.sort_by_key(|step| step.start_time);
  roots
}

/// Status of a completed test step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepStatus {
  Passed,
  Failed,
  Skipped,
  /// Step exists but is not yet implemented.
  Pending,
}

/// Category of a test step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepCategory {
  /// User-defined step via `test.step()`.
  TestStep,
  /// Expect assertion.
  Expect,
  /// Fixture setup/teardown.
  Fixture,
  /// Hook execution.
  Hook,
  /// Playwright API call.
  PwApi,
}

impl StepCategory {
  /// Whether this step category is visible in standard reporter output.
  /// `TestStep` and Hook are always shown. Expect, Fixture, `PwApi` are hidden
  /// unless verbose mode is enabled.
  #[must_use]
  pub fn is_visible(&self) -> bool {
    matches!(self, Self::TestStep | Self::Hook)
  }
}

impl fmt::Display for StepCategory {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::TestStep => write!(f, "test.step"),
      Self::Expect => write!(f, "expect"),
      Self::Fixture => write!(f, "fixture"),
      Self::Hook => write!(f, "hook"),
      Self::PwApi => write!(f, "pw:api"),
    }
  }
}

// ── Annotations ──

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TestAnnotation {
  /// Skip this test. Optional condition: `"firefox"`, `"chromium"`, `"linux"`, `"ci"`, `"!webkit"`.
  /// When condition is None, always skips. When condition is Some, skips only if condition matches.
  Skip {
    reason: Option<String>,
    condition: Option<String>,
  },
  /// Triple the timeout for this test (×3). Optional condition + description.
  /// Matches Playwright's `test.slow()` / `test.slow(condition, description)`.
  Slow {
    reason: Option<String>,
    condition: Option<String>,
  },
  /// Known bug — skip with intent to fix. Same condition semantics as Skip.
  /// Matches Playwright's `test.fixme()` / `test.fixme(condition, description)`.
  Fixme {
    reason: Option<String>,
    condition: Option<String>,
  },
  /// Expect this test to fail (inverts pass/fail). Optional condition + description.
  /// Matches Playwright's `test.fail()` / `test.fail(condition, description)`.
  Fail {
    reason: Option<String>,
    condition: Option<String>,
  },
  Only,
  Tag(String),
  /// A named lock: tests sharing one never run at the same time.
  /// Playwright's `test(title, { lock }, body)`.
  Lock(String),
  /// Structured metadata: type + description (e.g., issue/JIRA-1234, severity/critical).
  Info {
    type_name: String,
    description: String,
  },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExpectedStatus {
  #[default]
  Pass,
  Fail,
  /// It is not to run.
  Skip,
}

// ── Runtime Modifiers (shared between JS test body and Rust worker) ──

/// Runtime test modifiers set by `test.skip()`, `test.fail()`, `test.slow()` inside
/// a test body. The worker observes deadline updates while the body runs and
/// reads outcome modifiers after it finishes.
pub struct TestModifiers {
  /// Set by `test.skip()` / `test.fixme()` inside test body.
  pub skipped: AtomicBool,
  /// Reason for runtime skip.
  pub skip_reason: std::sync::Mutex<Option<String>>,
  /// Set by `test.fail()` inside test body — inverts pass/fail.
  pub expected_failure: AtomicBool,
  /// Set by `test.slow()` inside test body.
  pub slow: AtomicBool,
  /// Set by `testInfo.setTimeout()` inside test body.
  pub timeout_override: std::sync::Mutex<Option<u64>>,
  pub timeout_updates: tokio::sync::watch::Sender<Duration>,
}

impl Default for TestModifiers {
  fn default() -> Self {
    Self {
      skipped: AtomicBool::new(false),
      skip_reason: std::sync::Mutex::new(None),
      expected_failure: AtomicBool::new(false),
      slow: AtomicBool::new(false),
      timeout_override: std::sync::Mutex::new(None),
      timeout_updates: tokio::sync::watch::channel(Duration::ZERO).0,
    }
  }
}

impl std::fmt::Debug for TestModifiers {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("TestModifiers")
      .field("skipped", &self.skipped.load(Ordering::Relaxed))
      .field("expected_failure", &self.expected_failure.load(Ordering::Relaxed))
      .field("slow", &self.slow.load(Ordering::Relaxed))
      .finish_non_exhaustive()
  }
}

// ── Outcome ──

/// Status of a completed test.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TestStatus {
  #[default]
  Passed,
  Failed,
  TimedOut,
  Skipped,
  /// Passed on retry (flaky).
  Flaky,
  /// Interrupted by signal/cancellation.
  Interrupted,
}

impl fmt::Display for TestStatus {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(self.as_str())
  }
}

impl TestStatus {
  /// Playwright's `TestStatus` spelling — the one every serialized
  /// report (JSON, blob, CTRF, `TeamCity`) and every consumer of them
  /// uses. `Display` prints the same strings so the two never drift.
  #[must_use]
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Passed => "passed",
      Self::Failed => "failed",
      Self::TimedOut => "timedOut",
      Self::Skipped => "skipped",
      Self::Flaky => "flaky",
      Self::Interrupted => "interrupted",
    }
  }

  /// Parse back from [`Self::as_str`]. Unknown input reads as `failed`
  /// rather than silently passing.
  #[must_use]
  pub fn parse(s: &str) -> Self {
    match s {
      "passed" => Self::Passed,
      // "timed out" was the pre-parity spelling; blobs written by an
      // older build still merge.
      "timedOut" | "timed out" | "timed-out" => Self::TimedOut,
      "skipped" => Self::Skipped,
      "flaky" => Self::Flaky,
      "interrupted" => Self::Interrupted,
      _ => Self::Failed,
    }
  }

  /// Whether this attempt counts as a failure for exit codes and
  /// `<failure>` elements.
  #[must_use]
  pub fn is_failure(self) -> bool {
    matches!(self, Self::Failed | Self::TimedOut | Self::Interrupted)
  }
}

/// Playwright's `TestCase.outcome()`: how a test reads once all its
/// attempts are in, as opposed to how one attempt ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TestOutcomeKind {
  #[default]
  Expected,
  Unexpected,
  Flaky,
  Skipped,
}

impl TestOutcomeKind {
  #[must_use]
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Expected => "expected",
      Self::Unexpected => "unexpected",
      Self::Flaky => "flaky",
      Self::Skipped => "skipped",
    }
  }
}

impl fmt::Display for TestOutcomeKind {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(self.as_str())
  }
}

/// How a test reads once every attempt is in — Playwright's
/// `TestCase.outcome()`, and the single place that rule lives.
///
/// `expected` is measured against the test's declared status, so a
/// `test.fail()` test that fails is *expected* and one that passes is
/// *unexpected*.
#[must_use]
pub fn outcome_kind(attempts: &[TestStatus], expected: ExpectedStatus) -> TestOutcomeKind {
  let Some(last) = attempts.last().copied() else {
    return TestOutcomeKind::Skipped;
  };
  if attempts.iter().all(|s| *s == TestStatus::Skipped) {
    return TestOutcomeKind::Skipped;
  }
  let matches_expectation = |status: TestStatus| match expected {
    ExpectedStatus::Pass => matches!(status, TestStatus::Passed | TestStatus::Flaky | TestStatus::Skipped),
    ExpectedStatus::Fail => matches!(status, TestStatus::Failed | TestStatus::TimedOut),
    ExpectedStatus::Skip => status == TestStatus::Skipped,
  };
  if !matches_expectation(last) {
    return TestOutcomeKind::Unexpected;
  }
  if last == TestStatus::Flaky || attempts.iter().any(|s| !matches_expectation(*s)) {
    return TestOutcomeKind::Flaky;
  }
  TestOutcomeKind::Expected
}

/// Result of a single test attempt.
#[derive(Debug, Clone)]
pub struct TestOutcome {
  pub test_id: TestId,
  pub status: TestStatus,
  pub duration: Duration,
  pub attempt: u32,
  pub max_attempts: u32,
  pub error: Option<TestFailure>,
  /// Every error this attempt produced — the hard failure first, then
  /// the soft-assertion failures. Mirrors Playwright's
  /// `TestResult.errors`; `error` is the first entry.
  pub errors: Vec<TestFailure>,
  pub attachments: Vec<Attachment>,
  /// The snapshot comparisons the attempt made; their images are among
  /// `attachments`.
  pub snapshots: Vec<crate::snapshot_record::SnapshotComparison>,
  pub steps: Vec<TestStep>,
  pub stdout: String,
  pub stderr: String,
  /// Annotations from the test definition + runtime (tags, severity, issues, etc.).
  pub annotations: Vec<TestAnnotation>,
  /// Project/run metadata (from config). Available to reporters for JSON/HTML output.
  pub metadata: serde_json::Value,
  /// Project that ran this attempt. Empty for a single-project run.
  pub project_name: String,
  /// Worker that ran it (Playwright's `TestResult.workerIndex`).
  pub worker_index: u32,
  /// Playwright's `TestResult.parallelIndex` — the worker slot, which a
  /// restarted worker reuses.
  pub parallel_index: u32,
  /// Wall-clock start of this attempt. Reports quote it as ISO-8601.
  pub start_time: SystemTime,
  /// Status this test was declared to end in (`test.fail()` flips it).
  pub expected_status: ExpectedStatus,
  /// Effective timeout for this attempt, after `test.slow()` and
  /// `testInfo.setTimeout()`.
  pub timeout: Duration,
  /// [`TestCase::metadata`], carried onto the attempt so a reporter
  /// reads it from the outcome it is handed. Distinct from
  /// [`Self::metadata`], which is the RUN's (from config).
  pub case_metadata: Option<serde_json::Value>,
}

impl Default for TestOutcome {
  fn default() -> Self {
    Self {
      test_id: TestId::default(),
      status: TestStatus::default(),
      duration: Duration::ZERO,
      attempt: 1,
      max_attempts: 1,
      error: None,
      errors: Vec::new(),
      attachments: Vec::new(),
      snapshots: Vec::new(),
      steps: Vec::new(),
      stdout: String::new(),
      stderr: String::new(),
      annotations: Vec::new(),
      metadata: serde_json::Value::Null,
      project_name: String::new(),
      worker_index: 0,
      parallel_index: 0,
      start_time: SystemTime::UNIX_EPOCH,
      expected_status: ExpectedStatus::Pass,
      timeout: Duration::ZERO,
      case_metadata: None,
    }
  }
}

impl TestOutcome {
  /// Milliseconds since the Unix epoch at which this attempt started.
  #[must_use]
  pub fn start_epoch_ms(&self) -> i64 {
    self
      .start_time
      .duration_since(SystemTime::UNIX_EPOCH)
      .ok()
      .and_then(|d| i64::try_from(d.as_millis()).ok())
      .unwrap_or_default()
  }

  /// ISO-8601 rendering of [`Self::start_time`], the form Playwright's
  /// JSON report and `JUnit`'s `timestamp` attribute both use.
  #[must_use]
  pub fn start_iso8601(&self) -> String {
    crate::identity::epoch_ms_to_iso8601(self.start_epoch_ms())
  }

  /// Tags declared on the test, without the leading `@`.
  #[must_use]
  pub fn tags(&self) -> Vec<String> {
    self
      .annotations
      .iter()
      .filter_map(|a| match a {
        TestAnnotation::Tag(tag) => Some(tag.trim_start_matches('@').to_string()),
        _ => None,
      })
      .collect()
  }
}

/// A test failure with diagnostic information.
#[derive(Debug, Clone)]
pub struct TestFailure {
  /// The class of the error, where whatever threw it has classes: `TypeError`.
  pub name: Option<String>,
  pub message: String,
  pub stack: Option<String>,
  pub diff: Option<String>,
  /// The source around where it was thrown.
  pub snippet: Option<String>,
  /// A PNG of what there was to see when it failed, from a host that has something to show.
  pub screenshot: Option<Vec<u8>>,
  /// What the subject looked like where an `expect` failed, when the host
  /// can describe it: Playwright's `TestInfoError.errorContext`.
  pub error_context: Option<String>,
}

impl fmt::Display for TestFailure {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{}", self.message)?;
    if let Some(diff) = &self.diff {
      write!(f, "\n{diff}")?;
    }
    Ok(())
  }
}

/// Whether `file` is a source of the runner, of the host built on it or of the standard
/// library, and not of the suite.
pub(crate) fn is_library_source(file: &str) -> bool {
  let parts: Vec<&str> = file.split(['/', '\\']).collect();
  let is_library = parts.windows(2).any(|pair| {
    (pair[0].starts_with("ferrijs-") && pair[1] == "src")
      || (pair[0] == "library" && matches!(pair[1], "core" | "alloc" | "std"))
  });
  is_library || (crate::reporter::product().is_own_source)(file)
}

/// The stack frame of `location`, if it is in the suite: a failure that a library raised of
/// its own, such as a fixture that timed out, has no line of the suite to show. The standard
/// library is the caller in `map_err(TestFailure::msg)`.
fn suite_frame(location: &std::panic::Location<'_>) -> Option<String> {
  (!is_library_source(location.file())).then(|| format!("at {location}"))
}

/// The line that called the caller, as [`TestFailure::stack`] has it, if it is in the suite.
/// For a host that makes failures by hand.
#[must_use]
#[track_caller]
pub fn caller_frame() -> Option<String> {
  suite_frame(std::panic::Location::caller())
}

impl TestFailure {
  /// The message after the class of the error, as Playwright has it: `TypeError: no`.
  #[must_use]
  pub fn headline(&self) -> std::borrow::Cow<'_, str> {
    match &self.name {
      Some(name) if !self.message.starts_with(name.as_str()) => format!("{name}: {}", self.message).into(),
      _ => self.message.as_str().into(),
    }
  }

  /// A failure carrying only a message, raised at the calling line: what
  /// `throw new Error(message)` is in a Playwright test.
  #[must_use]
  #[track_caller]
  pub fn msg(message: impl fmt::Display) -> Self {
    Self {
      name: None,
      message: message.to_string(),
      stack: suite_frame(std::panic::Location::caller()),
      diff: None,
      snippet: None,
      screenshot: None,
      error_context: None,
    }
  }

  /// Prefix the message with `context`, keeping the diff, stack and
  /// captured page state.
  #[must_use]
  pub fn context(mut self, context: impl fmt::Display) -> Self {
    self.message = format!("{context}: {}", self.message);
    self
  }

  /// What an error of the host's own comes to, if it is one.
  #[track_caller]
  fn described(error: crate::reporter::ErrorRef<'_>) -> Option<Self> {
    let caller = std::panic::Location::caller();
    let failure = (crate::reporter::product().describe_error)(error);
    failure.map(|failure| failure.located_at(caller))
  }

  /// Point a failure that names no line at `location`.
  fn located_at(mut self, location: &std::panic::Location<'_>) -> Self {
    if self.stack.is_none() {
      self.stack = suite_frame(location);
    }
    self
  }

  fn of_assertion(assertion: ferrijs_expect::AssertionFailure) -> Self {
    Self {
      name: None,
      message: assertion.message,
      stack: assertion.location.map(|location| format!("at {location}")),
      diff: assertion.diff,
      snippet: None,
      screenshot: None,
      error_context: assertion.error_context,
    }
  }

  #[track_caller]
  fn of_boxed(error: &(dyn std::error::Error + 'static)) -> Self {
    match Self::described(crate::reporter::ErrorRef::Boxed(error)) {
      Some(failure) => failure,
      None => Self::from_error(error),
    }
  }

  /// Any other error: its message, then each `source()` underneath it.
  #[track_caller]
  fn from_error(err: &(dyn std::error::Error + 'static)) -> Self {
    let mut message = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
      message.push_str("\n\nCaused by: ");
      message.push_str(&cause.to_string());
      source = cause.source();
    }
    Self::msg(message)
  }
}

/// `?` on any error inside a test, hook or fixture fails it with that
/// error, the way any throw fails a Playwright test. Like `anyhow::Error`,
/// `TestFailure` is therefore not itself a `std::error::Error` (the
/// blanket conversion would otherwise overlap `From<T> for T`), and a
/// message-only failure is [`TestFailure::msg`].
///
/// An [`ferrijs_expect::AssertionFailure`] keeps its diff, location and
/// error context.
impl<E> From<E> for TestFailure
where
  E: std::error::Error + Send + Sync + 'static,
{
  #[track_caller]
  fn from(err: E) -> Self {
    let mut slot = Some(err);
    let any: &mut dyn std::any::Any = &mut slot;
    if let Some(assertion) = any
      .downcast_mut::<Option<ferrijs_expect::AssertionFailure>>()
      .and_then(Option::take)
    {
      return Self::of_assertion(assertion).located_at(std::panic::Location::caller());
    }
    let Some(err) = slot else { return Self::msg("") };
    match Self::described(crate::reporter::ErrorRef::Value(&err)) {
      Some(failure) => failure,
      None => Self::from_error(&err),
    }
  }
}

/// What a test written in Rust may return: nothing, or a `Result` with any error that can
/// be shown, such as a [`TestFailure`], an `anyhow::Error`, a `Box<dyn Error>` or a text.
pub trait IntoTestResult {
  /// # Errors
  ///
  /// Returns the failure when the test returned an `Err`.
  fn into_test_result(self) -> std::result::Result<(), TestFailure>;
}

impl IntoTestResult for () {
  fn into_test_result(self) -> std::result::Result<(), TestFailure> {
    Ok(())
  }
}

impl<E: fmt::Display + 'static> IntoTestResult for std::result::Result<(), E> {
  #[track_caller]
  fn into_test_result(self) -> std::result::Result<(), TestFailure> {
    type Boxed = Box<dyn std::error::Error>;
    type Shared = Box<dyn std::error::Error + Send + Sync>;

    let Err(error) = self else { return Ok(()) };
    let mut slot = Some(error);
    let any: &mut dyn std::any::Any = &mut slot;
    if let Some(failure) = any.downcast_mut::<Option<TestFailure>>().and_then(Option::take) {
      return Err(failure);
    }
    if let Some(assertion) = any
      .downcast_mut::<Option<ferrijs_expect::AssertionFailure>>()
      .and_then(Option::take)
    {
      return Err(TestFailure::of_assertion(assertion).located_at(std::panic::Location::caller()));
    }
    if let Some(error) = any.downcast_mut::<Option<Boxed>>().and_then(Option::take) {
      return Err(TestFailure::of_boxed(error.as_ref()));
    }
    if let Some(error) = any.downcast_mut::<Option<Shared>>().and_then(Option::take) {
      return Err(TestFailure::of_boxed(error.as_ref()));
    }
    let Some(error) = slot else {
      return Err(TestFailure::msg(""));
    };
    Err(match TestFailure::described(crate::reporter::ErrorRef::Value(&error)) {
      Some(failure) => failure,
      // The long form, in which `anyhow::Error` has its causes.
      None => TestFailure::msg(format!("{error:#}")),
    })
  }
}

/// Attach context to a failure on its way out, as `anyhow::Context`:
///
/// ```ignore
/// let n: u32 = text.parse().context("todo counter")?;
/// let row = rows.first().context("no rows rendered")?;
/// ```
pub trait Context<T> {
  /// Fail with `context` in front of the underlying reason.
  ///
  /// # Errors
  ///
  /// The underlying failure, prefixed.
  fn context(self, context: impl fmt::Display) -> std::result::Result<T, TestFailure>;

  /// [`Self::context`] with the text built only on failure.
  ///
  /// # Errors
  ///
  /// The underlying failure, prefixed.
  fn with_context<C: fmt::Display>(self, context: impl FnOnce() -> C) -> std::result::Result<T, TestFailure>;
}

// Written out rather than with `map_err`, whose caller is the standard library.
impl<T, E> Context<T> for std::result::Result<T, E>
where
  TestFailure: From<E>,
{
  #[track_caller]
  fn context(self, context: impl fmt::Display) -> std::result::Result<T, TestFailure> {
    match self {
      Ok(value) => Ok(value),
      Err(e) => Err(TestFailure::from(e).context(context)),
    }
  }

  #[track_caller]
  fn with_context<C: fmt::Display>(self, context: impl FnOnce() -> C) -> std::result::Result<T, TestFailure> {
    match self {
      Ok(value) => Ok(value),
      Err(e) => Err(TestFailure::from(e).context(context())),
    }
  }
}

impl<T> Context<T> for Option<T> {
  #[track_caller]
  fn context(self, context: impl fmt::Display) -> std::result::Result<T, TestFailure> {
    match self {
      Some(value) => Ok(value),
      None => Err(TestFailure::msg(context)),
    }
  }

  #[track_caller]
  fn with_context<C: fmt::Display>(self, context: impl FnOnce() -> C) -> std::result::Result<T, TestFailure> {
    match self {
      Some(value) => Ok(value),
      None => Err(TestFailure::msg(context())),
    }
  }
}

/// An artifact attached to a test result.
#[derive(Debug, Clone)]
pub struct Attachment {
  pub name: String,
  pub content_type: String,
  pub body: AttachmentBody,
  /// The step that produced it (`stepInfo.attach`), when one did.
  pub step_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum AttachmentBody {
  Bytes(Vec<u8>),
  Path(PathBuf),
}

impl From<Vec<u8>> for AttachmentBody {
  fn from(bytes: Vec<u8>) -> Self {
    Self::Bytes(bytes)
  }
}

impl From<&[u8]> for AttachmentBody {
  fn from(bytes: &[u8]) -> Self {
    Self::Bytes(bytes.to_vec())
  }
}

impl From<String> for AttachmentBody {
  fn from(text: String) -> Self {
    Self::Bytes(text.into_bytes())
  }
}

impl From<&str> for AttachmentBody {
  fn from(text: &str) -> Self {
    Self::Bytes(text.as_bytes().to_vec())
  }
}

impl From<PathBuf> for AttachmentBody {
  fn from(path: PathBuf) -> Self {
    Self::Path(path)
  }
}

impl From<&std::path::Path> for AttachmentBody {
  fn from(path: &std::path::Path) -> Self {
    Self::Path(path.to_path_buf())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn finished(id: &str, parent: Option<&str>, start_ms: u64) -> TestStep {
    TestStep {
      step_id: id.into(),
      title: id.into(),
      category: StepCategory::TestStep,
      duration: Duration::from_millis(1),
      subtitle: None,
      params: None,
      start_time: SystemTime::UNIX_EPOCH + Duration::from_millis(start_ms),
      status: StepStatus::Passed,
      error: None,
      location: None,
      annotations: Vec::new(),
      parent_step_id: parent.map(Into::into),
      metadata: None,
      steps: Vec::new(),
    }
  }

  fn outline(steps: &[TestStep]) -> String {
    steps
      .iter()
      .map(|step| {
        if step.steps.is_empty() {
          step.title.clone()
        } else {
          format!("{}({})", step.title, outline(&step.steps))
        }
      })
      .collect::<Vec<_>>()
      .join(" ")
  }

  #[test]
  fn steps_nest_under_the_step_they_ran_inside_in_start_order() {
    // Finish order, as the runner records them: every child before its
    // parent.
    let tree = nest_steps(vec![
      finished("charge", Some("pay"), 3),
      finished("pay", Some("checkout"), 2),
      finished("receipt", Some("checkout"), 4),
      finished("checkout", None, 1),
      finished("plain", None, 5),
    ]);
    assert_eq!(outline(&tree), "checkout(pay(charge) receipt) plain");
  }

  #[test]
  fn steps_that_overlap_keep_their_start_order() {
    // Two concurrent roots: the one that started first finishes last.
    let tree = nest_steps(vec![
      finished("b-child", Some("b"), 4),
      finished("b", None, 2),
      finished("a-child", Some("a"), 3),
      finished("a", None, 1),
    ]);
    assert_eq!(outline(&tree), "a(a-child) b(b-child)");
  }

  #[test]
  fn a_step_without_its_parent_stays_visible() {
    // The parent never finished (the test timed out inside it), or
    // finished before a child that outlived its body.
    let tree = nest_steps(vec![
      finished("orphan", Some("never-finished"), 2),
      finished("early-parent", None, 1),
      finished("late-child", Some("early-parent"), 3),
    ]);
    assert_eq!(outline(&tree), "early-parent orphan late-child");
  }

  #[test]
  fn a_plain_pass_is_expected() {
    assert_eq!(
      outcome_kind(&[TestStatus::Passed], ExpectedStatus::Pass),
      TestOutcomeKind::Expected
    );
  }

  #[test]
  fn a_declared_failure_that_fails_is_expected() {
    assert_eq!(
      outcome_kind(&[TestStatus::Failed], ExpectedStatus::Fail),
      TestOutcomeKind::Expected
    );
    assert_eq!(
      outcome_kind(&[TestStatus::TimedOut], ExpectedStatus::Fail),
      TestOutcomeKind::Expected
    );
  }

  #[test]
  fn a_declared_failure_that_passes_is_unexpected() {
    assert_eq!(
      outcome_kind(&[TestStatus::Passed], ExpectedStatus::Fail),
      TestOutcomeKind::Unexpected
    );
  }

  #[test]
  fn failing_then_passing_is_flaky() {
    assert_eq!(
      outcome_kind(&[TestStatus::Failed, TestStatus::Passed], ExpectedStatus::Pass),
      TestOutcomeKind::Flaky
    );
  }

  #[test]
  fn failing_every_attempt_stays_unexpected() {
    assert_eq!(
      outcome_kind(&[TestStatus::Failed, TestStatus::Failed], ExpectedStatus::Pass),
      TestOutcomeKind::Unexpected
    );
  }

  #[test]
  fn only_skips_read_as_skipped() {
    assert_eq!(
      outcome_kind(&[TestStatus::Skipped], ExpectedStatus::Pass),
      TestOutcomeKind::Skipped
    );
    assert_eq!(outcome_kind(&[], ExpectedStatus::Pass), TestOutcomeKind::Skipped);
  }

  #[test]
  fn status_strings_round_trip_and_accept_the_old_spelling() {
    for status in [
      TestStatus::Passed,
      TestStatus::Failed,
      TestStatus::TimedOut,
      TestStatus::Skipped,
      TestStatus::Flaky,
      TestStatus::Interrupted,
    ] {
      assert_eq!(TestStatus::parse(status.as_str()), status);
    }
    assert_eq!(TestStatus::parse("timed out"), TestStatus::TimedOut);
    assert_eq!(TestStatus::parse("timed-out"), TestStatus::TimedOut);
    assert_eq!(
      TestStatus::parse("nonsense"),
      TestStatus::Failed,
      "unknown never passes"
    );
  }

  #[derive(Debug)]
  struct Outer(std::io::Error);

  impl std::fmt::Display for Outer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      f.write_str("loading fixtures")
    }
  }

  impl std::error::Error for Outer {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
      Some(&self.0)
    }
  }

  fn parse_count(text: &str) -> crate::Result<u32> {
    let re = regex::Regex::new(r"(\d+)")?;
    let digits = re.captures(text).and_then(|c| c.get(1)).context("no number rendered")?;
    Ok(digits.as_str().parse::<u32>()?)
  }

  #[test]
  fn question_mark_accepts_any_error() {
    assert_eq!(parse_count("Count: 42").unwrap(), 42);
    assert_eq!(parse_count("Count: none").unwrap_err().message, "no number rendered");
    let overflow = parse_count("Count: 99999999999").unwrap_err();
    assert_eq!(overflow.message, "number too large to fit in target type");

    let json: std::result::Result<u32, _> = serde_json::from_str("nope");
    let failure = TestFailure::from(json.unwrap_err());
    assert!(failure.message.starts_with("expected ident"), "{}", failure.message);
  }

  #[test]
  fn an_error_source_chain_is_kept() {
    let failure = TestFailure::from(Outer(std::io::Error::other("disk full")));
    assert_eq!(failure.message, "loading fixtures\n\nCaused by: disk full");
  }

  #[test]
  fn an_assertion_failure_keeps_its_rendering() {
    let mut assertion =
      ferrijs_expect::AssertionFailure::new("expect(value).toBe() failed", Some("Expected: 1".into()));
    assertion.error_context = Some("- button".into());
    let failure = TestFailure::from(assertion);
    assert_eq!(failure.message, "expect(value).toBe() failed");
    assert_eq!(failure.diff.as_deref(), Some("Expected: 1"));
    assert_eq!(failure.error_context.as_deref(), Some("- button"));
  }

  #[test]
  fn context_prefixes_without_losing_detail() {
    let mut inner = TestFailure::msg("boom");
    inner.diff = Some("diff".into());
    let failure = Err::<(), _>(inner).context("saving the cart").unwrap_err();
    assert_eq!(failure.message, "saving the cart: boom");
    assert_eq!(failure.diff.as_deref(), Some("diff"));
    let lazy = None::<u8>.with_context(|| format!("row {}", 3)).unwrap_err();
    assert_eq!(lazy.message, "row 3");
  }

  #[test]
  fn a_plan_keeps_its_suites_in_the_order_their_tests_were_added() {
    let mut builder = TestPlanBuilder::new();
    let added: Vec<String> = (0..16).map(|n| format!("{n:02}.spec.ts")).collect();
    for file in &added {
      let id = TestId {
        file: file.clone(),
        suite: Some(format!("{file}::root")),
        name: "works".into(),
        ..TestId::default()
      };
      builder.add_test(TestCase::new(id, |_| async { Ok(()) }));
    }
    let files: Vec<String> = builder
      .build()
      .suites
      .iter()
      .map(|suite| suite.tests[0].id.file.clone())
      .collect();
    assert_eq!(files, added);
  }

  /// Which of a test's steps the trace of the host has.
  #[derive(Default)]
  struct Told(Arc<std::sync::Mutex<Vec<String>>>);

  struct Span(Arc<std::sync::Mutex<Vec<String>>>, String);

  impl StepTracer for Told {
    fn open(&self, step: &TracedStep<'_>) -> Option<Box<dyn StepSpan>> {
      let about = step.subtitle.unwrap_or_default();
      lock(&self.0).push(format!("{} nests={} {about}", step.title, step.nests));
      Some(Box::new(Span(Arc::clone(&self.0), step.title.to_owned())))
    }
  }

  impl StepSpan for Span {
    fn close(self: Box<Self>, error: Option<String>) {
      lock(&self.0).push(format!("{} ended {}", self.1, error.unwrap_or_default()));
    }
  }

  /// A failed assertion is where a viewer opens the trace.
  #[tokio::test]
  async fn the_trace_is_told_of_assertions_too() {
    let info = TestInfo::new_anonymous();
    let told = Told::default();
    let lines = Arc::clone(&told.0);
    *lock(&info.step_tracer) = Some(Arc::new(told));
    let _hook = info.begin_step("beforeEach", StepCategory::Hook).await;
    let mut spec = crate::step::StepSpec::new("toBe".to_owned());
    spec.options.subtitle = Some("getByText('q')".to_owned());
    let failed = info.open_step_now(spec, false).step_id;
    let outcome = crate::step::StepOutcome {
      status: StepStatus::Failed,
      error: Some("no".to_owned()),
      annotations: Vec::new(),
    };
    info.close_step_now(&failed, outcome);
    let lines = lock(&lines).clone();
    assert_eq!(
      lines,
      [
        "beforeEach nests=true ",
        "toBe nests=false getByText('q')",
        "toBe ended no"
      ]
    );
  }

  #[test]
  fn the_running_step_is_the_innermost_that_runs_code() {
    let info = TestInfo::new_anonymous();
    assert_eq!(info.running_step(), None);
    let open = |title: &str, nests| {
      info
        .open_step_now(crate::step::StepSpec::new(title.to_owned()), nests)
        .step_id
    };
    let outer = open("outer", true);
    let inner = open("inner", true);
    let _click = open("click", false);
    assert_eq!(info.running_step().as_ref(), Some(&inner), "nothing goes under a leaf");
    let passed = crate::step::StepOutcome {
      status: StepStatus::Passed,
      error: None,
      annotations: Vec::new(),
    };
    info.close_step_now(&inner, passed);
    assert_eq!(info.running_step(), Some(outer));
  }
}
