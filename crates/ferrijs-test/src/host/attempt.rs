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

  /// A worker is about to start.
  ///
  /// # Errors
  ///
  /// Returns why it cannot: the tests it was to run fail with that.
  fn start_worker(&self, worker: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure>;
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
