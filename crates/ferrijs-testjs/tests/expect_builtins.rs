#![allow(clippy::expect_used)]
//! Playwright's own tests of `expect`'s value matchers, which it took from Jest.

use std::sync::Arc;

use ferrijs_test::config::{CliOverrides, ReporterConfig, TestConfig};
use ferrijs_test::runner::TestRunner;
use ferrijs_testjs::JsFrontend;

/// The titles that failed, with why.
fn failures(suite: &serde_json::Value, out: &mut Vec<String>) {
  for spec in suite["specs"].as_array().into_iter().flatten() {
    for result in spec["tests"][0]["results"].as_array().into_iter().flatten() {
      if result["status"] != "passed" {
        out.push(format!("{}: {}", spec["title"], result["error"]["message"]));
      }
    }
  }
  for child in suite["suites"].as_array().into_iter().flatten() {
    failures(child, out);
  }
}

/// Run the files in a project of their own, and answer which tests failed of how many.
async fn run(name: &str, files: &[(&str, &str)]) -> (Vec<String>, usize) {
  Box::pin(run_under(name, files, TestConfig::default())).await
}

async fn run_under(name: &str, files: &[(&str, &str)], config: TestConfig) -> (Vec<String>, usize) {
  let dir = tempfile::tempdir().expect("tempdir");
  for (file, text) in files {
    std::fs::write(dir.path().join(file), text).expect("write spec");
  }
  let report = dir.path().join("report.json");
  let config = TestConfig {
    test_dir: Some(dir.path().display().to_string()),
    config_dir: Some(dir.path().to_path_buf()),
    output_dir: dir.path().join("test-results"),
    workers: Some(2),
    reporter: vec![ReporterConfig {
      name: "json".into(),
      options: [("outputFile".to_owned(), serde_json::json!(report.display().to_string()))]
        .into_iter()
        .collect(),
    }],
    ..config
  };
  let frontend = JsFrontend::new(Arc::new(ferrijs::Runtime::builder), name);
  let (plan, sessions) = frontend
    .plan(&config, dir.path())
    .await
    .expect("plan")
    .expect("tests found");
  let total = plan.total_tests;
  TestRunner::new(config, CliOverrides::default()).run(plan).await;
  sessions.teardown().await;

  let report: serde_json::Value = serde_json::from_slice(&std::fs::read(&report).expect("report")).expect("json");
  let mut failed = Vec::new();
  for suite in report["suites"].as_array().into_iter().flatten() {
    failures(suite, &mut failed);
  }
  (failed, total)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_value_matchers_pass_playwrights_own_tests() {
  let spec = include_str!("fixtures/expect_builtins.test.ts");
  let (failed, total) = run("ferrijs-testjs-builtins", &[("expect_builtins.test.ts", spec)]).await;
  let count = failed.len();
  assert!(failed.is_empty(), "{count} of {total} failed:\n{}", failed.join("\n"));
  assert_eq!(total, 278);
}

/// Each case fails, passes or is refused as it was in Playwright, and says as much of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_matcher_ends_as_in_playwright() {
  let spec = r#"
import { test, expect } from "ferrijs/test";
import { outcomes } from "./expect_cases.mjs";
import recorded from "./expect_cases.playwright.json";
const seen = outcomes(expect);
for (const [name, theirs] of Object.entries(recorded))
  test(name, () => { if (JSON.stringify(seen[name]) !== JSON.stringify(theirs)) throw new Error(`${JSON.stringify(seen[name])}, not ${JSON.stringify(theirs)}`) });
test("every case is recorded", () => { expect(Object.keys(seen)).toEqual(Object.keys(recorded)) });
"#;
  let files = [
    ("cases.test.ts", spec),
    ("expect_cases.mjs", include_str!("fixtures/expect_cases.mjs")),
    (
      "expect_cases.playwright.json",
      include_str!("fixtures/expect_cases.playwright.json"),
    ),
  ];
  let (failed, total) = run("ferrijs-testjs-cases", &files).await;
  let count = failed.len();
  assert!(failed.is_empty(), "{count} of {total} differ:\n{}", failed.join("\n"));
}

/// A test that never waits is stopped where the engine looks up, which it does only once
/// in a while: this one gives it the time to.
#[tokio::test(flavor = "multi_thread")]
async fn a_timeout_of_zero_is_no_limit() {
  let spec = r#"
import { test, expect } from "ferrijs/test";
test("goes on", () => { let sum = 0; for (let i = 0; i < 300000; i++) sum += i % 2; expect(sum).toBe(150000) });
"#;
  let config = TestConfig {
    timeout: 0,
    ..TestConfig::default()
  };
  let (failed, _) = Box::pin(run_under("ferrijs-testjs-unlimited", &[("long.test.ts", spec)], config)).await;
  assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// What a test does not wait for is told of all the same.
#[tokio::test(flavor = "multi_thread")]
async fn to_throw_is_settled_when_it_returns() {
  let spec = r#"
import { test, expect } from "ferrijs/test";
test("not thrown", () => { expect(() => {}).toThrow() });
test("async, waited for", async () => { await expect(async () => { throw new Error("x") }).toThrow("x") });
"#;
  let (failed, total) = run("ferrijs-testjs-throws", &[("throws.test.ts", spec)]).await;
  assert_eq!((failed.len(), total), (1, 2));
  assert!(failed[0].starts_with("\"not thrown\""), "{}", failed[0]);
}

/// The config is made when it is looked at, which a test cannot tell.
#[tokio::test(flavor = "multi_thread")]
async fn test_info_has_all_of_it_when_it_is_looked_at() {
  let spec = r#"
import { test, expect } from "ferrijs/test";
for (const turn of [1, 2]) test(`reads ${turn}`, ({}, info) => {
  expect(Object.keys(info)).toContain("config");
  const { config } = info;
  expect(config.workers).toBe(2);
  expect(info.config).toBe(config);
  expect(config.mine).toBeUndefined();
  config.mine = true;
  info.config = 5;
  expect(info.config).toBe(5);
  expect(test.info()).toBe(info);
});
test("skips itself", ({}, info) => { info.skip(true, "not here"); throw new Error("went on") });
test("has more time", ({}, info) => { info.setTimeout(5000); info.annotations.push({ type: "mine" }); expect(info.annotations).toHaveLength(1) });
"#;
  let (failed, total) = run("ferrijs-testjs-info", &[("info.test.ts", spec)]).await;
  assert_eq!(total, 4);
  let unexpected: Vec<_> = failed.iter().filter(|said| !said.contains("skips itself")).collect();
  assert!(unexpected.is_empty(), "{unexpected:?}");
}
