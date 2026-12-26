//! The scopes a worker is in: their `beforeAll` hooks, and when the `afterAll` ones run.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use super::Worker;
use super::attempt::AttemptRun;
use super::verdict::run_caught;
use crate::budget::{BudgetStart, run_within_from};
use crate::dispatcher::TestAssignment;
use crate::fixture::{FixturePool, FixtureScope};
use crate::model::{StepCategory, SuiteHookFn, TestFailure, TestId, TestInfo};
use crate::scope::SuiteScope;

/// What a worker has set up for the tests it runs.
#[derive(Default)]
pub(super) struct ActiveScopes {
  /// Outermost first.
  entered: Vec<ActiveScope>,
  /// The worker's own `auto` fixtures are up.
  has_auto_fixtures: bool,
}

struct ActiveScope {
  scope: Arc<SuiteScope>,
  repeat_each_index: u32,
  pool: FixturePool,
}

/// A test whose scopes did not come up.
pub(super) struct ScopeFailure {
  pub failure: TestFailure,
  /// The scope that failed, whose other tests cannot run either. `None` for the worker.
  pub scope: Option<String>,
}

impl ActiveScopes {
  /// Of the scopes that have hooks, how many the worker is in.
  pub(super) fn len(&self) -> usize {
    self.entered.len()
  }
}

impl Worker {
  /// Set up what `assignment` is declared in as far as this worker has not: its own `auto`
  /// fixtures, then the `beforeAll` hooks of each scope from the outermost in. They are
  /// steps of the test they run for, as in Playwright, and what they print is its output.
  pub(super) async fn enter_scopes(
    &self,
    pool: &FixturePool,
    active: &mut ActiveScopes,
    assignment: &TestAssignment,
    run: &AttemptRun,
  ) -> Result<(), ScopeFailure> {
    if !active.has_auto_fixtures {
      for name in pool.auto_fixture_names_for(FixtureScope::Worker) {
        let resolving = pool.clone();
        run_caught(async move { resolving.resolve(&name).await })
          .await
          .map_err(|failure| ScopeFailure { failure, scope: None })?;
      }
      active.has_auto_fixtures = true;
    }
    if !assignment.scope.outwards().any(|scope| scope.hooks.has_all()) {
      return Ok(());
    }

    let repeat_each_index = assignment.test.id.repeat_each_index;
    for scope in SuiteScope::inwards(&assignment.scope) {
      if !scope.hooks.has_all() {
        continue;
      }
      let is_in = active
        .entered
        .iter()
        .any(|entered| entered.scope.key == scope.key && entered.repeat_each_index == repeat_each_index);
      if is_in {
        continue;
      }
      let fixtures = self.means.host.scope_fixtures(&run.info);
      let entering = ActiveScope {
        pool: pool.child_overlay(fixtures, FixtureScope::Worker),
        repeat_each_index,
        scope: Arc::clone(&scope),
      };
      entering.pool.inject("test_info", Arc::clone(&run.info));
      // It is left again whatever becomes of it: its `afterAll` hooks clean up what those
      // before the one that failed have set up.
      let scope_pool = entering.pool.clone();
      active.entered.push(entering);
      let hooks = &scope.hooks.before_all;
      for (index, hook) in hooks.iter().enumerate() {
        let title = hook_title("beforeAll", index, hooks.len());
        self
          .run_scope_hook(hook, &scope_pool, &run.info, &title)
          .await
          .map_err(|failure| ScopeFailure {
            failure,
            scope: Some(scope.key.clone()),
          })?;
      }
    }
    Ok(())
  }

  /// Leave the scopes `stays` does not want, innermost first: their `afterAll` hooks, then
  /// their fixtures. What fails keeps none of the rest from running. The hooks belong to
  /// the test of `info`, the last of the scope, or to none.
  pub(super) async fn leave_scopes(
    &self,
    active: &mut ActiveScopes,
    info: Option<&Arc<TestInfo>>,
    stays: impl Fn(&SuiteScope) -> bool,
  ) -> Vec<TestFailure> {
    let mut failures = Vec::new();
    if active.entered.iter().all(|entered| stays(&entered.scope)) {
      return failures;
    }
    let (kept, mut leaving): (Vec<_>, Vec<_>) = std::mem::take(&mut active.entered)
      .into_iter()
      .partition(|entered| stays(&entered.scope));
    active.entered = kept;
    while let Some(ActiveScope {
      scope,
      repeat_each_index,
      pool,
    }) = leaving.pop()
    {
      let own_info;
      let info = if let Some(info) = info {
        info
      } else {
        own_info = Arc::new(self.info_of_scope(&scope, repeat_each_index));
        &own_info
      };
      pool.inject("test_info", Arc::clone(info));
      let hooks = &scope.hooks.after_all;
      for (index, hook) in hooks.iter().enumerate() {
        let title = hook_title("afterAll", index, hooks.len());
        let ended = self.run_scope_hook(hook, &pool, info, &title).await;
        failures.extend(ended.err());
      }
      let stuck = pool.teardown_within(self.hook_timeout()).await;
      failures.extend(stuck.into_iter().map(TestFailure::msg));
    }
    failures
  }

  /// A `testInfo` for the hooks of a scope that no test is left of.
  fn info_of_scope(&self, scope: &SuiteScope, repeat_each_index: u32) -> TestInfo {
    let file = scope.outwards().last().map_or("", |file| file.key.as_str());
    let id = TestId {
      repeat_each_index,
      file: file.to_owned(),
      suite: Some(scope.key.clone()),
      name: "afterAll hooks".to_owned(),
      ..TestId::default()
    };
    self.test_info(id, self.hook_timeout())
  }

  /// What a hook of a scope may take, which is no part of the test's time.
  pub(super) fn hook_timeout(&self) -> Duration {
    Duration::from_millis(self.config().timeout)
  }

  /// Wait for one piece of the worker's cleanup as long as a hook may take, so that one
  /// that never ends does not keep the worker from it.
  pub(super) async fn bounded(
    &self,
    what: &str,
    cleanup: impl Future<Output = Result<(), TestFailure>>,
  ) -> Result<(), TestFailure> {
    let limit = self.hook_timeout();
    let start = BudgetStart::watched_by(Arc::clone(&self.watchdog));
    run_within_from(&start, limit, cleanup).await.unwrap_or_else(|_| {
      let limit = limit.as_millis();
      Err(TestFailure::msg(format!(
        "Tearing down the {what} exceeded the timeout of {limit}ms."
      )))
    })
  }

  /// Run one `beforeAll` or `afterAll` hook on a budget of its own.
  async fn run_scope_hook(
    &self,
    hook: &SuiteHookFn,
    pool: &FixturePool,
    info: &Arc<TestInfo>,
    title: &str,
  ) -> Result<(), TestFailure> {
    let step = info.begin_step(title, StepCategory::Hook).await;
    let limit = self.hook_timeout();
    info.progress.start_phase(limit);
    let start = BudgetStart::watched_by(Arc::clone(&self.watchdog));
    let ended = tokio::select! {
      biased;
      ended = run_within_from(&start, limit, run_caught(hook(pool.clone()))) => ended.unwrap_or_else(|_| {
        // What it ran in may still be at it.
        info.progress.retire_worker();
        Err(TestFailure::msg(format!("\"{title}\" hook timeout of {}ms exceeded.", limit.as_millis())))
      }),
      () = self.interrupted.wait() => Err(TestFailure::msg("The run was interrupted.")),
    };
    step.end(ended.as_ref().err().map(|failure| failure.message.clone()));
    ended
  }
}

/// `beforeEach`, or `beforeEach [1]` when the suite has several.
pub(super) fn hook_title(kind: &str, index: usize, count: usize) -> String {
  if count == 1 {
    kind.to_string()
  } else {
    format!("{kind} [{index}]")
  }
}
