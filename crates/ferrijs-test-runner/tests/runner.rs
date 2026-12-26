//! What the runner does around the tests it runs: scopes, groups, retries, time and hosts.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrijs_test_runner::config::{CliOverrides, ProjectConfig, Retries, RetryStrategy, TestConfig};
use ferrijs_test_runner::dispatcher::TestAssignment;
use ferrijs_test_runner::fixture::{FixtureDef, FixturePool, FixtureScope};
use ferrijs_test_runner::host::{
  AttemptEnd, AttemptHost, AttemptStart, FixtureDefs, HostFuture, TestHost, WorkerHost, WorkerStart,
};
use ferrijs_test_runner::model::{
  Attachment, AttachmentBody, HookDef, HookKind, SuiteDef, SuiteMode, TestCase, TestFailure, TestId, TestInfo,
  TestOutcome, TestPlan, TestPlanBuilder, TestStatus,
};
use ferrijs_test_runner::reporter::{Reporter, ReporterEvent};
use ferrijs_test_runner::runner::TestRunner;
use ferrijs_test_runner::worker::WarmWorker;

type Outcome = Result<(), TestFailure>;

/// What happened, in order.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
  fn say(&self, line: impl Into<String>) {
    self.0.lock().unwrap().push(line.into());
  }

  fn lines(&self) -> Vec<String> {
    self.0.lock().unwrap().clone()
  }
}

struct Results(Arc<Mutex<Vec<Arc<TestOutcome>>>>, Log);

#[async_trait::async_trait]
impl Reporter for Results {
  async fn on_event(&mut self, event: &ReporterEvent) {
    match event {
      ReporterEvent::TestFinished { outcome } => self.0.lock().unwrap().push(Arc::clone(outcome)),
      ReporterEvent::RunError { error, .. } => self.1.say(format!("run error: {}", error.message)),
      _ => {},
    }
  }
}

/// A plan of one file, with what its tests and hooks do written to a log.
#[derive(Default)]
struct Spec {
  builder: TestPlanBuilder,
  log: Log,
}

impl Spec {
  fn new() -> Self {
    let mut spec = Self::default();
    spec.builder.add_suite(SuiteDef {
      id: "f".into(),
      name: "f".into(),
      file: "f".into(),
      ..SuiteDef::default()
    });
    spec
  }

  fn describe(&mut self, id: &str, parent: &str, mode: Option<SuiteMode>) {
    self.builder.add_suite(SuiteDef {
      id: id.into(),
      parent: Some(parent.into()),
      name: id.into(),
      label: id.into(),
      file: "f".into(),
      mode,
    });
  }

  fn suite_hook(&mut self, suite: &str, is_before: bool, run: impl Fn() -> Outcome + Send + Sync + 'static) {
    let (log, name) = (self.log.clone(), if is_before { "beforeAll" } else { "afterAll" });
    let line = format!("{suite} {name}");
    let call: ferrijs_test_runner::model::SuiteHookFn = Arc::new(move |_| {
      log.say(line.clone());
      let ended = run();
      Box::pin(async move { ended })
    });
    self.builder.add_hook(HookDef {
      suite_id: suite.into(),
      kind: if is_before {
        HookKind::BeforeAll(call)
      } else {
        HookKind::AfterAll(call)
      },
    });
  }

  fn each_hook(
    &mut self,
    suite: &str,
    is_before: bool,
    run: impl Fn(&TestInfo) -> (String, Outcome) + Send + Sync + 'static,
  ) {
    let log = self.log.clone();
    let call: ferrijs_test_runner::model::HookFn = Arc::new(move |_, info| {
      let (line, ended) = run(&info);
      log.say(line);
      Box::pin(async move { ended })
    });
    self.builder.add_hook(HookDef {
      suite_id: suite.into(),
      kind: if is_before {
        HookKind::BeforeEach(call)
      } else {
        HookKind::AfterEach(call)
      },
    });
  }

  fn case<F>(&self, suite: &str, name: &str, body: impl Fn(FixturePool) -> F + Send + Sync + 'static) -> TestCase
  where
    F: Future<Output = Outcome> + Send + 'static,
  {
    let id = TestId {
      file: "f".into(),
      suite: Some(suite.into()),
      name: name.into(),
      ..TestId::default()
    };
    let (log, line) = (self.log.clone(), name.to_owned());
    TestCase::new(id, move |pool| {
      log.say(line.clone());
      body(pool)
    })
  }

  fn passes(&mut self, suite: &str, name: &str) {
    let case = self.case(suite, name, |_| async { Ok(()) });
    self.builder.add_test(case);
  }

  fn fails(&mut self, suite: &str, name: &str, times: u32) {
    let left = AtomicU32::new(times);
    let case = self.case(suite, name, move |_| {
      let fails = left
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
        .is_ok();
      async move { if fails { Err(TestFailure::msg("no")) } else { Ok(()) } }
    });
    self.builder.add_test(case);
  }

  fn run(self, config: TestConfig) -> Running {
    self.run_on(config, None, FixtureDefs::default())
  }

  fn run_on(self, config: TestConfig, host: Option<Arc<dyn TestHost>>, fixtures: FixtureDefs) -> Running {
    Box::pin(run(self.builder.build(), self.log, config, host, fixtures))
  }
}

type Running = std::pin::Pin<Box<dyn Future<Output = Ran>>>;

struct Ran {
  code: i32,
  log: Vec<String>,
  results: Vec<Arc<TestOutcome>>,
}

impl Ran {
  /// Every attempt as `name#attempt status`, in the order they were reported.
  fn attempts(&self) -> Vec<String> {
    let of = |outcome: &Arc<TestOutcome>| {
      let status = format!("{:?}", outcome.status).to_lowercase();
      format!("{}#{} {status}", outcome.test_id.name, outcome.attempt)
    };
    self.results.iter().map(of).collect()
  }

  fn result(&self, name: &str) -> &TestOutcome {
    self
      .results
      .iter()
      .find(|outcome| outcome.test_id.name == name)
      .unwrap()
  }
}

fn config() -> TestConfig {
  TestConfig {
    workers: Some(1),
    reporter: Vec::new(),
    timeout: 5_000,
    output_dir: std::env::temp_dir().join("ferrijs-test-runner"),
    // Durations are kept below it, which would be the crate's own folder.
    config_dir: Some(std::env::temp_dir().join("ferrijs-test-runner")),
    ..TestConfig::default()
  }
}

async fn run(
  plan: TestPlan,
  log: Log,
  config: TestConfig,
  host: Option<Arc<dyn TestHost>>,
  fixtures: FixtureDefs,
) -> Ran {
  let results = Arc::default();
  let mut runner = TestRunner::new(config, CliOverrides::default()).with_fixtures(fixtures);
  if let Some(host) = host {
    runner = runner.with_host(host);
  }
  runner.add_reporter(Box::new(Results(Arc::clone(&results), log.clone())));
  let code = tokio::time::timeout(Duration::from_secs(20), Box::pin(runner.run(plan)))
    .await
    .expect("the run ends");
  let results = results.lock().unwrap().clone();
  Ran {
    code,
    log: log.lines(),
    results,
  }
}

fn never() -> impl Future<Output = Outcome> + Send {
  std::future::pending()
}

#[tokio::test]
async fn scopes_are_entered_and_left_around_their_tests_in_the_order_they_are_written() {
  let mut spec = Spec::new();
  for (id, parent) in [("outer", "f"), ("inner", "outer")] {
    spec.describe(id, parent, None);
  }
  for suite in ["f", "outer", "inner"] {
    spec.suite_hook(suite, true, || Ok(()));
    spec.suite_hook(suite, false, || Ok(()));
  }
  for (suite, name) in [
    ("f", "one"),
    ("outer", "two"),
    ("inner", "three"),
    ("outer", "four"),
    ("f", "five"),
  ] {
    spec.passes(suite, name);
  }
  let ran = spec.run(config()).await;
  assert_eq!(ran.code, 0);
  assert_eq!(
    ran.log,
    [
      "f beforeAll",
      "one",
      "outer beforeAll",
      "two",
      "inner beforeAll",
      "three",
      "inner afterAll",
      "four",
      "outer afterAll",
      "five",
      "f afterAll"
    ]
  );
}

#[tokio::test]
async fn a_serial_scope_is_tried_again_as_a_whole() {
  let mut spec = Spec::new();
  spec.describe("chain", "f", Some(SuiteMode::Serial));
  spec.suite_hook("chain", true, || Ok(()));
  spec.suite_hook("chain", false, || Ok(()));
  spec.passes("chain", "s1");
  spec.fails("chain", "s2", 1);
  spec.passes("chain", "s3");
  spec.passes("f", "after");
  let ran = spec
    .run(TestConfig {
      retries: 1.into(),
      ..config()
    })
    .await;
  assert_eq!(ran.code, 0, "{:?}", ran.attempts());
  assert_eq!(
    ran.attempts(),
    [
      "s1#1 passed",
      "s2#1 failed",
      "s3#1 skipped",
      "s1#2 passed",
      "s2#2 passed",
      "s3#2 passed",
      "after#1 passed"
    ]
  );
  let hooks = |name: &str| ran.log.iter().filter(|line| *line == name).count();
  assert_eq!((hooks("chain beforeAll"), hooks("chain afterAll")), (2, 2));
}

#[tokio::test]
async fn a_failing_before_all_fails_its_first_test_and_skips_the_rest() {
  let mut spec = Spec::new();
  spec.describe("bad", "f", None);
  spec.suite_hook("bad", true, || Err(TestFailure::msg("all")));
  spec.suite_hook("bad", false, || Ok(()));
  spec.passes("bad", "x1");
  spec.passes("bad", "x2");
  spec.passes("f", "other");
  let ran = spec.run(config()).await;
  assert_eq!(ran.code, 1, "a test that could not run is a failure of the run");
  assert_eq!(ran.result("x1").status, TestStatus::Failed);
  assert_eq!(ran.result("x1").error.as_ref().unwrap().message, "all");
  assert_eq!(ran.result("x2").status, TestStatus::Skipped);
  assert_eq!(ran.result("other").status, TestStatus::Passed);
  assert_eq!(ran.log, ["bad beforeAll", "bad afterAll", "other"]);
}

#[tokio::test]
async fn a_failing_after_all_fails_the_last_test_of_its_scope() {
  let mut spec = Spec::new();
  spec.describe("bad", "f", None);
  spec.suite_hook("bad", false, || Err(TestFailure::msg("late")));
  spec.passes("bad", "x1");
  spec.passes("bad", "x2");
  let ran = spec.run(config()).await;
  assert_eq!(ran.code, 1);
  assert_eq!(ran.attempts(), ["x1#1 passed", "x2#1 failed"]);
  assert_eq!(ran.result("x2").errors.len(), 1);
}

#[tokio::test]
async fn a_failing_before_each_keeps_the_body_from_running_and_no_other_hook() {
  let mut spec = Spec::new();
  spec.each_hook("f", true, |_| ("bad".into(), Err(TestFailure::msg("no"))));
  spec.each_hook("f", true, |_| ("second".into(), Ok(())));
  spec.each_hook("f", false, |info| {
    let messages: Vec<String> = info.all_errors().into_iter().map(|error| error.message).collect();
    (
      format!("after {:?} {messages:?}", info.progress.status().unwrap()),
      Ok(()),
    )
  });
  spec.passes("f", "never");
  let ran = spec.run(config()).await;
  assert_eq!(ran.log, ["bad", "second", "after Failed [\"no\"]"]);
  assert_eq!(ran.result("never").errors.len(), 1, "the error is reported once");
}

#[tokio::test]
async fn a_test_that_times_out_still_cleans_up_and_costs_its_worker() {
  let mut spec = Spec::new();
  let down = spec.log.clone();
  let fixture = FixtureDef {
    name: "thing".into(),
    scope: FixtureScope::Test,
    dependencies: Vec::new(),
    setup: Arc::new(|_| Box::pin(async { Ok(Arc::new(1_u32) as ferrijs_test_runner::fixture::ArcValue) })),
    teardown: Some(Arc::new(move |_| {
      down.say("down");
      Box::pin(async { Ok(()) })
    })),
    timeout: Duration::from_secs(5),
    auto: false,
  };
  spec.each_hook("f", false, |info| {
    (format!("after {:?}", info.progress.status().unwrap()), Ok(()))
  });
  let mut stuck = spec.case("f", "stuck", |pool| async move {
    pool.get::<u32>("thing").await?;
    never().await
  });
  stuck.timeout = Some(Duration::from_millis(60));
  spec.builder.add_test(stuck);
  spec.passes("f", "next");
  let fixtures = std::iter::once(("thing".to_owned(), fixture)).collect();
  let ran = spec.run_on(config(), None, fixtures).await;
  assert_eq!(ran.log, ["stuck", "after TimedOut", "down", "next", "after Passed"]);
  assert_eq!(ran.result("stuck").status, TestStatus::TimedOut);
  assert_ne!(ran.result("stuck").worker_index, ran.result("next").worker_index);
  assert_eq!(ran.result("stuck").parallel_index, ran.result("next").parallel_index);
}

#[tokio::test]
async fn retries_go_by_what_the_failure_was() {
  let rules: Retries =
    serde_json::from_value(serde_json::json!([{ "count": 2, "condition": { "regExp": "^no$" } }])).unwrap();
  let mut spec = Spec::new();
  spec.fails("f", "covered", 2);
  let other = spec.case("f", "other", |_| async { Err(TestFailure::msg("something else")) });
  spec.builder.add_test(other);
  let ran = spec
    .run(TestConfig {
      retries: rules,
      ..config()
    })
    .await;
  let count = |name: &str| {
    ran
      .results
      .iter()
      .filter(|outcome| outcome.test_id.name == name)
      .count()
  };
  assert_eq!((count("covered"), count("other")), (3, 1));
  let other = ran.result("other");
  assert_eq!(
    (other.attempt, other.max_attempts),
    (1, 1),
    "a reporter sees that it was the last"
  );
}

#[tokio::test]
async fn isolated_retries_wait_for_everything_else_and_run_one_at_a_time() {
  let mut spec = Spec::new();
  let running = Arc::new(AtomicU32::new(0));
  for index in 0..4 {
    let running = Arc::clone(&running);
    let failed = AtomicU32::new(0);
    let mut case = spec.case("f", &format!("t{index}"), move |_| {
      let is_first = failed.fetch_add(1, Ordering::SeqCst) == 0;
      let running = Arc::clone(&running);
      async move {
        if is_first {
          return Err(TestFailure::msg("no"));
        }
        let others = running.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(20)).await;
        running.fetch_sub(1, Ordering::SeqCst);
        if others == 0 {
          Ok(())
        } else {
          Err(TestFailure::msg("not alone"))
        }
      }
    });
    case.id.line = Some(index);
    spec.builder.add_test(case);
  }
  let ran = spec
    .run(TestConfig {
      retries: 1.into(),
      retry_strategy: RetryStrategy::Isolated,
      workers: Some(4),
      fully_parallel: true,
      ..config()
    })
    .await;
  assert_eq!(ran.code, 0, "{:?}", ran.attempts());
}

#[tokio::test]
async fn the_global_timeout_cuts_tests_short_and_the_run_still_ends_in_order() {
  let mut spec = Spec::new();
  spec.suite_hook("f", false, || Ok(()));
  spec.each_hook("f", false, |_| ("afterEach".into(), Ok(())));
  let stuck = spec.case("f", "stuck", |_| never());
  spec.builder.add_test(stuck);
  spec.passes("f", "never");
  let ran = spec
    .run(TestConfig {
      global_timeout: 100,
      ..config()
    })
    .await;
  assert_eq!(ran.code, 1);
  assert_eq!(ran.attempts(), ["stuck#1 interrupted"]);
  assert_eq!(ran.log, ["stuck", "afterEach", "f afterAll"]);
}

#[tokio::test]
async fn max_failures_counts_tests_and_not_attempts() {
  let mut spec = Spec::new();
  spec.fails("f", "flaky", 1);
  spec.fails("f", "broken", 9);
  spec.passes("f", "never");
  let ran = spec
    .run(TestConfig {
      retries: 1.into(),
      max_failures: 1,
      ..config()
    })
    .await;
  assert!(
    ran.attempts().contains(&"flaky#2 passed".to_owned()),
    "{:?}",
    ran.attempts()
  );
  assert!(
    ran.attempts().contains(&"broken#2 failed".to_owned()),
    "{:?}",
    ran.attempts()
  );
}

/// The projects are under way together, and take turns at the one worker there is.
#[tokio::test]
async fn max_failures_is_for_all_projects_together() {
  let project = |name: &str| ProjectConfig {
    name: name.to_owned(),
    ..ProjectConfig::default()
  };
  let mut spec = Spec::new();
  for name in ["a", "b", "c"] {
    spec.fails("f", name, 9);
  }
  let ran = spec
    .run(TestConfig {
      projects: vec![project("one"), project("two")],
      max_failures: 1,
      ..config()
    })
    .await;
  assert_eq!(ran.attempts().len(), 1, "{:?}", ran.attempts());
}

/// A host that writes down everything it is asked.
struct Recorder {
  log: Log,
  refuses: Option<&'static str>,
  survives: bool,
}

struct RecorderWorker {
  log: Log,
  name: String,
  survives: bool,
}

struct RecorderAttempt {
  log: Log,
  name: String,
}

impl TestHost for Recorder {
  fn worker_options(&self) -> &[&str] {
    &["device"]
  }

  fn start_worker(&self, worker: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure> {
    let device = worker
      .config
      .use_options
      .get("device")
      .and_then(|device| device.as_str());
    let device = device.unwrap_or("none").to_owned();
    if self.refuses == Some(device.as_str()) {
      return Err(TestFailure::msg(format!("no such device: {device}")));
    }
    self.log.say(format!("start {device}"));
    Ok(Arc::new(RecorderWorker {
      log: self.log.clone(),
      name: device,
      survives: self.survives,
    }))
  }
}

impl WorkerHost for RecorderWorker {
  fn start_attempt(&self, attempt: &AttemptStart<'_>) -> Option<Arc<dyn AttemptHost>> {
    Some(Arc::new(RecorderAttempt {
      log: self.log.clone(),
      name: attempt.test.id.name.clone(),
    }))
  }

  fn survives(&self, _status: TestStatus) -> bool {
    self.survives
  }

  fn close(&self) -> HostFuture<'_, Outcome> {
    self.log.say(format!("close {}", self.name));
    Box::pin(async { Ok(()) })
  }
}

impl AttemptHost for RecorderAttempt {
  fn prepare<'a>(&'a self, _pool: &'a FixturePool) -> HostFuture<'a, Outcome> {
    self.log.say(format!("prepare {}", self.name));
    Box::pin(async { Ok(()) })
  }

  fn body_ended<'a>(&'a self, _pool: &'a FixturePool, end: AttemptEnd<'a>) -> HostFuture<'a, ()> {
    self.log.say(format!("ended {:?}", end.status));
    Box::pin(async {})
  }

  fn describe_timeout(&self) -> Option<String> {
    Some("waiting for the device".into())
  }

  fn finish<'a>(&'a self, _pool: &'a FixturePool, end: AttemptEnd<'a>) -> HostFuture<'a, Vec<Attachment>> {
    self.log.say(format!("finish {:?}", end.status));
    Box::pin(async {
      vec![Attachment {
        name: "recording".into(),
        content_type: "text/plain".into(),
        body: AttachmentBody::Bytes(b"x".to_vec()),
        step_id: None,
      }]
    })
  }
}

fn recorder(spec: &Spec, refuses: Option<&'static str>, survives: bool) -> Arc<dyn TestHost> {
  Arc::new(Recorder {
    log: spec.log.clone(),
    refuses,
    survives,
  })
}

#[tokio::test]
async fn a_host_is_asked_at_each_point_of_an_attempt() {
  let mut spec = Spec::new();
  spec.each_hook("f", true, |_| ("beforeEach".into(), Ok(())));
  spec.each_hook("f", false, |_| ("afterEach".into(), Err(TestFailure::msg("late"))));
  spec.passes("f", "body");
  let host = recorder(&spec, None, false);
  let ran = spec.run_on(config(), Some(host), FixtureDefs::default()).await;
  assert_eq!(
    ran.log,
    [
      "start none",
      "prepare body",
      "beforeEach",
      "body",
      "ended Passed",
      "afterEach",
      "finish Failed",
      "close none"
    ]
  );
  assert_eq!(ran.result("body").attachments.len(), 1);
}

#[tokio::test]
async fn a_host_adds_to_what_a_timeout_says() {
  let mut spec = Spec::new();
  let mut stuck = spec.case("f", "stuck", |_| never());
  stuck.timeout = Some(Duration::from_millis(40));
  spec.builder.add_test(stuck);
  let host = recorder(&spec, None, false);
  let ran = spec.run_on(config(), Some(host), FixtureDefs::default()).await;
  let message = &ran.result("stuck").error.as_ref().unwrap().message;
  assert!(message.contains("waiting for the device"), "{message}");
}

#[tokio::test]
async fn tests_that_need_other_worker_options_get_a_worker_of_their_own() {
  let mut spec = Spec::new();
  for (suite, device) in [("f", None), ("phone", Some("phone")), ("gone", Some("gone"))] {
    if suite != "f" {
      spec.describe(suite, "f", None);
    }
    for index in 0..2 {
      let mut case = spec.case(suite, &format!("{suite}{index}"), |_| async { Ok(()) });
      case.use_options = device.map(|device| serde_json::json!({ "device": device, "other": index }));
      spec.builder.add_test(case);
    }
  }
  let host = recorder(&spec, Some("gone"), false);
  let ran = spec.run_on(config(), Some(host), FixtureDefs::default()).await;
  let starts: Vec<&String> = ran.log.iter().filter(|line| line.starts_with("start")).collect();
  assert_eq!(starts, ["start none", "start phone"]);
  assert_eq!(ran.code, 1);
  let refused = ran.result("gone0");
  assert_eq!(refused.error.as_ref().unwrap().message, "no such device: gone");
  assert_eq!(ran.results.len(), 6, "every test has a result");
}

#[tokio::test]
async fn a_worker_ends_with_a_failure_unless_its_host_survives_it() {
  for (survives, workers) in [(false, 2), (true, 1)] {
    let mut spec = Spec::new();
    spec.fails("f", "bad", 1);
    spec.passes("f", "good");
    let host = recorder(&spec, None, survives);
    let ran = spec.run_on(config(), Some(host), FixtureDefs::default()).await;
    let starts = ran.log.iter().filter(|line| line.starts_with("start")).count();
    assert_eq!(starts, workers, "{:?}", ran.log);
    assert_eq!(ran.result("good").status, TestStatus::Passed);
  }
}

#[tokio::test]
async fn global_teardown_runs_after_a_failure_and_reports_its_own() {
  let mut spec = Spec::new();
  spec.fails("f", "bad", 1);
  let log = spec.log.clone();
  let plan = spec.builder.build();
  let results = Arc::default();
  let mut hooks = ferrijs_test_runner::model::TestHooks::default();
  let up = log.clone();
  hooks.global_setup_fns.push(Arc::new(move |_| {
    up.say("setup");
    Box::pin(async { Ok(()) })
  }));
  let down = log.clone();
  hooks.global_teardown_fns.push(Arc::new(move |_| {
    down.say("teardown");
    Box::pin(async { Err(TestFailure::msg("left behind")) })
  }));
  let mut runner = TestRunner::with_hooks(config(), hooks, CliOverrides::default());
  runner.add_reporter(Box::new(Results(results, log.clone())));
  assert_eq!(runner.run(plan).await, ferrijs_test_runner::exit::INFRASTRUCTURE);
  assert_eq!(
    log.lines(),
    [
      "setup",
      "bad",
      "teardown",
      "run error: global teardown failed: left behind"
    ]
  );
}

#[tokio::test]
async fn a_warm_worker_keeps_what_its_tests_share_until_it_is_shut_down() {
  let mut spec = Spec::new();
  spec.suite_hook("f", true, || Ok(()));
  spec.suite_hook("f", false, || Ok(()));
  spec.passes("f", "one");
  spec.fails("f", "two", 1);
  let host = recorder(&spec, None, true);
  let log = spec.log.clone();
  let plan = spec.builder.build();
  let tests: Vec<TestAssignment> = plan.suites[0]
    .tests
    .iter()
    .map(|test| TestAssignment {
      test: test.clone(),
      attempt: 1,
      scope: Arc::clone(&plan.suites[0].scope),
    })
    .collect();
  let config = Arc::new(TestConfig {
    retries: 1.into(),
    ..config()
  });
  let mut worker = WarmWorker::new(3, &config, FixtureDefs::default(), Some(Arc::clone(&host)), None, None).unwrap();
  assert!(worker.suits(&tests[0]));
  let mut other = tests[0].clone();
  other.test.use_options = Some(serde_json::json!({ "device": "phone" }));
  assert!(!worker.suits(&other), "it was made without a device");

  let one = Box::pin(worker.run_test(&tests[0])).await;
  assert_eq!((one.outcome.status, one.outcome.worker_index), (TestStatus::Passed, 3));
  let two = Box::pin(worker.run_test(&tests[1])).await;
  assert!(two.should_retry && !two.is_spent, "its host survives a failure");
  assert_eq!(Box::pin(worker.shut_down()).await, Vec::<String>::new());
  let hooks: Vec<String> = log
    .lines()
    .into_iter()
    .filter(|line| line.contains("All") || line.contains("close"))
    .collect();
  assert_eq!(hooks, ["f beforeAll", "f afterAll", "close none"]);
}

/// Keeps the counts it is told.
#[derive(Clone, Default)]
struct Counting(Arc<Mutex<Vec<usize>>>);

impl TestHost for Counting {
  fn start_worker(&self, _: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure> {
    Ok(Arc::new(self.clone()))
  }
}

impl WorkerHost for Counting {
  fn expect_tests(&self, count: usize) {
    self.0.lock().unwrap().push(count);
  }
}

#[tokio::test]
async fn a_warm_worker_tells_its_host_how_many_tests_to_be_ready_for() {
  let mut spec = Spec::new();
  spec.passes("f", "one");
  let plan = spec.builder.build();
  let test = TestAssignment {
    test: plan.suites[0].tests[0].clone(),
    attempt: 1,
    scope: Arc::clone(&plan.suites[0].scope),
  };
  let host = Counting::default();
  for expected in [None, Some(2)] {
    let worker = WarmWorker::new(
      0,
      &Arc::new(config()),
      FixtureDefs::default(),
      Some(Arc::new(host.clone())),
      None,
      None,
    );
    let mut worker = worker.unwrap();
    if let Some(count) = expected {
      worker = worker.with_expected_tests(count);
    }
    Box::pin(worker.run_test(&test)).await;
    Box::pin(worker.shut_down()).await;
  }
  assert_eq!(*host.0.lock().unwrap(), [0, 2]);
}

/// Refuses a device that is told not to be there.
struct Picky;

impl TestHost for Picky {
  fn worker_options(&self) -> &[&str] {
    &["device"]
  }

  fn configure(&self, config: &mut TestConfig) -> Result<(), String> {
    if config.use_options.contains_key("noDevice") {
      return Err("no device".to_owned());
    }
    Ok(())
  }

  fn start_worker(&self, _: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure> {
    Ok(Arc::new(Counting::default()))
  }
}

#[tokio::test]
async fn a_warm_worker_leaves_a_scope_when_told_and_goes_on_under_another_config() {
  let mut spec = Spec::new();
  let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
  spec.builder.add_suite(SuiteDef {
    id: "g".into(),
    name: "g".into(),
    file: "g".into(),
    ..SuiteDef::default()
  });
  for suite in ["f", "g"] {
    spec.suite_hook(suite, true, || Ok(()));
    spec.suite_hook(suite, false, move || match suite {
      "f" => Err(TestFailure::msg("f is stuck")),
      _ => Ok(()),
    });
    let seen = Arc::clone(&seen);
    let id = TestId {
      file: suite.into(),
      suite: Some(suite.into()),
      name: "t".into(),
      ..TestId::default()
    };
    let mut case = TestCase::new(id, move |pool| {
      let info = pool.try_get_cached::<TestInfo>("test_info").unwrap();
      let config = info.config_snapshot.clone().unwrap();
      let url = format!("{} {}", config.use_options["url"], config.use_options["device"]);
      let dir = info.output_dir.parent().unwrap().file_name().unwrap();
      seen.lock().unwrap().push((url, dir.display().to_string()));
      async { Ok(()) }
    });
    case.use_options = Some(serde_json::json!({ "device": "phone" }));
    spec.builder.add_test(case);
  }
  let log = spec.log.clone();
  let plan = spec.builder.build();
  let tests: Vec<TestAssignment> = plan
    .suites
    .iter()
    .flat_map(|suite| suite.tests.iter().map(|test| (test, &suite.scope)))
    .map(|(test, scope)| TestAssignment {
      test: test.clone(),
      attempt: 1,
      scope: Arc::clone(scope),
    })
    .collect();
  let under = |options: serde_json::Value, dir: &str| {
    Arc::new(TestConfig {
      use_options: options.as_object().unwrap().clone(),
      output_dir: std::env::temp_dir().join(dir),
      ..config()
    })
  };
  let first = under(serde_json::json!({ "url": "a" }), "one");
  let made = WarmWorker::new(
    0,
    &first,
    FixtureDefs::default(),
    Some(Arc::new(Picky)),
    None,
    Some(&tests[0]),
  );
  let mut worker = made.unwrap();
  Box::pin(worker.run_test(&tests[0])).await;
  let second = under(serde_json::json!({ "url": "b" }), "two");
  worker.set_config(&second).unwrap();
  let refused = worker.set_config(&under(serde_json::json!({ "noDevice": true }), "three"));
  assert!(refused.unwrap_err().message.contains("no device"));
  assert!(worker.suits(&tests[1]), "it is still the worker of a phone");
  Box::pin(worker.run_test(&tests[1])).await;
  let expected = [("\"a\" \"phone\"", "one"), ("\"b\" \"phone\"", "two")];
  let expected = expected.map(|(url, dir)| (url.to_owned(), dir.to_owned()));
  assert_eq!(*seen.lock().unwrap(), expected);

  assert_eq!(worker.active_scopes(), 2, "{:?}", log.lines());
  assert_eq!(Box::pin(worker.finish_scope("nobody")).await, [""; 0]);
  let key = &tests[0].scope.key;
  assert_eq!(Box::pin(worker.finish_scope(key)).await, ["f is stuck"]);
  assert_eq!(Box::pin(worker.finish_scope(key)).await, [""; 0], "once");
  assert_eq!(worker.active_scopes(), 1);
  assert_eq!(Box::pin(worker.shut_down()).await, [""; 0]);
  let hooks = ["f beforeAll", "g beforeAll", "f afterAll", "g afterAll"];
  assert_eq!(log.lines(), hooks);
}

#[tokio::test(flavor = "multi_thread")]
async fn isolated_retries_all_run_however_the_workers_leave() {
  for round in 0..100 {
    let mut spec = Spec::new();
    for index in 0..6 {
      let failed = AtomicU32::new(0);
      let is_flaky = index < 2;
      let mut case = spec.case("f", &format!("t{index}"), move |_| {
        let fails = is_flaky && failed.fetch_add(1, Ordering::SeqCst) == 0;
        async move {
          if fails {
            return Err(TestFailure::msg("no"));
          }
          tokio::time::sleep(Duration::from_millis(if is_flaky { 0 } else { 5 })).await;
          Ok(())
        }
      });
      case.id.line = Some(index);
      spec.builder.add_test(case);
    }
    let ran = spec
      .run(TestConfig {
        retries: 1.into(),
        retry_strategy: RetryStrategy::Isolated,
        workers: Some(3),
        fully_parallel: true,
        ..config()
      })
      .await;
    assert_eq!(
      (ran.code, ran.attempts().len()),
      (0, 8),
      "round {round}: {:?}",
      ran.attempts()
    );
  }
}
