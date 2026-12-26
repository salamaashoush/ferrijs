//! Assertions are among the steps of a test where a reporter reads them, and cost nothing
//! where none does.
#![allow(clippy::expect_used)]

use std::sync::{Arc, Mutex};

use ferrijs_test::JsFrontend;
use ferrijs_test_runner::config::{CliOverrides, ReporterConfig, TestConfig};
use ferrijs_test_runner::model::{TestOutcome, TestStatus, TestStep};
use ferrijs_test_runner::reporter::{Reporter, ReporterEvent};
use ferrijs_test_runner::runner::TestRunner;

const SPEC: &str = r#"
import { test, expect } from "ferrijs/test";
test("passes", async () => {
  let asked = 0;
  const big = { toJSON() { asked++; return {} } };
  await test.step("outer", async () => {
    expect(1).toBe(1);
    expect(NaN).toBe(NaN);
    expect(0).not.toBe(-0);
    expect(undefined).toBe();
    expect(big).toBe(big);
    expect([big]).toEqual([big]);
    await expect(async () => { await test.step("inner", () => expect(2).toBe(2)) }).toPass();
  });
  console.log("asked", asked);
});
test("fails", () => {
  expect.soft(1).toBe(2);
  expect(0).toBe(-0);
});
"#;

struct Kept {
  reads: bool,
  outcomes: Arc<Mutex<Vec<Arc<TestOutcome>>>>,
}

#[async_trait::async_trait]
impl Reporter for Kept {
  fn reads_assertions(&self) -> bool {
    self.reads
  }

  async fn on_event(&mut self, event: &ReporterEvent) {
    if let ReporterEvent::TestFinished { outcome } = event {
      self.outcomes.lock().expect("outcomes").push(Arc::clone(outcome));
    }
  }
}

fn titles(steps: &[TestStep], into: &mut Vec<String>) {
  for step in steps {
    into.push(step.title.clone());
    titles(&step.steps, into);
  }
}

async fn run(reads: bool) -> Vec<Arc<TestOutcome>> {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(dir.path().join("a.test.ts"), SPEC).expect("write spec");
  let config = TestConfig {
    test_dir: Some(dir.path().display().to_string()),
    config_dir: Some(dir.path().to_path_buf()),
    output_dir: dir.path().join("test-results"),
    workers: Some(1),
    reporter: vec![ReporterConfig::named("empty")],
    ..TestConfig::default()
  };
  let frontend = JsFrontend::new(Arc::new(ferrijs::Runtime::builder), "ferrijs-test-recorded");
  let planned = frontend.plan(&config, dir.path()).await.expect("plan");
  let (plan, sessions) = planned.expect("tests found");
  let mut runner = TestRunner::new(config, CliOverrides::default());
  let outcomes = Arc::new(Mutex::new(Vec::new()));
  runner.add_reporter(Box::new(Kept {
    reads,
    outcomes: Arc::clone(&outcomes),
  }));
  Box::pin(runner.run(plan)).await;
  sessions.teardown().await;
  std::mem::take(&mut *outcomes.lock().expect("outcomes"))
}

#[tokio::test(flavor = "multi_thread")]
async fn assertions_are_recorded_for_those_who_read_them() {
  let outcomes = Box::pin(run(true)).await;
  let mut steps = Vec::new();
  titles(&outcomes[0].steps, &mut steps);
  assert_eq!(
    steps.iter().filter(|title| *title == r#"Expect "toBe""#).count(),
    5,
    "{steps:?}"
  );
  assert!(steps.contains(&"Expect \"toEqual\"".to_owned()), "{steps:?}");

  let quiet = Box::pin(run(false)).await;
  let mut steps = Vec::new();
  titles(&quiet[0].steps, &mut steps);
  assert_eq!(steps, ["outer", "Expect \"toPass\"", "inner"]);
  assert_eq!(quiet[0].stdout.trim(), "asked 0");

  for outcomes in [outcomes, quiet] {
    let ended: Vec<TestStatus> = outcomes.iter().map(|outcome| outcome.status).collect();
    assert_eq!(ended, [TestStatus::Passed, TestStatus::Failed]);
    assert_eq!(outcomes[1].errors.len(), 2);
    assert!(outcomes[1].errors.iter().all(|error| error.snippet.is_some()));
  }
}
