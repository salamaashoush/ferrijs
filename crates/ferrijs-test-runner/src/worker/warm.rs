//! A worker that is kept ready and given one test at a time, by whoever does the
//! scheduling: a service that runs tests on demand, or an editor.

use std::sync::Arc;

use super::scopes::ActiveScopes;
use super::{Worker, WorkerMeans};
use crate::config::TestConfig;
use crate::dispatcher::{TestAssignment, TestGroup};
use crate::fixture::{FixtureDef, FixturePool, FixtureScope};
use crate::host::{NoHost, TestHost, WorkerStart};
use crate::model::{TestFailure, TestOutcome};
use crate::reporter::EventBus;
use crate::runner::RunStop;

/// A worker kept between tests, with the scopes and fixtures that they share.
pub struct WarmWorker {
  worker: Worker,
  host: Arc<dyn TestHost>,
  pool: FixturePool,
  active: ActiveScopes,
  most_scopes: usize,
  expected: usize,
}

/// What came of a test that a [`WarmWorker`] ran.
pub struct WarmRun {
  pub outcome: Arc<TestOutcome>,
  /// It is worth another attempt, which the caller decides on.
  pub should_retry: bool,
  /// The worker is not fit for another test: shut it down and make a new one.
  pub is_spent: bool,
  /// What could not be cleaned up and is none of the test's.
  pub errors: Vec<String>,
}

impl WarmWorker {
  /// A worker for tests of `config`, with the options of `like`, the first that it is to
  /// run, where the host needs any.
  ///
  /// # Errors
  ///
  /// Returns why its host cannot start one.
  pub fn new(
    id: u32,
    config: &Arc<TestConfig>,
    fixtures: rustc_hash::FxHashMap<String, FixtureDef>,
    host: Option<Arc<dyn TestHost>>,
    event_bus: Option<EventBus>,
    like: Option<&TestAssignment>,
  ) -> Result<Self, TestFailure> {
    let host = host.unwrap_or_else(|| Arc::new(NoHost));
    let keys = host.worker_options();
    let options = like.and_then(|like| like.test.worker_options(keys));
    let config = crate::host::config_with_options(&host, config, options.as_ref())?;
    let start = WorkerStart {
      id,
      slot: id,
      config: Arc::clone(&config),
    };
    let means = WorkerMeans {
      config,
      event_bus,
      host: host.start_worker(&start)?,
      stop: RunStop::default(),
      options,
      option_keys: keys.iter().map(|key| (*key).to_owned()).collect(),
    };
    let globals = FixturePool::new(fixtures, FixtureScope::Global);
    let pool = globals.child_with_defs(means.host.fixtures(), FixtureScope::Worker);
    Ok(Self {
      worker: Worker::new(id, id, means),
      host,
      pool,
      active: ActiveScopes::default(),
      most_scopes: 16,
      expected: 0,
    })
  }

  /// Stay in at most `count` scopes that have a `beforeAll` hook or an `afterAll` one. It
  /// leaves all of them before a test that would make it more.
  #[must_use]
  pub fn with_most_scopes(mut self, count: usize) -> Self {
    self.most_scopes = count;
    self
  }

  /// Tell the host with each test that so many are likely to follow, for one that gets things
  /// ready ahead of time. None, unless this is said.
  #[must_use]
  pub fn with_expected_tests(mut self, count: usize) -> Self {
    self.expected = count;
    self
  }

  /// Whether it can run `test`, or another has to be made for the options it asks for.
  #[must_use]
  pub fn suits(&self, test: &TestAssignment) -> bool {
    self.worker.suits(&TestGroup::from(test.clone()))
  }

  /// Run the tests from here on under `config`, with the scopes and the fixtures there are.
  /// Those were made under the one before and stay as they are, and so does its host's part
  /// of the worker: a test sees `config` in its `testInfo` and its options.
  ///
  /// # Errors
  ///
  /// When the host refuses it with the options that the worker was made for. The one before
  /// goes on then.
  pub fn set_config(&mut self, config: &Arc<TestConfig>) -> Result<(), TestFailure> {
    let options = self.worker.means.options.as_ref();
    let config = crate::host::config_with_options(&self.host, config, options)?;
    self.worker.set_config(config);
    Ok(())
  }

  /// How many scopes it is in that have a `beforeAll` hook or an `afterAll` one.
  #[must_use]
  pub fn active_scopes(&self) -> usize {
    self.active.len()
  }

  /// Leave the scope of this [`SuiteScope::key`](crate::scope::SuiteScope::key) and those in
  /// it: no test of it comes any more. Answers what failed.
  pub async fn finish_scope(&mut self, key: &str) -> Vec<String> {
    let left = self
      .worker
      .leave_scopes(&mut self.active, None, |scope| !scope.is_within(key))
      .await;
    left.into_iter().map(|failure| failure.message).collect()
  }

  /// Run one test. The scopes it is declared in stay set up for the next.
  pub async fn run_test(&mut self, test: &TestAssignment) -> WarmRun {
    let mut errors = Vec::new();
    if self.active.len() >= self.most_scopes {
      let left = self
        .worker
        .leave_scopes(&mut self.active, None, |scope| test.scope.is_within(&scope.key))
        .await;
      errors.extend(left.into_iter().map(|failure| failure.message));
    }
    self.worker.means.host.expect_tests(self.expected);
    let _held = crate::locks::acquire(crate::locks::names(&test.test.annotations), &self.worker.known.root).await;
    let ran = Box::pin(self.worker.run_test(&self.pool, &mut self.active, test, |_| true)).await;
    errors.extend(ran.errors);
    WarmRun {
      outcome: ran.outcome,
      should_retry: ran.has_retries,
      is_spent: ran.retires,
      errors,
    }
  }

  /// Leave every scope, and tear down everything the worker has. Answers what failed.
  pub async fn shut_down(mut self) -> Vec<String> {
    let mut errors = Box::pin(self.worker.shut_down(&self.pool, &mut self.active)).await;
    if let Some(globals) = self.pool.scope_root(FixtureScope::Global) {
      errors.extend(globals.teardown_within(self.worker.hook_timeout()).await);
    }
    errors
  }
}
