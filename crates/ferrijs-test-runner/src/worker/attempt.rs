//! One attempt at a test: what is set up for it, its hooks and body, and what is left of it.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::future::Either;

use super::scopes::{ActiveScopes, hook_title};
use super::verdict::{Ended, Verdict, evaluate_condition, expects_failure, run_caught, should_skip};
use super::{Cut, Worker, test_artifact_dir_name};
use crate::budget::{BudgetStart, run_within_from, run_within_updates_from};
use crate::dispatcher::TestAssignment;
use crate::fixture::{FixturePool, FixtureScope};
use crate::host::{AttemptHost, AttemptStart};
use crate::model::{
  Attachment, ExpectedStatus, StepCategory, TestAnnotation, TestCase, TestFailure, TestId, TestInfo, TestModifiers,
  TestOutcome, TestOutcomeKind, TestStatus, outcome_kind,
};
use crate::reporter::ReporterEvent;
use crate::scope::{EachHook, SuiteScope};

const FIXTURES: &str = "setting up fixtures";

/// What came of a test.
pub(super) struct Ran {
  pub outcome: Arc<TestOutcome>,
  /// It ended as it should have, or did not run.
  pub is_expected: bool,
  /// It may be tried again.
  pub has_retries: bool,
  /// The scope whose `beforeAll` hook failed for it.
  pub fallen: Option<String>,
  /// The worker is to run no other.
  pub retires: bool,
  /// What failed that is none of the test's.
  pub errors: Vec<String>,
}

/// Everything one attempt runs against.
pub(super) struct AttemptRun {
  pub info: Arc<TestInfo>,
  pool: FixturePool,
  modifiers: Arc<TestModifiers>,
  host: Option<Arc<dyn AttemptHost>>,
  started_at: SystemTime,
}

/// How far an attempt has come towards its body.
enum BeforeBody {
  Ready,
  Failed(TestFailure),
  Cut(Cut, &'static str),
}

impl BeforeBody {
  fn is_ready(&self) -> bool {
    matches!(self, Self::Ready)
  }

  /// Go through another phase, unless an earlier one ended it.
  async fn then(&mut self, name: &'static str, phase: impl Future<Output = Ended>) {
    if self.is_ready() {
      *self = match phase.await {
        Ok(Ok(())) => return,
        Ok(Err(failure)) => Self::Failed(failure),
        Err(cut) => Self::Cut(cut, name),
      };
    }
  }
}

/// What cleaning up after a body came to.
struct Teardown {
  budget: BudgetStart,
  /// Failures of fixtures. Those of hooks are on the test's info.
  errors: Vec<TestFailure>,
  /// What ran out of time.
  timeouts: Vec<TestFailure>,
  has_failed_hook: bool,
}

impl Worker {
  /// Run one test from its scopes' hooks to its outcome, which is reported. Scopes that
  /// `stays` does not want are left before that, so that a failure of their `afterAll`
  /// hooks is one of this test, the last there is of them.
  #[tracing::instrument(skip_all, fields(worker_id = self.id, test, attempt = assignment.attempt))]
  pub(super) async fn run_test(
    &self,
    pool: &FixturePool,
    active: &mut ActiveScopes,
    assignment: &TestAssignment,
    stays: impl Fn(&SuiteScope) -> bool,
  ) -> Ran {
    let test = &assignment.test;
    if !tracing::Span::current().is_disabled() {
      tracing::Span::current().record("test", test.id.full_name().as_str());
    }
    if should_skip(test, self.config()) {
      let left = Box::pin(self.leave_scopes(active, None, stays)).await;
      return Ran {
        outcome: self.skipped(assignment),
        is_expected: true,
        has_retries: false,
        fallen: None,
        retires: false,
        errors: left.into_iter().map(|failure| failure.message).collect(),
      };
    }
    self.emit(|| ReporterEvent::TestStarted {
      test_id: test.id.clone(),
      project: self.project().to_owned(),
      attempt: assignment.attempt,
      tags: crate::reporter::api::tags(&test.annotations),
      worker_id: self.id,
    });

    let run = self.start_attempt(pool, assignment);
    let mut before = BeforeBody::Ready;
    let mut fallen = None;
    if let Err(failed) = Box::pin(self.enter_scopes(pool, active, assignment, &run)).await {
      before = BeforeBody::Failed(failed.failure);
      fallen = failed.scope;
    }

    // What its worker has for all tests does not count for this one's time, as in Playwright.
    if !test.fixture_requests.is_empty() {
      let ready = run_caught(run.pool.resolve_worker_dependencies(&test.fixture_requests));
      let ready = async {
        tokio::select! {
          ended = ready => Ok(ended),
          () = self.interrupted.wait() => Err(Cut::Interrupted),
        }
      };
      before.then(FIXTURES, ready).await;
    }
    let budget = BudgetStart::watched_by(Arc::clone(&self.watchdog));
    let has_hooks = Box::pin(self.set_up(&run, assignment, &budget, &mut before)).await;
    let (ended, phase) = match before {
      // A soft assertion raised anywhere in it is kept with this test, and fails it at the end.
      BeforeBody::Ready => {
        let body = run.in_test_scope(run_caught((test.test_fn)(run.pool.clone())));
        (Box::pin(self.within(&run, &budget, body)).await, None)
      },
      BeforeBody::Failed(failure) => (Ok(Err(failure)), None),
      BeforeBody::Cut(cut, phase) => (Err(cut), Some(phase)),
    };
    let timeout = *run.modifiers.timeout_updates.borrow();
    let said = match (&ended, &run.host) {
      (Err(Cut::TimedOut), Some(host)) => host.describe_timeout(),
      _ => None,
    };
    let phase = phase.or(run.info.progress.sets_up_fixtures().then_some(FIXTURES));
    let mut verdict = Verdict::of(ended, timeout, phase, said, run.info.has_soft_errors());
    run.tell(&verdict);
    if let Some(host) = &run.host {
      host.body_ended(&run.pool, verdict.end()).await;
    }

    let hooks_of = has_hooks.then_some(&*assignment.scope);
    let teardown = Box::pin(self.tear_down(&run, hooks_of, timeout)).await;
    let evidence = Box::pin(self.collect(&run, &teardown, &mut verdict, timeout)).await;
    Box::pin(self.settle(active, assignment, stays, run, verdict, teardown, evidence, fallen)).await
  }

  /// `testInfo` for `id`.
  pub(super) fn test_info(&self, id: TestId, timeout: Duration) -> TestInfo {
    let config = self.config();
    TestInfo {
      title_path: id.title_path(),
      worker_index: self.id,
      parallel_index: self.slot,
      repeat_each_index: id.repeat_each_index,
      output_dir: self.known.output_dir.join(test_artifact_dir_name(&id, self.project())),
      test_id: id,
      snapshot_dir: self.known.snapshot_dir.clone(),
      snapshot_path_template: config.snapshot_path_template.clone(),
      update_snapshots: config.update_snapshots,
      ignore_snapshots: config.ignore_snapshots,
      config_snapshot: Some(Arc::clone(config)),
      config_document: Arc::clone(&self.known.config_document),
      project_document: Arc::clone(&self.known.project_document),
      expect: Arc::clone(&self.known.expect),
      config_dir: config.config_dir.clone().unwrap_or_default(),
      test_dir: config.test_dir.as_ref().map_or_default(std::path::PathBuf::from),
      timeout,
      event_bus: self.means.event_bus.clone(),
      ..TestInfo::new_anonymous()
    }
  }

  fn start_attempt(&self, pool: &FixturePool, assignment: &TestAssignment) -> AttemptRun {
    let test = &assignment.test;
    let timeout = self.timeout_for(test);
    let tags = test.annotations.iter().filter_map(|annotation| match annotation {
      TestAnnotation::Tag(tag) => Some(tag.clone()),
      _ => None,
    });
    let info = Arc::new(TestInfo {
      retry: assignment.attempt.saturating_sub(1),
      tags: tags.collect(),
      locks: crate::locks::declared(&test.annotations),
      ..self.test_info(test.id.clone(), timeout)
    });
    let host = self.means.host.start_attempt(&AttemptStart {
      test,
      info: &info,
      attempt: assignment.attempt,
    });
    let fixtures = host.as_ref().map_or_default(|host| host.fixtures());
    let pool = pool.child_with_defs(fixtures, FixtureScope::Test);
    pool.inject("test_info", Arc::clone(&info));
    let modifiers = Arc::new(TestModifiers::default());
    modifiers.timeout_updates.send_replace(timeout);
    pool.inject("__test_modifiers", Arc::clone(&modifiers));
    AttemptRun {
      info,
      pool,
      modifiers,
      host,
      started_at: SystemTime::now(),
    }
  }

  /// `phase` on the test's time, until the run is over.
  async fn within<F: Future>(&self, run: &AttemptRun, budget: &BudgetStart, phase: F) -> Result<F::Output, Cut> {
    tokio::select! {
      biased;
      ended = run_within_updates_from(budget, run.modifiers.timeout_updates.subscribe(), phase) => {
        ended.map_err(|_| Cut::TimedOut)
      },
      () = self.interrupted.wait() => Err(Cut::Interrupted),
    }
  }

  /// Set up what the body runs with, and run its `beforeEach` hooks. Answers whether it got
  /// to the hooks: otherwise there is nothing for the `afterEach` ones to undo.
  async fn set_up(
    &self,
    run: &AttemptRun,
    assignment: &TestAssignment,
    budget: &BudgetStart,
    before: &mut BeforeBody,
  ) -> bool {
    let test = &assignment.test;
    run.info.progress.start_phase(run.info.timeout);
    let auto = run.pool.auto_fixture_names_for(FixtureScope::Test);
    if !auto.is_empty() {
      let pool = &run.pool;
      let resolving = run_caught(async move {
        for name in auto {
          pool.resolve(&name).await?;
        }
        Ok(())
      });
      let resolving = Box::pin(self.within(run, budget, run.in_test_scope(resolving)));
      before.then(FIXTURES, resolving).await;
    }
    if let Some(host) = &run.host {
      let preparing = run.in_test_scope(run_caught(host.prepare(&run.pool)));
      before.then(FIXTURES, self.within(run, budget, preparing)).await;
    }
    if let Some(prepare) = &test.prepare {
      let preparing = run.in_test_scope(run_caught((prepare.before_hooks)(run.pool.clone())));
      before.then(FIXTURES, self.within(run, budget, preparing)).await;
    }
    let has_hooks = before.is_ready();
    let hooks = assignment.scope.before_each();
    if !hooks.is_empty() {
      let running = Box::pin(self.run_before_each(run, &hooks, budget));
      before.then("running beforeEach hooks", running).await;
    }
    if let Some(before_body) = test.prepare.as_ref().and_then(|prepare| prepare.before_body.as_ref()) {
      let preparing = run.in_test_scope(run_caught(before_body(run.pool.clone())));
      before.then(FIXTURES, self.within(run, budget, preparing)).await;
    }
    has_hooks
  }

  /// Answers the first failure. A hook that fails keeps none of the others from running;
  /// one that skips the test does, and so does the end of its time.
  async fn run_before_each(&self, run: &AttemptRun, hooks: &[&EachHook], budget: &BudgetStart) -> Ended {
    let mut first = None;
    for (index, hook) in hooks.iter().enumerate() {
      let title = || hook_title("beforeEach", index, hooks.len());
      let step = hook.reported.then(|| run.info.begin_step(title(), StepCategory::Hook));
      let step = match step {
        Some(step) => Some(step.await),
        None => None,
      };
      let ended = self.within(run, budget, run.call(hook)).await;
      if let Some(step) = step {
        let limit = run.modifiers.timeout_updates.borrow().as_millis();
        step.end(match &ended {
          Ok(Ok(())) => None,
          Ok(Err(failure)) => Some(failure.message.clone()),
          Err(Cut::TimedOut) => Some(format!("Test timeout of {limit}ms exceeded.")),
          Err(Cut::Interrupted) => Some("The run was interrupted.".to_owned()),
        });
      }
      let Err(failure) = ended? else { continue };
      if failure.message.contains(super::RUNTIME_SKIP_MARKER) {
        return Ok(Err(first.unwrap_or(failure)));
      }
      run.keep_error(&failure);
      first.get_or_insert(failure);
    }
    Ok(first.map_or(Ok(()), Err))
  }

  /// Cleaning up has as much time as the test, or as a test of its project where that is
  /// more: one that timed out still cleans up, and what hangs still ends.
  fn cleanup_limit(&self, test_timeout: Duration) -> Duration {
    let configured = self.hook_timeout();
    if configured.is_zero() || test_timeout.is_zero() {
      Duration::ZERO
    } else {
      configured.max(test_timeout)
    }
  }

  fn cleanup_budget(&self, run: &AttemptRun, limit: Duration) -> BudgetStart {
    run.info.progress.start_phase(limit);
    BudgetStart::watched_by(Arc::clone(&self.watchdog))
  }

  /// Run the `afterEach` hooks, inner scopes first, then tear down the test's fixtures in
  /// the reverse of the order they were set up. One that fails does not keep the rest from
  /// running. One that never ends uses up the time it shares, and what is left has as much
  /// again.
  async fn tear_down(&self, run: &AttemptRun, scope: Option<&SuiteScope>, test_timeout: Duration) -> Teardown {
    let limit = self.cleanup_limit(test_timeout);
    let mut teardown = Teardown {
      budget: self.cleanup_budget(run, limit),
      errors: Vec::new(),
      timeouts: Vec::new(),
      has_failed_hook: false,
    };
    let exceeded = |phase: &str| {
      TestFailure::msg(format!(
        "Tearing down the test exceeded the after-hooks timeout of {}ms while {phase}.",
        limit.as_millis()
      ))
    };
    let hooks = scope.map_or_default(SuiteScope::after_each);
    for (index, hook) in hooks.iter().enumerate() {
      let step = if hook.reported {
        let title = hook_title("afterEach", index, hooks.len());
        Some(run.info.begin_step(title, StepCategory::Hook).await)
      } else {
        None
      };
      let ended = run_within_from(&teardown.budget, limit, run.call(hook)).await;
      if let Some(step) = step {
        step.end(match &ended {
          Ok(Ok(())) => None,
          Ok(Err(failure)) => Some(failure.message.clone()),
          Err(_) => Some(format!("afterEach timeout of {}ms exceeded.", limit.as_millis())),
        });
      }
      match ended {
        Ok(Ok(())) => {},
        Ok(Err(failure)) => {
          run.keep_error(&failure);
          teardown.has_failed_hook = true;
          if run.info.progress.status() != Some(TestStatus::TimedOut) {
            run.info.progress.set_status(TestStatus::Failed);
          }
        },
        Err(_) => {
          run.info.progress.retire_worker();
          teardown.timeouts.push(exceeded("running afterEach hooks"));
          teardown.budget = self.cleanup_budget(run, limit);
          break;
        },
      }
    }

    let tries = if teardown.timeouts.is_empty() { 2 } else { 1 };
    for _ in 0..tries {
      if run.pool.has_no_teardown() {
        break;
      }
      let tearing_down = run.in_test_scope(run.pool.teardown_all());
      if let Ok(ended) = run_within_from(&teardown.budget, limit, tearing_down).await {
        teardown.errors.extend(ended.err());
        break;
      }
      run.info.progress.retire_worker();
      teardown.timeouts.push(exceeded("tearing down test fixtures"));
      run.pool.abandon_teardown();
      teardown.budget = self.cleanup_budget(run, limit);
    }
    teardown
  }

  /// What the host keeps of the attempt, in what is left of the time to clean up.
  async fn collect(
    &self,
    run: &AttemptRun,
    teardown: &Teardown,
    verdict: &mut Verdict,
    test_timeout: Duration,
  ) -> Vec<Attachment> {
    let Some(host) = &run.host else { return Vec::new() };
    verdict.add_teardown(
      &run.info,
      teardown.has_failed_hook,
      &teardown.errors,
      &teardown.timeouts,
    );
    let limit = self.cleanup_limit(test_timeout);
    let finishing = host.finish(&run.pool, verdict.end());
    run_within_from(&teardown.budget, limit, finishing)
      .await
      .unwrap_or_else(|_| {
        verdict.time_out(TestFailure::msg(format!(
          "Tearing down the test exceeded the after-hooks timeout of {}ms while collecting its artifacts.",
          limit.as_millis()
        )));
        Vec::new()
      })
  }

  /// The attempt's outcome, once the scopes that end with it have been left.
  #[expect(
    clippy::too_many_arguments,
    reason = "all that an attempt left, each of another kind"
  )]
  async fn settle(
    &self,
    active: &mut ActiveScopes,
    assignment: &TestAssignment,
    stays: impl Fn(&SuiteScope) -> bool,
    run: AttemptRun,
    mut verdict: Verdict,
    teardown: Teardown,
    mut attachments: Vec<Attachment>,
    fallen: Option<String>,
  ) -> Ran {
    let test = &assignment.test;
    let info = &run.info;
    if run.host.is_none() {
      verdict.add_teardown(info, teardown.has_failed_hook, &teardown.errors, &teardown.timeouts);
    }
    let fails = expects_failure(test, self.config())
      || run
        .modifiers
        .expected_failure
        .load(std::sync::atomic::Ordering::Relaxed);
    let expected_status = match test.expected_status {
      _ if fails => ExpectedStatus::Fail,
      // It says to skip it, and the run says to run it.
      ExpectedStatus::Skip => ExpectedStatus::Pass,
      expected => expected,
    };

    let is_unexpected = |status| outcome_kind(&[status], expected_status) == TestOutcomeKind::Unexpected;
    let retires =
      |status| info.progress.retires_worker() || (is_unexpected(status) && !self.means.host.survives(status));
    let is_last = retires(verdict.status);
    let left = Box::pin(self.leave_scopes(active, Some(info), |scope| !is_last && stays(scope))).await;
    for failure in left {
      verdict.fail(failure);
    }

    // What a call that was cut short has open never says that it ended.
    info.close_open_steps("step never completed (test aborted)");
    let steps = crate::model::nest_steps(take(&info.steps));
    attachments.append(&mut take(&info.attachments));
    let mut annotations = test.annotations.clone();
    annotations.append(&mut *info.annotations.lock().await);
    let output = take(&info.output);

    let status = verdict.status;
    let has_failed = status.is_failure() || is_unexpected(status);
    let (mut error, mut errors) = verdict.into_errors(info, expected_status);
    for failure in &mut errors {
      self.sources.excerpt(failure);
    }
    if let Some((error, first)) = error.as_mut().zip(errors.first()) {
      error.snippet.clone_from(&first.snippet);
    }
    let granted = if has_failed {
      self.retries_of(test).granted(&errors)
    } else {
      self.retries_of(test).most()
    };
    let may_retry = !info.non_retriable.load(std::sync::atomic::Ordering::Relaxed) && status != TestStatus::Interrupted;
    let has_retries = is_unexpected(status) && may_retry && assignment.attempt <= granted;
    let outcome = Arc::new(TestOutcome {
      status,
      duration: info.elapsed(),
      // A failure that no retry can mend has had its last, by which a reporter tells it
      // from one that is tried again.
      max_attempts: if is_unexpected(status) && !has_retries {
        assignment.attempt
      } else {
        (granted + 1).max(assignment.attempt)
      },
      error,
      errors,
      attachments,
      snapshots: take(&info.snapshots),
      steps,
      stdout: output.stdout,
      stderr: output.stderr,
      annotations,
      expected_status: if status == TestStatus::Skipped {
        ExpectedStatus::Skip
      } else {
        expected_status
      },
      timeout: *run.modifiers.timeout_updates.borrow(),
      ..self.outcome_of(assignment, run.started_at)
    });
    self.emit(|| ReporterEvent::TestFinished {
      outcome: Arc::clone(&outcome),
    });
    Ran {
      outcome,
      is_expected: !is_unexpected(status),
      has_retries,
      fallen,
      retires: retires(status),
      errors: Vec::new(),
    }
  }

  /// The test's timeout: its own or the config's, tripled when a `slow` annotation applies.
  fn timeout_for(&self, test: &TestCase) -> Duration {
    let timeout = test.timeout.unwrap_or_else(|| self.hook_timeout());
    let is_slow = test.annotations.iter().any(|annotation| match annotation {
      TestAnnotation::Slow { condition: None, .. } => true,
      TestAnnotation::Slow {
        condition: Some(condition),
        ..
      } => evaluate_condition(condition, self.config()),
      _ => false,
    });
    if is_slow { timeout * 3 } else { timeout }
  }
}

fn take<T: Default>(kept: &std::sync::Mutex<T>) -> T {
  std::mem::take(&mut *kept.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
}

impl AttemptRun {
  /// `fut` as the test's own code runs: its soft assertions are kept with the test, and its
  /// `expect` goes by the project's settings.
  fn in_test_scope<'a>(
    &'a self,
    fut: impl Future<Output = Result<(), TestFailure>> + Send + 'a,
  ) -> impl Future<Output = Result<(), TestFailure>> + 'a {
    let sink = Arc::clone(&self.info) as Arc<dyn ferrijs_expect::SoftSink>;
    let fut = ferrijs_expect::with_expect_config(Arc::clone(&self.info.expect), ferrijs_expect::with_sink(sink, fut));
    let fut = crate::step::CURRENT_TEST.scope(Arc::clone(&self.info), fut);
    match &self.host {
      Some(host) => Either::Left(host.scope(Box::pin(fut))),
      None => Either::Right(fut),
    }
  }

  fn call(&self, hook: &EachHook) -> impl Future<Output = Result<(), TestFailure>> {
    self.in_test_scope(run_caught((hook.call)(self.pool.clone(), Arc::clone(&self.info))))
  }

  /// Keep an error for the hooks that follow, unless whoever threw it has.
  fn keep_error(&self, failure: &TestFailure) {
    let is_kept = self
      .info
      .errors
      .lock()
      .is_ok_and(|errors| errors.iter().any(|kept| kept.message == failure.message));
    if !is_kept {
      self.info.add_error(failure.clone());
    }
  }

  /// Tell the hooks that run from here on how the body ended.
  fn tell(&self, verdict: &Verdict) {
    self.info.progress.set_status(verdict.status);
    if let Some(error) = &verdict.error {
      self.keep_error(error);
    }
  }
}
