//! Which tests run, in what order, and where their snapshots are.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrijs_test_runner::config::{CliOverrides, ProjectConfig, ReporterConfig, ShardArg, TestConfig};
use ferrijs_test_runner::host::{TestHost, WorkerHost, WorkerStart};
use ferrijs_test_runner::model::{SuiteDef, TestCase, TestFailure, TestId, TestInfo, TestPlan, TestPlanBuilder};
use ferrijs_test_runner::runner::TestRunner;
use ferrijs_test_runner::snapshot_path::SnapshotKind;
use ferrijs_test_runner::{FixturePool, exit};

type Ran = Arc<Mutex<Vec<String>>>;

fn id(name: &str, line: usize) -> TestId {
  TestId {
    file: "f".into(),
    suite: Some("f".into()),
    name: name.into(),
    line: Some(line),
    root_path: Some("f".into()),
    ..TestId::default()
  }
}

/// Tests of one file, each of which takes as long as `wait` says and fails if its name says.
fn plan(names: &[&str], ran: &Ran, wait: fn(&str) -> u64) -> TestPlan {
  let mut builder = TestPlanBuilder::new();
  builder.add_suite(SuiteDef {
    id: "f".into(),
    name: "f".into(),
    file: "f".into(),
    ..SuiteDef::default()
  });
  for (line, name) in names.iter().enumerate() {
    let (ran, name) = (Arc::clone(ran), (*name).to_owned());
    builder.add_test(TestCase::new(id(&name, line + 1), move |_: FixturePool| {
      let (ran, name) = (Arc::clone(&ran), name.clone());
      async move {
        tokio::time::sleep(Duration::from_millis(wait(&name))).await;
        ran.lock().unwrap().push(name.clone());
        if name.contains("fails") {
          return Err(TestFailure::msg("no"));
        }
        Ok(())
      }
    }));
  }
  builder.build()
}

fn config(dir: &Path) -> TestConfig {
  TestConfig {
    config_dir: Some(dir.to_path_buf()),
    output_dir: dir.join("out"),
    workers: Some(1),
    fully_parallel: true,
    reporter: vec![ReporterConfig::named("empty")],
    ..TestConfig::default()
  }
}

async fn run(plan: TestPlan, config: TestConfig, overrides: CliOverrides, ran: &Ran) -> (i32, Vec<String>) {
  ran.lock().unwrap().clear();
  let code = Box::pin(TestRunner::new(config, overrides).run(plan)).await;
  (code, ran.lock().unwrap().clone())
}

#[tokio::test]
async fn the_last_failures_of_a_project_with_a_folder_of_its_own_are_found() {
  let dir = tempfile::tempdir().unwrap();
  let own = serde_json::json!({ "name": "acme", "outputDir": dir.path().join("own") });
  let project: ProjectConfig = serde_json::from_value(own).unwrap();
  let mut reporter = ReporterConfig::named("json");
  let file = serde_json::json!(dir.path().join("report.json"));
  reporter.options.insert("outputFile".into(), file);
  let config = TestConfig {
    projects: vec![project],
    // With `empty` alone nothing is recorded.
    reporter: vec![reporter],
    ..config(dir.path())
  };
  let ran = Ran::default();
  let plan = plan(&["passes", "fails"], &ran, |_| 0);
  let (code, _) = run(plan.clone(), config.clone(), CliOverrides::default(), &ran).await;
  assert_eq!(code, exit::FAILED);
  let last_failed = CliOverrides {
    last_failed: true,
    ..CliOverrides::default()
  };
  let (_, again) = run(plan, config, last_failed, &ran).await;
  assert_eq!(again, ["fails"]);
}

#[tokio::test]
async fn a_shard_may_split_a_file_whose_tests_run_at_once() {
  let ran = Ran::default();
  let assignment = |project: &str| {
    let of = |name, line| id(name, line).stable_id(project);
    [(of("one", 1), 1), (of("two", 2), 2)].into_iter().collect()
  };
  for project in ["", "acme"] {
    for (forbid_only, reporter) in [(false, "empty"), (true, "empty"), (false, "json")] {
      let dir = tempfile::tempdir().unwrap();
      let projects = if project.is_empty() {
        Vec::new()
      } else {
        vec![serde_json::from_value(serde_json::json!({ "name": project })).unwrap()]
      };
      let mut reporter = ReporterConfig::named(reporter);
      let file = serde_json::json!(dir.path().join("report.json"));
      reporter.options.insert("outputFile".into(), file);
      let config = TestConfig {
        projects,
        forbid_only,
        reporter: vec![reporter],
        ..config(dir.path())
      };
      let overrides = CliOverrides {
        shard: Some(ShardArg { current: 2, total: 2 }),
        shard_assignment: Some(assignment(project)),
        ..CliOverrides::default()
      };
      let ended = run(plan(&["one", "two"], &ran, |_| 0), config, overrides, &ran).await;
      assert_eq!(ended, (exit::PASSED, vec!["two".to_owned()]), "{project} {forbid_only}");
    }
  }
}

#[tokio::test]
async fn an_order_that_was_asked_for_stays_whatever_took_long_before() {
  let ran = Ran::default();
  for keeps_order in [true, false] {
    let dir = tempfile::tempdir().unwrap();
    let mut plan = plan(&["short", "long", "middle"], &ran, |name| match name {
      "long" => 60,
      "middle" => 25,
      _ => 0,
    });
    plan.keeps_order = keeps_order;
    let written = ["short", "long", "middle"];
    let first = run(plan.clone(), config(dir.path()), CliOverrides::default(), &ran)
      .await
      .1;
    assert_eq!(first, written);
    let second = run(plan, config(dir.path()), CliOverrides::default(), &ran).await.1;
    if keeps_order {
      assert_eq!(second, written);
    } else {
      assert_eq!(second, ["long", "middle", "short"]);
    }
  }
}

struct Templates;

struct Nobody;

impl WorkerHost for Nobody {}

impl TestHost for Templates {
  fn start_worker(&self, _: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure> {
    Ok(Arc::new(Nobody))
  }

  fn snapshot_template(&self, _: &TestConfig, kind: SnapshotKind) -> Option<String> {
    (kind == SnapshotKind::Screenshot).then(|| "shots/{arg}{ext}".to_owned())
  }
}

#[tokio::test]
async fn a_host_says_where_screenshots_are() {
  let dir = tempfile::tempdir().unwrap();
  let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
  let kept = Arc::clone(&seen);
  let mut builder = TestPlanBuilder::new();
  builder.add_suite(SuiteDef {
    id: "f".into(),
    name: "f".into(),
    file: "f".into(),
    ..SuiteDef::default()
  });
  builder.add_test(TestCase::new(id("t", 1), move |pool: FixturePool| {
    let context = pool.try_get_cached::<TestInfo>("test_info").unwrap().snapshot_context();
    let mut kept = kept.lock().unwrap();
    kept.extend([context.screenshot_template, context.aria_template]);
    async { Ok(()) }
  }));
  let runner = TestRunner::new(config(dir.path()), CliOverrides::default());
  let mut runner = runner.with_host(Arc::new(Templates));
  assert_eq!(Box::pin(runner.run(builder.build())).await, exit::PASSED);
  assert_eq!(*seen.lock().unwrap(), [Some("shots/{arg}{ext}".to_owned()), None]);
}
