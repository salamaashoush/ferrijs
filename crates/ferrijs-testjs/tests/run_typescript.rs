//! A TypeScript test file, bundled and run through the runner end to end.

use std::sync::Arc;

use ferrijs_test::config::{CliOverrides, ReporterConfig, TestConfig};
use ferrijs_test::runner::TestRunner;
use ferrijs_testjs::JsFrontend;

const SPEC: &str = r#"
import { test, expect } from "ferrijs/test";

test("adds", () => {
  expect(1 + 1).toBe(2);
});

test.describe("group", () => {
  test("compares objects", () => {
    expect({ a: 1 }).toEqual({ a: 2 });
  });
});

const withThing = test.extend<{ thing: number }>({
  thing: async ({}, use) => {
    await use(41);
  },
});

withThing("uses a fixture", ({ thing }) => {
  expect(thing + 1).toBe(42);
});

let tornDown = 0;
const withAround = test.extend<{ around: void }>({
  around: [
    async ({}, use) => {
      await use();
      tornDown += 1;
    },
    { auto: true },
  ],
});

withAround("an auto fixture may provide no value", () => {
  expect(tornDown).toBe(0);
});

test.skip("is skipped", () => {
  throw new Error("never runs");
});
"#;

fn statuses(report: &serde_json::Value) -> Vec<(String, String)> {
  fn walk(suite: &serde_json::Value, out: &mut Vec<(String, String)>) {
    for spec in suite["specs"].as_array().into_iter().flatten() {
      for test in spec["tests"].as_array().into_iter().flatten() {
        let status = test["results"]
          .as_array()
          .and_then(|r| r.last())
          .and_then(|r| r["status"].as_str())
          .unwrap_or("none");
        out.push((
          spec["title"].as_str().unwrap_or_default().to_string(),
          status.to_string(),
        ));
      }
    }
    for child in suite["suites"].as_array().into_iter().flatten() {
      walk(child, out);
    }
  }
  let mut out = Vec::new();
  for suite in report["suites"].as_array().into_iter().flatten() {
    walk(suite, &mut out);
  }
  out.sort();
  out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_typescript_spec_runs_through_the_runner() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(dir.path().join("example.test.ts"), SPEC).expect("write spec");
  let report = dir.path().join("report.json");

  let config = TestConfig {
    test_dir: Some(dir.path().display().to_string()),
    config_dir: Some(dir.path().to_path_buf()),
    output_dir: dir.path().join("test-results"),
    workers: Some(2),
    reporter: vec![ReporterConfig {
      name: "json".into(),
      options: [(
        "outputFile".to_string(),
        serde_json::Value::String(report.display().to_string()),
      )]
      .into_iter()
      .collect(),
    }],
    ..TestConfig::default()
  };

  let frontend = JsFrontend::new(Arc::new(ferrijs::Runtime::builder), "ferrijs-testjs-it");
  let (plan, sessions) = frontend
    .plan(&config, dir.path())
    .await
    .expect("plan")
    .expect("tests found");
  assert_eq!(plan.total_tests, 5);

  let code = TestRunner::new(config, CliOverrides::default()).run(plan).await;
  sessions.teardown().await;
  assert_ne!(code, 0, "one test fails");

  let report: serde_json::Value = serde_json::from_slice(&std::fs::read(&report).expect("report")).expect("json");
  assert_eq!(
    statuses(&report),
    vec![
      ("adds".to_string(), "passed".to_string()),
      ("an auto fixture may provide no value".to_string(), "passed".to_string()),
      ("compares objects".to_string(), "failed".to_string()),
      ("is skipped".to_string(), "skipped".to_string()),
      ("uses a fixture".to_string(), "passed".to_string()),
    ]
  );
}
