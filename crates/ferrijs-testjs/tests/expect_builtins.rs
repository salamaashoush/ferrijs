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

/// Hooks, modifiers and settings at the top of a file are for its own tests, those of a
/// describe for the ones in it, and a worker finds them by the place they had in the plan.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_file_declares_is_for_its_own_tests() {
  let first = r#"
import { test, expect } from "ferrijs/test";
const seen: string[] = [];
test.beforeEach(() => { seen.push("file") });
test.beforeEach(async ({}, info) => { seen.push(info.title) });
test.afterEach(() => { seen.length = 0 });
test("outside", () => { expect(seen).toEqual(["file", "outside"]) });
test.describe("outer", () => {
  test.beforeEach(() => { seen.push("outer") });
  test.describe("inner", () => {
    test.beforeEach(() => { seen.push("inner") });
    test("in both", () => { expect(seen).toEqual(["file", "in both", "outer", "inner"]) });
  });
  test("in one", () => { expect(seen).toEqual(["file", "in one", "outer"]) });
});
"#;
  let second = r#"
import { test, expect } from "ferrijs/test";
import { made } from "./made";
test.describe.configure({ timeout: 1234 });
const own = test.extend<{ thing: number }>({ thing: async ({}, use) => { await use(made(6)) } });
own.beforeEach(({ thing }) => { expect(thing).toBe(42) });
own("has a fixture", ({ thing }, info) => { expect([thing, info.timeout]).toEqual([42, 1234]); expect(info.line).toBe(7) });
"#;
  let third = r#"
import { test, expect } from "ferrijs/test";
test.skip(() => true, "not here");
test("is skipped", () => { throw new Error("ran") });
"#;
  let files = [
    ("first.test.ts", first),
    ("second.test.ts", second),
    ("third.test.ts", third),
    ("made.ts", "export const made = (n: number) => n * 7;\n"),
  ];
  let (failed, total) = run("ferrijs-testjs-scopes", &files).await;
  assert_eq!(total, 5);
  let unexpected: Vec<_> = failed.iter().filter(|said| !said.contains("is skipped")).collect();
  assert!(unexpected.is_empty(), "{unexpected:?}");
  assert!(!failed.iter().any(|said| said.contains("ran")), "{failed:?}");
}

/// What a matcher of a script's own has to work with.
#[tokio::test(flavor = "multi_thread")]
async fn a_matcher_of_ones_own_can_compare_and_say_what_is_wrong() {
  let spec = r#"
import { test, expect as base } from "ferrijs/test";
let seen: any;
const expect = base.extend({
  toBeLike(actual: unknown, wanted: unknown) {
    seen = this;
    const pass = this.equals(actual, wanted);
    return { pass, message: () => `${this.utils.matcherHint("toBeLike", undefined, undefined, { isNot: this.isNot })}\n\n${this.utils.diff(wanted, actual)}` };
  },
});
test("compares", () => {
  expect({ a: 1, f: undefined }).toBeLike({ a: base.any(Number) });
  expect(new Set([1])).not.toBeLike(new Set([2]));
  base(() => expect({ a: 1, b: 2 }).toBeLike({ a: 1, b: 3 })).toThrow('expect(received).toBeLike(expected)\n\n- Expected\n+ Received\n\n {\n   "a": 1,\n-  "b": 3\n+  "b": 2\n }');
  base(seen.equals({ a: 1, f: undefined }, { a: 1 }, undefined, true)).toBe(false);
  base([seen.title, seen.promise, seen.isNot, seen.customTesters]).toEqual(['Expect "toBeLike"', "", false, []]);
});
test("belongs to its own expect", () => {
  const late = base.extend({ toBeLate: () => ({ pass: true, message: () => "" }), toBe: () => ({ pass: true, message: () => "" }) });
  late(1).toBeLate(); late(1).not.not.toBeLate(); late(1).toBe(2);
  base(() => base(1).toBe(2)).toThrow();
  base((base(1) as any).toBeLate).toBeDefined();
  base((expect(1) as any).toBeLate).toBeUndefined();
  base(late(1)).toBeInstanceOf(Object.getPrototypeOf(base(1)).constructor);
  base(typeof (late(1) as any).toEqual).toBe("function");
});
test("has the words for it", () => {
  expect(1).toBeLike(1);
  const { utils } = seen;
  base(utils.matcherHint("toShow", "one", "two", { isNot: true, comment: "why", promise: "resolves", secondArgument: "three" })).toBe("expect(one).resolves.not.toShow(two, three) // why");
  base(utils.matcherHint(".toShow", undefined, "")).toBe("expect(received).toShow()");
  base([utils.pluralize("cat", 1), utils.pluralize("cat", 2), utils.pluralize("cat", 20)]).toEqual(["one cat", "two cats", "20 cats"]);
  base(utils.printWithType("Received", 5, utils.printReceived)).toBe("Received has type:  number\nReceived has value: 5");
  base(utils.matcherErrorMessage("hint", "generic", "specific")).toBe("hint\n\nMatcher error: generic\n\nspecific");
  base([utils.diff({ a: 1 }, { a: 1 }), utils.EXPECTED_COLOR("x")]).toEqual(["Compared values have no visual difference.", "x"]);
});
"#;
  let (failed, total) = run("ferrijs-testjs-own", &[("own.test.ts", spec)]).await;
  assert_eq!(total, 3);
  assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// What a script nests without end fails its assertion, or passes it, and nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_nested_too_deep_is_an_error_like_another() {
  let spec = r#"
import { test, expect } from "ferrijs/test";
const deep = (n: number, end = {}) => { let o: any = end; for (let i = 0; i < n; i++) o = { o }; return o };
const list = (n: number) => { let o: any = []; for (let i = 0; i < n; i++) o = [o]; return o };
const refused = (run: () => void) => { let said: any; try { run() } catch (e) { said = e } if (!said) throw new Error("passed"); return said.name };
const far = 200000;
test("too deep", () => {
  refused(() => expect(deep(far)).toEqual(deep(far)));
  refused(() => expect(list(far)).toStrictEqual(list(far)));
  refused(() => expect(deep(far)).toMatchObject(deep(far)));
  refused(() => expect([deep(far)]).toContainEqual(deep(far)));
  refused(() => expect(deep(far)).toBe(deep(far)));
  refused(() => expect(deep(far)).toEqual({ o: { o: 1 } }));
  refused(() => expect(new Map([[1, deep(far)]])).toEqual(new Map([[1, deep(far)]])));
  refused(() => expect({ a: deep(far) }).toEqual({ a: expect.objectContaining(deep(far)) }));
});
test("deep enough", () => { expect(deep(150, { a: 1 })).toEqual(deep(150, { a: 1 })) });
test("goes on after", () => { expect(1).toBe(1) });
"#;
  let (failed, total) = run("ferrijs-testjs-deep", &[("deep.test.ts", spec)]).await;
  assert_eq!(total, 3);
  assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A method decorator that makes a step of each call, as Playwright's guide has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_method_decorator_makes_steps() {
  let spec = r#"
import { test, expect } from "ferrijs/test";
const step = (target: Function, context: ClassMethodDecoratorContext) =>
  function (this: any, ...args: any[]) {
    const name = `${this.constructor.name}.${context.name as string}`;
    return test.step(name, async () => { this.steps.push(name); return target.call(this, ...args) });
  };
class LoginPage {
  steps: string[] = [];
  @step async login(user: string) { return `hello ${user}` }
}
test("decorated", async () => {
  const page = new LoginPage();
  expect(await page.login("ada")).toBe("hello ada");
  expect(page.steps).toEqual(["LoginPage.login"]);
});
"#;
  let (failed, total) = run("ferrijs-testjs-decorated", &[("decorated.test.ts", spec)]).await;
  assert_eq!(total, 1);
  assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_abort_ends_a_test_wherever_it_is_called_and_whoever_catches_it() {
  let spec = r#"
import { test, expect } from "ferrijs/test";
test("in the body", () => { test.abort("stop") });
test("caught", () => { try { test.abort("stop") } catch {} });
test("in a timer", async () => { setTimeout(() => { try { test.abort() } catch {} }, 5); await new Promise(() => {}) });
const breaks = test.extend<{ gone: number }>({ gone: async ({}, use) => { test.abort("no"); await use(1) } });
breaks("in a fixture", ({ gone }) => {});
test("goes on after them", () => { expect(() => test.abort).not.toThrow() });
"#;
  let (failed, total) = Box::pin(run("ferrijs-testjs-abort", &[("abort.test.ts", spec)])).await;
  assert_eq!((failed.len(), total), (4, 5), "{failed:#?}");
  assert!(failed.iter().all(|error| error.contains("Test aborted")), "{failed:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_loop_that_never_ends_costs_its_test_and_none_after_it() {
  let spec = r#"
import { test, expect } from "ferrijs/test";
const slow = test.extend<{ stuck: number }>({ stuck: async ({}, use) => { await new Promise(() => {}); await use(1) } });
test.describe.configure({ mode: "default" });
test("spins", () => { test.setTimeout(100); for (;;) {} });
test("still runs", () => { expect(1).toBe(1) });
slow("waits for a fixture", ({ stuck }) => {});
"#;
  let config = TestConfig {
    timeout: 400,
    ..TestConfig::default()
  };
  let (mut failed, total) = Box::pin(run_under("ferrijs-testjs-loop", &[("loop.test.ts", spec)], config)).await;
  failed.sort();
  assert_eq!((failed.len(), total), (2, 3), "{failed:#?}");
  assert!(failed.iter().all(|error| error.contains("timed out")), "{failed:#?}");
  assert!(
    failed.iter().any(|error| error.contains("while setting up fixtures")),
    "{failed:#?}"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn retries_by_what_the_failure_was() {
  let spec = r#"
import { test, expect } from "ferrijs/test";
test.describe(() => {
  test.describe.configure({ retries: [{ count: 2, condition: /flaky/i }] });
  test("covered", ({}, info) => { if (info.retry < 2) throw new Error("Flaky net") });
  test("not covered", ({}, info) => { if (!info.retry) throw new Error("real") });
});
test("the time it has", ({}, info) => {
  const first = info.timeout;
  test.slow();
  expect(info.timeout).toBe(first * 3);
  info.setTimeout(1234);
  expect(info.timeout).toBe(1234);
});
test("attachments and errors", async ({}, info) => {
  await info.attach("note", { body: "text" });
  expect(info.attachments).toHaveLength(1);
  expect(info.attachments[0].body!.toString()).toBe("text");
  expect(info.attachments[0].contentType).toBe("text/plain");
  expect([info.status, info.error, info.errors]).toEqual([undefined, undefined, []]);
});
"#;
  let (failed, total) = Box::pin(run("ferrijs-testjs-rules", &[("rules.test.ts", spec)])).await;
  // One of each attempt that failed: the third at the first test passes.
  let expected = [
    r#""covered": "Error: Flaky net""#,
    r#""covered": "Error: Flaky net""#,
    r#""not covered": "Error: real""#,
  ];
  assert_eq!((failed, total), (expected.map(str::to_owned).to_vec(), 4));
}
