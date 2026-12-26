//! What a host and the global hooks are asked for around a run and its projects.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::sync::{Arc, Mutex};

use ferrijs_test_runner::config::{CliOverrides, HostValue, ProjectConfig, ShardArg, TestConfig};
use ferrijs_test_runner::exit;
use ferrijs_test_runner::host::{HostFuture, RunStart, TestHost, WorkerHost, WorkerStart};
use ferrijs_test_runner::model::{
  SuiteDef, SuiteHookFn, TestCase, TestFailure, TestHooks, TestId, TestPlan, TestPlanBuilder,
};
use ferrijs_test_runner::reporter::{Reporter, ReporterEvent, RunStatus};
use ferrijs_test_runner::runner::TestRunner;

type Outcome = Result<(), TestFailure>;
type Log = Arc<Mutex<Vec<String>>>;

struct Events(Log);

#[async_trait::async_trait]
impl Reporter for Events {
  async fn on_event(&mut self, event: &ReporterEvent) {
    let line = match event {
      ReporterEvent::RunError { error, .. } => format!("error: {}", error.message),
      ReporterEvent::RunFinished { status, .. } if *status != RunStatus::Passed => format!("run {status:?}"),
      _ => return,
    };
    self.0.lock().unwrap().push(line);
  }
}

/// What the host reads out of a config, once.
struct Browser(String);

/// Writes down what it is asked, and refuses `refuses`.
struct Host {
  log: Log,
  refuses: &'static str,
}

impl Host {
  fn asked(&self, line: String) -> HostFuture<'_, Outcome> {
    let ended = if line == self.refuses {
      Err(TestFailure::msg(format!("no {line}")))
    } else {
      Ok(())
    };
    self.log.lock().unwrap().push(line);
    Box::pin(async move { ended })
  }
}

fn name(config: &TestConfig) -> &str {
  config.name.as_deref().unwrap_or("run")
}

impl TestHost for Host {
  fn worker_options(&self) -> &[&str] {
    &["browser"]
  }

  fn configure(&self, config: &mut TestConfig) -> Result<(), String> {
    let line = format!("configure {}", name(config));
    if line == self.refuses {
      return Err(format!("no {line}"));
    }
    self.log.lock().unwrap().push(line);
    let browser = config.use_options.get("browser").and_then(serde_json::Value::as_str);
    let port = config.project.as_ref().and_then(|project| project.other.get("port"));
    config.host = HostValue::new(Browser(format!(
      "{} {}",
      browser.unwrap_or("any"),
      port.cloned().unwrap_or_default()
    )));
    Ok(())
  }

  fn start_run<'a>(&'a self, run: RunStart<'a>) -> HostFuture<'a, Outcome> {
    let projects: Vec<&str> = run.projects.iter().map(|project| name(project)).collect();
    self
      .log
      .lock()
      .unwrap()
      .push(format!("projects {}", projects.join(",")));
    self.asked("start run".into())
  }

  fn end_run(&self) -> HostFuture<'_, Outcome> {
    self.asked("end run".into())
  }

  fn start_project<'a>(&'a self, project: &'a Arc<TestConfig>) -> HostFuture<'a, Outcome> {
    self.asked(format!("start {}", name(project)))
  }

  fn end_project<'a>(&'a self, project: &'a Arc<TestConfig>) -> HostFuture<'a, Outcome> {
    self.asked(format!("end {}", name(project)))
  }

  fn start_worker(&self, worker: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure> {
    let browser = worker.config.host.get::<Browser>().expect("configured");
    self.log.lock().unwrap().push(format!("worker {}", browser.0));
    Ok(Arc::new(Worker))
  }
}

struct Worker;
impl WorkerHost for Worker {}

fn plan(log: &Log, options: Option<serde_json::Value>) -> TestPlan {
  let mut builder = TestPlanBuilder::new();
  builder.add_suite(SuiteDef {
    id: "f".into(),
    name: "f".into(),
    file: "f".into(),
    ..SuiteDef::default()
  });
  let id = TestId {
    file: "f".into(),
    suite: Some("f".into()),
    name: "test".into(),
    ..TestId::default()
  };
  let log = Arc::clone(log);
  let mut case = TestCase::new(id, move |_| {
    log.lock().unwrap().push("test".into());
    async { Ok(()) }
  });
  case.use_options = options;
  builder.add_test(case);
  builder.build()
}

fn hooks(log: &Log, is_failing: bool) -> TestHooks {
  let hook = |line: &'static str, ended: Outcome| -> SuiteHookFn {
    let log = Arc::clone(log);
    Arc::new(move |_| {
      log.lock().unwrap().push(line.into());
      let ended = ended.clone();
      Box::pin(async move { ended })
    })
  };
  let setup = if is_failing {
    Err(TestFailure::msg("no database"))
  } else {
    Ok(())
  };
  TestHooks {
    global_setup_fns: vec![hook("setup", setup)],
    global_teardown_fns: vec![hook("teardown", Ok(()))],
  }
}

fn projects() -> TestConfig {
  serde_json::from_value(serde_json::json!({
    "workers": 1,
    "projects": [
      { "name": "shop", "dependencies": ["login"], "use": { "browser": "firefox" } },
      { "name": "login", "port": 3000 },
    ],
  }))
  .expect("a config")
}

/// Durations are kept below its folder, which would be the crate's own.
fn elsewhere(config: TestConfig) -> TestConfig {
  let dir = std::env::temp_dir().join("ferrijs-test-lifecycle");
  TestConfig {
    output_dir: dir.join("results"),
    config_dir: Some(dir),
    ..config
  }
}

async fn run(config: TestConfig, refuses: &'static str, is_setup_failing: bool) -> (i32, Vec<String>) {
  let log = Log::default();
  let mut runner = TestRunner::with_hooks(
    elsewhere(config),
    hooks(&log, is_setup_failing),
    CliOverrides::default(),
  );
  runner = runner.with_host(Arc::new(Host {
    log: Arc::clone(&log),
    refuses,
  }));
  let plan = plan(&log, None);
  runner.add_reporter(Box::new(Events(Arc::clone(&log))));
  let code = Box::pin(runner.run(plan)).await;
  let lines = log.lock().unwrap().clone();
  (code, lines)
}

#[tokio::test]
async fn a_run_is_set_up_once_around_all_of_its_projects() {
  let (code, lines) = run(projects(), "", false).await;
  assert_eq!(
    lines,
    [
      "configure run",
      "configure shop",
      "configure login",
      "projects login,shop",
      "start run",
      "setup",
      "start login",
      "start shop",
      "worker any 3000",
      "test",
      "worker firefox null",
      "test",
      "end shop",
      "end login",
      "teardown",
      "end run",
    ]
  );
  assert_eq!(code, exit::PASSED);
}

#[tokio::test]
async fn a_config_without_projects_is_the_one_project() {
  let (code, lines) = run(TestConfig::default(), "", false).await;
  let expected = "configure run|projects run|start run|setup|start run|worker any null|test|end run|teardown|end run";
  assert_eq!((code, lines.join("|").as_str()), (exit::PASSED, expected));
}

#[tokio::test]
async fn what_was_set_up_before_a_failure_is_torn_down_and_no_test_runs() {
  let (code, lines) = run(projects(), "start shop", false).await;
  assert_eq!(
    lines[4..],
    [
      "start run",
      "setup",
      "start login",
      "start shop",
      "end shop",
      "end login",
      "teardown",
      "end run",
      "error: no start shop",
      "run Failed",
    ]
  );
  assert_eq!(code, exit::INFRASTRUCTURE);

  let (code, lines) = run(projects(), "", true).await;
  assert_eq!(
    lines[4..],
    [
      "start run",
      "setup",
      "teardown",
      "end run",
      "error: global setup failed: no database",
      "run Failed",
    ]
  );
  assert_eq!(code, exit::FAILED);

  let (code, lines) = run(projects(), "start run", false).await;
  assert_eq!(
    lines[4..],
    ["start run", "end run", "error: no start run", "run Failed"]
  );
  assert_eq!(code, exit::INFRASTRUCTURE);
}

#[tokio::test]
async fn a_host_that_cannot_clean_up_fails_a_run_whose_tests_passed() {
  let (code, lines) = run(projects(), "end login", false).await;
  assert_eq!(
    lines[lines.len() - 5..],
    ["end login", "teardown", "end run", "error: no end login", "run Failed"]
  );
  assert_eq!(code, exit::INFRASTRUCTURE);
}

#[tokio::test]
async fn a_config_the_host_refuses_runs_nothing() {
  for refused in ["configure run", "configure shop"] {
    let (code, lines) = run(projects(), refused, false).await;
    assert_eq!(code, exit::USAGE, "{refused}");
    assert!(lines.iter().all(|line| line.starts_with("configure")), "{lines:?}");
  }
}

#[tokio::test]
async fn options_of_a_test_are_settled_for_its_worker() {
  let log = Log::default();
  let host = Host {
    log: Arc::clone(&log),
    refuses: "",
  };
  let mut runner = TestRunner::new(elsewhere(TestConfig::default()), CliOverrides::default()).with_host(Arc::new(host));
  let plan = plan(&log, Some(serde_json::json!({ "browser": "webkit" })));
  assert_eq!(Box::pin(runner.run(plan)).await, exit::PASSED);
  let lines = log.lock().unwrap().clone();
  let asked: Vec<&String> = lines
    .iter()
    .filter(|line| line.starts_with("configure") || line.starts_with("worker"))
    .collect();
  assert_eq!(asked, ["configure run", "configure run", "worker webkit null"]);
}

#[tokio::test]
async fn a_run_without_tests_fails_unless_another_shard_has_them() {
  let code = async |config: TestConfig| {
    let log = Log::default();
    let mut runner = TestRunner::new(elsewhere(config), CliOverrides::default());
    Box::pin(runner.run(plan(&log, None))).await
  };
  let none = TestConfig {
    config_grep: Some("nothing like it".into()),
    ..TestConfig::default()
  };
  assert_eq!(code(none.clone()).await, exit::FAILED);
  let mut in_project = none.clone();
  in_project.projects = vec![ProjectConfig {
    name: "one".into(),
    ..ProjectConfig::default()
  }];
  assert_eq!(code(in_project).await, exit::FAILED);
  let allowed = TestConfig {
    pass_with_no_tests: true,
    ..none
  };
  assert_eq!(code(allowed).await, exit::PASSED);
  for current in 1..=2 {
    let shard = TestConfig {
      shard: Some(ShardArg { current, total: 2 }),
      ..TestConfig::default()
    };
    assert_eq!(code(shard).await, exit::PASSED, "shard {current}");
  }
}

#[tokio::test]
async fn values_given_to_a_run_are_fixtures_of_all_its_projects() {
  use ferrijs_test_runner::fixture::ArcValue;

  let seen = Arc::new(Mutex::new(Vec::new()));
  let mut builder = TestPlanBuilder::new();
  let id = TestId {
    file: "f".into(),
    name: "test".into(),
    ..TestId::default()
  };
  builder.add_suite(SuiteDef {
    id: "f".into(),
    name: "f".into(),
    file: "f".into(),
    ..SuiteDef::default()
  });
  let id = TestId {
    suite: Some("f".into()),
    ..id
  };
  let log = Arc::clone(&seen);
  builder.add_test(TestCase::new(id, move |pool| {
    let log = Arc::clone(&log);
    async move {
      let port = pool.get::<u16>("port").await?;
      log.lock().unwrap().push(*port);
      Ok(())
    }
  }));
  let values = [("port".to_owned(), Arc::new(8080_u16) as ArcValue)];
  let mut runner =
    TestRunner::new(elsewhere(projects()), CliOverrides::default()).with_global_values(values.into_iter().collect());
  assert_eq!(Box::pin(runner.run(builder.build())).await, exit::PASSED);
  assert_eq!(*seen.lock().unwrap(), [8080, 8080]);
}
