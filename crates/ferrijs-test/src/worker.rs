//! Worker: runs its share of the plan, one test at a time, with the
//! fixtures, hooks and budget each test is owed.
//!
//! Hook execution model (matching Playwright):
//! - beforeAll: once per suite PER WORKER, tracked in `active_suites` map
//! - afterAll: when worker finishes, for every suite that had beforeAll run
//! - beforeEach: before every test, gets the test's fixture pool
//! - afterEach: after every test (even on failure), gets the test's fixture pool
//!
//! Serial batches: all tests run in order on this worker. On first failure, remaining
//! tests are skipped but afterAll still runs.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use rustc_hash::FxHashMap;
use tokio::sync::{Mutex, mpsc};

use crate::budget::{BudgetStart, Timedout, Watchdog, run_within_updates_from};
use crate::config::TestConfig;
use crate::dispatcher::{SerialBatch, TestAssignment, WorkItem};
use crate::fixture::{FixturePool, FixtureScope};
use crate::model::{
  Attachment, ExpectedStatus, Hooks, StepCategory, TestAnnotation, TestFailure, TestInfo, TestOutcome, TestStatus,
};
use crate::reporter::{EventBus, ReporterEvent};

/// Why a worker stopped taking work.
pub struct WorkerExit {
  /// An item taken from the queue and not run, for the next worker.
  pub pending: Option<WorkItem>,
}

/// What a host does around each attempt beyond the fixtures it provides:
/// keep evidence of a failure (a screenshot, a trace, a node log).
pub trait AttemptHook: Send + Sync {
  /// The attempt finished; `failed` when its body or a hook failed.
  /// Returns attachments to add to the outcome.
  fn after_attempt(
    &self,
    pool: FixturePool,
    test_info: Arc<TestInfo>,
    failed: bool,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Attachment>> + Send>>;
}

pub struct WorkerTestResult {
  /// Shared with the reporter event that carried it: an outcome holds
  /// the attempt's screenshots and step tree, and copying it per
  /// consumer is the single largest allocation a finished test makes.
  pub outcome: Arc<TestOutcome>,
  pub should_retry: bool,
  /// The case as it was scheduled, so a retry runs with every setting it
  /// was declared with: timeout, retries, `test.fail()`, annotations, the
  /// `test.use` bag.
  pub test: crate::model::TestCase,
  pub suite_key: String,
  pub hooks: Arc<Hooks>,
  pub suite_mode: crate::model::SuiteMode,
  /// The tests of this test's serial group that never started because it
  /// failed and will be retried; they run after the retry, in order, on
  /// the same worker.
  pub serial_tail: Vec<TestAssignment>,
}

/// Per-suite state tracked on this worker.
struct SuiteState {
  repeat_each_index: u32,
  before_all_ran: bool,
  before_all_failed: bool,
  hooks: Arc<Hooks>,
  fixture_pool: FixturePool,
}

/// A worker that processes tests sequentially.
pub struct Worker {
  /// Unique across the whole run, including projects executing at the
  /// same time: it names this worker's scratch directory and is what a
  /// UI is told, so two workers sharing a number would share artifacts.
  pub id: u32,
  /// Which of this runner's worker slots this is (`0..workers`). The
  /// number a test sees as `parallelIndex`.
  pub slot: u32,
  config: Arc<TestConfig>,
  /// See [`TestInfo::config_document`].
  config_document: Arc<std::sync::OnceLock<Arc<serde_json::Value>>>,
  event_bus: Option<EventBus>,
  hook: Option<Arc<dyn AttemptHook>>,
  watchdog: Arc<Watchdog>,
}

pub(crate) fn test_artifact_dir_name(id: &crate::model::TestId, project: &str) -> String {
  let mut titles = id.title_path();
  let file = titles.remove(0);
  let name = artifact_dir_name(&file, &titles.join(" "), project);
  if id.repeat_each_index == 0 {
    name
  } else {
    format!("{name}-repeat{}", id.repeat_each_index)
  }
}

/// The name of a test's folder under `outputDir`, as Playwright's
/// `TestInfo.outputDir` builds it (`worker/testInfo.ts`): the spec path
/// without its `.spec`/`.test` extension and with its separators as `-`,
/// then the title path through `sanitizeForFilePath`, trimmed to a length
/// a Windows path can carry. No separator, `..`, or character a Windows
/// file name refuses survives, so every artifact stays inside `outputDir`.
pub(crate) fn artifact_dir_name(file: &str, title: &str, project: &str) -> String {
  let file = strip_test_extension(file).replace(['/', '\\', ':'], "-");
  let name = crate::snapshot_path::trim_long_string(
    &format!("{file}-{}", crate::snapshot_path::sanitize_for_file_path(title)),
    crate::snapshot_path::WINDOWS_FRIENDLY_LENGTH,
  );
  if project.is_empty() {
    name
  } else {
    format!(
      "{name}-{}",
      crate::model::hex_prefix(&crate::identity::sha1_hex(project.as_bytes()), 12)
    )
  }
}

fn strip_test_extension(file: &str) -> &str {
  const KINDS: [&str; 2] = [".spec.", ".test."];
  const EXTENSIONS: [&str; 8] = ["js", "ts", "jsx", "tsx", "mjs", "mts", "cjs", "cts"];
  KINDS
    .iter()
    .flat_map(|kind| EXTENSIONS.iter().map(move |ext| (kind, ext)))
    .find_map(|(kind, ext)| file.strip_suffix(ext)?.strip_suffix(kind))
    .unwrap_or(file)
}

/// `TestInfo.outputDir` / `snapshotDir` are user-facing and absolute in
/// Playwright (`testInfo.outputDir: "Absolute path to a directory..."`);
/// the config keeps its relative form for display. A relative dir also
/// breaks consumers that resolve paths against a different working
/// directory — e.g. the browser stat'ing a `setInputFiles` path.
fn absolutize(p: std::path::PathBuf) -> std::path::PathBuf {
  std::path::absolute(&p).unwrap_or(p)
}

/// Playwright's `snapshotDir`: the configured one, else `testDir`, else
/// the directory of the config file.
fn snapshot_dir(config: &crate::config::TestConfig) -> std::path::PathBuf {
  let dir = config
    .snapshot_dir
    .as_ref()
    .or(config.test_dir.as_ref())
    .map(std::path::PathBuf::from)
    .or_else(|| config.config_dir.clone())
    .unwrap_or_else(|| std::path::PathBuf::from("."));
  absolutize(dir)
}

impl Worker {
  #[must_use]
  pub fn new(
    id: u32,
    slot: u32,
    config: Arc<TestConfig>,
    event_bus: Option<EventBus>,
    hook: Option<Arc<dyn AttemptHook>>,
  ) -> Self {
    Self {
      id,
      slot,
      config,
      config_document: Arc::default(),
      event_bus,
      hook,
      watchdog: Arc::default(),
    }
  }

  /// The run facts every outcome this worker produces carries: which
  /// worker and slot ran it, under which project, when it started, and
  /// what it was declared to do. Sites fill the rest.
  fn outcome_base(&self, test: &crate::model::TestCase, started_at: SystemTime) -> TestOutcome {
    TestOutcome {
      project_name: self.config.name.clone().unwrap_or_default(),
      worker_index: self.id,
      parallel_index: self.slot,
      start_time: started_at,
      expected_status: test.expected_status,
      timeout: test
        .timeout
        .unwrap_or_else(|| Duration::from_millis(self.config.timeout)),
      metadata: self.config.metadata.clone(),
      case_metadata: test.metadata.clone(),
      ..Default::default()
    }
  }

  /// The `expect` block this worker's project resolved to. Every
  /// assertion a test makes — in a hook, in the body, in a fixture —
  /// defaults from it, which is why the whole test runs inside the
  /// scope rather than just the body.
  fn expect_config(&self) -> Arc<crate::config::ExpectConfig> {
    Arc::new(self.config.resolved_expect(None))
  }

  fn create_suite_test_info(&self, suite_key: &str, repeat_each_index: u32) -> Arc<TestInfo> {
    Arc::new(TestInfo {
      test_id: crate::model::TestId {
        root_path: None,
        repeat_each_index,
        file: suite_key.to_string(),
        suite: None,
        name: "suite hooks".to_string(),
        line: None,
        column: None,
      },
      title_path: vec![suite_key.to_string(), "suite hooks".to_string()],
      retry: 0,
      worker_index: self.id,
      parallel_index: self.slot,
      repeat_each_index,
      output_dir: absolutize(self.config.output_dir.join("__suite_hooks__").join(artifact_dir_name(
        suite_key.split("::").next().unwrap_or(suite_key),
        &suite_key.split("::").skip(1).collect::<Vec<_>>().join(" "),
        self.config.name.as_deref().unwrap_or_default(),
      ))),
      snapshot_dir: snapshot_dir(&self.config),
      snapshot_path_template: self.config.snapshot_path_template.clone(),
      update_snapshots: self.config.update_snapshots,
      ignore_snapshots: self.config.ignore_snapshots,
      attachments: Arc::new(Mutex::new(Vec::new())),
      snapshots: Arc::default(),
      snapshot_attachments: Arc::default(),
      steps: Arc::default(),
      soft_errors: Arc::new(std::sync::Mutex::new(Vec::new())),
      non_retriable: Arc::new(std::sync::atomic::AtomicBool::new(false)),
      errors: Arc::new(Mutex::new(Vec::new())),
      snapshot_suffix: Arc::new(Mutex::new(String::new())),
      column: None,
      project: None,
      config_snapshot: Some(Arc::clone(&self.config)),
      config_document: Arc::clone(&self.config_document),
      expect: Arc::new(self.config.resolved_expect(None)),
      config_dir: self.config.config_dir.clone().unwrap_or_default(),
      test_dir: self
        .config
        .test_dir
        .as_ref()
        .map_or_else(std::path::PathBuf::new, std::path::PathBuf::from),
      snapshot_names: Arc::new(std::sync::Mutex::new(crate::snapshot_path::SnapshotNames::default())),
      aria_snapshot_names: Arc::new(std::sync::Mutex::new(crate::snapshot_path::SnapshotNames::default())),
      timeout: Duration::from_millis(self.config.timeout),
      tags: Vec::new(),
      start_time: Instant::now(),
      event_bus: self.event_bus.clone(),
      annotations: Arc::new(Mutex::new(Vec::new())),
      step_tracer: Arc::new(std::sync::Mutex::new(None)),
      open_steps: Arc::default(),
      output: std::sync::Arc::new(std::sync::Mutex::new(crate::model::TestOutput::default())),
    })
  }

  /// Run `afterAll` for every suite whose `beforeAll` ran on this worker.
  async fn run_after_all(&self, active_suites: &FxHashMap<String, SuiteState>) {
    for (suite_key, state) in active_suites {
      if !state.before_all_ran {
        continue;
      }
      for (i, hook) in state.hooks.after_all.iter().enumerate() {
        let title = hook_title("afterAll", i, state.hooks.after_all.len());
        // afterAll has no test context: its steps go under a synthetic
        // test named after the suite.
        let step = SuiteHookStep {
          test_id: crate::model::TestId {
            root_path: None,
            repeat_each_index: state.repeat_each_index,
            file: suite_key.clone(),
            suite: None,
            name: title.clone(),
            line: None,
            column: None,
          },
          step_id: format!("hook:afterAll:{suite_key}:{i}"),
          title,
          describe: ToString::to_string,
        };
        if let Err(e) = self.run_suite_hook(hook, &state.fixture_pool, step).await {
          tracing::warn!(target: "ferrijs_test::worker", "afterAll error: {e}");
        }
      }
    }
  }

  /// Run work items from `rx` until it closes or `stop_flag` is set, then
  /// tear down every fixture pool. Returns the item
  /// of the next `repeatEach` repetition, which this worker stopped at
  /// rather than run.
  ///
  /// # Errors
  ///
  /// Returns every fixture teardown and browser close failure, joined.
  #[tracing::instrument(skip_all, fields(worker_id = self.id))]
  pub async fn run(
    &self,
    custom_fixture_pool: FixturePool,
    rx: async_channel::Receiver<WorkItem>,
    place: &crate::dispatcher::RosterPlace,
    result_tx: mpsc::Sender<WorkerTestResult>,
    stop_flag: Arc<std::sync::atomic::AtomicBool>,
    mut pending: Option<WorkItem>,
  ) -> crate::Result<WorkerExit> {
    if let Some(event_bus) = &self.event_bus {
      event_bus.emit(ReporterEvent::WorkerStarted { worker_id: self.id });
    }

    let root_fixture_pool = custom_fixture_pool;
    let custom_fixture_pool = root_fixture_pool.child_with_defs(FxHashMap::default(), FixtureScope::Worker);

    let mut active_suites: FxHashMap<String, SuiteState> = FxHashMap::default();

    let mut repetition = None;
    while let Some(item) = match pending.take() {
      Some(item) => Some(item),
      None => place.next_or_leave(&rx),
    } {
      // `--max-failures` / `-x` flips this flag; drop any items that were
      // already buffered in the channel rather than processing them.
      if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
        break;
      }
      let index = item.repeat_each_index();
      if repetition.is_some_and(|previous| previous != index) {
        pending = Some(item);
        break;
      }
      repetition = Some(index);
      let locks = item.lock_names();
      let _held = crate::locks::acquire(locks.iter().map(String::as_str)).await;
      match item {
        WorkItem::Single(assignment) => {
          let result = ferrijs_expect::with_expect_config(
            self.expect_config(),
            Box::pin(self.run_single(&custom_fixture_pool, &mut active_suites, *assignment)),
          )
          .await;
          if result_tx.send(result).await.is_err() {
            break;
          }
        },
        WorkItem::Serial(batch) => {
          let results = Box::pin(self.run_serial_batch(&custom_fixture_pool, &mut active_suites, batch)).await;
          for result in results {
            if result_tx.send(result).await.is_err() {
              break;
            }
          }
        },
      }
      // Yield so the runner can observe the just-sent result and trip the
      // stop flag (for `--max-failures` / `-x`) before this worker races
      // to pull the next item out of the buffered channel.
      tokio::task::yield_now().await;
    }

    // Run afterAll for every suite that had beforeAll on this worker.
    Box::pin(self.run_after_all(&active_suites)).await;

    let mut cleanup_errors = Vec::new();
    for state in active_suites.values() {
      if let Err(error) = state.fixture_pool.teardown_all().await {
        cleanup_errors.push(error.to_string());
      }
    }
    for pool in [&custom_fixture_pool, &root_fixture_pool] {
      if let Err(error) = pool.teardown_all().await {
        cleanup_errors.push(error.to_string());
      }
    }

    if let Some(event_bus) = &self.event_bus {
      event_bus.emit(ReporterEvent::WorkerFinished { worker_id: self.id });
    }
    if cleanup_errors.is_empty() {
      Ok(WorkerExit { pending })
    } else {
      Err(TestFailure::msg(cleanup_errors.join("; ")))
    }
  }

  /// Run a serial batch: all tests in order, skip rest on failure.
  async fn run_serial_batch(
    &self,
    custom_pool: &FixturePool,
    active_suites: &mut FxHashMap<String, SuiteState>,
    batch: SerialBatch,
  ) -> Vec<WorkerTestResult> {
    let mut results = Vec::with_capacity(batch.assignments.len());
    let mut serial_failed = false;

    let mut assignments = batch.assignments.into_iter();
    while let Some(assignment) = assignments.next() {
      if serial_failed {
        // Skip remaining tests in the serial suite.
        let test = &assignment.test;
        let outcome = Arc::new(TestOutcome {
          test_id: test.id.clone(),
          status: TestStatus::Skipped,
          duration: Duration::ZERO,
          attempt: assignment.attempt,
          max_attempts: test.retries.unwrap_or(self.config.retries) + 1,
          error: Some(TestFailure {
            message: "skipped due to previous failure in serial suite".into(),
            stack: None,
            diff: None,
            error_context: None,
          }),
          annotations: test.annotations.clone(),
          ..self.outcome_base(test, SystemTime::now())
        });
        if let Some(event_bus) = &self.event_bus {
          event_bus.emit(ReporterEvent::TestFinished {
            outcome: Arc::clone(&outcome),
          });
        }
        results.push(WorkerTestResult {
          outcome,
          should_retry: false,
          test: assignment.test.clone(),
          suite_key: assignment.suite_key,
          hooks: assignment.hooks,
          suite_mode: assignment.suite_mode,
          serial_tail: Vec::new(),
        });
        continue;
      }

      let mut result = ferrijs_expect::with_expect_config(
        self.expect_config(),
        Box::pin(self.run_single(custom_pool, active_suites, assignment)),
      )
      .await;
      if result.should_retry {
        // The group resumes at the retry: what never started rides with
        // it instead of being reported skipped and then run anyway.
        result.serial_tail = assignments.by_ref().collect();
        results.push(result);
        break;
      }
      if result.outcome.status == TestStatus::Failed || result.outcome.status == TestStatus::TimedOut {
        serial_failed = true;
      }
      results.push(result);
    }

    results
  }

  /// Run a single test with full hook lifecycle.
  #[tracing::instrument(skip_all, fields(worker_id = self.id, test, attempt = assignment.attempt))]
  async fn run_single(
    &self,
    custom_pool: &FixturePool,
    active_suites: &mut FxHashMap<String, SuiteState>,
    assignment: TestAssignment,
  ) -> WorkerTestResult {
    let test = &assignment.test;
    tracing::Span::current().record("test", test.id.full_name().as_str());
    let attempt = assignment.attempt;
    let max_attempts = test.retries.unwrap_or(self.config.retries) + 1;

    tracing::debug!(
      target: "ferrijs_test::worker",
      worker = self.id,
      test = test.id.full_name(),
      attempt,
      max_attempts,
      "dispatching test",
    );

    // If beforeAll failed, skip this test.
    if Box::pin(self.ensure_suite_ready(custom_pool, active_suites, &assignment)).await {
      let outcome = TestOutcome {
        test_id: test.id.clone(),
        status: TestStatus::Skipped,
        duration: Duration::ZERO,
        attempt,
        max_attempts,
        error: Some(TestFailure {
          message: format!("skipped: beforeAll failed for suite '{}'", assignment.suite_key),
          stack: None,
          diff: None,
          error_context: None,
        }),
        annotations: test.annotations.clone(),
        ..self.outcome_base(test, SystemTime::now())
      };
      return self.finish(outcome, false, assignment);
    }

    if should_skip(test, &self.config.use_options) {
      let outcome = TestOutcome {
        test_id: test.id.clone(),
        status: TestStatus::Skipped,
        duration: Duration::ZERO,
        attempt,
        max_attempts,
        annotations: test.annotations.clone(),
        ..self.outcome_base(test, SystemTime::now())
      };
      return self.finish(outcome, false, assignment);
    }

    if let Some(event_bus) = &self.event_bus {
      event_bus.emit(ReporterEvent::TestStarted {
        test_id: test.id.clone(),
        project: self.config.name.clone().unwrap_or_default(),
        attempt,
        worker_id: self.id,
      });
    }

    let (outcome, should_retry) = Box::pin(self.run_attempt(custom_pool, &assignment, max_attempts)).await;
    self.finish(outcome, should_retry, assignment)
  }

  /// Report a finished attempt and hand it back to the runner.
  fn finish(&self, outcome: TestOutcome, should_retry: bool, assignment: TestAssignment) -> WorkerTestResult {
    let outcome = Arc::new(outcome);
    if let Some(event_bus) = &self.event_bus {
      event_bus.emit(ReporterEvent::TestFinished {
        outcome: Arc::clone(&outcome),
      });
    }
    WorkerTestResult {
      outcome,
      should_retry,
      test: assignment.test,
      suite_key: assignment.suite_key,
      hooks: assignment.hooks,
      suite_mode: assignment.suite_mode,
      serial_tail: Vec::new(),
    }
  }

  /// Set up the test's suite on this worker the first time one of its
  /// tests arrives: its fixture pool, its worker-scope `auto` fixtures and
  /// its `beforeAll` hooks. Returns whether a `beforeAll` hook failed, in
  /// which case none of the suite's tests run.
  async fn ensure_suite_ready(
    &self,
    custom_pool: &FixturePool,
    active_suites: &mut FxHashMap<String, SuiteState>,
    assignment: &TestAssignment,
  ) -> bool {
    let test_id = &assignment.test.id;
    let suite_key = &assignment.suite_key;
    let hooks = &assignment.hooks;
    let suite_state = active_suites.entry(suite_key.clone()).or_insert_with(|| {
      let suite_test_info = self.create_suite_test_info(suite_key, test_id.repeat_each_index);
      let suite_pool = custom_pool.child_with_defs(FxHashMap::default(), FixtureScope::Worker);
      suite_pool.inject("test_info", suite_test_info);

      SuiteState {
        repeat_each_index: test_id.repeat_each_index,
        before_all_ran: false,
        before_all_failed: false,
        hooks: Arc::clone(hooks),
        fixture_pool: suite_pool,
      }
    });

    // Worker-scope `auto: true` fixtures resolve once before beforeAll runs.
    for name in suite_state.fixture_pool.auto_fixture_names_for(FixtureScope::Worker) {
      if let Err(e) = suite_state.fixture_pool.resolve(&name).await {
        tracing::warn!(target: "ferrijs_test::worker", "auto fixture '{name}' (suite) failed: {e}");
      }
    }

    if !suite_state.before_all_ran && !hooks.before_all.is_empty() {
      for (i, hook) in hooks.before_all.iter().enumerate() {
        let step = SuiteHookStep {
          test_id: test_id.clone(),
          step_id: format!("hook:beforeAll:{suite_key}:{i}"),
          title: hook_title("beforeAll", i, hooks.before_all.len()),
          describe: |failure| failure.message.clone(),
        };
        let result = self.run_suite_hook(hook, &suite_state.fixture_pool, step).await;
        if let Err(e) = result {
          tracing::error!(target: "ferrijs_test::worker", "beforeAll failed for {suite_key}: {e}");
          suite_state.before_all_failed = true;
          break;
        }
      }
      suite_state.before_all_ran = true;
    }
    suite_state.before_all_failed
  }

  /// Run one `beforeAll` / `afterAll` hook, reported as a step of
  /// `step.test_id`.
  async fn run_suite_hook(
    &self,
    hook: &crate::model::SuiteHookFn,
    pool: &FixturePool,
    step: SuiteHookStep,
  ) -> Result<(), TestFailure> {
    if let Some(event_bus) = &self.event_bus {
      event_bus.emit(ReporterEvent::StepStarted(Arc::new(
        crate::reporter::StepStartedEvent {
          project: self.config.name.clone().unwrap_or_default(),
          test_id: step.test_id.clone(),
          step_id: step.step_id.clone(),
          parent_step_id: None,
          title: step.title.clone(),
          category: StepCategory::Hook,
          location: None,
          subtitle: None,
          params: None,
        },
      )));
    }
    let start = Instant::now();
    let result = run_caught(hook(pool.clone())).await;
    let duration = start.elapsed();
    if let Some(event_bus) = &self.event_bus {
      event_bus.emit(ReporterEvent::StepFinished(Arc::new(
        crate::reporter::StepFinishedEvent {
          project: self.config.name.clone().unwrap_or_default(),
          test_id: step.test_id,
          step_id: step.step_id,
          title: step.title,
          category: StepCategory::Hook,
          duration,
          error: result.as_ref().err().map(step.describe),
          metadata: None,
          annotations: Vec::new(),
        },
      )));
    }
    result
  }

  /// The test's own `TestInfo` for this attempt.
  fn new_test_info(
    &self,
    test: &crate::model::TestCase,
    attempt: u32,
    timeout: Duration,
    start: Instant,
  ) -> Arc<TestInfo> {
    let test_id = &test.id;
    Arc::new(TestInfo {
      test_id: test_id.clone(),
      title_path: test_id.title_path(),
      retry: attempt.saturating_sub(1),
      worker_index: self.id,
      parallel_index: self.slot,
      repeat_each_index: test_id.repeat_each_index,
      output_dir: absolutize(self.config.output_dir.join(test_artifact_dir_name(
        test_id,
        self.config.name.as_deref().unwrap_or_default(),
      ))),
      snapshot_dir: snapshot_dir(&self.config),
      snapshot_path_template: self.config.snapshot_path_template.clone(),
      update_snapshots: self.config.update_snapshots,
      ignore_snapshots: self.config.ignore_snapshots,
      attachments: Arc::new(Mutex::new(Vec::new())),
      snapshots: Arc::default(),
      snapshot_attachments: Arc::default(),
      steps: Arc::default(),
      soft_errors: Arc::new(std::sync::Mutex::new(Vec::new())),
      non_retriable: Arc::new(std::sync::atomic::AtomicBool::new(false)),
      errors: Arc::new(Mutex::new(Vec::new())),
      snapshot_suffix: Arc::new(Mutex::new(String::new())),
      column: None,
      project: None,
      config_snapshot: Some(Arc::clone(&self.config)),
      config_document: Arc::clone(&self.config_document),
      expect: Arc::new(self.config.resolved_expect(None)),
      config_dir: self.config.config_dir.clone().unwrap_or_default(),
      test_dir: self
        .config
        .test_dir
        .as_ref()
        .map_or_else(std::path::PathBuf::new, std::path::PathBuf::from),
      snapshot_names: Arc::new(std::sync::Mutex::new(crate::snapshot_path::SnapshotNames::default())),
      aria_snapshot_names: Arc::new(std::sync::Mutex::new(crate::snapshot_path::SnapshotNames::default())),
      timeout,
      tags: test
        .annotations
        .iter()
        .filter_map(|a| match a {
          TestAnnotation::Tag(t) => Some(t.clone()),
          _ => None,
        })
        .collect(),
      start_time: start,
      event_bus: self.event_bus.clone(),
      annotations: Arc::new(Mutex::new(Vec::new())),
      step_tracer: Arc::new(std::sync::Mutex::new(None)),
      open_steps: Arc::default(),
      output: std::sync::Arc::new(std::sync::Mutex::new(crate::model::TestOutput::default())),
    })
  }

  /// Everything one attempt runs against: its `TestInfo` and the fixture
  /// pool built for it.
  fn prepare_attempt(
    &self,
    custom_pool: &FixturePool,
    test: &crate::model::TestCase,
    attempt: u32,
    timeout: Duration,
    start: Instant,
  ) -> AttemptRun {
    let test_info = self.new_test_info(test, attempt, timeout, start);
    let test_pool = custom_pool.child_with_defs(FxHashMap::default(), FixtureScope::Test);
    test_pool.inject("test_info", Arc::clone(&test_info));
    let modifiers = Arc::new(crate::TestModifiers::default());
    modifiers.timeout_updates.send_replace(timeout);
    test_pool.inject("__test_modifiers", Arc::clone(&modifiers));
    AttemptRun {
      test_info,
      test_pool,
      modifiers,
    }
  }

  /// One attempt of the test, from fixture setup to the outcome, and
  /// whether it should be retried.
  async fn run_attempt(
    &self,
    custom_pool: &FixturePool,
    assignment: &TestAssignment,
    max_attempts: u32,
  ) -> (TestOutcome, bool) {
    let test = &assignment.test;
    let attempt = assignment.attempt;
    let hooks = &assignment.hooks;
    let start = Instant::now();
    let started_at = SystemTime::now();
    let run = self.prepare_attempt(custom_pool, test, attempt, self.timeout_for(test), start);

    let AttemptSetup {
      budget,
      before_each_err,
      timed_out_while,
    } = Box::pin(self.set_up_attempt(&run, test, &hooks.before_each)).await;

    let timeout_result = if timed_out_while.is_some() {
      Err(Timedout)
    } else if let Some(err) = before_each_err {
      Ok(Err(err))
    } else {
      // Soft assertions raised anywhere in the body land on this test's
      // own collector and fail it at the end, instead of stopping here.
      run_within_updates_from(
        &budget,
        run.modifiers.timeout_updates.subscribe(),
        run.in_test_scope(run_caught((test.test_fn)(run.test_pool.clone()))),
      )
      .await
    };
    let timeout_dur = *run.modifiers.timeout_updates.borrow();

    let after = AfterBudget::new(&self.config, timeout_dur, Arc::clone(&self.watchdog));
    let mut teardown_stuck = Box::pin(run.run_after_each(&hooks.after_each, &after)).await;

    let test_failed =
      timeout_result.as_ref().is_err() || timeout_result.as_ref().is_ok_and(std::result::Result::is_err);
    let ended = AttemptEnd {
      attempt,
      timeout_result,
      timeout_dur,
      timed_out_while,
    };
    let evidence = match &self.hook {
      Some(hook) => after_hooks_step(
        &after.start,
        &after.updates,
        &mut teardown_stuck,
        "keeping the attempt's evidence",
        hook.after_attempt(run.test_pool.clone(), Arc::clone(&run.test_info), test_failed),
      )
      .await
      .unwrap_or_default(),
      None => Vec::new(),
    };
    let settled = Settled {
      start,
      started_at,
      max_attempts,
      evidence,
      teardown_failure: teardown_stuck.map(|phase| after.exceeded_while(phase)),
    };
    Box::pin(self.settle_outcome(test, &run, ended, settled)).await
  }

  /// Set up what the attempt's body runs with: the worker-scope fixtures
  /// outside the test's budget, then the test's budget, its `auto`
  /// fixtures, its page when the video is recorded, and its `beforeEach`
  /// hooks.
  ///
  /// # Errors
  ///
  /// Returns the failure to create the page the video records, which
  /// fails the attempt.
  async fn set_up_attempt(
    &self,
    run: &AttemptRun,
    test: &crate::model::TestCase,
    before_each: &[crate::model::HookFn],
  ) -> AttemptSetup {
    // Worker-scoped fixtures are set up outside the test's budget, as
    // Playwright gives them a slot of their own.
    let mut before_each_err = run
      .test_pool
      .resolve_worker_dependencies(&test.fixture_requests)
      .await
      .err();

    // Test-scoped fixture setup, beforeEach and the body then spend one
    // budget, as they do in Playwright (`workerMain.ts` runs them in the
    // test's default slot).
    let budget = BudgetStart::watched_by(Arc::clone(&self.watchdog));
    let mut timed_out_while: Option<&'static str> = None;
    if before_each_err.is_none() {
      match run.set_up_auto_fixtures(&budget).await {
        Ok(result) => before_each_err = result.err(),
        Err(Timedout) => timed_out_while = Some("setting up fixtures"),
      }
    }
    if before_each_err.is_none() && timed_out_while.is_none() {
      match Box::pin(run.run_before_each(before_each, &budget)).await {
        Ok(Ok(())) => {},
        Ok(Err(e)) => before_each_err = Some(e),
        Err(Timedout) => timed_out_while = Some("running beforeEach hooks"),
      }
    }
    AttemptSetup {
      budget,
      before_each_err,
      timed_out_while,
    }
  }

  /// The test's timeout: its own or the config's, tripled when a `slow`
  /// annotation applies.
  fn timeout_for(&self, test: &crate::model::TestCase) -> Duration {
    let timeout = test
      .timeout
      .unwrap_or_else(|| Duration::from_millis(self.config.timeout));
    let is_slow = test.annotations.iter().any(|a| match a {
      TestAnnotation::Slow { condition: None, .. } => true,
      TestAnnotation::Slow {
        condition: Some(cond), ..
      } => evaluate_condition(cond, &self.config.use_options),
      _ => false,
    });
    if is_slow { timeout * 3 } else { timeout }
  }

  /// The attempt's outcome from what it ended with and what it left, and
  /// whether to retry it.
  async fn settle_outcome(
    &self,
    test: &crate::model::TestCase,
    run: &AttemptRun,
    ended: AttemptEnd,
    settled: Settled,
  ) -> (TestOutcome, bool) {
    let test_info = &run.test_info;
    let test_id = &test.id;
    let AttemptEnd {
      attempt,
      timeout_result,
      timeout_dur,
      timed_out_while,
    } = ended;
    let Settled {
      start,
      started_at,
      max_attempts,
      evidence,
      teardown_failure,
    } = settled;
    let duration = start.elapsed();

    let raw = raw_result(timeout_result, timeout_dur, timed_out_while);
    let (raw_status, raw_error) = match raw {
      RawResult::Ended(status, error) => (status, error),
      RawResult::SkippedAtRuntime => {
        let mut annotations = test.annotations.clone();
        annotations.extend(test_info.get_annotations().await);
        let outcome = TestOutcome {
          test_id: test_id.clone(),
          status: TestStatus::Skipped,
          duration: start.elapsed(),
          attempt,
          max_attempts,
          annotations,
          ..self.outcome_base(test, started_at)
        };
        return (outcome, false);
      },
    };

    let expected_status = self.effective_expected_status(test, run).await;

    // Soft assertions are part of WHAT HAPPENED, so they settle before
    // `test.fail()` is consulted: a test that only failed softly did
    // fail, and `test.fail()` must be able to expect that.
    let soft_errors = test_info.drain_soft_errors();
    let (status, error) = judge(raw_status, raw_error, &soft_errors, expected_status);

    let recorded = take_recorded(test_info, evidence).await;

    // Merge compile-time annotations with runtime annotations.
    let mut annotations = test.annotations.clone();
    annotations.extend(test_info.get_annotations().await);

    // What the test printed belongs to the test, not to the process:
    // reporters, the HTML report and the UI's terminal read it here.
    let output = test_info
      .output
      .lock()
      .map_or_default(|mut held| std::mem::take(&mut *held));

    // `errors` leads with the hard failure and then the soft assertions
    // the test collected: reporters that show every error read it, and
    // `error` stays the first for the ones that show one.
    let mut errors: Vec<TestFailure> = error.iter().cloned().collect();
    errors.extend(soft_errors);
    let (status, error) = with_teardown_failure(status, error, &mut errors, teardown_failure);
    let outcome = TestOutcome {
      test_id: test_id.clone(),
      status,
      duration,
      attempt,
      max_attempts,
      error,
      errors,
      attachments: recorded.attachments,
      snapshots: recorded.snapshots,
      steps: recorded.steps,
      stdout: output.stdout,
      stderr: output.stderr,
      annotations,
      // The effective expectation, not the declared one: `test.fail()`
      // called inside the body arms after the base was built.
      expected_status,
      ..self.outcome_base(test, started_at)
    };

    let should_retry = crate::model::outcome_kind(&[outcome.status], outcome.expected_status)
      == crate::model::TestOutcomeKind::Unexpected
      && attempt < max_attempts
      && !test_info.non_retriable.load(std::sync::atomic::Ordering::Relaxed);
    (outcome, should_retry)
  }

  /// The expectation the attempt is judged against: the declared one, a
  /// `fail` annotation that applies, or `test.fail()` called at runtime.
  async fn effective_expected_status(&self, test: &crate::model::TestCase, run: &AttemptRun) -> ExpectedStatus {
    let mut expected_status = expected_status_for(test, &self.config.use_options);
    // Runtime modifiers the body set (`testInfo.fail()`, `setTimeout`).
    if let Ok(modifiers) = run.test_pool.get::<crate::TestModifiers>("__test_modifiers").await {
      if modifiers.expected_failure.load(std::sync::atomic::Ordering::Relaxed) {
        expected_status = ExpectedStatus::Fail;
      }
      // timeout_override: already elapsed for this attempt, but log for debugging.
      if let Ok(guard) = modifiers.timeout_override.lock()
        && let Some(ms) = *guard
      {
        tracing::debug!(target: "ferrijs_test::worker", "test.setTimeout({ms}ms) called at runtime");
      }
    }
    expected_status
  }
}

/// Take what the test recorded on its `TestInfo`: its steps, and its
/// attachments and snapshots after the host's `evidence`.
async fn take_recorded(test_info: &TestInfo, mut attachments: Vec<Attachment>) -> Recorded {
  // A call a timeout cut short never reports its own end.
  test_info.close_open_steps("step never completed (test aborted)");
  let steps = std::mem::take(
    &mut *test_info
      .steps
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner),
  );
  let steps = crate::model::nest_steps(steps);
  attachments.append(&mut *test_info.attachments.lock().await);
  attachments.extend(
    test_info
      .snapshot_attachments
      .lock()
      .map_or_default(|mut held| std::mem::take(&mut *held)),
  );
  let snapshots = test_info
    .snapshots
    .lock()
    .map_or_default(|mut held| std::mem::take(&mut *held));
  Recorded {
    steps,
    attachments,
    snapshots,
  }
}

/// Everything one attempt of a test runs against.
struct AttemptRun {
  test_info: Arc<TestInfo>,
  test_pool: FixturePool,
  modifiers: Arc<crate::TestModifiers>,
}

impl AttemptRun {
  /// `fut` as the test's own code runs: its soft assertions collected on
  /// the test.
  fn in_test_scope<F: std::future::Future>(&self, fut: F) -> impl std::future::Future<Output = F::Output> {
    ferrijs_expect::with_sink(Arc::clone(&self.test_info) as Arc<dyn ferrijs_expect::SoftSink>, fut)
  }

  /// Playwright `auto: true` fixtures resolve regardless of whether the
  /// test body destructured them. Walk the full def graph for this scope
  /// (and any narrower parents) and pre-resolve.
  async fn set_up_auto_fixtures(&self, budget: &BudgetStart) -> Result<crate::Result<()>, Timedout> {
    run_within_updates_from(budget, self.modifiers.timeout_updates.subscribe(), async {
      for name in self.test_pool.auto_fixture_names_for(FixtureScope::Test) {
        self.test_pool.resolve(&name).await?;
      }
      Ok::<(), TestFailure>(())
    })
    .await
  }

  /// Run the `beforeEach` hooks in order on the test's budget, stopping
  /// at the first that fails or runs the budget out.
  async fn run_before_each(
    &self,
    hooks: &[crate::model::HookFn],
    budget: &BudgetStart,
  ) -> Result<Result<(), TestFailure>, Timedout> {
    for (i, hook) in hooks.iter().enumerate() {
      let step_handle = self
        .test_info
        .begin_step(&hook_title("beforeEach", i, hooks.len()), StepCategory::Hook)
        .await;
      let Ok(result) = run_within_updates_from(
        budget,
        self.modifiers.timeout_updates.subscribe(),
        self.in_test_scope(run_caught(hook(self.test_pool.clone(), Arc::clone(&self.test_info)))),
      )
      .await
      else {
        let limit = *self.modifiers.timeout_updates.borrow();
        step_handle.end(Some(format!("Test timeout of {}ms exceeded.", limit.as_millis())));
        return Err(Timedout);
      };
      step_handle.end(result.as_ref().err().map(|e| e.message.clone()));
      if let Err(e) = result {
        return Ok(Err(e));
      }
    }
    Ok(Ok(()))
  }

  /// Run the `afterEach` hooks in order on the after-hooks budget. A
  /// failing hook is logged and the rest still run; one that runs the
  /// budget out stops them, and the phase it stopped in is returned.
  async fn run_after_each(&self, hooks: &[crate::model::HookFn], after: &AfterBudget) -> Option<&'static str> {
    for (i, hook) in hooks.iter().enumerate() {
      let step_handle = self
        .test_info
        .begin_step(&hook_title("afterEach", i, hooks.len()), StepCategory::Hook)
        .await;
      let Ok(result) = run_within_updates_from(
        &after.start,
        after.updates.clone(),
        self.in_test_scope(run_caught(hook(self.test_pool.clone(), Arc::clone(&self.test_info)))),
      )
      .await
      else {
        let message = format!("afterEach timeout of {}ms exceeded.", after.limit.as_millis());
        tracing::warn!(target: "ferrijs_test::worker", "{message}");
        step_handle.end(Some(message));
        return Some("running afterEach hooks");
      };
      step_handle.end(result.as_ref().err().map(|e| e.message.clone()));
      if let Err(e) = result {
        tracing::warn!(target: "ferrijs_test::worker", "afterEach error: {e}");
      }
    }
    None
  }
}

/// After hooks get a budget of their own, the larger of the configured
/// and the test's timeout (Playwright's `calculateMaxTimeout`), so a test
/// that timed out still cleans up and a hung hook still ends. Artifact
/// capture and context teardown spend the same budget, as Playwright's
/// fixture teardown shares the after-hooks slot, so a page that wedged
/// the test cannot wedge the run.
struct AfterBudget {
  limit: Duration,
  start: BudgetStart,
  updates: tokio::sync::watch::Receiver<Duration>,
  /// Held so `updates` stays open: a closed channel would end the budget.
  _limit: tokio::sync::watch::Sender<Duration>,
}

impl AfterBudget {
  fn new(config: &TestConfig, test_timeout: Duration, watchdog: Arc<Watchdog>) -> Self {
    let configured = Duration::from_millis(config.timeout);
    let limit = if configured.is_zero() || test_timeout.is_zero() {
      Duration::ZERO
    } else {
      configured.max(test_timeout)
    };
    let (sender, updates) = tokio::sync::watch::channel(limit);
    Self {
      limit,
      start: BudgetStart::watched_by(watchdog),
      updates,
      _limit: sender,
    }
  }

  /// The failure of a teardown that ran this budget out in `phase`.
  fn exceeded_while(&self, phase: &str) -> TestFailure {
    TestFailure {
      message: format!(
        "Tearing down the test exceeded the after-hooks timeout of {}ms while {phase}.",
        self.limit.as_millis()
      ),
      stack: None,
      diff: None,
      error_context: None,
    }
  }
}

/// What [`Worker::set_up_attempt`] leaves for the hooks and the body.
struct AttemptSetup {
  budget: BudgetStart,
  before_each_err: Option<TestFailure>,
  timed_out_while: Option<&'static str>,
}

/// How the attempt's hooks and body ended.
struct AttemptEnd {
  attempt: u32,
  timeout_result: Result<Result<(), TestFailure>, Timedout>,
  /// The test's timeout as it stood at the end, `test.setTimeout` included.
  timeout_dur: Duration,
  /// The phase the test's budget ran out in, when it ran out before the body.
  timed_out_while: Option<&'static str>,
}

/// What the attempt left once torn down.
struct Settled {
  start: Instant,
  started_at: SystemTime,
  max_attempts: u32,
  /// What the host's [`AttemptHook`] kept of the attempt.
  evidence: Vec<Attachment>,
  teardown_failure: Option<TestFailure>,
}

/// What a test recorded on its `TestInfo` while it ran.
struct Recorded {
  steps: Vec<crate::model::TestStep>,
  attachments: Vec<Attachment>,
  snapshots: Vec<crate::snapshot_record::SnapshotComparison>,
}

/// A `beforeAll` / `afterAll` hook as the step it is reported as.
struct SuiteHookStep {
  test_id: crate::model::TestId,
  step_id: String,
  title: String,
  /// How the step's error reads.
  describe: fn(&TestFailure) -> String,
}

/// `beforeEach`, or `beforeEach [1]` when the suite has several.
fn hook_title(kind: &str, index: usize, count: usize) -> String {
  if count == 1 {
    kind.to_string()
  } else {
    format!("{kind} [{index}]")
  }
}

/// Whether a `skip` or `fixme` annotation applies to this run.
fn should_skip(test: &crate::model::TestCase, use_options: &crate::config::UseOptions) -> bool {
  test.annotations.iter().any(|a| match a {
    TestAnnotation::Skip { condition: None, .. } | TestAnnotation::Fixme { condition: None, .. } => true,
    TestAnnotation::Skip {
      condition: Some(cond), ..
    }
    | TestAnnotation::Fixme {
      condition: Some(cond), ..
    } => evaluate_condition(cond, use_options),
    _ => false,
  })
}

/// The declared expectation, turned to failure by a `fail` annotation
/// whose condition holds.
fn expected_status_for(test: &crate::model::TestCase, use_options: &crate::config::UseOptions) -> ExpectedStatus {
  let fails = test.annotations.iter().any(|a| match a {
    TestAnnotation::Fail { condition: None, .. } => true,
    TestAnnotation::Fail {
      condition: Some(cond), ..
    } => evaluate_condition(cond, use_options),
    _ => false,
  });
  if fails {
    ExpectedStatus::Fail
  } else {
    test.expected_status
  }
}

/// How the body ended, before soft assertions and `test.fail()`.
enum RawResult {
  Ended(TestStatus, Option<TestFailure>),
  /// The body called `test.skip()`.
  SkippedAtRuntime,
}

/// The attempt's raw status: passed, failed (with the failure
/// screenshot when the failure brought none), timed out, or skipped from
/// inside the body.
/// The message prefix a host throws to skip a test from inside its body
/// (`test.skip()` at runtime), which the worker reports as skipped.
pub const RUNTIME_SKIP_MARKER: &str = "__FERRIJS_TEST_SKIP__:";

fn raw_result(
  timeout_result: Result<Result<(), TestFailure>, Timedout>,
  timeout_dur: Duration,
  timed_out_while: Option<&'static str>,
) -> RawResult {
  match timeout_result {
    Ok(Ok(())) => RawResult::Ended(TestStatus::Passed, None),
    Ok(Err(failure)) => {
      // Runtime skip: test body called test.skip() — treat as skip, not failure.
      // This mirrors Playwright's TestSkipError thrown by test.skip() inside body.
      if failure.message.contains(RUNTIME_SKIP_MARKER) {
        let reason = failure.message.split(RUNTIME_SKIP_MARKER).nth(1).unwrap_or("");
        tracing::debug!(target: "ferrijs_test::worker", "test skipped at runtime: {reason}");
        return RawResult::SkippedAtRuntime;
      }
      RawResult::Ended(TestStatus::Failed, Some(failure))
    },
    Err(_) => RawResult::Ended(
      TestStatus::TimedOut,
      Some(TestFailure {
        message: format!(
          "test timed out after {timeout_dur:?}{}",
          timed_out_while.map_or_default(|phase| format!(" while {phase}")),
        ),
        stack: None,
        diff: None,
        error_context: None,
      }),
    ),
  }
}

/// A teardown that ran out of time fails a test that had passed, and is
/// one more error on one that had not.
fn with_teardown_failure(
  status: TestStatus,
  error: Option<TestFailure>,
  errors: &mut Vec<TestFailure>,
  teardown_failure: Option<TestFailure>,
) -> (TestStatus, Option<TestFailure>) {
  match teardown_failure {
    Some(failure) => {
      errors.push(failure.clone());
      if status == TestStatus::Passed {
        (TestStatus::TimedOut, Some(failure))
      } else {
        (status, error.or(Some(failure)))
      }
    },
    None => (status, error),
  }
}

/// The attempt's status and error once its soft assertions and
/// `test.fail()` are taken into account.
fn judge(
  raw_status: TestStatus,
  raw_error: Option<TestFailure>,
  soft_errors: &[TestFailure],
  expected_status: ExpectedStatus,
) -> (TestStatus, Option<TestFailure>) {
  let (raw_status, raw_error) = if !soft_errors.is_empty() && raw_status == TestStatus::Passed {
    let msg = soft_errors
      .iter()
      .map(|e| format!("  - {}", e.message))
      .collect::<Vec<_>>()
      .join("\n");
    (
      TestStatus::Failed,
      Some(TestFailure {
        message: format!("{} soft assertion(s) failed:\n{msg}", soft_errors.len()),
        stack: None,
        diff: None,
        error_context: None,
      }),
    )
  } else {
    (raw_status, raw_error)
  };

  // `test.fail()` does not rewrite what happened: the attempt keeps the
  // status it ended with, and `expected_status` says which one counts as
  // success. Every consumer compares the two through
  // `model::outcome_kind` — inverting here instead would report a
  // `test.fail` test as `passed` in the JSON report, where Playwright
  // reports `failed` with `expectedStatus: "failed"`.
  match (&raw_status, &expected_status) {
    (TestStatus::Passed, ExpectedStatus::Fail) => (
      TestStatus::Passed,
      Some(TestFailure {
        message: "Expected to fail, but passed.".into(),
        stack: None,
        diff: None,
        error_context: None,
      }),
    ),
    _ => (raw_status, raw_error),
  }
}

/// One teardown step on the after-hooks budget. Once a step has run the
/// budget out, the steps after it are skipped rather than started on
/// nothing.
async fn after_hooks_step<F: std::future::Future>(
  budget: &BudgetStart,
  limit: &tokio::sync::watch::Receiver<Duration>,
  stuck: &mut Option<&'static str>,
  phase: &'static str,
  step: F,
) -> Option<F::Output> {
  if stuck.is_some() {
    return None;
  }
  if let Ok(output) = run_within_updates_from(budget, limit.clone(), step).await {
    Some(output)
  } else {
    *stuck = Some(phase);
    None
  }
}

std::thread_local! {
  /// Location + backtrace captured by the panic hook, read by
  /// `run_caught` right after `catch_unwind` returns on the same thread
  /// (unwinding resolves within the poll that panicked).
  static LAST_PANIC_STACK: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Chain a capture step onto the process panic hook (once) so test
/// failures carry the panic's location and backtrace, not just its
/// message. The previous hook still runs, keeping default stderr output.
fn install_panic_capture() {
  static HOOK: std::sync::Once = std::sync::Once::new();
  HOOK.call_once(|| {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
      let location = info.location().map_or_else(
        || "<unknown>".to_string(),
        |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
      );
      let backtrace = std::backtrace::Backtrace::force_capture();
      LAST_PANIC_STACK.with(|cell| *cell.borrow_mut() = Some(format!("panicked at {location}\n{backtrace}")));
      previous(info);
    }));
  });
}

/// Await a test or hook future, converting a panic (`assert!`, `unwrap`,
/// ...) into a `TestFailure` so std assertion macros fail the single test
/// instead of unwinding through the worker.
async fn run_caught<F>(fut: F) -> Result<(), TestFailure>
where
  F: std::future::Future<Output = Result<(), TestFailure>>,
{
  use futures_util::FutureExt;
  install_panic_capture();
  match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
    Ok(result) => result,
    Err(payload) => {
      let message = payload
        .downcast_ref::<&'static str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("panic with non-string payload");
      let stack = LAST_PANIC_STACK.with(|cell| cell.borrow_mut().take());
      Err(TestFailure {
        message: format!("panicked: {message}"),
        stack,
        diff: None,
        error_context: None,
      })
    },
  }
}

/// Whether a `skip` / `fixme` / `fail` / `slow` condition holds: an OS
/// (`linux`, `macos`, `windows`), `ci`, `debug`, `env:VAR` (set and
/// non-empty), `use:key` (the `use` option is truthy) or `use:key=value`
/// (it is that string). `!` negates and `+` joins conditions that must all
/// hold; an unknown condition never holds.
fn evaluate_condition(condition: &str, use_options: &crate::config::UseOptions) -> bool {
  let condition = condition.trim();
  if let Some(inner) = condition.strip_prefix('!') {
    return !evaluate_condition(inner, use_options);
  }
  if condition.contains('+') {
    return condition.split('+').all(|part| evaluate_condition(part, use_options));
  }
  match condition {
    "linux" => cfg!(target_os = "linux"),
    "macos" | "darwin" => cfg!(target_os = "macos"),
    "windows" | "win32" => cfg!(target_os = "windows"),
    "ci" => std::env::var("CI").is_ok(),
    "debug" => cfg!(debug_assertions),
    other if let Some(var_name) = other.strip_prefix("env:") => std::env::var(var_name).is_ok_and(|v| !v.is_empty()),
    other if let Some(option) = other.strip_prefix("use:") => match option.split_once('=') {
      Some((key, value)) => use_options.get(key).and_then(serde_json::Value::as_str) == Some(value),
      None => use_options.get(option).is_some_and(|value| match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(s) => !s.is_empty(),
        _ => true,
      }),
    },
    _ => false,
  }
}

#[cfg(test)]
mod tests {

  use super::{after_hooks_step, artifact_dir_name, evaluate_condition};
  use crate::budget::BudgetStart;

  #[test]
  fn an_output_dir_name_is_one_path_component_windows_accepts() {
    assert_eq!(
      artifact_dir_name("tests/e2e/tracing.test.ts", "tracing har tracing_start_har", ""),
      "tests-e2e-tracing-tracing-har-tracing_start_har"
    );
    let hostile = artifact_dir_name("C:\\specs\\a.spec.mjs", "a > b: \"c\" <d>|e? *f ../../g", "cdp-pipe");
    assert!(
      !hostile.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*', ' ']) && !hostile.contains(".."),
      "{hostile}"
    );
    let long = artifact_dir_name("a.test.ts", &"title ".repeat(30), "");
    assert_eq!(long.chars().count(), 60, "{long}");
  }

  #[tokio::test]
  async fn a_wedged_teardown_step_names_itself_and_skips_the_rest() {
    let (_limit_tx, limit) = tokio::sync::watch::channel(std::time::Duration::from_millis(50));
    let budget = BudgetStart::now();
    let mut stuck = None;
    assert_eq!(
      after_hooks_step(&budget, &limit, &mut stuck, "capturing the failure screenshot", async {
        1
      })
      .await,
      Some(1)
    );
    assert_eq!(
      after_hooks_step(
        &budget,
        &limit,
        &mut stuck,
        "saving the trace",
        std::future::pending::<()>()
      )
      .await,
      None
    );
    assert_eq!(stuck, Some("saving the trace"));
    let polled = std::sync::atomic::AtomicBool::new(false);
    let close = async { polled.store(true, std::sync::atomic::Ordering::SeqCst) };
    assert_eq!(
      after_hooks_step(&budget, &limit, &mut stuck, "closing the browser context", close).await,
      None
    );
    assert!(!polled.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(stuck, Some("saving the trace"));
  }

  #[test]
  fn use_conditions_read_the_use_options() {
    let options: crate::config::UseOptions =
      serde_json::from_value(serde_json::json!({ "chain": "simulator", "proofs": false, "fund": 10 })).unwrap();
    assert!(evaluate_condition("use:chain=simulator", &options));
    assert!(!evaluate_condition("use:chain=localdev", &options));
    assert!(evaluate_condition("!use:proofs", &options));
    assert!(evaluate_condition("use:fund+use:chain", &options));
    assert!(!evaluate_condition("use:missing", &options));
    assert!(
      !evaluate_condition("firefox", &options),
      "an unknown condition never holds"
    );
  }
}
