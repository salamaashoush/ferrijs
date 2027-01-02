//! Test runner orchestrator: plans projects, dispatches work to workers,
//! handles retries with flaky detection, and reports.

use std::sync::Arc;
use std::time::Instant;

use rustc_hash::FxHashMap;
use tokio::sync::mpsc;

use crate::config::{CliOverrides, ProjectConfig, TestConfig};
use crate::dispatcher::{Dispatcher, TestAssignment, TestGroup, WorkerRoster};
use crate::exit;
use crate::fixture::{FixtureDef, FixturePool, FixtureScope, validate_dag};
use crate::host::{NoHost, TestHost, WorkerStart};
use crate::model::{Grouping, TestHooks, TestPlan, TestStatus};
use crate::reporter::{EventBus, EventBusBuilder, ReporterDriver, ReporterEvent, ReporterSet};
use crate::shard;
use crate::worker::{Again, Assignments, Results, Worker, WorkerMeans, WorkerTestResult};

/// One run's event plumbing: the bus tests emit into, plus the reporters
/// draining it — the session's, and any this run added.
/// See [`TestRunner::start_run_bus`].
pub struct RunBus {
  pub bus: EventBus,
  reporters: Option<tokio::task::JoinHandle<ReporterSet>>,
  extra_reporters: Option<tokio::task::JoinHandle<ReporterSet>>,
}

/// Plans discovered per project, shared between the runner and whatever
/// rebuilds them.
///
/// Written once for a one-shot run and once per cycle under watch / UI.
/// Read once per project per run, so the lock is never on a hot path.
#[derive(Clone, Default)]
pub struct ProjectPlans(Arc<std::sync::RwLock<FxHashMap<String, Arc<TestPlan>>>>);

impl ProjectPlans {
  /// Replace every plan.
  pub fn set(&self, plans: FxHashMap<String, TestPlan>) {
    *self.0.write().unwrap_or_else(std::sync::PoisonError::into_inner) =
      plans.into_iter().map(|(name, plan)| (name, Arc::new(plan))).collect();
  }

  /// The plan `name` runs, if it has one of its own.
  #[must_use]
  pub fn get(&self, name: &str) -> Option<Arc<TestPlan>> {
    self
      .0
      .read()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .get(name)
      .map(Arc::clone)
  }

  /// Whether any project has a plan of its own.
  #[must_use]
  pub fn is_empty(&self) -> bool {
    self
      .0
      .read()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .is_empty()
  }
}

/// One project of a run: the config it executes under, and the name its
/// test ids are hashed with. A config without `[[test.projects]]` is
/// itself one project.
#[derive(Clone)]
pub struct ProjectRun {
  pub name: String,
  pub config: Arc<TestConfig>,
  project: Option<ProjectConfig>,
  repeat_each: u32,
  /// This project's own plan, when discovery itself differs per project
  /// (see [`TestRunner::set_project_plans`]). `None` narrows the shared
  /// plan instead.
  plan: Option<Arc<TestPlan>>,
}

impl ProjectRun {
  /// The `[[test.projects]]` entry this run came from, if any.
  #[must_use]
  pub fn project_config(&self) -> Option<&ProjectConfig> {
    self.project.as_ref()
  }

  /// `plan` narrowed to the tests this project runs — or this project's
  /// own plan, narrowed, when it has one.
  #[must_use]
  pub fn narrow(&self, plan: &TestPlan) -> TestPlan {
    let mut narrowed = self.plan.as_deref().unwrap_or(plan).clone();
    if let Some(project) = &self.project {
      filter_plan_for_project(&mut narrowed, &self.config, project);
    }
    narrowed.fully_parallel = self.config.fully_parallel;
    narrowed.expand_repetitions(self.repeat_each);
    narrowed
  }
}

/// A project's own event bus, plus the tasks draining it. The bus is
/// closed and those tasks awaited when the project finishes, so nothing
/// a consumer forwards arrives after the run it belongs to has ended.
pub struct ProjectStream {
  pub bus: EventBus,
  pub drains: Vec<tokio::task::JoinHandle<()>>,
}

/// How a caller takes part in a multi-project run.
///
/// [`TestRunner::run`] needs neither: every project reports onto the one
/// bus its reporters read. A consumer that must tell projects apart —
/// the UI computes a test's id from the project that ran it — asks for a
/// stream per project, and narrows each project's plan itself.
#[derive(Default)]
pub struct ProjectHooks<'a> {
  pub stream: Option<&'a (dyn Fn(&str) -> ProjectStream + Send + Sync)>,
  pub narrow: Option<&'a PlanNarrower>,
}

/// Narrows a named project's plan in place.
pub type PlanNarrower = dyn Fn(&str, &mut TestPlan) + Send + Sync;

/// Aggregate outcome of one `execute()` pass. The multi-project orchestrator
/// sums these across concurrently-run projects to emit a single `RunFinished`.
#[derive(Clone, Copy, Default)]
pub struct ExecuteSummary {
  pub exit_code: i32,
  pub total: usize,
  pub passed: usize,
  pub failed: usize,
  pub skipped: usize,
  pub flaky: usize,
}

/// Top-level test runner.
pub struct TestRunner {
  config: Arc<TestConfig>,
  hooks: TestHooks,
  reporters: ReporterSet,
  overrides: CliOverrides,
  /// The fixtures the host provides to every test, beside the ones its
  /// frontend defines.
  fixtures: FxHashMap<String, FixtureDef>,
  global_values: Arc<FxHashMap<String, crate::fixture::ArcValue>>,
  /// What the tests run on besides the runner's own.
  host: Arc<dyn TestHost>,
  /// Why the host cannot run with `config`.
  misconfigured: Option<String>,
  /// The config of each of its projects, once somebody asked for them.
  settled: Arc<std::sync::OnceLock<Result<Vec<Arc<TestConfig>>, String>>>,
  /// The `Global` fixtures of the run that this is a project of, which has them set up
  /// before its projects and torn down after.
  run_globals: Option<FixturePool>,
  /// When set, `execute()` does not emit `RunStarted` / `RunFinished`. The
  /// multi-project orchestrator turns this on for every per-project run so a
  /// single aggregate run boundary is emitted once around all projects,
  /// rather than one pair per project (which would reset terminal counters
  /// and finalize reporters mid-run).
  suppress_run_boundary: bool,
  /// The output directory of the run this is a project of, where what the last one left is.
  run_output_dir: Option<std::path::PathBuf>,
  /// Cooperative cancel for an in-flight `execute` (UI Stop).
  run_stop: RunStop,
  /// Plans discovered per project, when discovery itself differs per
  /// project rather than the projects narrowing one shared plan.
  ///
  /// Spec files are discovered once and narrowed — a project's `testDir`
  /// and `grep` select from the same corpus. BDD is not like that: a
  /// project names its own feature globs, its own step graph and its own
  /// tag expression, so its scenarios are a different discovery, not a
  /// subset of someone else's. Empty for every other host, which then
  /// pays nothing for this.
  /// Shared, so a watch or UI cycle can refresh it in place: the plan
  /// factory those loops call hands back one plan, and rebinding a field
  /// on the runner from inside the closure is not something its
  /// signature allows.
  project_plans: ProjectPlans,
  /// Worker numbers for the run in flight, shared with every project of
  /// it — see the reservation in [`Self::execute_with_summary`].
  worker_ids: Arc<std::sync::atomic::AtomicU32>,
  /// The run's worker slots when projects share them; a runner on its
  /// own makes its own.
  run_slots: Option<Arc<crate::dispatcher::RunSlots>>,
  /// The failures of the run, which its projects count together.
  run_failures: Option<Arc<crate::dispatcher::FailureLimit>>,
  /// The project's roster, when the run that started it ranked it
  /// before it began.
  project_roster: Option<Arc<crate::dispatcher::WorkerRoster>>,
  /// Test durations from earlier runs, shared by every project of a run.
  timings: Option<Arc<crate::timings::Timings>>,
}

/// Drop and annotate what a reporter's `preprocess` asked for, under
/// `project_name`. A case is named by its stable id under that project,
/// so excluding a test in one project leaves the same test running in
/// another.
///
/// Applied after the run's own filters, which means an exclusion does
/// not rebalance `--shard`. Playwright's answer to that is
/// `TestRun.skipSharding()`, which a reporter that reshapes the corpus
/// is expected to call and which the runner honours.
fn apply_run_edits(plan: &mut TestPlan, project_name: &str, edits: &crate::reporter::TestRunEdits) {
  if edits.excluded.is_empty() && edits.annotations.is_empty() {
    return;
  }
  for suite in &mut plan.suites {
    suite
      .tests
      .retain(|test| !edits.excluded.contains(&test.id.stable_id(project_name)));
    for test in &mut suite.tests {
      let id = test.id.stable_id(project_name);
      for (target, annotation) in &edits.annotations {
        if *target == id {
          test.annotations.push(annotation.clone());
        }
      }
    }
  }
  plan.total_tests = plan.suites.iter().map(|suite| suite.tests.len()).sum();
}

/// Playwright's `onEnd` returning `{ status }`: a reporter may decide
/// how the run ended, and the exit code follows it. Read once, after
/// the reporters have drained and finalized.
fn apply_status_override(reporters: &ReporterSet, exit_code: i32) -> i32 {
  match reporters.status_override() {
    Some(crate::reporter::RunStatus::Passed) => exit::PASSED,
    Some(_) => exit::worst(exit_code, exit::FAILED),
    None => exit_code,
  }
}

/// Cooperative cancel signal for an in-flight [`TestRunner::execute`].
/// Requesting a stop trips the dispatcher's hard-stop: workers drop
/// queued items and exit after their current test, and `execute`
/// unwinds normally — contexts close, traces stop, live-trace entries
/// unregister. Dropping the `execute` future instead would detach the
/// spawned worker tasks: the in-flight tests would keep driving the
/// shared browser behind an "idle" UI and overlap the next run.
#[derive(Clone)]
pub struct RunStop(Arc<tokio::sync::watch::Sender<StopLevel>>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StopLevel {
  Running,
  /// The tests that are running end by themselves, and nothing new starts.
  Finishing,
  /// They are cut short, and what is around them is torn down.
  Interrupted,
  /// The same, because `globalTimeout` ran out.
  TimedOut,
}

impl Default for RunStop {
  fn default() -> Self {
    Self(Arc::new(tokio::sync::watch::channel(StopLevel::Running).0))
  }
}

impl RunStop {
  /// Ask the in-flight run to stop after the tests currently executing.
  pub fn request(&self) {
    self.raise(StopLevel::Finishing);
  }

  /// End the in-flight run now: the tests executing are cut short and reported as
  /// interrupted. Their hooks and fixtures still clean up.
  pub fn interrupt(&self) {
    self.raise(StopLevel::Interrupted);
  }

  fn time_out(&self) {
    self.raise(StopLevel::TimedOut);
  }

  pub(crate) fn raise(&self, level: StopLevel) {
    self.0.send_if_modified(|current| {
      let is_raised = *current < level;
      *current = level.max(*current);
      is_raised
    });
  }

  fn reset(&self) {
    self.0.send_replace(StopLevel::Running);
  }

  /// Whether a stop was asked for: the difference between a run that finished and one that
  /// was cut short.
  #[must_use]
  pub fn is_requested(&self) -> bool {
    *self.0.borrow() != StopLevel::Running
  }

  pub(crate) fn level(&self) -> StopLevel {
    *self.0.borrow()
  }

  /// Resolves once more is asked for than `level`.
  pub(crate) async fn beyond(&self, level: StopLevel) {
    let _ = self.0.subscribe().wait_for(|now| *now > level).await;
  }

  fn is_timed_out(&self) -> bool {
    *self.0.borrow() == StopLevel::TimedOut
  }

  /// Resolves once nothing new is to start.
  pub async fn requested(&self) {
    self.reached(StopLevel::Finishing).await;
  }

  /// Resolves once the tests that are running are to be cut short.
  pub async fn interrupted(&self) {
    self.reached(StopLevel::Interrupted).await;
  }

  async fn reached(&self, wanted: StopLevel) {
    // The sender lives in `self`, so that this can only end by the level.
    let _ = self.0.subscribe().wait_for(|level| *level >= wanted).await;
  }
}

impl TestRunner {
  /// Build a runner with no programmatic suite hooks. For runners that need
  /// `before_all` / `after_all` closures, use [`TestRunner::with_hooks`].
  #[must_use]
  pub fn new(config: TestConfig, overrides: CliOverrides) -> Self {
    Self::with_hooks(config, TestHooks::default(), overrides)
  }

  /// Give every test the host's `fixtures`, beside the ones its frontend
  /// defines.
  #[must_use]
  pub fn with_fixtures(mut self, fixtures: FxHashMap<String, FixtureDef>) -> Self {
    self.fixtures = fixtures;
    self
  }

  /// Give the run values that are there already, by the names that fixtures and tests ask
  /// for them. All of it shares them, and nothing here takes them down.
  #[must_use]
  pub fn with_global_values(mut self, values: FxHashMap<String, crate::fixture::ArcValue>) -> Self {
    self.global_values = Arc::new(values);
    self
  }

  /// A pool for the `Global` fixtures of a run.
  fn new_globals(&self) -> FixturePool {
    let globals = FixturePool::new(self.fixtures.clone(), FixtureScope::Global);
    for (name, value) in &*self.global_values {
      globals.inject_any(name, Arc::clone(value));
    }
    globals
  }

  /// Run the tests on `host`.
  #[must_use]
  pub fn with_host(mut self, host: Arc<dyn TestHost>) -> Self {
    let mut config = (*self.config).clone();
    self.misconfigured = crate::host::settle(&host, &mut config).err();
    self.config = Arc::new(config);
    self.settled = Arc::default();
    self.host = host;
    self
  }

  /// Build a runner with programmatic suite hooks supplied at construction.
  #[must_use]
  pub fn with_hooks(config: TestConfig, hooks: TestHooks, mut overrides: CliOverrides) -> Self {
    if overrides.shard.is_none() {
      overrides.shard.clone_from(&config.shard);
    }
    let reporters = crate::reporter::create_reporters(&config.reporter, &config);
    Self {
      config: Arc::new(config),
      hooks,
      reporters,
      overrides,
      fixtures: FxHashMap::default(),
      global_values: Arc::default(),
      host: Arc::new(NoHost),
      misconfigured: None,
      settled: Arc::default(),
      run_globals: None,
      suppress_run_boundary: false,
      run_output_dir: None,
      run_stop: RunStop::default(),
      project_plans: ProjectPlans::default(),
      worker_ids: Arc::new(std::sync::atomic::AtomicU32::new(0)),
      run_slots: None,
      run_failures: None,
      project_roster: None,
      timings: None,
    }
  }

  /// Give each named project the plan it runs, replacing the shared one.
  ///
  /// A project with no entry here still narrows the plan passed to
  /// [`Self::run`], so a host can mix the two — which is what keeps a
  /// config that declares no per-project discovery on exactly the path
  /// it was on before, building one plan and one bundle.
  pub fn set_project_plans(&self, plans: FxHashMap<String, TestPlan>) {
    self.project_plans.set(plans);
  }

  /// The store [`Self::set_project_plans`] writes to, so a watch cycle's
  /// plan factory can refresh it as the corpus changes on disk.
  #[must_use]
  pub fn project_plans(&self) -> ProjectPlans {
    self.project_plans.clone()
  }

  /// Playwright's `Reporter.preprocess`: hand every reporter the corpus
  /// before the run and apply what they ask for.
  ///
  /// The view is the projects this run will EXECUTE. Playwright also
  /// prepends the unfiltered dependency projects and marks them
  /// read-only so a reporter cannot edit a setup project; here they are
  /// simply not in the tree, which enforces the same rule by absence.
  ///
  /// Returns the edits, so each project can drop what was excluded
  /// under ITS name — the plan is shared across projects, and the same
  /// test excluded in one project still runs in another.
  async fn preprocess_corpus(&mut self, plan: &TestPlan) -> Result<crate::reporter::TestRunEdits, String> {
    let mut edits = crate::reporter::TestRunEdits::default();
    if !self.reporters.reads_preamble() {
      return Ok(edits);
    }
    let runs: Vec<ProjectRun> = if self.config.projects.is_empty() {
      self.project_runs()?
    } else {
      let selected = select_projects(
        &self.config.projects,
        &self.overrides.project_filter,
        self.overrides.include_non_default_projects,
      )?;
      self
        .project_runs()?
        .into_iter()
        .enumerate()
        .filter(|(idx, _)| selected.contains(idx))
        .map(|(_, run)| run)
        .collect()
    };
    let narrowed: Vec<TestPlan> = runs
      .iter()
      .map(|run| {
        let mut narrowed = run.narrow(plan);
        self.apply_run_filters(&mut narrowed, &run.name)?;
        Ok(narrowed)
      })
      .collect::<Result<_, String>>()?;
    let project_plans: Vec<crate::reporter::api::ProjectPlan<'_>> = runs
      .iter()
      .zip(narrowed.iter())
      .map(|(run, plan)| crate::reporter::api::ProjectPlan {
        name: run.name.as_str(),
        config: run.config.as_ref(),
        project: run.project_config(),
        plan,
      })
      .collect();
    let preamble = crate::reporter::api::RunPreamble::build(&self.config, &project_plans, true);
    self.reporters.preprocess(&preamble, &mut edits).await?;
    if edits.skip_sharding {
      // The reporter has taken sharding over itself.
      self.overrides.shard = None;
    }
    Ok(edits)
  }

  /// Handle for cancelling an in-flight `execute` cooperatively (see
  /// [`RunStop`]).
  #[must_use]
  pub fn stop_handle(&self) -> RunStop {
    self.run_stop.clone()
  }

  /// Append an additional reporter after construction (e.g., NAPI `ResultCollector`).
  pub fn add_reporter(&mut self, reporter: Box<dyn crate::reporter::Reporter>) {
    self.reporters.add(reporter);
  }

  /// The resolved configuration this runner runs with.
  #[must_use]
  pub fn config(&self) -> &TestConfig {
    &self.config
  }

  /// The command-line choices this runner was built with.
  #[must_use]
  pub fn overrides(&self) -> &CliOverrides {
    &self.overrides
  }

  /// A runner for one caller-driven run: this runner's fixtures, hooks
  /// and stop signal under a different config and overrides. The config is
  /// one of [`Self::project_runs`], or made from one, since the host is not
  /// asked about it again. Reporters stay with this runner — the caller
  /// owns the run's event bus.
  #[must_use]
  pub fn with_run_options(&self, config: Arc<TestConfig>, overrides: CliOverrides) -> Self {
    let settled = if Arc::ptr_eq(&config, &self.config) {
      Arc::clone(&self.settled)
    } else {
      Arc::default()
    };
    Self {
      config,
      settled,
      misconfigured: self.misconfigured.clone(),
      hooks: self.hooks.clone(),
      reporters: ReporterSet::default(),
      overrides,
      fixtures: self.fixtures.clone(),
      global_values: Arc::clone(&self.global_values),
      host: Arc::clone(&self.host),
      run_globals: self.run_globals.clone(),
      suppress_run_boundary: self.suppress_run_boundary,
      run_output_dir: self.run_output_dir.clone(),
      run_stop: self.run_stop.clone(),
      project_plans: self.project_plans.clone(),
      worker_ids: Arc::clone(&self.worker_ids),
      run_slots: self.run_slots.clone(),
      run_failures: self.run_failures.clone(),
      project_roster: None,
      timings: self.timings.clone(),
    }
  }

  /// The config of each entry of `projects`, merged and settled with the host once.
  fn project_configs(&self) -> Result<&[Arc<TestConfig>], String> {
    if let Some(wrong) = &self.misconfigured {
      return Err(wrong.clone());
    }
    let merge = |project| {
      let mut config = self.config.merge_project(project);
      crate::host::settle(&self.host, &mut config)?;
      Ok(Arc::new(config))
    };
    let configs = self.settled.get_or_init(|| {
      let configs: Vec<_> = self.config.projects.iter().map(merge).collect::<Result<_, String>>()?;
      self.config.host.settled(&configs);
      Ok(configs)
    });
    configs.as_deref().map_err(Clone::clone)
  }

  /// How often each test of a project with `config` runs. The command line does not mean the
  /// projects that others depend on, whose runner has no word from it.
  fn repetitions(&self, config: &TestConfig) -> u32 {
    self.overrides.repeat_each.unwrap_or(config.repeat_each)
  }

  /// The projects this runner covers: its `[[test.projects]]` merged
  /// onto the config, or the config itself when it declares none.
  ///
  /// # Errors
  ///
  /// What the host finds wrong with one of their configs.
  pub fn project_runs(&self) -> Result<Vec<ProjectRun>, String> {
    let configs = self.project_configs()?;
    if self.config.projects.is_empty() {
      return Ok(vec![ProjectRun {
        name: self.config.name.clone().unwrap_or_default(),
        config: Arc::clone(&self.config),
        project: None,
        repeat_each: self.repetitions(&self.config),
        plan: None,
      }]);
    }
    let runs = self.config.projects.iter().zip(configs);
    Ok(
      runs
        .map(|(project, config)| ProjectRun {
          name: project.name.clone(),
          config: Arc::clone(config),
          project: Some(project.clone()),
          repeat_each: self.repetitions(config),
          plan: self.project_plans.get(&project.name),
        })
        .collect(),
    )
  }

  /// Cancel the run in flight (the UI's Stop). Workers drop what is
  /// queued and finish what they started, so `execute` still unwinds
  /// cleanly.
  pub fn request_stop(&self) {
    self.run_stop.request();
  }

  /// Clear a previous cancellation before starting a new run.
  pub fn reset_stop(&self) {
    self.run_stop.reset();
  }

  /// Build the event bus for one run, wiring the configured reporters
  /// plus any this run adds (`runTests({ reporters })`).
  ///
  /// The configured reporters are taken for the duration and handed back
  /// by [`Self::finish_run_bus`] — the same take/restore the watch loop
  /// does, so reporter state survives across runs. `extra` belongs to
  /// the one run: it is finalized and dropped with it.
  ///
  /// A caller that watches the stream itself subscribes per project
  /// instead (see [`ProjectStream`]), so this takes no subscriber.
  pub fn start_run_bus(&mut self, extra: ReporterSet) -> RunBus {
    let mut builder = EventBusBuilder::new();
    let reporters = (!self.reporters.is_empty()).then(|| {
      let subscription = builder.subscribe_reporters(&self.reporters);
      let reporters = std::mem::take(&mut self.reporters);
      tokio::spawn(ReporterDriver::new(reporters, subscription).run())
    });
    let extra_reporters = (!extra.is_empty()).then(|| {
      let subscription = builder.subscribe_reporters(&extra);
      tokio::spawn(ReporterDriver::new(extra, subscription).run())
    });
    RunBus {
      bus: builder.build(),
      reporters,
      extra_reporters,
    }
  }

  /// Close a run's bus, wait for its reporters to drain, and take the
  /// configured ones back.
  pub async fn finish_run_bus(&mut self, run: RunBus) {
    run.bus.close();
    if let Some(reporters) = run.reporters
      && let Ok(reporters) = reporters.await
    {
      self.reporters = reporters;
    }
    if let Some(extra) = run.extra_reporters {
      let _ = extra.await;
    }
  }

  /// Run the full test plan. Returns exit code (0 = all passed).
  ///
  /// When `config.projects` is non-empty, topologically sorts projects by
  /// dependencies and runs each with a merged config. Otherwise runs the
  /// plan directly (single-project path).
  ///
  /// Convenience wrapper: creates an `EventBus`, subscribes a `ReporterDriver`,
  /// and delegates to `execute()`. For real-time external observation (TUI, WebSocket),
  /// use `execute()` directly with a custom bus.
  pub async fn run(&mut self, plan: TestPlan) -> i32 {
    let is_usable = self
      .project_configs()
      .map(|_| ())
      .and_then(|()| self.validate_selection(&plan));
    if let Err(message) = is_usable {
      eprintln!("Error: {message}");
      return exit::USAGE;
    }
    if self.overrides.list_only {
      return self.print_list(&plan);
    }
    // Playwright's `config.expect.timeout`: make the configured default
    // visible to every bare `expect()` in this process. A project with
    // its own `expect` block narrows it again per test, in the worker.
    ferrijs_expect::set_default_expect_timeout(std::time::Duration::from_millis(
      self.config.resolved_expect(None).timeout_ms(),
    ));
    // A fresh run numbers its workers from zero again (watch and UI
    // sessions run many).
    self.worker_ids.store(0, std::sync::atomic::Ordering::SeqCst);
    let global_timeout = self.config.global_timeout;
    let stop = self.run_stop.clone();
    let inner = async move {
      // ── Multi-project path ──
      if !self.config.projects.is_empty() {
        return Box::pin(self.run_projects(plan)).await;
      }

      // ── Single-project path ──
      let mut plan = plan;
      plan.expand_repetitions(self.repetitions(&self.config));
      match self.preprocess_corpus(&plan).await {
        Ok(edits) => {
          let project = self.config.name.clone().unwrap_or_default();
          apply_run_edits(&mut plan, &project, &edits);
        },
        Err(message) => {
          eprintln!("Error: reporter preprocess failed: {message}");
          return exit::FAILED;
        },
      }

      let mut builder = EventBusBuilder::new();
      let driver_handle = if self.reporters.is_empty() {
        None
      } else {
        let reporter_sub = builder.subscribe_reporters(&self.reporters);
        let reporters = std::mem::take(&mut self.reporters);
        let driver = ReporterDriver::new(reporters, reporter_sub);
        Some(tokio::spawn(driver.run()))
      };
      let bus = builder.build();

      let exit_code = self.execute(plan, bus.clone()).await;

      // Explicitly close senders so the driver's recv() returns None.
      // Cannot rely on Drop — tokio::spawn defers task deallocation,
      // keeping Arc<EventBusInner> alive after JoinHandle::await returns.
      bus.close();

      if let Some(driver_handle) = driver_handle
        && let Ok(reporters) = driver_handle.await
      {
        self.reporters = reporters;
      }

      apply_status_override(&self.reporters, exit_code)
    };

    if global_timeout == 0 {
      return inner.await;
    }
    // The tests are cut short and the run goes on to its end: to drop it would leave its
    // workers at what they do, and nothing would be reported.
    let mut inner = std::pin::pin!(inner);
    let limit = std::time::Duration::from_millis(global_timeout);
    if let Ok(code) = tokio::time::timeout(limit, inner.as_mut()).await {
      return code;
    }
    tracing::error!(target: "ferrijs_test_runner::runner", global_timeout_ms = global_timeout, "global timeout exceeded");
    eprintln!("Error: global timeout of {global_timeout}ms exceeded");
    stop.time_out();
    exit::worst(inner.await, exit::FAILED)
  }

  /// [`Self::run`] for a one-shot command. The first SIGINT or SIGTERM
  /// stops the run after the tests in flight, which then reports as
  /// interrupted and exits [`exit::INTERRUPTED`]; a second cuts those tests short, and a
  /// third exits at once.
  ///
  /// Not part of `run` itself: once a signal handler is installed the
  /// default disposition never comes back, and a watch loop between runs
  /// must still die on Ctrl+C.
  pub async fn run_with_signals(&mut self, plan: TestPlan) -> i32 {
    let stop = self.run_stop.clone();
    let listener = tokio::spawn(async move {
      wait_for_termination().await;
      eprintln!("\nInterrupted: finishing the tests in flight (interrupt again to stop now)");
      stop.request();
      wait_for_termination().await;
      eprintln!("\nInterrupted again: cleaning up (interrupt once more to leave at once)");
      stop.interrupt();
      wait_for_termination().await;
      crate::reporter::base::flush_stdout();
      std::process::exit(exit::INTERRUPTED);
    });
    let code = Box::pin(self.run(plan)).await;
    listener.abort();
    code
  }

  /// Run multiple projects in dependency order, reporting to the
  /// configured reporters.
  async fn run_projects(&mut self, plan: TestPlan) -> i32 {
    let edits = match self.preprocess_corpus(&plan).await {
      Ok(edits) => edits,
      Err(message) => {
        eprintln!("Error: reporter preprocess failed: {message}");
        return 1;
      },
    };

    let mut builder = EventBusBuilder::new();
    let driver_handle = if self.reporters.is_empty() {
      None
    } else {
      let sub = builder.subscribe_reporters(&self.reporters);
      let reporters = std::mem::take(&mut self.reporters);
      Some(tokio::spawn(ReporterDriver::new(reporters, sub).run()))
    };
    let bus = builder.build();

    let narrow = move |name: &str, plan: &mut TestPlan| apply_run_edits(plan, name, &edits);
    let summary = Box::pin(self.execute_projects_with_summary(
      plan,
      bus.clone(),
      ProjectHooks {
        narrow: Some(&narrow),
        ..ProjectHooks::default()
      },
    ))
    .await;

    bus.close();
    if let Some(driver_handle) = driver_handle
      && let Ok(reporters) = driver_handle.await
    {
      self.reporters = reporters;
    }
    apply_status_override(&self.reporters, summary.exit_code)
  }

  /// Execute `plan` once per project, in dependency order, onto `bus`.
  ///
  /// Each project creates a merged config and runs the full execute pipeline
  /// with its own browser instance. Results are aggregated — if any project
  /// fails, the overall exit code is non-zero.
  ///
  /// Follows Playwright's project semantics:
  /// - Projects are topologically sorted by `dependencies`
  /// - A project only runs after all its dependencies have passed
  /// - `teardown` projects run after the project and all its dependents complete
  /// - If a dependency fails, dependent projects are skipped
  ///
  /// A config that declares no projects is itself the one project.
  pub async fn execute_projects_with_summary(
    &self,
    plan: TestPlan,
    bus: EventBus,
    hooks: ProjectHooks<'_>,
  ) -> ExecuteSummary {
    self.worker_ids.store(0, std::sync::atomic::Ordering::SeqCst);
    if let Some(wrong) = &self.misconfigured {
      return Self::unusable(wrong);
    }
    if self.config.projects.is_empty() {
      return self.execute_single_project(plan, bus, &hooks).await;
    }
    let projects = self.config.projects.clone();

    let (scheduled, cli_teardown_idx) = match self.scheduled_projects() {
      Ok(scheduled) => scheduled,
      Err(e) => {
        tracing::error!(target: "ferrijs_test_runner::runner", "{e}");
        eprintln!("Error: {e}");
        return ExecuteSummary {
          exit_code: exit::USAGE,
          ..Default::default()
        };
      },
    };
    let prereqs = project_prerequisites(&projects, &scheduled, cli_teardown_idx);

    let (planning, mut plans) = match self.plan_projects(&plan, &projects, &scheduled, &hooks) {
      Ok(planned) => planned,
      Err(message) => {
        eprintln!("Error: {message}");
        return ExecuteSummary {
          exit_code: exit::USAGE,
          ..Default::default()
        };
      },
    };
    let scratch = crate::scratch::enter_all(&self.config, planning.merged.values());
    let total_tests = planning.total_tests;
    if total_tests == 0 && planning.matched_before_shard == 0 {
      return self.no_tests_found(&bus);
    }

    // ── Single aggregate run boundary ──
    let reporting_enabled = bus.has_subscribers();

    // `workers` is the global concurrency budget; never launch more workers
    // than tests across all projects in flight.
    let num_workers = self
      .config
      .worker_count()
      .min(u32::try_from(total_tests).unwrap_or(u32::MAX))
      .max(1);
    if reporting_enabled {
      let project_plans: Vec<crate::reporter::api::ProjectPlan<'_>> = scheduled
        .iter()
        .filter_map(|idx| {
          Some(crate::reporter::api::ProjectPlan {
            name: projects[*idx].name.as_str(),
            config: planning.merged.get(idx)?.as_ref(),
            project: Some(&projects[*idx]),
            plan: plans.get(idx)?,
          })
        })
        .collect();
      self.emit_run_started(&bus, &project_plans, total_tests, num_workers);
    }
    let run_start = Instant::now();

    let with_tests = scheduled
      .iter()
      .filter(|idx| plans.get(idx).is_some_and(|plan| plan.total_tests > 0));
    let configs = with_tests.filter_map(|idx| planning.merged.get(idx).cloned()).collect();
    let globals = self.new_globals();
    let scope = match self.set_up_run(&globals, configs, &bus).await {
      Ok(scope) => scope,
      Err(failed) => return Self::report_failed_setup(failed, &bus, reporting_enabled, total_tests, run_start),
    };

    let mut agg = Box::pin(self.schedule_projects(
      ProjectRunContext {
        projects: &projects,
        planning: &planning,
        num_workers,
        hooks: &hooks,
        bus: &bus,
        globals: &globals,
      },
      &mut plans,
      ProjectSchedule::new(prereqs, scheduled),
    ))
    .await;
    if self.tear_down_run(scope, &globals, &bus).await {
      agg.exit_code = exit::worst(agg.exit_code, exit::INFRASTRUCTURE);
    }

    // ── Single aggregate RunFinished ──
    if reporting_enabled {
      let has_failed = agg.exit_code != exit::PASSED && agg.exit_code != exit::INTERRUPTED;
      let status = self.run_status(has_failed);
      Self::emit_run_finished(&bus, &agg, total_tests, run_start.elapsed(), status);
    }

    // Every project is finished with its scratch directory now.
    drop(scratch);

    if self.run_stop.is_timed_out() {
      agg.exit_code = exit::worst(agg.exit_code, exit::FAILED);
    } else if self.run_stop.is_requested() {
      agg.exit_code = exit::worst(agg.exit_code, exit::INTERRUPTED);
    }
    agg.total = total_tests;
    agg
  }

  /// The ready-set scheduler: spawn every dependency-ready project up to
  /// the parallelism cap, drive completions through a `JoinSet`, and
  /// re-evaluate readiness on each completion. Dependency ordering,
  /// teardown ordering and dependency-failure skipping all follow from
  /// the prerequisites in `schedule`.
  async fn schedule_projects(
    &self,
    cx: ProjectRunContext<'_>,
    plans: &mut FxHashMap<usize, TestPlan>,
    mut schedule: ProjectSchedule,
  ) -> ExecuteSummary {
    // `max_parallel_projects == 0` means unbounded (cap at the number of
    // scheduled projects).
    let cap = if self.config.max_parallel_projects == 0 {
      schedule.remaining.len().max(1)
    } else {
      self.config.max_parallel_projects as usize
    };
    let mut join_set: tokio::task::JoinSet<(usize, Option<ExecuteSummary>)> = tokio::task::JoinSet::new();
    let mut in_flight = 0usize;
    // Every project running draws its workers from these, the one with
    // the longest critical path first: its own expected work, and the
    // work of the projects that wait for it to finish.
    let worker_slots = crate::dispatcher::RunSlots::new(cx.num_workers);
    let failures = crate::dispatcher::FailureLimit::new(self.config.max_failures as usize);
    let timings = Arc::new(crate::timings::Timings::load(&crate::identity::root(&self.config)));
    let mut planned: FxHashMap<usize, Vec<u64>> = plans
      .iter()
      .map(|(&idx, plan)| {
        let name = cx.projects[idx].name.as_str();
        let tests = plan.suites.iter().flat_map(|suite| &suite.tests);
        (idx, tests.map(|test| timings.expected([test], name)).collect())
      })
      .collect();
    let after = work_waiting_on(cx.projects, &schedule.remaining, |idx| {
      planned.get(&idx).map_or(0, |work| {
        work.iter().sum::<u64>() / u64::from(self.project_cap(&cx, idx))
      })
    });
    let mut rosters: FxHashMap<usize, Arc<crate::dispatcher::WorkerRoster>> = FxHashMap::default();

    loop {
      // Launch every ready project up to the parallelism cap. Skips (no tests
      // or dependency failed) resolve immediately and may unblock others, so
      // keep scanning until no further progress is possible this round.
      // A stop (a signal, the UI's Stop, `maxFailures`) lets running projects finish their
      // current tests and starts nothing new.
      while in_flight < cap && !self.run_stop.is_requested() && !failures.is_reached() {
        let Some(idx) = schedule.next_ready() else { break };
        let name = cx.projects[idx].name.as_str();

        // Skip a normal project whose passing-required prerequisites did not
        // pass (dependency failure). Teardowns are never skipped this way.
        if schedule.is_blocked(idx) {
          tracing::warn!(target: "ferrijs_test_runner::runner", project = name, "skipping — dependency failed");
          schedule.terminal.insert(idx);
          schedule.exit_code = exit::worst(schedule.exit_code, exit::FAILED);
          continue;
        }

        let Some(project_plan) = plans.remove(&idx).filter(|plan| plan.total_tests > 0) else {
          tracing::debug!(target: "ferrijs_test_runner::runner", project = name, "no tests matched, skipping");
          schedule.terminal.insert(idx);
          schedule.passed.insert(idx);
          continue;
        };

        tracing::info!(
          target: "ferrijs_test_runner::runner",
          project = name,
          tests = project_plan.total_tests,
          "running project",
        );

        let mut sub_runner = self.project_runner(&cx, idx, project_plan.total_tests);
        let roster = crate::dispatcher::WorkerRoster::planned(
          self.project_cap(&cx, idx).min(sub_runner.config.worker_count()) as usize,
          cx.num_workers as usize,
          after.get(&idx).copied().unwrap_or_default(),
          planned.remove(&idx).unwrap_or_default(),
        );
        worker_slots.starting(&roster);
        rosters.insert(idx, Arc::clone(&roster));
        sub_runner.run_slots = Some(Arc::clone(&worker_slots));
        sub_runner.run_failures = Some(Arc::clone(&failures));
        sub_runner.project_roster = Some(roster);
        sub_runner.timings = Some(Arc::clone(&timings));
        let (project_bus, drains) = match cx.hooks.stream {
          Some(stream) => {
            let stream = stream(name);
            (stream.bus, stream.drains)
          },
          None => (cx.bus.clone(), Vec::new()),
        };
        let owns_bus = cx.hooks.stream.is_some();
        join_set.spawn(async move {
          let summary = sub_runner.execute_with_summary(project_plan, project_bus.clone()).await;
          // A bus of this project's own is this project's to close: its
          // drains must finish before the caller calls the run over.
          if owns_bus {
            project_bus.close();
            for drain in drains {
              let _ = drain.await;
            }
          }
          (idx, Some(summary))
        });
        in_flight += 1;
      }

      // Nothing running and nothing launchable — done (or a cycle the topo
      // sort already rejected, so `remaining` is unreachable prereqs).
      if in_flight == 0 {
        break;
      }

      // Await the next completion, then loop to launch newly-ready projects.
      if let Some(joined) = join_set.join_next().await {
        in_flight -= 1;
        schedule.finished(joined, &rosters, &worker_slots);
      }
    }

    if let Err(error) = timings.save() {
      tracing::warn!(target: "ferrijs_test_runner::runner", "could not keep test durations: {error}");
    }
    let mut agg = schedule.agg;
    agg.exit_code = schedule.exit_code;
    agg
  }

  /// How many of the run's worker slots project `idx` may hold at once.
  fn project_cap(&self, cx: &ProjectRunContext<'_>, idx: usize) -> u32 {
    cx.planning
      .merged
      .get(&idx)
      .map_or_else(|| self.config.worker_count(), |config| config.worker_count())
      .clamp(1, cx.num_workers)
  }

  /// The runner one project runs on: its merged config, its overrides,
  /// and no run boundary of its own.
  fn project_runner(&self, cx: &ProjectRunContext<'_>, idx: usize, total_tests: usize) -> Self {
    let mut project_config = cx
      .planning
      .merged
      .get(&idx)
      .map_or_else(|| (*self.config).clone(), |c| (**c).clone());
    // A project's `workers` caps how many of the run's slots it holds
    // at once, as in Playwright; which ones it gets is decided test by
    // test, not up front.
    project_config.workers = Some(
      project_config
        .worker_count()
        .max(1)
        .min(cx.num_workers)
        .min(u32::try_from(total_tests).unwrap_or(u32::MAX)),
    );
    let overrides = if cx.planning.exempt.contains(&idx) {
      cx.planning.exempt_overrides.clone()
    } else {
      self.overrides.clone()
    };
    let mut sub_runner = self.with_run_options(Arc::new(project_config), overrides);
    sub_runner.suppress_run_boundary = true;
    sub_runner.run_output_dir = Some(self.config.output_dir.clone());
    sub_runner.run_globals = Some(cx.globals.clone());
    sub_runner
  }

  /// Each scheduled project's merged config and filtered plan, built up
  /// front so the run can report an accurate aggregate total and reuse
  /// them when it spawns the projects. The output directories of projects
  /// that never preserve output are cleared on the way.
  ///
  /// # Errors
  ///
  /// Returns the message of a run filter that does not apply.
  fn plan_projects(
    &self,
    plan: &TestPlan,
    projects: &[ProjectConfig],
    scheduled: &[usize],
    hooks: &ProjectHooks<'_>,
  ) -> Result<(ProjectPlanning, FxHashMap<usize, TestPlan>), String> {
    // Build each project's merged config + filtered plan up front so we can
    // both report an accurate aggregate total and reuse them when spawning.
    let mut merged: FxHashMap<usize, Arc<TestConfig>> = FxHashMap::default();
    let mut plans: FxHashMap<usize, TestPlan> = FxHashMap::default();
    let mut total_tests = 0usize;
    let mut matched_before_shard = 0usize;
    // A project others depend on runs whole, and only when one of them
    // has tests (see `dependents_of`); dependents are planned first.
    let dependents = dependents_of(projects, scheduled);
    let exempt_overrides = without_selection(&self.overrides);
    let exempt_runner = self.with_run_options(Arc::clone(&self.config), exempt_overrides.clone());
    let mut exempt: rustc_hash::FxHashSet<usize> = rustc_hash::FxHashSet::default();
    let configs = self.project_configs()?;
    for &idx in scheduled.iter().rev() {
      let mc = &configs[idx];
      let mut p = self
        .project_plans
        .get(&projects[idx].name)
        .map_or_else(|| plan.clone(), |own| (*own).clone());
      filter_plan_for_project(&mut p, mc, &projects[idx]);
      let needed_by = dependents.get(&idx).map_or(&[][..], Vec::as_slice);
      let filters = if needed_by.is_empty() {
        self
      } else {
        exempt.insert(idx);
        &exempt_runner
      };
      p.fully_parallel = mc.fully_parallel;
      let before_shard = filters.apply_run_filters(&mut p, &projects[idx].name)?;
      if !needed_by.is_empty()
        && needed_by
          .iter()
          .all(|other| plans.get(other).is_none_or(|plan| plan.total_tests == 0))
      {
        p.suites.clear();
        p.total_tests = 0;
      } else {
        matched_before_shard += before_shard;
      }
      p.expand_repetitions(filters.repetitions(mc));
      if let Some(narrow) = hooks.narrow {
        narrow(&projects[idx].name, &mut p);
      }
      total_tests += p.total_tests;
      let repeat_each = filters.repetitions(mc);
      let config = if repeat_each == mc.repeat_each {
        Arc::clone(mc)
      } else {
        Arc::new(TestConfig {
          repeat_each,
          ..(**mc).clone()
        })
      };
      merged.insert(idx, config);
      plans.insert(idx, p);
    }

    Ok((
      ProjectPlanning {
        merged,
        total_tests,
        matched_before_shard,
        exempt,
        exempt_overrides,
      },
      plans,
    ))
  }

  /// The projects a multi-project run schedules, in dependency order: the
  /// selected ones, their dependencies (unless `--no-deps`) and teardowns
  /// — Playwright's `buildProjectsClosure` — plus the `--teardown`
  /// project, whose index is returned beside them.
  fn scheduled_projects(&self) -> Result<(Vec<usize>, Option<usize>), String> {
    let projects = &self.config.projects;
    let sorted = topo_sort_projects(projects).map_err(|e| format!("project dependency error: {e}"))?;
    let mut allowed_indices: rustc_hash::FxHashSet<usize> = select_projects(
      projects,
      &self.overrides.project_filter,
      self.overrides.include_non_default_projects,
    )?
    .into_iter()
    .collect();
    if !self.overrides.no_deps {
      let mut frontier: Vec<usize> = allowed_indices.iter().copied().collect();
      while let Some(idx) = frontier.pop() {
        let deps = projects[idx].dependencies.iter().chain(projects[idx].teardown.iter());
        for dep_name in deps {
          if let Some(dep_idx) = projects.iter().position(|p| &p.name == dep_name)
            && allowed_indices.insert(dep_idx)
          {
            frontier.push(dep_idx);
          }
        }
      }
    }
    let sorted: Vec<usize> = sorted.into_iter().filter(|idx| allowed_indices.contains(idx)).collect();

    // `--teardown NAME` overrides any project-declared teardown by
    // forcing it onto the run regardless of explicit project filter.
    let cli_teardown_idx: Option<usize> = self
      .overrides
      .teardown
      .as_deref()
      .and_then(|name| projects.iter().position(|p| p.name == name));

    tracing::info!(
      target: "ferrijs_test_runner::runner",
      projects = sorted.len(),
      order = ?sorted.iter().map(|i| &projects[*i].name).collect::<Vec<_>>(),
      "running projects in dependency order",
    );

    // Append CLI-supplied teardown so the scheduler tracks it like any other
    // project. It runs after every other selected project reaches a terminal
    // state, regardless of pass/fail — modelled below as a teardown with all
    // remaining projects as prerequisites.
    let mut scheduled: Vec<usize> = sorted;
    if let Some(td_idx) = cli_teardown_idx
      && !scheduled.contains(&td_idx)
    {
      scheduled.push(td_idx);
    }
    Ok((scheduled, cli_teardown_idx))
  }

  /// Every project a run covers, in the order it schedules them. A config
  /// without projects is itself the one project.
  fn scheduled_runs(&self) -> Result<Vec<ProjectRun>, String> {
    let runs = self.project_runs()?;
    if self.config.projects.is_empty() {
      return Ok(runs);
    }
    let (scheduled, _) = self.scheduled_projects()?;
    Ok(scheduled.into_iter().filter_map(|idx| runs.get(idx).cloned()).collect())
  }

  /// Refuse a `--project` where the config has none, unless it is the name of the config
  /// itself. To run everything would look as if that project had passed.
  fn check_project_names(&self) -> Result<(), String> {
    let names = &self.overrides.project_filter;
    if names.is_empty() || !self.config.projects.is_empty() {
      return Ok(());
    }
    let own = ProjectConfig {
      name: self.config.name.clone().unwrap_or_default(),
      ..ProjectConfig::default()
    };
    if own.name.is_empty() {
      let names: Vec<String> = names.iter().map(|name| format!("\"{name}\"")).collect();
      return Err(format!(
        "Project(s) {} not found. The config has no projects.",
        names.join(", ")
      ));
    }
    select_projects(&[own], names, true).map(|_| ())
  }

  /// Fail fast on a selection that cannot be what the caller meant: a
  /// `--test-id` naming no test of this corpus (an orchestrator's listing
  /// and this checkout disagree), or a `--shard-assignment` splitting a
  /// serial group.
  ///
  /// # Errors
  /// The message naming what is wrong with the selection.
  pub fn validate_selection(&self, plan: &TestPlan) -> Result<(), String> {
    self.check_project_names()?;
    if self.overrides.test_ids.is_empty() && self.overrides.shard_assignment.is_none() {
      return Ok(());
    }
    let runs = self.scheduled_runs()?;
    if !self.overrides.test_ids.is_empty() {
      let mut known: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
      for run in &runs {
        let narrowed = run.narrow(plan);
        for suite in &narrowed.suites {
          known.extend(suite.tests.iter().map(|test| test.id.stable_id(&run.name)));
        }
      }
      let unknown: Vec<&str> = self
        .overrides
        .test_ids
        .iter()
        .filter(|id| !known.contains(id.as_str()))
        .map(String::as_str)
        .collect();
      if !unknown.is_empty() {
        return Err(format!(
          "{} test id(s) match no test in this suite: {}",
          unknown.len(),
          unknown.join(", ")
        ));
      }
    }
    self.list(plan).map(|_| ())
  }

  /// The tests this run would execute, project by project, after every
  /// filter the command line and config apply — without starting a web
  /// server, launching a browser or calling a reporter.
  ///
  /// # Errors
  /// When the project selection or the shard assignment is invalid.
  pub fn list(&self, plan: &TestPlan) -> Result<Vec<crate::listing::ListedTest>, String> {
    self.check_project_names()?;
    let runs = self.scheduled_runs()?;
    // As the run plans them: a project others depend on runs whole, and
    // only when one of them has tests (see `dependents_of`).
    let indices: Vec<usize> = runs
      .iter()
      .map(|run| {
        self
          .config
          .projects
          .iter()
          .position(|p| p.name == run.name)
          .unwrap_or(usize::MAX)
      })
      .collect();
    let dependents = dependents_of(&self.config.projects, &indices);
    let mut plans: FxHashMap<usize, TestPlan> = FxHashMap::default();
    for (run, &idx) in runs.iter().zip(&indices).rev() {
      let needed_by = dependents.get(&idx).map_or(&[][..], Vec::as_slice);
      let mut run = run.clone();
      if !needed_by.is_empty() {
        run.repeat_each = run.config.repeat_each;
      }
      let mut narrowed = run.narrow(plan);
      let overrides = if needed_by.is_empty() {
        self.overrides.clone()
      } else {
        without_selection(&self.overrides)
      };
      let runner = self.with_run_options(Arc::clone(&run.config), overrides);
      runner.select_tests(&mut narrowed, &run.name)?;
      if !needed_by.is_empty()
        && needed_by
          .iter()
          .all(|other| plans.get(other).is_none_or(|p| p.total_tests == 0))
      {
        narrowed.suites.clear();
        narrowed.total_tests = 0;
      }
      plans.insert(idx, narrowed);
    }
    let mut listed = Vec::new();
    for (run, idx) in runs.iter().zip(&indices) {
      if let Some(narrowed) = plans.get(idx) {
        listed.extend(crate::listing::list_plan(narrowed, &run.name, &run.config));
      }
    }
    Ok(listed)
  }

  /// `--list`: print what would run, as text or (`--format json`) as the
  /// listing document, and exit without running it.
  fn print_list(&self, plan: &TestPlan) -> i32 {
    match self.list(plan) {
      Ok(listed) => match crate::listing::print(&listed, &[], self.overrides.list_json) {
        Ok(()) => exit::PASSED,
        Err(e) => {
          eprintln!("Error: could not write the listing: {e}");
          exit::INFRASTRUCTURE
        },
      },
      Err(message) => {
        eprintln!("Error: {message}");
        exit::USAGE
      },
    }
  }

  /// The one-project case of [`Self::execute_projects_with_summary`]:
  /// the config is itself the project, so there is nothing to merge or
  /// schedule — only the caller's hooks to honour.
  async fn execute_single_project(&self, plan: TestPlan, bus: EventBus, hooks: &ProjectHooks<'_>) -> ExecuteSummary {
    let name = self.config.name.clone().unwrap_or_default();
    let mut plan = plan;
    if let Some(narrow) = hooks.narrow {
      narrow(&name, &mut plan);
    }
    let (project_bus, drains) = match hooks.stream {
      Some(stream) => {
        let stream = stream(&name);
        (stream.bus, stream.drains)
      },
      None => (bus, Vec::new()),
    };
    let summary = self.execute_with_summary(plan, project_bus.clone()).await;
    if hooks.stream.is_some() {
      project_bus.close();
      for drain in drains {
        let _ = drain.await;
      }
    }
    summary
  }

  /// Core execution engine. Emits events on the provided `EventBus`.
  ///
  /// Takes `&self` — no reporter ownership, no mutable state. The caller
  /// controls who subscribes to the bus (reporters, TUI, external consumers).
  ///
  /// The bus is consumed by value and dropped when execution completes,
  /// closing all subscriber channels and signaling consumers to finalize.
  pub async fn execute(&self, plan: TestPlan, event_bus: EventBus) -> i32 {
    self.execute_with_summary(plan, event_bus).await.exit_code
  }

  /// Narrow `plan` by what the command line and the config asked for
  /// (test ids, locations, shard, grep, tag), with ids computed under
  /// `project`. Applied by every `execute`, and by the multi-project
  /// orchestrator when it counts the run — a total that ignored `--grep`
  /// reported more tests than ever ran.
  ///
  /// Answers how many tests there are for all shards together.
  fn apply_run_filters(&self, plan: &mut TestPlan, project: &str) -> Result<usize, String> {
    self.apply_filters_but_shard(plan, project);
    self.apply_shard(plan, project)
  }

  fn apply_filters_but_shard(&self, plan: &mut TestPlan, project: &str) {
    crate::discovery::tag_all(plan, &self.config.tag);
    if !self.overrides.test_ids.is_empty() {
      crate::discovery::filter_by_test_ids(plan, project, &self.overrides.test_ids);
    }
    // The positional files, as Playwright filters a project's files by
    // them. A file:line argument narrows its file to those lines below.
    if !self.overrides.test_files.is_empty() {
      let cwd = std::env::current_dir().unwrap_or_default();
      let files = crate::discovery::FileFilter::new(&self.overrides.test_files, &cwd);
      crate::discovery::filter_by_named_files(plan, &files, &self.overrides.locations);
    }
    if let Some(affected) = &self.overrides.affected_files {
      crate::discovery::filter_by_file(plan, |file| affected.contains(file));
    }
    if !self.overrides.locations.is_empty() {
      crate::discovery::filter_by_locations(plan, &self.overrides.locations);
    }
    // Apply grep: CLI overrides take precedence, then config-level grep.
    let grep = self.overrides.grep.as_ref().or(self.config.config_grep.as_ref());
    let grep_inv = self
      .overrides
      .grep_invert
      .as_ref()
      .or(self.config.config_grep_invert.as_ref());
    if let Some(grep) = grep {
      crate::discovery::filter_by_grep(plan, grep, false);
    }
    if let Some(grep_inv) = grep_inv {
      crate::discovery::filter_by_grep(plan, grep_inv, true);
    }
    if let Some(tag) = &self.overrides.tag {
      crate::discovery::filter_by_tag(plan, tag);
    }
    if self.config.ignored == crate::config::IgnoredTests::Only {
      crate::discovery::filter_by_ignored(plan, &self.config);
    }
  }

  /// Leave the tests of this shard, and answer how many there were.
  fn apply_shard(&self, plan: &mut TestPlan, project: &str) -> Result<usize, String> {
    let matched = plan.total_tests;
    if let Some(shard_arg) = &self.overrides.shard {
      shard::filter_by_shard(
        plan,
        &crate::model::ShardInfo {
          current: shard_arg.current,
          total: shard_arg.total,
        },
        project,
        self.overrides.shard_assignment.as_ref(),
      )?;
    }
    Ok(matched)
  }

  /// A run that has nothing to run on any shard, which fails unless the config says
  /// otherwise.
  fn no_tests_found(&self, event_bus: &EventBus) -> ExecuteSummary {
    let may_be_empty = self.overrides.pass_with_no_tests || self.overrides.affected_files.is_some();
    if self.config.pass_with_no_tests || may_be_empty {
      return ExecuteSummary::default();
    }
    if event_bus.has_subscribers() {
      event_bus.emit(ReporterEvent::RunError {
        error: Box::new(crate::model::TestFailure::msg("No tests found")),
        worker_info: None,
      });
    } else {
      eprintln!("Error: No tests found");
    }
    ExecuteSummary {
      exit_code: exit::FAILED,
      ..Default::default()
    }
  }

  fn unusable(why: &str) -> ExecuteSummary {
    eprintln!("Error: {why}");
    ExecuteSummary {
      exit_code: exit::USAGE,
      ..Default::default()
    }
  }

  /// Everything that decides which tests of `plan` run, in the order
  /// `execute` applies it: the run filters, `.only`, `--last-failed`, then
  /// `--shard` and `repeatEach`. `--list` goes through exactly this, so
  /// what it prints is what a run with the same flags executes. Answers how
  /// many tests there are for all shards together.
  fn select_tests(&self, plan: &mut TestPlan, project: &str) -> Result<usize, String> {
    plan.fully_parallel = self.config.fully_parallel;
    self.apply_filters_but_shard(plan, project);
    crate::discovery::filter_by_only(plan);
    if self.overrides.last_failed {
      let recorded_in = self.run_output_dir.as_ref().unwrap_or(&self.config.output_dir);
      let rerun_path = recorded_in.join("@rerun.txt");
      crate::discovery::filter_by_rerun(plan, &rerun_path);
    }
    let matched = self.apply_shard(plan, project)?;
    plan.expand_repetitions(self.repetitions(&self.config));
    Ok(matched)
  }

  /// Core execution engine, returning the full per-run tally. `execute()` is
  /// the thin `i32` wrapper; the multi-project orchestrator uses the summary
  /// to aggregate counts across concurrently-run projects.
  #[tracing::instrument(skip_all, fields(workers = self.config.worker_count(), tests = plan.total_tests))]
  pub async fn execute_with_summary(&self, mut plan: TestPlan, event_bus: EventBus) -> ExecuteSummary {
    let project = self.config.name.clone().unwrap_or_default();
    if let Some(wrong) = &self.misconfigured {
      return Self::unusable(wrong);
    }
    let matched_before_shard = match self.prepare_plan(&mut plan, &project) {
      Ok(matched) => matched,
      Err(summary) => return summary,
    };
    // Only the outermost runner: projects run concurrently and share one
    // output directory, which their orchestrator holds for all of them.
    let scratch = (!self.suppress_run_boundary).then(|| crate::scratch::enter_all(&self.config, [&self.config]));

    let total_tests = plan.total_tests;
    tracing::debug!(
      target: "ferrijs_test_runner::runner",
      total_tests,
      suites = plan.suites.len(),
      "test plan after filtering",
    );
    if total_tests == 0 {
      if matched_before_shard == 0 && !self.suppress_run_boundary {
        return self.no_tests_found(&event_bus);
      }
      tracing::info!(target: "ferrijs_test_runner::runner", "no tests found");
      return ExecuteSummary::default();
    }

    // Never launch more workers than tests — extra workers launch browsers for nothing.
    let num_workers = self
      .config
      .worker_count()
      .min(u32::try_from(total_tests).unwrap_or(u32::MAX))
      .max(1);

    // Custom `#[fixture]` definitions, collected once and seeded into every
    // worker's fixture pool so tests can resolve them via `ctx.get`.
    if let Err(summary) = self.check_fixtures(&event_bus, total_tests) {
      return summary;
    }

    let reporting_enabled = event_bus.has_subscribers();
    // Boundary events (`RunStarted` / `RunFinished`) are emitted once per
    // `execute()` for the single-project path, but suppressed when the
    // multi-project orchestrator drives many `execute()` calls into one
    // shared bus — it emits a single aggregate boundary itself.
    let emit_boundary = reporting_enabled && !self.suppress_run_boundary;
    if emit_boundary {
      let project_plans = [crate::reporter::api::ProjectPlan {
        name: self.config.name.as_deref().unwrap_or_default(),
        config: &self.config,
        project: None,
        plan: &plan,
      }];
      self.emit_run_started(&event_bus, &project_plans, total_tests, num_workers);
    }

    let start = Instant::now();

    let globals = match &self.run_globals {
      Some(shared) => shared.clone(),
      None => self.new_globals(),
    };
    let scope = if self.run_globals.is_some() {
      None
    } else {
      match self
        .set_up_run(&globals, vec![Arc::clone(&self.config)], &event_bus)
        .await
      {
        Ok(scope) => Some(scope),
        Err(failed) => return Self::report_failed_setup(failed, &event_bus, emit_boundary, total_tests, start),
      }
    };

    let workers = Box::pin(self.run_workers(&plan, &event_bus, &globals, num_workers, &project)).await;
    let has_failed_teardown = match scope {
      Some(scope) => self.tear_down_run(scope, &globals, &event_bus).await,
      None => false,
    };
    let infrastructure_failed = workers.infrastructure_failed || has_failed_teardown;

    let duration = start.elapsed();
    let counts = RunCounts::of(&workers.attempt_history);
    self.drop_passing_output(&workers.attempt_history);

    // The loose trace files were only interesting while their tests were
    // running; the ones worth keeping are zipped into each test's own
    // output directory by now. Outermost runner only, for the reason
    // above.
    drop(scratch);

    let ran = ExecuteSummary {
      exit_code: self.run_exit_code(&counts, infrastructure_failed),
      total: total_tests,
      passed: counts.passed,
      failed: counts.failed,
      skipped: counts.skipped,
      flaky: counts.flaky,
    };
    if emit_boundary {
      let status = self.run_status(counts.failed > 0 || infrastructure_failed);
      Self::emit_run_finished(&event_bus, &ran, total_tests, duration, status);
    }
    ran
  }

  fn emit_run_started(
    &self,
    bus: &EventBus,
    projects: &[crate::reporter::api::ProjectPlan<'_>],
    total_tests: usize,
    num_workers: u32,
  ) {
    let metadata = self.run_metadata();
    bus.emit(ReporterEvent::RunStarted {
      total_tests,
      num_workers,
      metadata: metadata.clone(),
      start_time: std::time::SystemTime::now(),
      preamble: bus.preamble(|with_tests| {
        crate::reporter::api::RunPreamble::build(&self.config, projects, with_tests)
          .with_shard(self.overrides.shard.as_ref())
          .with_metadata(&metadata)
      }),
    });
  }

  fn emit_run_finished(
    bus: &EventBus,
    ran: &ExecuteSummary,
    total: usize,
    duration: std::time::Duration,
    status: crate::reporter::RunStatus,
  ) {
    bus.emit(ReporterEvent::RunFinished {
      total,
      passed: ran.passed,
      failed: ran.failed,
      skipped: ran.skipped,
      flaky: ran.flaky,
      duration,
      status,
    });
  }

  /// Queue the plan's work and run it on workers that come and go with
  /// it, collecting every result.
  async fn run_workers(
    &self,
    plan: &TestPlan,
    event_bus: &EventBus,
    globals: &FixturePool,
    num_workers: u32,
    project: &str,
  ) -> WorkersRun {
    let dispatcher = Arc::new(match &self.run_failures {
      Some(failures) => Dispatcher::within(Arc::clone(failures)),
      None => Dispatcher::new(self.config.max_failures as usize),
    });
    let (timings, owns_timings) = match &self.timings {
      Some(timings) => (Arc::clone(timings), false),
      None => (
        Arc::new(crate::timings::Timings::load(&crate::identity::root(&self.config))),
        true,
      ),
    };
    let groups = test_groups(plan, num_workers as usize, self.host.worker_options());
    let (slots, roster) = self.queue_work(groups, &dispatcher, &timings, num_workers, plan.keeps_order);

    let (result_tx, result_rx) = mpsc::unbounded_channel::<Vec<WorkerTestResult>>();
    let spawner = WorkerSpawner {
      config: Arc::clone(&self.config),
      event_bus: event_bus.has_subscribers().then(|| event_bus.clone()),
      host: Arc::clone(&self.host),
      stop: self.run_stop.clone(),
      worker_ids: Arc::clone(&self.worker_ids),
      dispatcher: Arc::clone(&dispatcher),
      result_tx,
      globals: globals.clone(),
      slots,
      roster: Arc::clone(&roster),
    };
    let mut worker_handles: Vec<_> = roster
      .enlist(&dispatcher.queue())
      .into_iter()
      .map(|place| spawner.spawn(place))
      .collect();

    let mut attempt_history = Box::pin(self.collect_results(
      ResultCollection {
        dispatcher: &dispatcher,
        roster: &roster,
        timings: &timings,
        project,
        total_tests: plan.local_tests(),
        spawner: &spawner,
      },
      result_rx,
      &mut worker_handles,
    ))
    .await;
    let mut infrastructure_failed = join_workers(worker_handles, event_bus, &self.config).await;
    for (remote, tests) in plan.remotes() {
      if dispatcher.is_stopped() || self.run_stop.is_requested() {
        break;
      }
      let run = self.run_remote(remote, tests, &spawner, &timings, project, &mut attempt_history);
      infrastructure_failed |= Box::pin(run).await;
    }

    if owns_timings && let Err(error) = timings.save() {
      tracing::warn!(target: "ferrijs_test_runner::runner", "could not keep test durations: {error}");
    }

    WorkersRun {
      attempt_history,
      infrastructure_failed,
    }
  }

  /// Have `remote` run its `tests` in as many of the run's slots as are free, once one is.
  /// Its workers are not told of others that become free later.
  async fn run_remote(
    &self,
    remote: Arc<dyn crate::remote::RemoteTests>,
    tests: Vec<crate::model::TestId>,
    spawner: &WorkerSpawner,
    timings: &crate::timings::Timings,
    project: &str,
    attempt_history: &mut AttemptHistory,
  ) -> bool {
    let most = (self.config.worker_count().max(1) as usize).min(tests.len());
    let first = tokio::select! {
      slot = spawner.slots.take(&spawner.roster) => slot,
      () = self.run_stop.requested() => return false,
    };
    let mut held = vec![first];
    held.extend(spawner.slots.take_free(most - 1));
    let dispatcher = &spawner.dispatcher;
    let no_bus = EventBusBuilder::new().build();
    let job = crate::remote::Job {
      remote,
      tests,
      config: Arc::clone(&self.config),
      workers: u32::try_from(held.len()).unwrap_or(u32::MAX),
      repeat_each: self.repetitions(&self.config),
      run_stop: &self.run_stop,
      is_over: &|| dispatcher.is_stopped(),
    };
    let relay = crate::remote::Relay {
      bus: spawner.event_bus.as_ref().unwrap_or(&no_bus),
      project,
      config: &self.config,
      worker_ids: &self.worker_ids,
      finished: &mut |outcome, stable_id| record_attempt(attempt_history, timings, stable_id, outcome),
      failed: &|| dispatcher.failed(),
    };
    crate::remote::run(job, relay).await
  }

  /// Narrow `plan` to what this run executes, after the `--forbid-only`
  /// check.
  ///
  /// # Errors
  ///
  /// Returns the summary of a run that cannot start: a filter that does
  /// not apply, or an `.only` that `--forbid-only` refuses.
  fn prepare_plan(&self, plan: &mut TestPlan, project: &str) -> Result<usize, ExecuteSummary> {
    // What a shard may split goes by it.
    plan.fully_parallel = self.config.fully_parallel;
    let refused = |exit_code| ExecuteSummary {
      exit_code,
      ..Default::default()
    };
    // ── Forbid-only check, before `.only` narrows the plan ──
    if self.config.forbid_only || self.overrides.forbid_only {
      let mut candidates = plan.clone();
      if let Err(message) = self.apply_run_filters(&mut candidates, project) {
        eprintln!("Error: {message}");
        return Err(refused(exit::USAGE));
      }
      if let Err(e) = crate::discovery::check_forbid_only(&candidates) {
        eprint!("{e}");
        return Err(refused(exit::FAILED));
      }
    }

    let matched = self.select_tests(plan, project).map_err(|message| {
      eprintln!("Error: {message}");
      refused(exit::USAGE)
    })?;

    Ok(matched)
  }

  /// Validate the fixture graph the run's tests will resolve against.
  ///
  /// # Errors
  ///
  /// Returns the summary of a run that cannot start: fixtures that do not
  /// form a DAG.
  fn check_fixtures(&self, event_bus: &EventBus, total_tests: usize) -> Result<(), ExecuteSummary> {
    if let Err(e) = validate_dag(&self.fixtures, self.global_values.keys()) {
      tracing::error!(target: "ferrijs_test_runner::fixture", "fixture DAG error: {e}");
      // Nothing has run yet; without this the run exits non-zero with
      // no output at all, the reason only reachable through RUST_LOG.
      event_bus.emit(ReporterEvent::RunError {
        error: Box::new(crate::model::TestFailure::msg(format!("Invalid fixtures: {e}"))),
        worker_info: None,
      });
      return Err(ExecuteSummary {
        exit_code: exit::FAILED,
        total: total_tests,
        failed: total_tests,
        ..Default::default()
      });
    }
    Ok(())
  }

  /// The run's `metadata`, with the shuffle seed and, per
  /// `captureGitInfo`, the git state.
  fn run_metadata(&self) -> serde_json::Value {
    let mut run_metadata = with_shuffle_seed(self.config.metadata.clone(), self.overrides.shuffle.as_deref());
    if run_metadata.is_null() {
      run_metadata = serde_json::json!({});
    }
    let Some(map) = run_metadata.as_object_mut() else {
      return run_metadata;
    };
    if self.config.capture_git_info.commit == Some(true) {
      let info = crate::git_info::GitInfo::capture();
      map.insert("git".into(), serde_json::to_value(&info).unwrap_or_default());
    }
    let directory = std::env::current_dir().unwrap_or_default();
    crate::commit_info::capture(map, self.config.capture_git_info, &directory);
    if map.is_empty() {
      return self.config.metadata.clone();
    }
    run_metadata
  }

  /// Set up what is there once for the whole run: the host's part, the globals, then the
  /// host's part for each of `projects`. What was set up before a failure is torn down.
  async fn set_up_run(
    &self,
    globals: &FixturePool,
    projects: Vec<Arc<TestConfig>>,
    bus: &EventBus,
  ) -> Result<RunScope, FailedSetup> {
    let mut scope = RunScope::default();
    let run = crate::host::RunStart {
      config: &self.config,
      projects: &projects,
      events: bus,
    };
    let setting_up = async {
      let refused = |error| FailedSetup {
        error,
        exit_code: exit::INFRASTRUCTURE,
      };
      crate::worker::run_caught(self.host.start_run(run))
        .await
        .map_err(refused)?;
      scope.has_globals = true;
      self.set_up_globals(globals).await.map_err(|error| FailedSetup {
        error: error.context("global setup failed"),
        exit_code: exit::FAILED,
      })?;
      for project in &projects {
        scope.projects.push(Arc::clone(project));
        crate::worker::run_caught(self.host.start_project(project))
          .await
          .map_err(refused)?;
      }
      Ok(())
    };
    let ended = tokio::select! {
      ended = setting_up => ended,
      () = self.run_stop.interrupted() => Err(FailedSetup {
        error: crate::model::TestFailure::msg("the run was interrupted"),
        exit_code: if self.run_stop.is_timed_out() {
          exit::FAILED
        } else {
          exit::INTERRUPTED
        },
      }),
    };
    match ended {
      Ok(()) => Ok(scope),
      Err(failed) => {
        self.tear_down_run(scope, globals, bus).await;
        Err(failed)
      },
    }
  }

  /// Undo [`Self::set_up_run`] in reverse. Whatever fails keeps nothing else from running,
  /// and is an error of the run. Answers whether anything did.
  async fn tear_down_run(&self, scope: RunScope, globals: &FixturePool, bus: &EventBus) -> bool {
    let mut has_failed = false;
    let mut report = |ended: Result<(), crate::model::TestFailure>| {
      let Err(error) = ended else { return };
      has_failed = true;
      tracing::error!(target: "ferrijs_test_runner::runner", "{error}");
      bus.emit(ReporterEvent::RunError {
        error: Box::new(error),
        worker_info: None,
      });
    };
    for project in scope.projects.iter().rev() {
      report(crate::worker::run_caught(self.host.end_project(project)).await);
    }
    if scope.has_globals {
      for error in self.tear_down_globals(globals).await {
        report(Err(error.context("global teardown failed")));
      }
    }
    report(crate::worker::run_caught(self.host.end_run()).await);
    has_failed
  }

  /// Set up the `Global` fixtures that are `auto`, and run every global setup function in
  /// order.
  ///
  /// # Errors
  ///
  /// Returns the first failure; what comes after it does not run.
  async fn set_up_globals(&self, globals: &FixturePool) -> Result<(), crate::model::TestFailure> {
    for name in globals.auto_fixture_names_for(FixtureScope::Global) {
      crate::worker::run_caught(globals.resolve(&name)).await?;
    }
    for setup_fn in &self.hooks.global_setup_fns {
      crate::worker::run_caught(setup_fn(globals.clone())).await?;
    }
    Ok(())
  }

  /// Report a run that could not be set up: logged, and on the run's own
  /// boundary as a run error and a run of nothing but failures.
  fn report_failed_setup(
    failed: FailedSetup,
    event_bus: &EventBus,
    emit_boundary: bool,
    total_tests: usize,
    start: Instant,
  ) -> ExecuteSummary {
    let FailedSetup { error, exit_code } = failed;
    tracing::error!(target: "ferrijs_test_runner::runner", "{error}");
    let none_ran = ExecuteSummary {
      exit_code,
      total: total_tests,
      failed: total_tests,
      ..Default::default()
    };
    if emit_boundary {
      // It belongs to no test; without this channel every report would
      // show a run of zero failures.
      event_bus.emit(ReporterEvent::RunError {
        error: Box::new(error),
        worker_info: None,
      });
      let status = if exit_code == exit::INTERRUPTED {
        crate::reporter::RunStatus::Interrupted
      } else {
        crate::reporter::RunStatus::Failed
      };
      Self::emit_run_finished(event_bus, &none_ran, total_tests, start.elapsed(), status);
    }
    none_ran
  }

  /// How a run that has finished reads: failed, stopped, or passed.
  fn run_status(&self, failed: bool) -> crate::reporter::RunStatus {
    if self.run_stop.is_timed_out() {
      crate::reporter::RunStatus::TimedOut
    } else if failed {
      crate::reporter::RunStatus::Failed
    } else if self.run_stop.is_requested() {
      crate::reporter::RunStatus::Interrupted
    } else {
      crate::reporter::RunStatus::Passed
    }
  }

  /// Run every global teardown function and tear down the `Global` fixtures. Whatever fails
  /// keeps nothing else from running.
  async fn tear_down_globals(&self, globals: &FixturePool) -> Vec<crate::model::TestFailure> {
    let mut errors = Vec::new();
    for teardown_fn in &self.hooks.global_teardown_fns {
      let ended = crate::worker::run_caught(teardown_fn(globals.clone())).await;
      errors.extend(ended.err());
    }
    let limit = std::time::Duration::from_millis(self.config.timeout);
    let stuck = globals.teardown_within(limit).await;
    errors.extend(stuck.into_iter().map(crate::model::TestFailure::msg));
    errors
  }

  /// Order the work (shuffled, or longest first) and queue it on
  /// `dispatcher` through this run's roster, which is returned with the
  /// slots its workers draw from.
  fn queue_work(
    &self,
    groups: Vec<TestGroup>,
    dispatcher: &Dispatcher,
    timings: &crate::timings::Timings,
    num_workers: u32,
    keeps_order: bool,
  ) -> (Arc<crate::dispatcher::RunSlots>, Arc<crate::dispatcher::WorkerRoster>) {
    let project = self.config.name.clone().unwrap_or_default();
    let mut groups: Vec<(TestGroup, Option<u64>)> = groups
      .into_iter()
      .map(|group| {
        let estimate = timings.estimate(&group, &project);
        (group, estimate)
      })
      .collect();
    if let Some(seed) = &self.overrides.shuffle {
      shuffle_work(&mut groups, seed);
    } else if !keeps_order {
      // Longest first, so the run does not end on one long test while the
      // other workers wait. A test that never ran has no length to go by
      // and goes first, in plan order. Those that need another worker for their options,
      // or for being repeated, stay together, since each change starts one.
      let keys = self.host.worker_options();
      groups.sort_by_cached_key(|(group, estimate)| {
        let options = group.worker_options(keys).map(|options| options.to_string());
        let longest = std::cmp::Reverse(estimate.unwrap_or(0));
        (options, group.repeat_each_index(), estimate.is_some(), longest)
      });
    }
    let slots = self
      .run_slots
      .clone()
      .unwrap_or_else(|| crate::dispatcher::RunSlots::new(num_workers));
    let roster = self
      .project_roster
      .clone()
      .unwrap_or_else(|| crate::dispatcher::WorkerRoster::new(num_workers as usize, num_workers as usize));
    roster.begin(num_workers as usize);
    for (group, estimate) in groups {
      let expected = estimate.unwrap_or_else(|| timings.expected(group.tests(), &project));
      roster.enqueue(expected, || dispatcher.enqueue(group));
    }
    slots.started(&roster);
    (slots, roster)
  }

  /// Collect results as workers send them, re-dispatching retries and
  /// enlisting workers as the queue needs them, until every worker has
  /// left. Returns every test's statuses with what it was declared to
  /// end in: a `test.fail()` test that fails is a pass, and only the pair
  /// says so.
  async fn collect_results(
    &self,
    cx: ResultCollection<'_>,
    mut result_rx: mpsc::UnboundedReceiver<Vec<WorkerTestResult>>,
    worker_handles: &mut Vec<WorkerHandle>,
  ) -> AttemptHistory {
    let ResultCollection {
      dispatcher,
      roster,
      timings,
      project,
      total_tests,
      spawner,
    } = cx;
    let mut attempt_history = AttemptHistory::with_capacity_and_hasher(total_tests, rustc_hash::FxBuildHasher);
    // Results to come: one for each test, and one more for each that is tried again.
    let mut outstanding = total_tests;

    // `retryStrategy: 'isolated'`: a retry waits here until nothing else is left, then they
    // run one at a time.
    let is_isolated = self.config.retry_strategy == crate::config::RetryStrategy::Isolated;
    let mut waiting: std::collections::VecDeque<TestGroup> = std::collections::VecDeque::new();
    let mut waiting_tests = 0;
    let retry = |group: TestGroup| {
      let expected = timings.expected(group.tests(), project);
      roster.enqueue(expected, || dispatcher.enqueue(group));
    };
    let enlist = |handles: &mut Vec<WorkerHandle>| {
      let joining = roster.enlist(&dispatcher.queue()).into_iter();
      handles.extend(joining.map(|place| spawner.spawn(place)));
    };

    let mut is_stopping = false;
    let mut left_behind = usize::MAX;
    loop {
      let results = tokio::select! {
        biased;
        results = result_rx.recv() => results,
        // A worker sends its last result before it leaves, so with every
        // worker gone and nothing left to read, the run is over.
        () = roster.emptied() => {
          if !result_rx.is_empty() {
            continue;
          }
          // A worker that died took nothing but its own tests with it, and one that is spent
          // leaves what is queued. Others run that, as long as it gets less or results come.
          let left = dispatcher.queue().len();
          if left == 0 || left >= left_behind || dispatcher.is_stopped() || is_stopping {
            break;
          }
          left_behind = left;
          enlist(worker_handles);
          continue;
        },
        () = self.run_stop.requested(), if !is_stopping => {
          // Workers drop what is queued and end after their current test. The run then
          // unwinds as any other: what they send until then is still read.
          is_stopping = true;
          dispatcher.stop();
          continue;
        },
      };
      let Some(results) = results else { break };
      left_behind = usize::MAX;
      for result in results {
        let WorkerTestResult {
          outcome,
          again,
          stable_id,
        } = result;
        record_attempt(&mut attempt_history, timings, stable_id, &outcome);
        outstanding = outstanding.saturating_sub(1);
        if let Again::Here(count) = again {
          outstanding += count;
        }
        if let Again::Later(group) = again {
          outstanding += group.assignments.len();
          if is_isolated {
            waiting_tests += group.assignments.len();
            waiting.push_back(group);
          } else {
            retry(group);
          }
          roster.retry_settled();
        }
      }

      if outstanding == 0 {
        dispatcher.close();
      } else if outstanding == waiting_tests
        && let Some(group) = waiting.pop_front()
      {
        waiting_tests -= group.assignments.len();
        retry(group);
      }
      if !dispatcher.is_stopped() && !is_stopping {
        enlist(worker_handles);
      }
    }
    attempt_history
  }

  /// `preserve_output: "failures-only"`: delete the output directories of
  /// the tests that did not fail.
  fn drop_passing_output(&self, attempt_history: &AttemptHistory) {
    if self.config.preserve_output != "failures-only" {
      return;
    }
    for (test_key, (attempts, expected)) in attempt_history {
      if crate::model::outcome_kind(attempts, *expected) != crate::model::TestOutcomeKind::Unexpected {
        let test_output_dir = self.config.output_dir.join(crate::worker::test_artifact_dir_name(
          test_key,
          self.config.name.as_deref().unwrap_or_default(),
        ));
        if test_output_dir.exists() {
          let _ = std::fs::remove_dir_all(&test_output_dir);
        }
      }
    }
  }

  /// The run's exit status from its counts and how it ended.
  fn run_exit_code(&self, counts: &RunCounts, infrastructure_failed: bool) -> i32 {
    let mut exit_code = if counts.failed > 0 || (self.config.fail_on_flaky_tests && counts.flaky > 0) {
      exit::FAILED
    } else {
      exit::PASSED
    };
    if infrastructure_failed {
      exit_code = exit::worst(exit_code, exit::INFRASTRUCTURE);
    }
    if self.run_stop.is_timed_out() {
      exit_code = exit::worst(exit_code, exit::FAILED);
    } else if self.run_stop.is_requested() {
      exit_code = exit::worst(exit_code, exit::INTERRUPTED);
    }
    if exit_code == exit::FAILED && counts.failed == 0 && counts.flaky > 0 && self.config.fail_on_flaky_tests {
      let flaky = counts.flaky;
      tracing::warn!(
        target: "ferrijs_test_runner::runner",
        flaky,
        "fail_on_flaky_tests: flagging exit 1 for {flaky} flaky test(s)",
      );
    }
    exit_code
  }
}

/// Playwright's `filterProjects` (`runner/projectUtils.ts`): the
/// top-level projects a run selects, as indices into `projects`.
///
/// With no names, every project whose `default` is not `false` (or every
/// project, when `include_non_default`). Names match case-insensitively
/// and `*` is a wildcard; a literal name that matches nothing is an
/// error, as is a filter that selects nothing.
pub(crate) fn select_projects(
  projects: &[ProjectConfig],
  names: &[String],
  include_non_default: bool,
) -> Result<Vec<usize>, String> {
  if names.is_empty() {
    return Ok(
      projects
        .iter()
        .enumerate()
        .filter(|(_, p)| include_non_default || p.default.unwrap_or(true))
        .map(|(i, _)| i)
        .collect(),
    );
  }
  let available = || {
    projects
      .iter()
      .map(|p| format!("\"{}\"", p.name))
      .collect::<Vec<_>>()
      .join(", ")
  };
  let lowered: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
  let mut unmatched: Vec<&String> = names
    .iter()
    .zip(&lowered)
    .filter(|(_, l)| !l.contains('*'))
    .map(|(n, _)| n)
    .collect();
  let selected: Vec<usize> = projects
    .iter()
    .enumerate()
    .filter(|(_, p)| {
      let name = p.name.to_lowercase();
      let mut hit = false;
      for (original, pattern) in names.iter().zip(&lowered) {
        if pattern.contains('*') {
          hit |= wildcard_matches(pattern, &name);
        } else if *pattern == name {
          unmatched.retain(|n| *n != original);
          hit = true;
        }
      }
      hit
    })
    .map(|(i, _)| i)
    .collect();
  if !unmatched.is_empty() {
    let unknown = unmatched
      .iter()
      .map(|n| format!("\"{n}\""))
      .collect::<Vec<_>>()
      .join(", ");
    return Err(format!(
      "Project(s) {unknown} not found. Available projects: {}",
      available()
    ));
  }
  if selected.is_empty() {
    return Err(format!("No projects matched. Available projects: {}", available()));
  }
  Ok(selected)
}

/// Whole-string match where `*` stands for any run of characters.
fn wildcard_matches(pattern: &str, text: &str) -> bool {
  let parts: Vec<&str> = pattern.split('*').collect();
  let (first, rest) = parts.split_first().map_or(("", &[][..]), |(f, r)| (*f, r));
  let Some(mut remaining) = text.strip_prefix(first) else {
    return false;
  };
  let Some((last, middle)) = rest.split_last() else {
    return remaining.is_empty();
  };
  for part in middle {
    match remaining.split_once(*part) {
      Some((_, after)) => remaining = after,
      None => return false,
    }
  }
  remaining.len() >= last.len() && remaining.ends_with(last)
}

/// The plan as what a worker runs in one go, as Playwright's
/// `createTestGroups` divides it (`runner/testGroups.ts`): the tests of a
/// file or of an ordered scope together and in the order they are written,
/// tests that share a `beforeAll` in as many parts as there are workers,
/// and every other test alone.
fn test_groups(plan: &TestPlan, workers: usize, option_keys: &[&str]) -> Vec<TestGroup> {
  #[derive(PartialEq, Eq, Hash)]
  enum Within<'a> {
    File,
    Scope(&'a str),
    SharedHooks,
  }
  struct Building {
    tests: Vec<TestAssignment>,
    is_shared: bool,
    /// It takes tests from several scopes, which may be written in between each other.
    is_mixed: bool,
  }
  let mut groups: Vec<Building> = Vec::new();
  let mut joined: FxHashMap<(Within<'_>, &str, u32, String), usize> = FxHashMap::default();
  for suite in plan.suites.iter().filter(|suite| suite.remote.is_none()) {
    let grouping = suite.scope.grouping(plan.fully_parallel);
    for test in &suite.tests {
      let within = match grouping {
        Grouping::File => Some(Within::File),
        Grouping::Scope(scope) => Some(Within::Scope(&scope.key)),
        Grouping::SharedHooks => Some(Within::SharedHooks),
        Grouping::Alone => None,
      };
      let is_shared = matches!(grouping, Grouping::SharedHooks);
      let assignment = TestAssignment {
        test: test.clone(),
        attempt: 1,
        scope: Arc::clone(&suite.scope),
      };
      let index = within.map(|within| {
        let options = test.worker_options(option_keys);
        let options = options.map_or_default(|options| options.to_string());
        let key = (within, suite.file.as_str(), test.id.repeat_each_index, options);
        *joined.entry(key).or_insert(groups.len())
      });
      if let Some(group) = index.and_then(|index| groups.get_mut(index)) {
        let last = group.tests.last().map(|last| &last.scope);
        group.is_mixed |= last.is_some_and(|last| !Arc::ptr_eq(last, &assignment.scope));
        group.tests.push(assignment);
      } else {
        groups.push(Building {
          tests: vec![assignment],
          is_shared,
          is_mixed: false,
        });
      }
    }
  }
  let mut divided = Vec::with_capacity(groups.len());
  for Building {
    mut tests,
    is_shared,
    is_mixed,
  } in groups
  {
    if is_mixed {
      tests.sort_by_key(|assignment| assignment.test.declared);
    }
    if is_shared {
      let size = tests.len().div_ceil(workers.max(1)).max(1);
      divided.extend(tests.chunks(size).map(|part| TestGroup {
        assignments: part.to_vec(),
      }));
    } else {
      divided.push(TestGroup { assignments: tests });
    }
  }
  divided
}

/// Add an attempt to its test's history, and its duration to the
/// timings unless it was skipped.
fn record_attempt(
  attempt_history: &mut AttemptHistory,
  timings: &crate::timings::Timings,
  stable_id: String,
  outcome: &crate::model::TestOutcome,
) {
  let entry = attempt_history
    .entry(outcome.test_id.clone())
    .or_insert_with(|| (Vec::new(), outcome.expected_status));
  entry.0.push(outcome.status);
  entry.1 = outcome.expected_status;
  if outcome.status != TestStatus::Skipped {
    timings.record(stable_id, outcome.duration);
  }
}

type WorkerHandle = tokio::task::JoinHandle<Vec<WorkerError>>;

/// What a worker could not clean up.
struct WorkerError {
  worker: u32,
  slot: u32,
  message: String,
}

/// Wait for every worker to finish. Returns whether any failed to clean
/// up, each failure reported on `event_bus` as a run error.
async fn join_workers(worker_handles: Vec<WorkerHandle>, event_bus: &EventBus, config: &TestConfig) -> bool {
  let mut infrastructure_failed = false;
  for handle in worker_handles {
    let failed = match handle.await {
      Ok(errors) => errors
        .into_iter()
        .map(|error| {
          let worker = crate::reporter::api::worker_info(error.worker, error.slot, config);
          (error.message, Some(Box::new(worker)))
        })
        .collect(),
      Err(error) => vec![(error.to_string(), None)],
    };
    for (error, worker_info) in failed {
      infrastructure_failed = true;
      event_bus.emit(ReporterEvent::RunError {
        error: Box::new(crate::model::TestFailure::msg(format!(
          "worker cleanup failed: {error}"
        ))),
        worker_info,
      });
    }
  }
  infrastructure_failed
}

/// What a run's workers did.
struct WorkersRun {
  attempt_history: AttemptHistory,
  /// A worker failed to clean up.
  infrastructure_failed: bool,
}

/// Every test's statuses, with what it was declared to end in.
type AttemptHistory = FxHashMap<crate::model::TestId, (Vec<TestStatus>, crate::model::ExpectedStatus)>;

/// The final tally of a run, flaky detection included.
struct RunCounts {
  passed: usize,
  failed: usize,
  skipped: usize,
  flaky: usize,
}

impl RunCounts {
  fn of(attempt_history: &AttemptHistory) -> Self {
    let mut counts = Self {
      passed: 0,
      failed: 0,
      skipped: 0,
      flaky: 0,
    };
    for (attempts, expected) in attempt_history.values() {
      match crate::model::outcome_kind(attempts, *expected) {
        crate::model::TestOutcomeKind::Expected => counts.passed += 1,
        crate::model::TestOutcomeKind::Flaky => {
          counts.flaky += 1;
          counts.passed += 1;
        },
        crate::model::TestOutcomeKind::Skipped => counts.skipped += 1,
        crate::model::TestOutcomeKind::Unexpected => counts.failed += 1,
      }
    }
    counts
  }
}

/// What [`TestRunner::collect_results`] reads while the run goes.
struct ResultCollection<'a> {
  dispatcher: &'a Arc<Dispatcher>,
  roster: &'a Arc<crate::dispatcher::WorkerRoster>,
  timings: &'a Arc<crate::timings::Timings>,
  project: &'a str,
  total_tests: usize,
  spawner: &'a WorkerSpawner,
}

/// Starts the run's workers. Worker numbers are handed out per RUN, not
/// per runner: projects execute concurrently, and two workers numbered 0
/// would share a scratch directory, a `.playwright-artifacts-0` the UI
/// reads, and — via the per-worker script session — the "test currently
/// running" that `test.step()` and `test.info()` resolve against.
///
/// Workers come and go with the work, as Playwright's do: one leaves once
/// the queue is empty, handing its slot to a project still running, and
/// work queued later (a retry) enlists new ones.
struct WorkerSpawner {
  config: Arc<TestConfig>,
  event_bus: Option<EventBus>,
  host: Arc<dyn TestHost>,
  stop: RunStop,
  worker_ids: Arc<std::sync::atomic::AtomicU32>,
  dispatcher: Arc<Dispatcher>,
  result_tx: mpsc::UnboundedSender<Vec<WorkerTestResult>>,
  globals: FixturePool,
  slots: Arc<crate::dispatcher::RunSlots>,
  roster: Arc<WorkerRoster>,
}

impl WorkerSpawner {
  /// Run workers in one of the run's slots, each after the other, until no work is left
  /// for it. Answers what they could not clean up.
  fn spawn(&self, place: crate::dispatcher::RosterPlace) -> WorkerHandle {
    let config = Arc::clone(&self.config);
    let event_bus = self.event_bus.clone();
    let host = Arc::clone(&self.host);
    let stop = self.stop.clone();
    let worker_ids = Arc::clone(&self.worker_ids);
    let dispatcher = Arc::clone(&self.dispatcher);
    let result_tx = self.result_tx.clone();
    let globals = self.globals.clone();
    let slots = Arc::clone(&self.slots);
    let roster = Arc::clone(&self.roster);

    tokio::spawn(async move {
      // Held until the last worker has torn its fixtures down.
      let lease = slots.take(&roster).await;
      place.attach_pending_grant(lease.pending_grant());
      let queue = dispatcher.queue();
      // Goes before `place` does, however this ends.
      let results = Results::new(result_tx);
      let option_keys: Arc<[String]> = host.worker_options().iter().map(|key| (*key).to_owned()).collect();
      let work = Assignments {
        dispatcher: &dispatcher,
        queue: &queue,
        place: &place,
        results: &results,
        project: config.name.as_deref().unwrap_or_default(),
      };
      let mut errors = Vec::new();
      let mut pending = None;
      loop {
        let group = match pending.take() {
          Some(group) => group,
          None => match work.next().await {
            Some(group) => group,
            None => break,
          },
        };
        if dispatcher.is_stopped() {
          break;
        }
        let id = worker_ids.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let options = group.worker_options(host.worker_options());
        let (config, wrong) = match crate::host::config_with_options(&host, &config, options.as_ref()) {
          Ok(config) => (config, None),
          Err(failure) => (Arc::clone(&config), Some(failure)),
        };
        let start = WorkerStart {
          id,
          slot: lease.index(),
          config: Arc::clone(&config),
        };
        let started = wrong.map_or_else(|| host.start_worker(&start), Err);
        let (worker_host, refused) = match started {
          Ok(host) => (host, None),
          Err(failure) => (Arc::new(NoHost) as Arc<dyn crate::host::WorkerHost>, Some(failure)),
        };
        let means = WorkerMeans {
          config,
          event_bus: event_bus.clone(),
          host: worker_host,
          stop: stop.clone(),
          options,
          option_keys: Arc::clone(&option_keys),
        };
        let worker = Worker::new(id, lease.index(), means);
        if let Some(failure) = refused {
          worker.refuse(work, &group, &failure);
          continue;
        }
        let exit = Box::pin(worker.run(work, &globals, group)).await;
        errors.extend(exit.errors.into_iter().map(|message| WorkerError {
          worker: id,
          slot: lease.index(),
          message,
        }));
        pending = exit.pending;
      }
      errors
    })
  }
}

/// What a run has set up around its tests.
#[derive(Default)]
struct RunScope {
  has_globals: bool,
  /// Those the host was told of, in that order.
  projects: Vec<Arc<TestConfig>>,
}

/// Why a run did not get to its tests.
struct FailedSetup {
  error: crate::model::TestFailure,
  exit_code: i32,
}

/// The planned projects of a multi-project run.
struct ProjectPlanning {
  merged: FxHashMap<usize, Arc<TestConfig>>,
  total_tests: usize,
  /// How many tests there are for all shards together.
  matched_before_shard: usize,
  /// Projects others depend on, which run whole.
  exempt: rustc_hash::FxHashSet<usize>,
  exempt_overrides: CliOverrides,
}

/// What every project of a multi-project run is launched with.
struct ProjectRunContext<'a> {
  projects: &'a [ProjectConfig],
  planning: &'a ProjectPlanning,
  num_workers: u32,
  hooks: &'a ProjectHooks<'a>,
  bus: &'a EventBus,
  /// The run's, which its projects share.
  globals: &'a FixturePool,
}

/// Where the ready-set scheduler stands.
struct ProjectSchedule {
  /// Each project's prerequisites, as `(project, must_pass)`.
  prereqs: FxHashMap<usize, Vec<(usize, bool)>>,
  remaining: Vec<usize>,
  passed: rustc_hash::FxHashSet<usize>,
  terminal: rustc_hash::FxHashSet<usize>,
  exit_code: i32,
  agg: ExecuteSummary,
}

impl ProjectSchedule {
  fn new(prereqs: FxHashMap<usize, Vec<(usize, bool)>>, scheduled: Vec<usize>) -> Self {
    Self {
      prereqs,
      remaining: scheduled,
      passed: rustc_hash::FxHashSet::default(),
      terminal: rustc_hash::FxHashSet::default(),
      exit_code: exit::PASSED,
      agg: ExecuteSummary::default(),
    }
  }

  /// Take a not-yet-started project whose prerequisites are all terminal.
  fn next_ready(&mut self) -> Option<usize> {
    let idx = self.remaining.iter().copied().find(|&idx| {
      self
        .prereqs
        .get(&idx)
        .is_none_or(|rs| rs.iter().all(|(dep, _)| self.terminal.contains(dep)))
    })?;
    self.remaining.retain(|&i| i != idx);
    Some(idx)
  }

  /// A prerequisite that had to pass did not.
  fn is_blocked(&self, idx: usize) -> bool {
    self.prereqs.get(&idx).is_some_and(|rs| {
      rs.iter()
        .any(|&(dep, must_pass)| must_pass && !self.passed.contains(&dep))
    })
  }

  /// Record a project that finished, releasing what it held back.
  fn finished(
    &mut self,
    joined: Result<(usize, Option<ExecuteSummary>), tokio::task::JoinError>,
    rosters: &FxHashMap<usize, Arc<crate::dispatcher::WorkerRoster>>,
    worker_slots: &Arc<crate::dispatcher::RunSlots>,
  ) {
    match joined {
      Ok((idx, Some(summary))) => {
        if let Some(roster) = rosters.get(&idx) {
          worker_slots.started(roster);
        }
        self.terminal.insert(idx);
        if summary.exit_code == exit::PASSED {
          self.passed.insert(idx);
        } else {
          self.exit_code = exit::worst(self.exit_code, summary.exit_code);
        }
        self.agg.passed += summary.passed;
        self.agg.failed += summary.failed;
        self.agg.skipped += summary.skipped;
        self.agg.flaky += summary.flaky;
      },
      Ok((idx, None)) => {
        if let Some(roster) = rosters.get(&idx) {
          worker_slots.started(roster);
        }
        self.terminal.insert(idx);
        self.exit_code = exit::worst(self.exit_code, exit::FAILED);
      },
      Err(e) => {
        tracing::error!(target: "ferrijs_test_runner::runner", "project task panicked: {e}");
        // Which project it was is gone with it; none may hold slots
        // back for a start that will not come.
        for roster in rosters.values() {
          worker_slots.started(roster);
        }
        self.exit_code = exit::worst(self.exit_code, exit::INFRASTRUCTURE);
      },
    }
  }
}

/// Each scheduled project's prerequisites, as `(project, must_pass)`.
fn project_prerequisites(
  projects: &[ProjectConfig],
  scheduled: &[usize],
  cli_teardown_idx: Option<usize>,
) -> FxHashMap<usize, Vec<(usize, bool)>> {
  // Pre-compute each scheduled project's prerequisites and whether it is a
  // teardown. The ready-set scheduler spawns a project once all its
  // prerequisites have reached a terminal state.
  //
  // - A normal project requires every `dependencies` entry to have PASSED.
  //   If any dependency failed/was skipped, the project is itself skipped.
  // - A teardown project (referenced by another project's `teardown` field)
  //   requires only that its declaring parent reached a terminal state — it
  //   runs even if the parent failed (Playwright teardown semantics).
  // - The CLI-supplied teardown requires every other selected project to be
  //   terminal.
  let teardown_parent: FxHashMap<usize, usize> = projects
    .iter()
    .enumerate()
    .filter_map(|(parent_idx, p)| {
      p.teardown
        .as_deref()
        .and_then(|name| projects.iter().position(|q| q.name == name))
        .map(|td_idx| (td_idx, parent_idx))
    })
    .collect();

  // Prerequisites by index: (prereq_idx, must_pass).
  scheduled
    .iter()
    .map(|&idx| {
      let mut reqs: Vec<(usize, bool)> = Vec::new();
      // Normal dependencies must pass.
      for dep_name in &projects[idx].dependencies {
        if let Some(dep_idx) = projects.iter().position(|p| &p.name == dep_name)
          && scheduled.contains(&dep_idx)
        {
          reqs.push((dep_idx, true));
        }
      }
      // Teardown parent must merely be terminal.
      if let Some(&parent_idx) = teardown_parent.get(&idx)
        && scheduled.contains(&parent_idx)
      {
        reqs.push((parent_idx, false));
      }
      // CLI-supplied teardown waits on every other scheduled project.
      if Some(idx) == cli_teardown_idx {
        for &other in scheduled {
          if other != idx {
            reqs.push((other, false));
          }
        }
      }
      (idx, reqs)
    })
    .collect()
}

/// Topologically sort projects by `dependencies`. Returns indices in execution order.
///
/// Uses Kahn's algorithm. Returns `Err` if there's a cycle or a missing dependency.
fn topo_sort_projects(projects: &[ProjectConfig]) -> Result<Vec<usize>, String> {
  let name_to_idx: FxHashMap<&str, usize> = projects.iter().enumerate().map(|(i, p)| (p.name.as_str(), i)).collect();

  // Build adjacency list + in-degree.
  let n = projects.len();
  let mut in_degree = vec![0usize; n];
  let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];

  for (i, project) in projects.iter().enumerate() {
    for dep_name in &project.dependencies {
      let &dep_idx = name_to_idx
        .get(dep_name.as_str())
        .ok_or_else(|| format!("project '{}' depends on unknown project '{dep_name}'", project.name))?;
      adj[dep_idx].push(i);
      in_degree[i] += 1;
    }
  }

  // Kahn's algorithm.
  let mut queue: std::collections::VecDeque<usize> = in_degree
    .iter()
    .enumerate()
    .filter(|(_, d)| **d == 0)
    .map(|(i, _)| i)
    .collect();

  let mut order = Vec::with_capacity(n);
  while let Some(node) = queue.pop_front() {
    order.push(node);
    for next in &adj[node] {
      in_degree[*next] -= 1;
      if in_degree[*next] == 0 {
        queue.push_back(*next);
      }
    }
  }

  if order.len() != n {
    return Err(String::from("circular dependency detected among projects"));
  }

  Ok(order)
}

/// Filter a test plan for a specific project's scope.
///
/// Playwright's `shuffleTestGroups`: the order is the units sorted by a
/// hash of the seed and each unit's first test, so one seed always gives
/// one order.
fn shuffle_work(groups: &mut [(TestGroup, Option<u64>)], seed: &str) {
  groups.sort_by_cached_key(|(group, _)| {
    let first = group.tests().next().map(|test| &test.id);
    let key = first.map_or_default(crate::model::TestId::execution_key);
    crate::identity::sha1_hex(format!("{seed}\x1e{}\x1e{key}", first.map_or("", |id| id.file.as_str())).as_bytes())
  });
}

/// The run's `metadata` with Playwright's `shuffleSeed`, which the run
/// header reports.
fn with_shuffle_seed(mut metadata: serde_json::Value, seed: Option<&str>) -> serde_json::Value {
  let Some(seed) = seed else {
    return metadata;
  };
  match &mut metadata {
    serde_json::Value::Object(map) => {
      map.insert("shuffleSeed".into(), seed.into());
    },
    other => *other = serde_json::json!({ "shuffleSeed": seed }),
  }
  metadata
}

/// For each scheduled project, the scheduled projects that depend on it
/// or name it as their teardown: Playwright's `buildProjectsClosure`
/// marks such a project a dependency, which runs every test it has
/// whatever files the command line named, and only when a project that
/// needs it has tests to run. Indices are into `projects`; a run that
/// is no configured project (the implicit one a config without projects
/// runs) has nothing depending on it.
/// For each scheduled project, the longest chain of work that can only
/// start once it has finished: a project depending on it, then one
/// depending on that, each taking `span`.
fn work_waiting_on(
  projects: &[ProjectConfig],
  scheduled: &[usize],
  span: impl Fn(usize) -> u64,
) -> FxHashMap<usize, u64> {
  fn visit(
    idx: usize,
    projects: &[ProjectConfig],
    scheduled: &[usize],
    span: &dyn Fn(usize) -> u64,
    memo: &mut FxHashMap<usize, u64>,
  ) -> u64 {
    if let Some(&known) = memo.get(&idx) {
      return known;
    }
    // Dependencies were checked for cycles; this only keeps a malformed
    // graph from recursing without end.
    memo.insert(idx, 0);
    let name = projects.get(idx).map_or("", |project| project.name.as_str());
    let longest = scheduled
      .iter()
      .copied()
      .filter(|&other| {
        projects
          .get(other)
          .is_some_and(|project| project.dependencies.iter().any(|dep| dep == name))
      })
      .map(|other| span(other).saturating_add(visit(other, projects, scheduled, span, memo)))
      .max()
      .unwrap_or(0);
    memo.insert(idx, longest);
    longest
  }
  let mut memo = FxHashMap::default();
  for &idx in scheduled {
    visit(idx, projects, scheduled, &span, &mut memo);
  }
  memo
}

fn dependents_of(projects: &[ProjectConfig], scheduled: &[usize]) -> FxHashMap<usize, Vec<usize>> {
  scheduled
    .iter()
    .map(|&idx| {
      let Some(name) = projects.get(idx).map(|project| project.name.as_str()) else {
        return (idx, Vec::new());
      };
      let needing = scheduled
        .iter()
        .copied()
        .filter(|&other| {
          other != idx
            && projects.get(other).is_some_and(|project| {
              project.dependencies.iter().any(|dep| dep == name) || project.teardown.as_deref() == Some(name)
            })
        })
        .collect();
      (idx, needing)
    })
    .collect()
}

/// `overrides` without what picks tests, as a project others depend on runs:
/// Playwright filters and shards the projects asked for only
/// (`runner/loadUtils.ts`).
fn without_selection(overrides: &CliOverrides) -> CliOverrides {
  let mut overrides = overrides.clone();
  overrides.test_files.clear();
  overrides.affected_files = None;
  overrides.locations.clear();
  overrides.test_ids.clear();
  overrides.grep = None;
  overrides.grep_invert = None;
  overrides.tag = None;
  overrides.last_failed = false;
  overrides.shard = None;
  overrides.repeat_each = None;
  overrides
}

/// Applies project-level `test_dir`, `test_match`, `test_ignore`, grep, `grep_invert`, and tag filters.
fn filter_plan_for_project(plan: &mut TestPlan, config: &TestConfig, project: &ProjectConfig) {
  // Filter by test_dir: only keep suites whose file lives under it.
  // `testDir` is anchored to the config file it was written in, so it
  // arrives absolute while a plan's files are relative to the run's
  // working directory — comparing the two as written keeps nothing.
  if let Some(ref test_dir) = config.test_dir {
    let dir = absolute_path(test_dir);
    let mut paths = crate::identity::ComparablePaths::default();
    plan.suites.retain(|suite| {
      let file = paths.of(std::path::Path::new(&suite.file));
      let kept = file.starts_with(&dir);
      if !kept {
        tracing::debug!(
          target: "ferrijs_test_runner::runner",
          project = project.name,
          suite = %file.display(),
          test_dir = %dir.display(),
          "project filter dropped a suite: outside testDir",
        );
      }
      kept
    });
  }

  // The project's own testMatch and testIgnore (the merged config
  // carries them), as Playwright's `collectFilesForProject` applies them.
  let test_match = crate::discovery::FileMatcher::new(&config.test_match);
  let test_ignore = crate::discovery::FileMatcher::new(&config.test_ignore);
  if !test_match.is_empty() || !test_ignore.is_empty() {
    crate::discovery::filter_by_file(plan, |file| {
      (test_match.is_empty() || test_match.matches(file)) && !test_ignore.matches(file)
    });
  }

  // Another project may have collected what this one leaves out.
  if config.respects_git_ignore() {
    let root = absolute_path(config.test_dir.as_deref().unwrap_or("."));
    let git = crate::git_ignore::GitIgnore::below(&root);
    crate::discovery::filter_by_file(plan, |file| !git.ignores(file, false));
  }

  // Apply project-level grep filter (already merged into config.config_grep).
  if let Some(ref grep) = config.config_grep {
    crate::discovery::filter_by_grep(plan, grep, false);
  }
  if let Some(ref grep_inv) = config.config_grep_invert {
    crate::discovery::filter_by_grep(plan, grep_inv, true);
  }

  // Apply project-level tag filter.
  if let Some(ref tags) = project.tag {
    for tag in tags {
      crate::discovery::filter_by_tag(plan, tag);
    }
  }

  // Recount after filtering.
  plan.suites.retain(|s| !s.tests.is_empty());
  plan.total_tests = plan.suites.iter().map(|s| s.tests.len()).sum();
}

/// `path` in the form a prefix comparison can trust.
///
/// Two things break the naive `std::path::absolute`. It keeps `..`
/// verbatim, so a plan file discovered OUTSIDE the working directory
/// arrives as `<cwd>/../../tmp/specs/a.spec.ts` and is under no
/// `testDir`; and a bundler reports a spec through its REAL path
/// (`/private/var/...`) while `testDir` keeps the symlink the user
/// wrote (`/var/...`). Either one makes every project report "no tests
/// matched" for a config a single-project run happily executes.
///
/// So: canonicalize when the path exists (resolving symlinks the same
/// way for both sides), and fall back to a lexical absolute+normalize
/// when it does not — a `testDir` may name a directory nothing created
/// yet.
fn absolute_path(path: &str) -> std::path::PathBuf {
  let path = std::path::Path::new(path);
  if let Ok(real) = std::fs::canonicalize(path) {
    return real;
  }
  let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
  crate::identity::normalize_path(&absolute)
}

/// The next SIGINT or SIGTERM.
async fn wait_for_termination() {
  #[cfg(unix)]
  {
    use tokio::signal::unix::{SignalKind, signal};
    if let Ok(mut terminate) = signal(SignalKind::terminate()) {
      tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = terminate.recv() => {},
      }
      return;
    }
  }
  let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod run_stop_tests {
  use super::RunStop;
  use std::time::Duration;

  /// Every project of a run waits on one stop; a request reaches all of
  /// them, including one that started waiting after it.
  #[tokio::test]
  async fn a_stop_reaches_every_project_waiting_on_it() {
    let stop = RunStop::default();
    let waiting: Vec<_> = (0..3)
      .map(|_| {
        let stop = stop.clone();
        tokio::spawn(async move { stop.requested().await })
      })
      .collect();
    tokio::task::yield_now().await;
    stop.request();
    for project in waiting {
      tokio::time::timeout(Duration::from_millis(100), project)
        .await
        .expect("every waiting project wakes")
        .expect("task");
    }
    tokio::time::timeout(Duration::from_millis(100), stop.requested())
      .await
      .expect("a project that waits after the request returns at once");
  }
}

#[cfg(test)]
mod project_plan_tests {
  use std::sync::Arc;

  use rustc_hash::FxHashMap;

  use super::TestRunner;
  use crate::config::{ProjectConfig, TestConfig};
  use crate::model::{TestCase, TestId, TestPlan, TestSuite};

  fn plan_named(suite: &str) -> TestPlan {
    let id = TestId {
      file: format!("{suite}.feature"),
      suite: Some(suite.to_string()),
      name: "a scenario".to_string(),
      ..TestId::default()
    };
    TestPlan {
      suites: vec![TestSuite {
        name: suite.to_string(),
        file: format!("{suite}.feature"),
        tests: vec![TestCase::new(id, |_| async { Ok(()) })],
        annotations: Vec::new(),
        scope: Arc::default(),
        remote: None,
      }],
      total_tests: 1,
      ..TestPlan::default()
    }
  }

  fn runner_with(projects: Vec<&str>) -> TestRunner {
    TestRunner::new(
      TestConfig {
        projects: projects
          .into_iter()
          .map(|name| ProjectConfig {
            name: name.to_string(),
            ..Default::default()
          })
          .collect(),
        reporter: Vec::new(),
        ..Default::default()
      },
      crate::config::CliOverrides::default(),
    )
  }

  /// One suite per file, each with one test, as discovery hands them.
  fn plan_of_files(files: &[std::path::PathBuf]) -> TestPlan {
    let suites: Vec<TestSuite> = files
      .iter()
      .map(|file| {
        let mut suite = plan_named("suite").suites.remove(0);
        suite.file = file.to_string_lossy().into_owned();
        for test in &mut suite.tests {
          test.id.file.clone_from(&suite.file);
        }
        suite
      })
      .collect();
    TestPlan {
      total_tests: suites.len(),
      suites,
      ..TestPlan::default()
    }
  }

  /// A run that is no configured project, as a config without projects
  /// has, has nothing depending on it; one named among projects keeps
  /// the projects that need it.
  #[test]
  fn dependents_of_a_run_outside_the_configured_projects_are_none() {
    let projects = vec![
      ProjectConfig {
        name: "setup".into(),
        ..Default::default()
      },
      ProjectConfig {
        name: "app".into(),
        dependencies: vec!["setup".into()],
        ..Default::default()
      },
    ];
    let dependents = super::dependents_of(&[], &[usize::MAX]);
    assert_eq!(dependents.get(&usize::MAX), Some(&Vec::new()));
    let dependents = super::dependents_of(&projects, &[0, 1, usize::MAX]);
    assert_eq!(dependents.get(&0), Some(&vec![1]));
    assert_eq!(dependents.get(&1), Some(&Vec::new()));
  }

  /// Each project runs only the files its own testMatch and testIgnore
  /// pick, and a file named on the command line still brings the setup
  /// project its project depends on, as Playwright's
  /// `collectProjectsAndTestFiles` does.
  #[test]
  fn projects_run_their_own_files_and_a_named_file_keeps_its_setup() {
    let dir = tempfile::tempdir().expect("temp dir");
    let e2e = dir.path().join("e2e");
    std::fs::create_dir_all(e2e.join("console")).expect("dirs");
    let files: Vec<std::path::PathBuf> = ["portal.spec.ts", "console/owner.setup.ts", "console/dunning.spec.ts"]
      .iter()
      .map(|name| {
        let file = e2e.join(name);
        std::fs::write(&file, "").expect("write spec");
        crate::identity::comparable_path(&file)
      })
      .collect();
    let plan = plan_of_files(&files);
    let projects = vec![
      ProjectConfig {
        name: "chromium".into(),
        test_ignore: Some(vec!["console/**".into()]),
        ..Default::default()
      },
      ProjectConfig {
        name: "setup".into(),
        test_match: Some(vec!["console/owner.setup.ts".into()]),
        ..Default::default()
      },
      ProjectConfig {
        name: "console".into(),
        test_match: Some(vec!["console/**/*.spec.ts".into()]),
        dependencies: vec!["setup".into()],
        ..Default::default()
      },
    ];
    let listed = |overrides: crate::config::CliOverrides| -> Vec<(String, String)> {
      let runner = TestRunner::new(
        TestConfig {
          projects: projects.clone(),
          test_match: vec!["**/*.spec.ts".into()],
          reporter: Vec::new(),
          ..Default::default()
        },
        overrides,
      );
      runner
        .list(&plan)
        .expect("list")
        .into_iter()
        .map(|test| {
          let name = std::path::Path::new(&test.id.file)
            .file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned());
          (test.record.project, name)
        })
        .collect()
    };
    let pairs = |items: &[(&str, &str)]| -> Vec<(String, String)> {
      items.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect()
    };

    assert_eq!(
      listed(crate::config::CliOverrides::default()),
      pairs(&[
        ("chromium", "portal.spec.ts"),
        ("setup", "owner.setup.ts"),
        ("console", "dunning.spec.ts")
      ])
    );
    let dunning = crate::config::CliOverrides {
      test_files: vec![files[2].to_string_lossy().into_owned()],
      ..Default::default()
    };
    assert_eq!(
      listed(dunning),
      pairs(&[("setup", "owner.setup.ts"), ("console", "dunning.spec.ts")])
    );
    let portal = crate::config::CliOverrides {
      test_files: vec!["portal".into()],
      ..Default::default()
    };
    assert_eq!(listed(portal), pairs(&[("chromium", "portal.spec.ts")]));
  }

  /// The run's worker slots serve whichever project has work, as
  /// Playwright's dispatcher does: once a short project finishes, a long
  /// one started beside it takes its slot and runs on every slot the run
  /// has, rather than on the share it was given when both started.
  #[tokio::test]
  async fn a_project_takes_the_slots_another_project_gives_back() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().expect("temp dir");
    let file = |name: &str| {
      let path = dir.path().join(name);
      std::fs::write(&path, "").expect("write spec");
      crate::identity::comparable_path(&path)
    };
    let mut files = vec![file("short.spec.ts")];
    files.extend((0..8).map(|n| file(&format!("long-{n}.spec.ts"))));
    let mut plan = plan_of_files(&files);
    let running = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    for suite in plan.suites.iter_mut().filter(|suite| suite.file.contains("long-")) {
      for test in &mut suite.tests {
        let running = Arc::clone(&running);
        let most = Arc::clone(&most);
        test.test_fn = Arc::new(move |_| {
          let running = Arc::clone(&running);
          let most = Arc::clone(&most);
          Box::pin(async move {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            running.fetch_sub(1, Ordering::SeqCst);
            Ok(())
          })
        });
      }
    }
    let project = |name: &str, pattern: &str| ProjectConfig {
      name: name.into(),
      test_match: Some(vec![pattern.into()]),
      ..Default::default()
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut runner = TestRunner::new(
      TestConfig {
        projects: vec![project("long", "long-*.spec.ts"), project("short", "short.spec.ts")],
        test_match: vec!["**/*.spec.ts".into()],
        workers: Some(2),
        reporter: Vec::new(),
        config_dir: Some(dir.path().to_path_buf()),
        output_dir: dir.path().join("test-results"),
        ..Default::default()
      },
      crate::config::CliOverrides::default(),
    );
    assert_eq!(runner.run(plan).await, super::exit::PASSED);
    assert_eq!(most.load(Ordering::SeqCst), 2);
  }

  /// A run keeps how long each test took, and the next run starts the
  /// longest first, so no long test is left to run alone at the end.
  #[tokio::test]
  async fn the_next_run_starts_the_tests_that_took_longest() {
    use std::sync::Mutex;

    let dir = tempfile::tempdir().expect("temp dir");
    // Far enough apart that a timer ticking every 15.6ms (Windows) or a
    // loaded scheduler cannot swap two of them.
    let lengths = [20u64, 160, 60, 110];
    let files: Vec<std::path::PathBuf> = lengths
      .iter()
      .map(|ms| {
        let path = dir.path().join(format!("takes-{ms}.spec.ts"));
        std::fs::write(&path, "").expect("write spec");
        crate::identity::comparable_path(&path)
      })
      .collect();
    let started: Arc<Mutex<Vec<u64>>> = Arc::default();
    let plan = || {
      let mut plan = plan_of_files(&files);
      for (suite, &ms) in plan.suites.iter_mut().zip(&lengths) {
        let started = Arc::clone(&started);
        suite.tests[0].test_fn = Arc::new(move |_| {
          let started = Arc::clone(&started);
          Box::pin(async move {
            started.lock().expect("order").push(ms);
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            Ok(())
          })
        });
      }
      plan
    };
    let run = || {
      TestRunner::new(
        TestConfig {
          config_dir: Some(dir.path().to_path_buf()),
          workers: Some(1),
          reporter: Vec::new(),
          ..Default::default()
        },
        crate::config::CliOverrides::default(),
      )
    };
    assert_eq!(run().run(plan()).await, super::exit::PASSED);
    assert_eq!(
      *started.lock().expect("order"),
      lengths,
      "nothing known yet: plan order"
    );
    started.lock().expect("order").clear();
    assert_eq!(run().run(plan()).await, super::exit::PASSED);
    assert_eq!(*started.lock().expect("order"), [160, 110, 60, 20]);
  }

  /// A project given its own plan runs THAT plan, not the shared one —
  /// the whole point of the store, and a silent fallback to the shared
  /// plan would look like a passing run over the wrong corpus.
  #[test]
  fn a_project_with_its_own_plan_runs_it_instead_of_the_shared_one() {
    let runner = runner_with(vec!["smoke", "regression"]);
    let mut plans = FxHashMap::default();
    plans.insert("smoke".to_string(), plan_named("smoke-only"));
    runner.set_project_plans(plans);

    let shared = plan_named("shared");
    let runs = runner.project_runs().expect("projects");

    let smoke = runs.iter().find(|r| r.name == "smoke").expect("smoke run");
    assert_eq!(smoke.narrow(&shared).suites[0].name, "smoke-only");

    // And a project with no plan of its own still narrows the shared one.
    let regression = runs.iter().find(|r| r.name == "regression").expect("regression run");
    assert_eq!(regression.narrow(&shared).suites[0].name, "shared");
  }
}

#[cfg(test)]
mod project_filter_tests {
  use super::{absolute_path, select_projects, wildcard_matches};
  use crate::config::ProjectConfig;

  fn project(name: &str, default: Option<bool>) -> ProjectConfig {
    ProjectConfig {
      name: name.to_string(),
      default,
      ..Default::default()
    }
  }

  #[test]
  fn wildcards_match_the_whole_name() {
    assert!(wildcard_matches("slow*", "slow"));
    assert!(wildcard_matches("slow*", "slow-nightly"));
    assert!(wildcard_matches("*-nightly", "slow-nightly"));
    assert!(wildcard_matches("s*w*y", "slow-nightly"));
    assert!(!wildcard_matches("slow*", "very-slow"));
    assert!(!wildcard_matches("ab*b", "ab"));
    assert!(!wildcard_matches("*a*a", "a"));
  }

  #[test]
  fn no_filter_selects_default_projects_unless_asked_for_all() {
    let projects = [project("a", None), project("b", Some(false)), project("c", Some(true))];
    assert_eq!(select_projects(&projects, &[], false), Ok(vec![0, 2]));
    assert_eq!(select_projects(&projects, &[], true), Ok(vec![0, 1, 2]));
  }

  #[test]
  fn an_unknown_literal_name_is_an_error_even_beside_a_match() {
    let projects = [project("a", None), project("b", Some(false))];
    let names = ["B".to_string(), "zz".to_string()];
    assert_eq!(
      select_projects(&projects, &names, false),
      Err(r#"Project(s) "zz" not found. Available projects: "a", "b""#.to_string())
    );
  }

  /// A spec discovered outside the working directory reaches
  /// `filter_plan_for_project` as a `../..`-prefixed relative path.
  /// Making it absolute is not enough — the `..` components have to go,
  /// or the `testDir` prefix match fails and every project reports "no
  /// tests matched".
  #[test]
  fn an_out_of_tree_path_normalizes_before_it_is_compared() {
    let cwd = std::env::current_dir().expect("cwd");
    let resolved = absolute_path("../sibling-that-does-not-exist/specs/a.spec.ts");
    assert!(
      !resolved.components().any(|c| c.as_os_str() == ".."),
      "{} still carries `..`",
      resolved.display()
    );
    let expected = cwd
      .parent()
      .expect("cwd has a parent")
      .join("sibling-that-does-not-exist/specs/a.spec.ts");
    assert_eq!(resolved, expected);
    assert!(resolved.starts_with(absolute_path("../sibling-that-does-not-exist/specs")));
  }

  /// The other half: a bundler names a spec through its real path while
  /// `testDir` keeps the symlink the user wrote (`/var` -> `/private/var`
  /// on macOS). Both sides have to resolve the link or the prefix match
  /// fails on a path that exists.
  #[test]
  fn a_symlinked_test_dir_compares_equal_to_the_real_path() {
    let base = std::env::temp_dir().join(format!("ferri-abs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let real = base.join("real/specs");
    std::fs::create_dir_all(&real).expect("create dirs");
    let file = real.join("a.spec.ts");
    std::fs::write(&file, "").expect("write spec");

    let link = base.join("linked");
    #[cfg(unix)]
    std::os::unix::fs::symlink(base.join("real"), &link).expect("symlink");
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(base.join("real"), &link).expect("symlink");

    let via_link = absolute_path(&link.join("specs/a.spec.ts").to_string_lossy());
    let via_real = absolute_path(&file.to_string_lossy());
    assert_eq!(via_link, via_real);
    assert!(via_real.starts_with(absolute_path(&link.join("specs").to_string_lossy())));
    let _ = std::fs::remove_dir_all(&base);
  }
}
