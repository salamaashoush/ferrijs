//! What a matcher is given, gives back and throws: called directly, awaited and
//! polled.

use std::sync::Arc;

use ferrijs_test::JsFrontend;
use ferrijs_test_runner::config::{CliOverrides, ReporterConfig, TestConfig};
use ferrijs_test_runner::runner::TestRunner;

const SPEC: &str = r#"
import { test, expect } from "ferrijs/test";

const outcome = async (run) => {
  try { return ["passed", (await run()) ?? null]; } catch (error) { return ["failed", String(error.message).replace(/\u001b\[\d+m/g, "")]; }
};
const calls = [];
const own = expect.extend({
  toBeOdd(received, note) { calls.push([received, note, arguments.length, this.isNot]); return { pass: received % 2 === 1, message: () => `${received} is even` }; },
  async toBeOddLater(received) { await null; return { pass: received % 2 === 1, message: () => `${received} is even, later` }; },
});

test("own matchers", async () => {
  own(3).toBeOdd("why");
  own(4).not.toBeOdd();
  const failed = [await outcome(() => own(4).toBeOdd()), await outcome(() => own(4).toBeOddLater()), await outcome(() => own(5).toBeOddLater())];
  if (JSON.stringify(calls) !== JSON.stringify([[3, "why", 2, false], [4, undefined, 1, true], [4, undefined, 1, false]])) throw new Error(JSON.stringify(calls));
  if (failed[0][0] !== "failed" || !failed[0][1].includes("4 is even")) throw new Error(JSON.stringify(failed));
  if (failed[1][0] !== "failed" || !failed[1][1].includes("later")) throw new Error(JSON.stringify(failed));
  if (failed[2][0] !== "passed") throw new Error(JSON.stringify(failed));
});

test("polled", async () => {
  let at = 0;
  await expect.poll(() => ++at, { intervals: [1] }).toBeGreaterThan(3);
  if (at !== 4) throw new Error(`polled ${at} times`);
  await expect.poll(async () => ++at, { intervals: [1] }).not.toBe(5);
  if (at !== 6) throw new Error(`polled ${at} times`);
  await own.poll(() => ++at, { intervals: [1] }).toBeOdd();
  const late = await outcome(() => expect.poll(() => 1, { timeout: 20, intervals: [5] }).toEqual(2));
  if (late[0] !== "failed" || !late[1].endsWith("\n\nCall Log:\n- Timeout 20ms exceeded while waiting on the predicate")) throw new Error(JSON.stringify(late));
  const broken = await outcome(() => expect.poll(() => { throw new Error("no value"); }, { timeout: 20 }).toEqual(2));
  if (JSON.stringify(broken) !== '["failed","no value"]') throw new Error(JSON.stringify(broken));
  if (expect.poll(() => 1).nothing !== undefined) throw new Error("a matcher that is none");
});

test("fails", () => { expect({ a: 1 }).toEqual({ a: 2 }); });
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_matcher_does_the_same_whichever_way_it_is_called() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(dir.path().join("steps.test.ts"), SPEC).expect("write spec");
  let report = dir.path().join("report.json");
  let options = [(
    "outputFile".to_string(),
    serde_json::Value::String(report.display().to_string()),
  )];
  let config = TestConfig {
    test_dir: Some(dir.path().display().to_string()),
    config_dir: Some(dir.path().to_path_buf()),
    output_dir: dir.path().join("test-results"),
    workers: Some(1),
    reporter: vec![ReporterConfig {
      name: "json".into(),
      options: options.into_iter().collect(),
    }],
    ..TestConfig::default()
  };
  let frontend = JsFrontend::new(Arc::new(ferrijs::Runtime::builder), "ferrijs-test-steps");
  let (plan, sessions) = frontend
    .plan(&config, dir.path())
    .await
    .expect("plan")
    .expect("tests found");
  TestRunner::new(config, CliOverrides::default()).run(plan).await;
  sessions.teardown().await;

  let report: serde_json::Value = serde_json::from_slice(&std::fs::read(&report).expect("report")).expect("json");
  let specs = report["suites"][0]["specs"].as_array().expect("specs").clone();
  for spec in &specs {
    let result = &spec["tests"][0]["results"][0];
    let expected = if spec["title"] == "fails" { "failed" } else { "passed" };
    assert_eq!(
      result["status"], expected,
      "{}: {}",
      spec["title"], result["error"]["message"]
    );
  }
  assert_eq!(specs.len(), 3);
}
