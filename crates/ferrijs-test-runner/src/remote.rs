//! Tests that something else runs, as part of a run that is this one's: those of a harness
//! binary with a runner of its own, say.
//!
//! They are in the plan as any others are ([`TestPlan::add_remote`]), so all that selects,
//! lists, counts and divides tests has them. Only to run them is left to whoever has them.
//! What that tells as it happens goes to the reporters, and counts.

use std::sync::Arc;
use std::time::Duration;

use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::mpsc;

use crate::config::TestConfig;
use crate::model::{TestFailure, TestId, TestOutcome, TestOutcomeKind, TestPlan, outcome_kind};
use crate::panics::catch_panic;
use crate::reporter::{EventBus, ReporterEvent};
use crate::runner::{RunStop, StopLevel};

/// How long one that was told to end at once has for it.
const GRACE: Duration = Duration::from_secs(10);

/// Runs tests elsewhere.
#[async_trait::async_trait]
pub trait RemoteTests: Send + Sync {
  /// Run the tests of `run`, telling of them as it goes, and come back once nothing of it
  /// is left. That tests failed is told with their events. An error is for what kept them
  /// from running, and fails the run.
  ///
  /// It is asked once for each project that has some of its tests, and never twice at a
  /// time by one project.
  ///
  /// # Errors
  ///
  /// Whatever is to be said about it.
  async fn run(&self, run: RemoteRun) -> Result<(), String>;
}

/// What a [`RemoteTests`] is asked for.
pub struct RemoteRun {
  /// The project they are run for, with which their stable ids are made.
  pub project: String,
  /// That of the project. Retries, timeouts and the like are for the other side to follow.
  pub config: Arc<TestConfig>,
  /// Those that were selected, in the order of the plan. One that is repeated is here as
  /// often.
  pub tests: Vec<TestId>,
  /// How often each is to run.
  pub repeat_each: u32,
  /// How many may run at a time. So many of the run's workers do nothing meanwhile.
  pub workers: u32,
  pub events: RemoteEvents,
  /// Asked to end by a signal, a user, `maxFailures` or a time limit.
  pub stop: RunStop,
}

impl RemoteRun {
  /// The stable id of each test, whatever it is repeated.
  #[must_use]
  pub fn ids(&self) -> Vec<String> {
    let first = self.tests.iter().filter(|test| test.repeat_each_index == 0);
    first.map(|test| test.stable_id(&self.project)).collect()
  }
}

/// Where a [`RemoteTests`] tells of what happens.
#[derive(Clone)]
pub struct RemoteEvents(mpsc::UnboundedSender<ReporterEvent>);

impl RemoteEvents {
  /// Pass on an event of the other side as it came. The start and the end of a run there
  /// are left out, since they are not those of this one. Projects are named, and workers
  /// numbered, as they are here.
  pub fn tell(&self, event: ReporterEvent) {
    // Nobody listens once the run is over.
    let _ = self.0.send(event);
  }
}

impl TestPlan {
  /// Have `remote` run the tests of `plan`, after those that are here. Nothing of a test is
  /// used but what it is called and declared with, so that its body may be anything.
  pub fn add_remote(&mut self, plan: TestPlan, remote: &Arc<dyn RemoteTests>) {
    self.total_tests += plan.total_tests;
    self.suites.extend(plan.suites.into_iter().map(|mut suite| {
      suite.remote = Some(Arc::clone(remote));
      suite
    }));
  }

  /// The tests that each remote is to run, in the order of the plan.
  pub(crate) fn remotes(&self) -> Vec<(Arc<dyn RemoteTests>, Vec<TestId>)> {
    let mut remotes: Vec<(Arc<dyn RemoteTests>, Vec<TestId>)> = Vec::new();
    for suite in &self.suites {
      let Some(remote) = &suite.remote else { continue };
      let tests = suite.tests.iter().map(|test| test.id.clone());
      match remotes.iter_mut().find(|(known, _)| Arc::ptr_eq(known, remote)) {
        Some((_, known)) => known.extend(tests),
        None => remotes.push((Arc::clone(remote), tests.collect())),
      }
    }
    remotes
  }

  /// How many of its tests run here.
  pub(crate) fn local_tests(&self) -> usize {
    let here = self.suites.iter().filter(|suite| suite.remote.is_none());
    here.map(|suite| suite.tests.len()).sum()
  }
}

/// What a remote's events are held against and turned into.
pub(crate) struct Relay<'a> {
  pub bus: &'a EventBus,
  pub project: &'a str,
  pub config: &'a TestConfig,
  /// Numbers for the workers of the run.
  pub worker_ids: &'a std::sync::atomic::AtomicU32,
  /// Told of each attempt.
  pub finished: &'a mut (dyn FnMut(&TestOutcome, String) + Send),
  /// Told of each test that has failed for good.
  pub failed: &'a (dyn Fn() + Send + Sync),
}

/// The state of one remote's run.
struct Heard<'a, 'b> {
  relay: &'a mut Relay<'b>,
  /// The number each of its workers has here.
  workers: FxHashMap<u32, u32>,
  /// Those that are yet to be told of.
  missing: FxHashSet<String>,
  has_failed: bool,
}

impl Heard<'_, '_> {
  fn worker(&mut self, theirs: u32) -> u32 {
    let ids = self.relay.worker_ids;
    let next = || ids.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    *self.workers.entry(theirs).or_insert_with(next)
  }

  fn event(&mut self, event: ReporterEvent) {
    let project = self.relay.project;
    let event = match event {
      ReporterEvent::RunStarted { .. } | ReporterEvent::RunFinished { .. } => return,
      ReporterEvent::WorkerStarted { worker_id } => ReporterEvent::WorkerStarted {
        worker_id: self.worker(worker_id),
      },
      ReporterEvent::WorkerFinished { worker_id } => {
        let ours = self.worker(worker_id);
        // Another with that number is another worker.
        self.workers.remove(&worker_id);
        ReporterEvent::WorkerFinished { worker_id: ours }
      },
      ReporterEvent::TestStarted {
        test_id,
        attempt,
        tags,
        worker_id,
        ..
      } => ReporterEvent::TestStarted {
        test_id,
        project: project.to_owned(),
        attempt,
        tags,
        worker_id: self.worker(worker_id),
      },
      ReporterEvent::StepStarted(mut step) => {
        project.clone_into(&mut Arc::make_mut(&mut step).project);
        ReporterEvent::StepStarted(step)
      },
      ReporterEvent::StepFinished(mut step) => {
        project.clone_into(&mut Arc::make_mut(&mut step).project);
        ReporterEvent::StepFinished(step)
      },
      ReporterEvent::TestOutput(mut output) => {
        project.clone_into(&mut Arc::make_mut(&mut output).project);
        ReporterEvent::TestOutput(output)
      },
      ReporterEvent::TestFinished { outcome } => ReporterEvent::TestFinished {
        outcome: self.finished(Arc::unwrap_or_clone(outcome)),
      },
      ReporterEvent::RunHookFinished(mut hook) => {
        let worker = self.worker(hook.worker_id);
        let own = Arc::make_mut(&mut hook);
        own.worker_id = worker;
        project.clone_into(&mut own.project);
        ReporterEvent::RunHookFinished(hook)
      },
      ReporterEvent::RunError { error, worker_info } => {
        self.has_failed = true;
        let worker_info = worker_info.map(|theirs| {
          let worker = self.worker(theirs.worker_index);
          Box::new(crate::reporter::api::worker_info(
            worker,
            theirs.parallel_index,
            self.relay.config,
          ))
        });
        ReporterEvent::RunError { error, worker_info }
      },
    };
    self.relay.bus.emit(event);
  }

  fn finished(&mut self, mut outcome: TestOutcome) -> Arc<TestOutcome> {
    outcome.worker_index = self.worker(outcome.worker_index);
    self.relay.project.clone_into(&mut outcome.project_name);
    outcome.metadata.clone_from(&self.relay.config.metadata);
    let id = outcome.test_id.stable_id(self.relay.project);
    self.missing.remove(&id);
    let is_bad = outcome_kind(&[outcome.status], outcome.expected_status) == TestOutcomeKind::Unexpected;
    if is_bad && outcome.attempt >= outcome.max_attempts {
      (self.relay.failed)();
    }
    (self.relay.finished)(&outcome, id);
    Arc::new(outcome)
  }

  fn error(&mut self, message: String) {
    self.event(ReporterEvent::RunError {
      error: Box::new(TestFailure::msg(message)),
      worker_info: None,
    });
  }
}

/// What one remote is to do, and until when.
pub(crate) struct Job<'a> {
  pub remote: Arc<dyn RemoteTests>,
  pub tests: Vec<TestId>,
  pub config: Arc<TestConfig>,
  pub workers: u32,
  pub repeat_each: u32,
  pub run_stop: &'a RunStop,
  /// Whether enough tests have failed.
  pub is_over: &'a (dyn Fn() -> bool + Send + Sync),
}

/// Have a remote run its tests, until it is done or was cut short. Answers whether
/// something but a test failed.
pub(crate) async fn run(job: Job<'_>, mut relay: Relay<'_>) -> bool {
  let Job {
    remote,
    tests,
    config,
    workers,
    repeat_each,
    run_stop,
    is_over,
  } = job;
  let project = relay.project.to_owned();
  let missing = tests.iter().map(|test| test.stable_id(&project)).collect();
  let mut heard = Heard {
    relay: &mut relay,
    workers: FxHashMap::default(),
    missing,
    has_failed: false,
  };
  let (events, mut told) = mpsc::unbounded_channel();
  let stop = RunStop::default();
  // One that panics is no reason for the rest of the run to go with it.
  let running = catch_panic(remote.run(RemoteRun {
    project,
    config,
    tests,
    repeat_each,
    workers,
    events: RemoteEvents(events),
    stop: stop.clone(),
  }));
  let mut running = std::pin::pin!(running);
  let mut level = run_stop.level();
  let mut ended = None;
  let cut_off = tokio::time::sleep(Duration::MAX);
  let mut cut_off = std::pin::pin!(cut_off);
  loop {
    tokio::select! {
      biased;
      () = run_stop.beyond(level) => {
        level = run_stop.level();
        stop.raise(level);
        if level >= StopLevel::Interrupted {
          cut_off.as_mut().reset(tokio::time::Instant::now() + GRACE);
        }
      },
      Some(event) = told.recv() => {
        heard.event(event);
        if is_over() {
          stop.request();
        }
      },
      done = &mut running => {
        ended = Some(done);
        break;
      },
      () = &mut cut_off => break,
    }
  }
  while let Ok(event) = told.try_recv() {
    heard.event(event);
  }
  let missing = heard.missing.len();
  match ended {
    Some(Ok(Ok(()))) if missing > 0 && !stop.is_requested() => {
      let one = if missing == 1 { "test" } else { "tests" };
      heard.error(format!("{missing} {one} that were to run elsewhere were never told of"));
    },
    Some(Ok(Ok(()))) => {},
    Some(Ok(Err(message))) => heard.error(message),
    Some(Err(panicked)) => heard.error(panicked.message),
    None => heard.error("tests that run elsewhere did not end when they were told to".to_owned()),
  }
  heard.has_failed
}
