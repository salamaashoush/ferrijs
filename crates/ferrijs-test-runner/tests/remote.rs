//! Tests of a plan that something else runs: they are selected, counted and stopped as all
//! others are.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrijs_test_runner::config::{CliOverrides, ProjectConfig, TestConfig};
use ferrijs_test_runner::exit;
use ferrijs_test_runner::model::{
  SuiteDef, TestCase, TestFailure, TestId, TestOutcome, TestPlan, TestPlanBuilder, TestStatus,
};
use ferrijs_test_runner::remote::{RemoteRun, RemoteTests};
use ferrijs_test_runner::reporter::{Reporter, ReporterEvent, RunStatus};
use ferrijs_test_runner::runner::TestRunner;

type Log = Arc<Mutex<Vec<String>>>;

struct Events(Log);

#[async_trait::async_trait]
impl Reporter for Events {
  async fn on_event(&mut self, event: &ReporterEvent) {
    let line = match event {
      ReporterEvent::RunStarted { total_tests, .. } => format!("start {total_tests}"),
      ReporterEvent::TestStarted {
        test_id,
        project,
        worker_id,
        ..
      } => format!("{project}/{} on {worker_id}", test_id.name),
      ReporterEvent::TestFinished { outcome } => format!(
        "{}/{} {:?} on {}",
        outcome.project_name, outcome.test_id.name, outcome.status, outcome.worker_index
      ),
      ReporterEvent::RunError { error, .. } => format!("error: {}", error.message),
      ReporterEvent::RunFinished {
        total,
        passed,
        failed,
        flaky,
        status,
        ..
      } => format!(
        "end {total}: {passed} passed {failed} failed {flaky} flaky {}",
        status.as_str()
      ),
      _ => return,
    };
    self.0.lock().unwrap().push(line);
  }
}

/// How the other side goes about it.
#[derive(Clone, Copy, PartialEq)]
enum Way {
  Good,
  Forgets,
  Refuses,
  Panics,
  Hangs,
  /// The first try of each fails.
  Retries,
  /// Each fails, for as long as it is not told to stop.
  Fails,
}

struct Harness {
  way: Way,
  asked: Log,
}

#[async_trait::async_trait]
impl RemoteTests for Harness {
  async fn run(&self, run: RemoteRun) -> Result<(), String> {
    let names: Vec<&str> = run.tests.iter().map(|test| test.name.as_str()).collect();
    let asked = format!("{}[{}] x{}", run.project, names.join(","), run.workers);
    self.asked.lock().unwrap().push(asked);
    assert!(run.tests.len() >= run.ids().len());
    match self.way {
      Way::Refuses => return Err("no such binary".to_owned()),
      Way::Panics => panic!("a harness gone wrong"),
      Way::Hangs => std::future::pending().await,
      _ => {},
    }
    // A run of its own, whose start and end are not this one's.
    run.events.tell(ReporterEvent::RunFinished {
      total: 9,
      passed: 9,
      failed: 0,
      skipped: 0,
      flaky: 0,
      duration: Duration::ZERO,
      status: RunStatus::Passed,
    });
    let skipped = usize::from(self.way == Way::Forgets);
    for test in run.tests.iter().skip(skipped) {
      if run.stop.is_requested() {
        break;
      }
      let tries = if self.way == Way::Retries { 2 } else { 1 };
      for attempt in 1..=tries {
        run.events.tell(ReporterEvent::TestStarted {
          test_id: test.clone(),
          project: "theirs".to_owned(),
          attempt,
          tags: Vec::new(),
          worker_id: 0,
        });
        let has_failed = self.way == Way::Fails || attempt < tries;
        let error = has_failed.then(|| TestFailure::msg("no"));
        run.events.tell(ReporterEvent::TestFinished {
          outcome: Arc::new(TestOutcome {
            test_id: test.clone(),
            status: if has_failed {
              TestStatus::Failed
            } else {
              TestStatus::Passed
            },
            attempt,
            max_attempts: tries,
            error,
            project_name: "theirs".to_owned(),
            ..TestOutcome::default()
          }),
        });
      }
      // The runner has a turn, to say that it is enough.
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
    Ok(())
  }
}

fn plan(file: &str, names: &[&str]) -> TestPlan {
  let mut builder = TestPlanBuilder::new();
  builder.add_suite(SuiteDef {
    id: file.to_owned(),
    name: file.to_owned(),
    file: file.to_owned(),
    ..SuiteDef::default()
  });
  for name in names {
    let id = TestId {
      file: file.to_owned(),
      name: (*name).to_owned(),
      suite: Some(file.to_owned()),
      ..TestId::default()
    };
    builder.add_test(TestCase::new(id, |_| async { Ok(()) }));
  }
  builder.build()
}

struct Ran {
  code: i32,
  told: Vec<String>,
  asked: Vec<String>,
}

fn mixed(way: Way) -> (TestPlan, Log) {
  let asked = Log::default();
  let remote: Arc<dyn RemoteTests> = Arc::new(Harness {
    way,
    asked: Arc::clone(&asked),
  });
  let mut all = plan("a.spec.ts", &["here one", "here two"]);
  all.add_remote(plan("tests/b.rs", &["there one", "there two", "there three"]), &remote);
  (all, asked)
}

async fn run(way: Way, config: TestConfig, overrides: CliOverrides) -> Ran {
  let (plan, asked) = mixed(way);
  let told = Log::default();
  let mut runner = TestRunner::new(config, overrides);
  runner.add_reporter(Box::new(Events(Arc::clone(&told))));
  let code = Box::pin(runner.run(plan)).await;
  let take = |log: &Log| std::mem::take(&mut *log.lock().unwrap());
  Ran {
    code,
    told: take(&told),
    asked: take(&asked),
  }
}

fn config(workers: u32) -> TestConfig {
  TestConfig {
    workers: Some(workers),
    ..TestConfig::default()
  }
}

#[tokio::test]
async fn they_are_one_run_with_those_that_run_here() {
  let ran = run(Way::Good, config(1), CliOverrides::default()).await;
  assert_eq!(ran.code, exit::PASSED);
  assert_eq!(ran.asked, ["[there one,there two,there three] x1"]);
  assert_eq!(ran.told[0], "start 5");
  assert_eq!(
    ran.told[ran.told.len() - 3..],
    [
      "/there three on 1",
      "/there three Passed on 1",
      "end 5: 5 passed 0 failed 0 flaky passed"
    ]
  );
  assert_eq!(ran.told.iter().filter(|line| line.starts_with("end")).count(), 1);
}

#[tokio::test]
async fn they_are_selected_and_listed_as_the_others_are() {
  let overrides = CliOverrides {
    grep: Some("one|three".to_owned()),
    ..CliOverrides::default()
  };
  let ran = run(Way::Good, config(4), overrides.clone()).await;
  assert_eq!(ran.asked, ["[there one,there three] x2"]);
  assert_eq!(ran.told.last().unwrap(), "end 3: 3 passed 0 failed 0 flaky passed");
  let (plan, _) = mixed(Way::Good);
  let listed = TestRunner::new(config(1), overrides).list(&plan).unwrap();
  assert_eq!(listed.len(), 3);

  let none = CliOverrides {
    grep: Some("a.spec".to_owned()),
    ..CliOverrides::default()
  };
  let ran = run(Way::Good, config(1), none).await;
  assert_eq!(ran.asked, Vec::<String>::new());
}

#[tokio::test]
async fn each_project_asks_for_its_own() {
  let project = |name: &str| ProjectConfig {
    name: name.to_owned(),
    ..ProjectConfig::default()
  };
  let config = TestConfig {
    projects: vec![project("one"), project("two")],
    max_parallel_projects: 1,
    ..config(2)
  };
  let ran = run(Way::Good, config, CliOverrides::default()).await;
  let mut asked = ran.asked;
  asked.sort_unstable();
  assert_eq!(
    asked,
    [
      "one[there one,there two,there three] x2",
      "two[there one,there two,there three] x2"
    ]
  );
  assert!(ran.told.iter().any(|line| line.starts_with("two/there one on")));
  assert_eq!(ran.told.last().unwrap(), "end 10: 10 passed 0 failed 0 flaky passed");
}

#[tokio::test]
async fn one_that_passes_in_the_end_is_flaky() {
  let ran = run(Way::Retries, config(1), CliOverrides::default()).await;
  assert_eq!(ran.code, exit::PASSED);
  assert_eq!(ran.told.last().unwrap(), "end 5: 5 passed 0 failed 3 flaky passed");
}

#[tokio::test]
async fn enough_failures_stop_them() {
  let config = TestConfig {
    max_failures: 2,
    ..config(1)
  };
  let ran = run(Way::Fails, config, CliOverrides::default()).await;
  assert_eq!(ran.code, exit::FAILED);
  assert_eq!(ran.told.last().unwrap(), "end 5: 2 passed 2 failed 0 flaky failed");
}

/// Whichever project they are of, the one after them does not begin.
#[tokio::test]
async fn failures_count_for_the_run_and_not_the_project() {
  let project = |name: &str| ProjectConfig {
    name: name.to_owned(),
    ..ProjectConfig::default()
  };
  for (most, failed, asked) in [(1, 1, 1), (4, 4, 2)] {
    let config = TestConfig {
      projects: vec![project("one"), project("two")],
      max_parallel_projects: 1,
      max_failures: most,
      ..config(1)
    };
    let ran = run(Way::Fails, config, CliOverrides::default()).await;
    assert_eq!(ran.code, exit::FAILED);
    assert_eq!(ran.asked.len(), asked);
    let end = ran.told.last().unwrap();
    assert!(end.contains(&format!(" {failed} failed")), "{end}");
  }
}

#[tokio::test]
async fn whatever_keeps_them_from_running_fails_the_run() {
  for (way, why) in [
    (
      Way::Forgets,
      "error: 1 test that were to run elsewhere were never told of",
    ),
    (Way::Refuses, "error: no such binary"),
    (Way::Panics, "error: a harness gone wrong"),
  ] {
    let ran = run(way, config(1), CliOverrides::default()).await;
    assert_eq!(ran.code, exit::INFRASTRUCTURE, "{why}");
    assert!(ran.told.iter().any(|line| line.contains(&why[7..])), "{:?}", ran.told);
  }
}

#[tokio::test(start_paused = true)]
async fn one_that_does_not_end_is_left() {
  let config = TestConfig {
    global_timeout: 1000,
    ..config(1)
  };
  let ran = run(Way::Hangs, config, CliOverrides::default()).await;
  assert_ne!(ran.code, exit::PASSED);
  assert!(
    ran
      .told
      .iter()
      .any(|line| line.contains("did not end when they were told to")),
    "{:?}",
    ran.told
  );
  assert!(ran.told.last().unwrap().ends_with("timedout"), "{:?}", ran.told);
}

/// A process tells of its tests a line at a time.
#[cfg(feature = "shards")]
#[test]
fn an_event_is_a_line_and_back() {
  use ferrijs_test_runner::reporter::blob::decode_line;
  use ferrijs_test_runner::reporter::stream::LineEncoder;
  let dir = tempfile::tempdir().unwrap();
  let mut encoder = LineEncoder::new(dir.path().to_path_buf());
  let mut lines = Vec::new();
  encoder.header(&mut lines);
  let outcome = TestOutcome {
    test_id: TestId {
      file: "tests/b.rs".to_owned(),
      name: "line\nbreak".to_owned(),
      root_path: Some("crates/x/tests/b.rs".to_owned()),
      ..TestId::default()
    },
    status: TestStatus::Failed,
    worker_index: 3,
    ..TestOutcome::default()
  };
  let id = outcome.test_id.stable_id("p");
  encoder.encode(
    &ReporterEvent::TestFinished {
      outcome: Arc::new(outcome),
    },
    &mut lines,
  );
  encoder.encode(&ReporterEvent::WorkerFinished { worker_id: 3 }, &mut lines);
  let text = String::from_utf8(lines).unwrap();
  let events: Vec<_> = text.lines().map(|line| decode_line(line).unwrap()).collect();
  assert_eq!(events.len(), 3);
  assert!(events[0].is_none());
  let Some(ReporterEvent::TestFinished { outcome }) = &events[1] else {
    panic!("{:?}", events[1])
  };
  assert_eq!((outcome.test_id.stable_id("p"), outcome.worker_index), (id, 3));
  assert!(matches!(
    events[2],
    Some(ReporterEvent::WorkerFinished { worker_id: 3 })
  ));
  assert!(decode_line("{\"kind\":\"header\",\"schema\":99}").is_err() && decode_line("no").is_err());
}
