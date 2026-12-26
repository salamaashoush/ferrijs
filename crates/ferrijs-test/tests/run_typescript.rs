//! A TypeScript test file, bundled and run through the runner end to end.

use std::sync::Arc;

use ferrijs_test::JsFrontend;
use ferrijs_test_runner::config::{CliOverrides, ReporterConfig, TestConfig};
use ferrijs_test_runner::runner::TestRunner;

const SPEC: &str = r#"
import { test, expect } from "ferrijs/test";

test("adds", () => {
  expect(1 + 1).toBe(2);
});

test("rounds left of the point", () => {
  expect(101).toBeCloseTo(100, -1);
  expect(105).not.toBeCloseTo(100, -1);
  expect({ a: 101 }).toEqual({ a: expect.closeTo(100, -1) });
});

test.describe("group", () => {
  test("compares objects", () => {
    expect({ a: 1 }).toEqual({ a: 2 });
  });
});

test("knows Jest's name for toThrow", async () => {
  const fails = () => { throw new TypeError("no"); };
  await expect(fails).toThrowError(/no/);
  await expect(() => 1).not.toThrowError();
  await expect(Promise.reject(new Error("late"))).rejects.toThrowError("late");
  const own = expect.extend({ toThrowError: () => ({ pass: true, message: () => "" }) });
  own(1).toThrowError();
  await expect(fails).toThrowError("no");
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

  let frontend = JsFrontend::new(Arc::new(ferrijs::Runtime::builder), "ferrijs-test-it");
  let (plan, sessions) = frontend
    .plan(&config, dir.path())
    .await
    .expect("plan")
    .expect("tests found");
  assert_eq!(plan.total_tests, 7);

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
      ("knows Jest's name for toThrow".to_string(), "passed".to_string()),
      ("rounds left of the point".to_string(), "passed".to_string()),
      ("uses a fixture".to_string(), "passed".to_string()),
    ]
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_file_specs_with_shared_ts_helper_remap_and_pass() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(
    dir.path().join("helper.ts"),
    "export const double = (n: number): number => n * 2;\n",
  )
  .expect("write helper");
  std::fs::write(
    dir.path().join("a.test.ts"),
    r#"
import { test, expect } from "ferrijs/test";
import { double } from "./helper";

test("a uses helper", () => {
  expect(double(21)).toBe(42);
  expect([1, 2, 3]).toEqual([1, 2, 3]);
  expect("hello-123").toMatch(/^[a-z]+-\d+$/i);
});
"#,
  )
  .expect("write a.test.ts");
  std::fs::write(
    dir.path().join("b.test.ts"),
    r#"
import { test, expect } from "ferrijs/test";
import { double } from "./helper";

test("b uses helper", () => {
  expect({ ok: true, n: double(5) }).toEqual({ ok: true, n: 10 });
});
"#,
  )
  .expect("write b.test.ts");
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

  let frontend = JsFrontend::new(Arc::new(ferrijs::Runtime::builder), "ferrijs-test-multi");
  let (plan, sessions) = frontend
    .plan(&config, dir.path())
    .await
    .expect("plan")
    .expect("tests found");
  assert_eq!(plan.total_tests, 2);

  let code = TestRunner::new(config, CliOverrides::default()).run(plan).await;
  sessions.teardown().await;
  assert_eq!(code, 0, "multi-file specs should pass");

  let report: serde_json::Value = serde_json::from_slice(&std::fs::read(&report).expect("report")).expect("json");
  assert_eq!(
    statuses(&report),
    vec![
      ("a uses helper".to_string(), "passed".to_string()),
      ("b uses helper".to_string(), "passed".to_string()),
    ]
  );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "manual release benchmark for expect hot paths"]
async fn bench_expect_hot_paths() {
  use std::time::Instant;

  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(
    dir.path().join("bench.test.ts"),
    r#"
import { test, expect } from "ferrijs/test";

const leftObj = {
  id: 42,
  name: "widget",
  tags: ["alpha", "beta", "gamma", "delta"],
  nested: { ok: true, count: 100, list: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10] },
};
const rightObj = {
  id: 42,
  name: "widget",
  tags: ["alpha", "beta", "gamma", "delta"],
  nested: { ok: true, count: 100, list: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10] },
};

test("5000 toBe", () => {
  for (let i = 0; i < 5000; i++) {
    expect(i).toBe(i);
  }
});

test("1000 toEqual nested", () => {
  for (let i = 0; i < 1000; i++) {
    expect(leftObj).toEqual(rightObj);
  }
});

test("1000 toMatch regex", () => {
  for (let i = 0; i < 1000; i++) {
    expect("item-12345").toMatch(/^[a-z]+-\d+$/i);
  }
});
"#,
  )
  .expect("write bench spec");

  let config = TestConfig {
    test_dir: Some(dir.path().display().to_string()),
    config_dir: Some(dir.path().to_path_buf()),
    output_dir: dir.path().join("test-results"),
    workers: Some(1),
    ..TestConfig::default()
  };

  let frontend = JsFrontend::new(Arc::new(ferrijs::Runtime::builder), "ferrijs-test-bench");
  let (plan, sessions) = frontend
    .plan(&config, dir.path())
    .await
    .expect("plan")
    .expect("tests found");
  let t0 = Instant::now();
  let code = TestRunner::new(config, CliOverrides::default()).run(plan).await;
  let elapsed = t0.elapsed();
  sessions.teardown().await;
  assert_eq!(code, 0);
  println!("BENCH_TOTAL_MS={:.2}", elapsed.as_secs_f64() * 1000.0);
}
