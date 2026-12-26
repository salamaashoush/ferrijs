#![allow(clippy::expect_used)]
//! What a matcher and a test cost, through the whole runner.
//!
//! `bench <workload> <count> [workers]` runs one workload so many times. The difference
//! between two counts, divided by the difference of the counts, is the cost of one.

use std::sync::Arc;

use ferrijs_test::JsFrontend;
use ferrijs_test_runner::config::{CliOverrides, TestConfig};
use ferrijs_test_runner::runner::TestRunner;

const SETUP: &str = r#"
import { test, expect } from "ferrijs/test";
const made = (id: number) => ({
  id, name: "widget", tags: ["alpha", "beta", "gamma", "delta"],
  nested: { ok: true, count: 100, list: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10] },
});
const one = made(1), same = made(1);
const rows = Array.from({ length: 100 }, (_, id) => made(id)), others = Array.from({ length: 100 }, (_, id) => made(id));
const deep = (end: number) => { let o: any = { end }; for (let i = 0; i < DEPTH; i++) o = { o }; return o; };
const own = expect.extend({ toBeEven: (n: number) => ({ pass: n % 2 === 0, message: () => "odd" }) });
const fails = () => { throw new TypeError("no such thing"); };
"#;

/// The body that is repeated, by the name of its workload.
const MATCHERS: &[(&str, &str)] = &[
  ("nothing", ""),
  ("to_be", "expect(i).toBe(i);"),
  ("to_be_not", "expect(i).not.toBe(-1);"),
  ("to_be_text", "expect('widget').toBe('widget');"),
  ("truthy", "expect(one).toBeTruthy();"),
  ("greater", "expect(i).toBeGreaterThan(-1);"),
  ("to_equal", "expect(one).toEqual(same);"),
  ("to_equal_rows", "expect(rows).toEqual(others);"),
  ("to_equal_deep", "expect(deep(1)).toEqual(deep(1));"),
  ("to_strict_equal", "expect(one).toStrictEqual(same);"),
  (
    "to_match_object",
    "expect(one).toMatchObject({ id: 1, nested: { ok: true } });",
  ),
  (
    "asymmetric",
    "expect(one).toEqual(expect.objectContaining({ id: expect.any(Number), name: expect.stringContaining('wid') }));",
  ),
  ("to_match", "expect('item-12345').toMatch(/^[a-z]+-\\d+$/i);"),
  ("to_contain", "expect(one.tags).toContain('delta');"),
  ("to_contain_equal", "expect(rows).toContainEqual(one);"),
  ("to_have_length", "expect(rows).toHaveLength(100);"),
  ("to_have_property", "expect(one).toHaveProperty('nested.count', 100);"),
  ("to_throw", "expect(fails).toThrow('no such');"),
  ("custom", "own(4).toBeEven();"),
  ("failing", "try { expect(one).toBe(same); } catch {}"),
];

const FILE: &str = r#"
import { test, expect } from "ferrijs/test";
import { double } from "./helper";
test.beforeEach(() => {});
test.describe("group", () => {
  test.beforeEach(() => {});
  for (let i = 0; i < 9; i++) test(`doubles ${i}`, () => { expect(double(i)).toBe(i * 2) });
});
test("alone", async () => { expect(await Promise.resolve(double(2))).toEqual(4) });
"#;

/// How deep `to_equal_deep` goes.
fn depth() -> String {
  std::env::var("DEPTH").unwrap_or_else(|_| "300".to_owned())
}

fn spec(workload: &str, count: usize) -> String {
  let body = match workload {
    "tests" => return format!("{SETUP}\nfor (let i = 0; i < {count}; i++) test(`t${{i}}`, () => {{}});"),
    "async_tests" => {
      return format!("{SETUP}\nfor (let i = 0; i < {count}; i++) test(`t${{i}}`, async () => {{ await null; }});");
    },
    "fixture_tests" => {
      return format!(
        "{SETUP}\nconst fixed = test.extend<{{ thing: number }}>({{ thing: async ({{}}, use) => {{ await use(1); }} }});
         for (let i = 0; i < {count}; i++) fixed(`t${{i}}`, ({{ thing }}) => {{ expect(thing).toBe(1); }});"
      );
    },
    // A test that has something to do, for how the work spreads over the workers.
    "busy_tests" => {
      return format!(
        "{SETUP}\nfor (let i = 0; i < {count}; i++) test(`t${{i}}`, () => {{ let sum = 0; for (let n = 0; n < 20000; n++) sum += n % 7; expect(sum).toBeGreaterThan(0); }});"
      );
    },
    name => MATCHERS
      .iter()
      .find(|(known, _)| *known == name)
      .map_or_else(|| panic!("no workload is called {name}"), |(_, body)| *body),
  };
  format!("{SETUP}\ntest('all', () => {{ for (let i = 0; i < {count}; i++) {{ {body} }} }});")
}

#[tokio::main]
async fn main() {
  let args: Vec<String> = std::env::args().skip(1).collect();
  let workload = args.first().map_or("to_be", String::as_str);
  let count = args.get(1).and_then(|count| count.parse().ok()).unwrap_or(1000);
  let workers = args.get(2).and_then(|workers| workers.parse().ok()).unwrap_or(1);
  let dir = tempfile::tempdir().expect("tempdir");
  if workload == "files" {
    // A suite as projects have it: ten tests a file, with hooks and a helper they share.
    std::fs::write(
      dir.path().join("helper.ts"),
      "export const double = (n: number) => n * 2;\n",
    )
    .expect("write helper");
    for file in 0..count / 10 {
      std::fs::write(dir.path().join(format!("f{file}.test.ts")), FILE).expect("write spec");
    }
  } else {
    let spec = spec(workload, count).replace("DEPTH", &depth());
    std::fs::write(dir.path().join("bench.test.ts"), spec).expect("write spec");
  }
  let config = TestConfig {
    test_dir: Some(dir.path().display().to_string()),
    config_dir: Some(dir.path().to_path_buf()),
    output_dir: dir.path().join("test-results"),
    workers: Some(workers),
    reporter: Vec::new(),
    timeout: 600_000,
    fully_parallel: true,
    ..TestConfig::default()
  };
  let started = std::time::Instant::now();
  let frontend = JsFrontend::new(Arc::new(ferrijs::Runtime::builder), "ferrijs-test-bench");
  let (plan, sessions) = frontend
    .plan(&config, dir.path())
    .await
    .expect("plan")
    .expect("tests found");
  let planned = started.elapsed();
  let code = TestRunner::new(config, CliOverrides::default()).run(plan).await;
  sessions.teardown().await;
  assert_eq!(code, 0, "the workload passes");
  eprintln!(
    "{workload} x{count}: planned in {planned:?}, done in {:?}",
    started.elapsed()
  );
}
