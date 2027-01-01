//! What a host adds to the tests it runs: a browser, a chain, a device.
//!
//! The runner decides when things happen, and how long they may take. A host is asked at
//! the points where it has something to do of its own, and none of them has to be answered:
//! a run without a host is a run whose host does nothing.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::config::TestConfig;
use crate::fixture::{FixtureDef, FixturePool};
use crate::model::{Attachment, TestCase, TestFailure, TestInfo, TestStatus};
use crate::reporter::EventBus;

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type FixtureDefs = FxHashMap<String, FixtureDef>;

fn nothing<'a, T: Send + 'a>(value: T) -> HostFuture<'a, T> {
  Box::pin(std::future::ready(value))
}

/// Makes what each worker of a run works with.
pub trait TestHost: Send + Sync {
  /// The `use` options that a worker is made with, so that a test which sets one of them
  /// needs a worker of its own.
  fn worker_options(&self) -> &[&str] {
    &[]
  }

  /// Settle what the host makes of `config`, which it may put in
  /// [`config.host`](TestConfig::host), where its workers and their tests find it.
  ///
  /// This is asked once for the config of the run and once for that of each project, whose
  /// entry is [`config.project`](TestConfig::project), and again where tests need a worker
  /// with other options in `use`. The value that is there then is that of the config this
  /// one was made from.
  ///
  /// # Errors
  ///
  /// Returns what is wrong with it. Nothing runs then.
  fn configure(&self, _config: &mut TestConfig) -> Result<(), String> {
    Ok(())
  }

  /// Whether a condition holds, of a `skip`, `fixme`, `fail` or `slow`, that the runner does
  /// not know: `firefox`, or `headed`. The `!` and `+` of it are dealt with. `None` is one
  /// that the host does not know either, which never holds.
  fn condition(&self, _name: &str, _config: &TestConfig) -> Option<bool> {
    None
  }

  /// Why `test` cannot run under `config`, for each reason there is: its annotations ask for
  /// what this host has not got, say. It is skipped then, before any hook or fixture of it,
  /// and its result has the reasons. None at all is a test that can run.
  ///
  /// It is asked where the tests are selected and where one is about to run, so it should go
  /// by what is known without starting anything.
  fn unable(&self, _test: &TestCase, _config: &TestConfig) -> Vec<String> {
    Vec::new()
  }

  /// Add to what reporters and `testInfo.config` show of `config`, or change it: the
  /// document has the members of Playwright's `FullConfig`, or those of its `FullProject`
  /// where [`config.project`](TestConfig::project) is there.
  fn describe_config(&self, _config: &TestConfig, _document: &mut serde_json::Map<String, serde_json::Value>) {}

  /// Where snapshots of `kind` go by `config`, if the host has an option for it, as
  /// `expect.toHaveScreenshot.pathTemplate` is. It comes before `snapshotPathTemplate`.
  fn snapshot_template(&self, _config: &TestConfig, _kind: crate::snapshot_path::SnapshotKind) -> Option<String> {
    None
  }

  /// The run begins, and nothing of it has: neither its global setup nor a worker.
  ///
  /// # Errors
  ///
  /// Returns why it cannot go on. [`Self::end_run`] is asked all the same.
  fn start_run<'a>(&'a self, _run: RunStart<'a>) -> HostFuture<'a, Result<(), TestFailure>> {
    nothing(Ok(()))
  }

  /// The run has ended, its global teardown with it. Also after a [`Self::start_run`] that
  /// failed, or that was dropped because the run was interrupted.
  ///
  /// # Errors
  ///
  /// Returns what went wrong, now or since the start, which fails the run.
  fn end_run(&self) -> HostFuture<'_, Result<(), TestFailure>> {
    nothing(Ok(()))
  }

  /// A project with tests to run is about to. All of them are started, one after the other,
  /// between the global setup and the first test, since one may need what another has up.
  ///
  /// # Errors
  ///
  /// Returns why it cannot, which ends the run. [`Self::end_project`] is asked all the same.
  fn start_project<'a>(&'a self, _project: &'a Arc<TestConfig>) -> HostFuture<'a, Result<(), TestFailure>> {
    nothing(Ok(()))
  }

  /// The tests of all projects have ended. The project started last is ended first.
  ///
  /// # Errors
  ///
  /// Returns what went wrong, which fails the run.
  fn end_project<'a>(&'a self, _project: &'a Arc<TestConfig>) -> HostFuture<'a, Result<(), TestFailure>> {
    nothing(Ok(()))
  }

  /// A worker is about to start.
  ///
  /// # Errors
  ///
  /// Returns why it cannot: the tests it was to run fail with that.
  fn start_worker(&self, worker: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure>;
}

/// The run a [`TestHost`] is told of.
#[derive(Clone, Copy)]
pub struct RunStart<'a> {
  pub config: &'a Arc<TestConfig>,
  /// The config of each project that has tests to run. A run without projects is one itself.
  pub projects: &'a [Arc<TestConfig>],
  /// Where to report what goes wrong in between, such as a server that stopped.
  pub events: &'a EventBus,
}

/// Have `host` settle `config`.
pub(crate) fn settle(host: &Arc<dyn TestHost>, config: &mut TestConfig) -> Result<(), String> {
  let settled = host.configure(config);
  config.host.belongs_to(Arc::clone(host));
  settled
}

/// `config` with the options that tests ask of their worker.
pub(crate) fn config_with_options(
  host: &Arc<dyn TestHost>,
  config: &Arc<TestConfig>,
  options: Option<&serde_json::Value>,
) -> Result<Arc<TestConfig>, TestFailure> {
  let merged = config.with_use(options);
  if Arc::ptr_eq(&merged, config) {
    return Ok(merged);
  }
  let mut merged = Arc::unwrap_or_clone(merged);
  settle(host, &mut merged).map_err(TestFailure::msg)?;
  Ok(Arc::new(merged))
}

/// The worker a [`TestHost`] is asked to set up.
#[derive(Debug, Clone)]
pub struct WorkerStart {
  /// Different for every worker of a run.
  pub id: u32,
  /// Different for every worker that runs at the same time.
  pub slot: u32,
  /// The project's, with the options its tests ask for in `use`.
  pub config: Arc<TestConfig>,
}

/// A worker's part of a host.
pub trait WorkerHost: Send + Sync {
  /// Fixtures that all of its tests share. They are set up when one is asked for.
  fn fixtures(&self) -> FixtureDefs {
    FixtureDefs::default()
  }

  /// Fixtures for the `beforeAll` and `afterAll` hooks of one scope, which share them.
  fn scope_fixtures(&self, _info: &Arc<TestInfo>) -> FixtureDefs {
    FixtureDefs::default()
  }

  /// An attempt at a test is about to begin.
  fn start_attempt(&self, _attempt: &AttemptStart<'_>) -> Option<Arc<dyn AttemptHost>> {
    None
  }

  /// So many tests may still come, for a host that gets things ready ahead of time.
  fn expect_tests(&self, _count: usize) {}

  /// Whether to go on with this worker after a test that ended as it should not have. As
  /// in Playwright another takes its place otherwise, so that whatever the test left does
  /// not reach the next.
  fn survives(&self, _status: TestStatus) -> bool {
    false
  }

  /// The worker has ended, and all of its fixtures are gone.
  ///
  /// # Errors
  ///
  /// Returns what could not be cleaned up, which the run reports.
  fn close(&self) -> HostFuture<'_, Result<(), TestFailure>> {
    nothing(Ok(()))
  }
}

/// The attempt a [`WorkerHost`] is told of.
pub struct AttemptStart<'a> {
  pub test: &'a TestCase,
  pub info: &'a Arc<TestInfo>,
  /// The first is 1.
  pub attempt: u32,
}

/// How an attempt stands once its body has ended.
#[derive(Debug, Clone, Copy)]
pub struct AttemptEnd<'a> {
  pub status: TestStatus,
  pub error: Option<&'a TestFailure>,
}

/// An attempt's part of a host.
pub trait AttemptHost: Send + Sync {
  /// Fixtures of this attempt alone.
  fn fixtures(&self) -> FixtureDefs {
    FixtureDefs::default()
  }

  /// Run `code` as the test's own: a fixture of it, a hook, the body, or what
  /// [`Self::prepare`] does. A host that tells by the task who made a call says so around it.
  /// Test files in JavaScript run in a task of their realm, which this is not around.
  fn scope<'a>(&'a self, code: HostFuture<'a, Result<(), TestFailure>>) -> HostFuture<'a, Result<(), TestFailure>> {
    code
  }

  /// Get ready, on the test's time and before any hook of it: start a recording, say.
  ///
  /// # Errors
  ///
  /// Returns why it cannot, which fails the test before its hooks run.
  fn prepare<'a>(&'a self, _pool: &'a FixturePool) -> HostFuture<'a, Result<(), TestFailure>> {
    nothing(Ok(()))
  }

  /// The body has ended and the `afterEach` hooks have not run. This has no limit: a
  /// debugger may hold a test here.
  fn body_ended<'a>(&'a self, _pool: &'a FixturePool, _end: AttemptEnd<'a>) -> HostFuture<'a, ()> {
    nothing(())
  }

  /// What to say of a timeout besides that it happened, such as which call it cut short.
  fn describe_timeout(&self) -> Option<String> {
    None
  }

  /// Collect what is to be kept of the attempt, and let go of everything else. Its hooks
  /// have run and its fixtures are gone. It shares the time that those had; what it has
  /// kept by when that runs out is lost.
  fn finish<'a>(&'a self, _pool: &'a FixturePool, _end: AttemptEnd<'a>) -> HostFuture<'a, Vec<Attachment>> {
    nothing(Vec::new())
  }
}

/// A host that does nothing.
pub(crate) struct NoHost;

impl TestHost for NoHost {
  fn start_worker(&self, _worker: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure> {
    Ok(Arc::new(Self))
  }
}

impl WorkerHost for NoHost {}
