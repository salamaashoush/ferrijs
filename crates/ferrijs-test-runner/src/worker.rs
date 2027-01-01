//! Worker: runs groups of tests one after the other, each with its fixtures and hooks.
//!
//! As in Playwright a worker ends with the first test that did not end as it should, and
//! another goes on with the rest, unless its host says that it survives that.

mod attempt;
mod scopes;
mod verdict;
mod warm;

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;

use crate::budget::Watchdog;
use crate::config::{RetryStrategy, TestConfig};
use crate::dispatcher::{Dispatcher, RosterPlace, TestAssignment, TestGroup, WorkQueue};
use crate::fixture::{FixturePool, FixtureScope};
use crate::host::WorkerHost;
use crate::model::{ExpectedStatus, TestAnnotation, TestCase, TestFailure, TestOutcome, TestStatus};
use crate::reporter::{EventBus, ReporterEvent};
use crate::runner::RunStop;
use crate::scope::{ScopeLifetime, SuiteScope};

use scopes::ActiveScopes;
pub use verdict::RUNTIME_SKIP_MARKER;
pub use verdict::unknown_condition;
pub(crate) use verdict::{is_ignored, run_caught};
pub use warm::{WarmRun, WarmWorker};

/// How a worker came to stop.
#[derive(Default)]
pub(crate) struct WorkerExit {
  /// Tests it took from the queue and did not run, for the next.
  pub pending: Option<TestGroup>,
  /// What failed while it cleaned up.
  pub errors: Vec<String>,
}

/// What a worker reports of one test.
pub(crate) struct WorkerTestResult {
  /// Shared with the reporter event that carried it: an outcome holds the attempt's
  /// attachments and step tree, which are the most that a finished test allocates.
  pub outcome: Arc<TestOutcome>,
  pub again: Again,
  /// The test's [`crate::model::TestId::stable_id`], made here, where it is one of many at
  /// the same time, and not by whoever collects the results of all workers.
  pub stable_id: String,
}

/// What is to be tried again because of a result: the test, and with it all of a serial
/// scope, or those that a failed `beforeAll` hook kept from running.
pub(crate) enum Again {
  Nothing,
  /// So many, which go on with the rest of their group.
  Here(usize),
  /// Whenever the runner says.
  Later(TestGroup),
}

/// The way from a worker to whoever collects the results of all, who has to be woken for
/// each lot. That takes longer than a short test, so results that ask for nothing go
/// together.
pub(crate) struct Results {
  to: mpsc::UnboundedSender<Vec<WorkerTestResult>>,
  held: std::sync::Mutex<Vec<WorkerTestResult>>,
}

/// The most results that go together.
const LOT: usize = 64;

impl Results {
  pub fn new(to: mpsc::UnboundedSender<Vec<WorkerTestResult>>) -> Self {
    Self {
      to,
      held: std::sync::Mutex::default(),
    }
  }

  fn send(&self, result: WorkerTestResult) -> Result<(), ()> {
    let is_urgent = !matches!(result.again, Again::Nothing);
    let mut held = self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    held.push(result);
    let is_full = held.len() >= LOT;
    drop(held);
    if is_urgent || is_full {
      self.flush();
    }
    if self.to.is_closed() { Err(()) } else { Ok(()) }
  }

  /// Send what is held. A worker does before it waits for work or leaves, since the run is
  /// over when all have left and nothing is to be read.
  pub fn flush(&self) {
    let held = std::mem::take(&mut *self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    if !held.is_empty() {
      let _ = self.to.send(held);
    }
  }
}

impl Drop for Results {
  fn drop(&mut self) {
    self.flush();
  }
}

/// Where a worker gets its work and leaves what came of it.
#[derive(Clone, Copy)]
pub(crate) struct Assignments<'a> {
  pub dispatcher: &'a Dispatcher,
  pub queue: &'a WorkQueue,
  pub place: &'a RosterPlace,
  pub results: &'a Results,
  pub project: &'a str,
}

impl Assignments<'_> {
  /// The next group for this worker, or nothing when it has left the run.
  pub async fn next(&self) -> Option<TestGroup> {
    if let Some(group) = self.place.take_now(self.queue) {
      return Some(group);
    }
    self.results.flush();
    self.place.next_or_leave(self.queue).await
  }
}

/// Why a phase of an attempt did not come to its own end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
  /// The test's time ran out.
  TimedOut,
  /// The run is over.
  Interrupted,
}

/// What every worker is made with.
pub(crate) struct WorkerMeans {
  pub config: Arc<TestConfig>,
  pub event_bus: Option<EventBus>,
  pub host: Arc<dyn WorkerHost>,
  pub stop: RunStop,
  /// The options its host was made with, and the names of all such.
  pub options: Option<serde_json::Value>,
  pub option_keys: Arc<[String]>,
}

/// A worker that runs tests one at a time.
pub struct Worker {
  /// Unique across the whole run, including projects executing at the same time.
  id: u32,
  /// Which of the run's slots it holds, the `parallelIndex` a test sees.
  slot: u32,
  means: WorkerMeans,
  known: Known,
  watchdog: Arc<Watchdog>,
  interrupted: Interrupted,
  sources: crate::code_frame::Sources,
}

/// What a worker has worked out of its config, which every test asks for.
struct Known {
  /// See [`crate::model::TestInfo::config_document`].
  config_document: Arc<std::sync::OnceLock<Arc<serde_json::Value>>>,
  project_document: Arc<std::sync::OnceLock<Arc<serde_json::Value>>>,
  expect: Arc<crate::config::ExpectConfig>,
  /// Absolute, which it takes the system to say.
  output_dir: std::path::PathBuf,
  /// Of the config, where what processes share is.
  root: std::path::PathBuf,
  snapshot_dir: std::path::PathBuf,
}

impl Known {
  fn of(config: &TestConfig) -> Self {
    Self {
      config_document: Arc::default(),
      project_document: Arc::default(),
      expect: Arc::new(config.resolved_expect(None)),
      root: crate::identity::root(config),
      output_dir: absolutize(config.output_dir.clone()),
      snapshot_dir: snapshot_dir(config),
    }
  }
}

/// The end of the run, waited for once and not anew in each phase of each test: every wait
/// of its own takes a lock that all workers share.
struct Interrupted(std::sync::Mutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>);

impl Interrupted {
  fn new(stop: RunStop) -> Self {
    Self(std::sync::Mutex::new(Some(Box::pin(async move {
      stop.interrupted().await;
    }))))
  }

  async fn wait(&self) {
    std::future::poll_fn(|cx| {
      let mut waiting = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
      if let Some(future) = waiting.as_mut()
        && future.as_mut().poll(cx).is_pending()
      {
        return std::task::Poll::Pending;
      }
      *waiting = None;
      std::task::Poll::Ready(())
    })
    .await;
  }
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
/// directory.
fn absolutize(p: std::path::PathBuf) -> std::path::PathBuf {
  std::path::absolute(&p).unwrap_or(p)
}

/// Playwright's `snapshotDir`: the configured one, else `testDir`, else
/// the directory of the config file.
fn snapshot_dir(config: &TestConfig) -> std::path::PathBuf {
  let dir = config
    .snapshot_dir
    .as_ref()
    .or(config.test_dir.as_ref())
    .map(std::path::PathBuf::from)
    .or_else(|| config.config_dir.clone())
    .unwrap_or_else(|| std::path::PathBuf::from("."));
  absolutize(dir)
}

/// What a group's run left.
#[derive(Default)]
struct GroupEnd {
  /// Its tests still to run, for another worker.
  rest: Vec<TestAssignment>,
  /// This worker is to run nothing more.
  is_last: bool,
}

/// What a worker keeps from one group to the next.
struct Running<'a> {
  work: Assignments<'a>,
  pool: FixturePool,
  active: ActiveScopes,
  errors: Vec<String>,
}

impl Worker {
  pub(crate) fn new(id: u32, slot: u32, means: WorkerMeans) -> Self {
    Self {
      id,
      slot,
      known: Known::of(&means.config),
      watchdog: Arc::default(),
      interrupted: Interrupted::new(means.stop.clone()),
      sources: crate::code_frame::Sources::default(),
      means,
    }
  }

  /// Go on under `config`, with all that is set up.
  fn set_config(&mut self, config: Arc<TestConfig>) {
    self.known = Known::of(&config);
    self.means.config = config;
  }

  fn config(&self) -> &Arc<TestConfig> {
    &self.means.config
  }

  fn project(&self) -> &str {
    self.config().name.as_deref().unwrap_or_default()
  }

  fn emit(&self, event: impl FnOnce() -> ReporterEvent) {
    if let Some(event_bus) = &self.means.event_bus {
      event_bus.emit(event());
    }
  }

  /// Run `first`, then groups from the queue until there are none that this worker can run,
  /// and tear down everything it set up. Whatever fails of that keeps nothing else from
  /// being cleaned up.
  #[tracing::instrument(skip_all, fields(worker_id = self.id))]
  pub(crate) async fn run(&self, work: Assignments<'_>, globals: &FixturePool, first: TestGroup) -> WorkerExit {
    self.emit(|| ReporterEvent::WorkerStarted { worker_id: self.id });
    let repetition = first.repeat_each_index();
    let mut running = Running {
      work,
      pool: globals.child_with_defs(self.means.host.fixtures(), FixtureScope::Worker),
      active: ActiveScopes::default(),
      errors: Vec::new(),
    };
    let mut pending = None;
    let mut next = Some(first);
    while let Some(group) = next.take() {
      // Another failure may have been the last that `maxFailures` allows.
      if work.dispatcher.is_stopped() {
        break;
      }
      if group.repeat_each_index() != repetition || !self.suits(&group) {
        pending = Some(group);
        break;
      }
      let end = Box::pin(self.run_group(&mut running, group)).await;
      if !end.rest.is_empty() {
        pending = Some(TestGroup { assignments: end.rest });
      }
      if end.is_last || pending.is_some() {
        break;
      }
      next = work.next().await;
    }

    let Running {
      pool,
      mut active,
      mut errors,
      ..
    } = running;
    errors.extend(self.shut_down(&pool, &mut active).await);
    self.emit(|| ReporterEvent::WorkerFinished { worker_id: self.id });
    WorkerExit { pending, errors }
  }

  /// Leave every scope, tear down the worker's fixtures and close its host.
  async fn shut_down(&self, pool: &FixturePool, active: &mut ActiveScopes) -> Vec<String> {
    let mut errors: Vec<String> = Box::pin(self.leave_scopes(active, None, |_| false))
      .await
      .into_iter()
      .map(|failure| failure.message)
      .collect();
    errors.extend(pool.teardown_within(self.hook_timeout()).await);
    let closed = self.bounded("worker's host", self.means.host.close()).await;
    errors.extend(closed.err().map(|failure| failure.message));
    errors
  }

  /// Whether the worker was made with the options that `group` asks for.
  fn suits(&self, group: &TestGroup) -> bool {
    let keys = &self.means.option_keys;
    if keys.is_empty() {
      return true;
    }
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    group.worker_options(&keys) == self.means.options
  }

  /// Run a group's tests in order, each reported as it ends.
  async fn run_group(&self, running: &mut Running<'_>, group: TestGroup) -> GroupEnd {
    let work = running.work;
    let _held = tokio::select! {
      held = crate::locks::acquire(group.lock_names(), &self.known.root) => held,
      () = self.interrupted.wait() => return GroupEnd::default(),
    };

    let mut rest: VecDeque<TestAssignment> = group.assignments.into();
    // The tests of the serial scope that is running which have run: all are tried again
    // with one that fails.
    let mut ran_before: Vec<TestAssignment> = Vec::new();
    while let Some(assignment) = rest.pop_front() {
      if work.dispatcher.is_stopped() || self.means.stop.is_requested() {
        break;
      }
      self.means.host.expect_tests(work.queue.len() + rest.len());
      let next = rest.front().map(|next| Arc::clone(&next.scope));
      let stays = move |scope: &SuiteScope| {
        scope.lifetime == ScopeLifetime::Worker || next.as_ref().is_some_and(|next| next.is_within(&scope.key))
      };
      let ran = Box::pin(self.run_test(&running.pool, &mut running.active, &assignment, stays)).await;
      running.errors.extend(ran.errors.iter().cloned());

      let serial = assignment.scope.serial();
      if ran.is_expected && ran.fallen.is_none() {
        let is_closed = send(work, ran.outcome, Again::Nothing).is_err();
        if serial.is_some() {
          ran_before.push(assignment);
        }
        if is_closed || ran.retires {
          return GroupEnd {
            rest: rest.into(),
            is_last: true,
          };
        }
        continue;
      }

      // What goes down with it, as the outermost scope of those that do has it.
      let fallen = match (serial, ran.fallen) {
        (Some(serial), Some(scope)) if !serial.is_within(&scope) => Some(serial.key.clone()),
        (Some(serial), None) => Some(serial.key.clone()),
        (_, scope) => scope,
      };
      let mut group = Vec::new();
      if let Some(fallen) = fallen {
        let is_within = |other: &TestAssignment| other.scope.is_within(&fallen);
        let (fell, others) = rest.drain(..).partition::<Vec<_>, _>(is_within);
        rest = others.into();
        for test in &fell {
          let outcome = self.skipped(test);
          if send(work, outcome, Again::Nothing).is_err() {
            return GroupEnd {
              rest: Vec::new(),
              is_last: true,
            };
          }
        }
        group.extend(ran_before.drain(..).filter(is_within));
        group.push(assignment);
        group.extend(fell);
      } else {
        group.push(assignment);
      }

      let again = if ran.has_retries {
        for test in &mut group {
          test.attempt += 1;
        }
        if self.config().retry_strategy == RetryStrategy::Immediate {
          // Where they are declared among the others, as Playwright's worker has them.
          let count = group.len();
          rest.extend(group);
          rest.make_contiguous().sort_by_key(|test| test.test.declared);
          Again::Here(count)
        } else {
          work.place.owed_a_retry();
          Again::Later(TestGroup { assignments: group })
        }
      } else {
        if !ran.is_expected {
          work.dispatcher.failed();
        }
        Again::Nothing
      };
      let is_closed = send(work, ran.outcome, again).is_err();
      if ran.retires || is_closed {
        return GroupEnd {
          rest: rest.into(),
          is_last: true,
        };
      }
    }
    GroupEnd::default()
  }

  /// Fail every test of `group`, which no worker can be made for.
  pub(crate) fn refuse(&self, work: Assignments<'_>, group: &TestGroup, failure: &TestFailure) {
    for assignment in &group.assignments {
      let outcome = Arc::new(TestOutcome {
        status: TestStatus::Failed,
        error: Some(failure.clone()),
        errors: vec![failure.clone()],
        ..self.outcome_of(assignment, SystemTime::now())
      });
      self.emit(|| ReporterEvent::TestFinished {
        outcome: Arc::clone(&outcome),
      });
      work.dispatcher.failed();
      if send(work, outcome, Again::Nothing).is_err() {
        return;
      }
    }
  }

  /// The outcome of a test that another kept from running.
  fn skipped(&self, assignment: &TestAssignment) -> Arc<TestOutcome> {
    let mut outcome = self.outcome_of(assignment, SystemTime::now());
    outcome.status = TestStatus::Skipped;
    if verdict::should_skip(&assignment.test, self.config()) {
      outcome.expected_status = ExpectedStatus::Skip;
      let reasons = verdict::unable(&assignment.test, self.config()).into_iter();
      outcome.annotations.extend(reasons.map(|reason| TestAnnotation::Skip {
        reason: Some(reason),
        condition: None,
      }));
    }
    let outcome = Arc::new(outcome);
    self.emit(|| ReporterEvent::TestFinished {
      outcome: Arc::clone(&outcome),
    });
    outcome
  }

  /// What every outcome this worker produces says: which worker and slot ran it, under
  /// which project, when it started, and what it was declared to do.
  fn outcome_of(&self, assignment: &TestAssignment, start_time: SystemTime) -> TestOutcome {
    let test = &assignment.test;
    TestOutcome {
      test_id: test.id.clone(),
      attempt: assignment.attempt,
      max_attempts: self.retries_of(test).most() + 1,
      annotations: test.annotations.clone(),
      project_name: self.project().to_owned(),
      worker_index: self.id,
      parallel_index: self.slot,
      start_time,
      expected_status: test.expected_status,
      timeout: test
        .timeout
        .unwrap_or_else(|| Duration::from_millis(self.config().timeout)),
      metadata: self.config().metadata.clone(),
      case_metadata: test.metadata.clone(),
      ..Default::default()
    }
  }

  fn retries_of<'a>(&'a self, test: &'a TestCase) -> &'a crate::config::Retries {
    test.retries.as_ref().unwrap_or(&self.config().retries)
  }
}

/// `Err` where nobody listens any more.
fn send(work: Assignments<'_>, outcome: Arc<TestOutcome>, again: Again) -> Result<(), ()> {
  let result = WorkerTestResult {
    stable_id: outcome.test_id.stable_id(work.project),
    outcome,
    again,
  };
  work.results.send(result)
}

#[cfg(test)]
mod tests {
  use super::artifact_dir_name;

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
}
