#![allow(clippy::expect_used)]
//! `ferrijs test` over a directory of its own.

use std::path::Path;
use std::process::Command;

const SPEC: &str = r#"
import { test, expect } from "ferrijs/test";
import { double } from "./helper";
test("adds", () => { expect(double(2)).toBe(4) });
test.describe("cart", () => {
  test("breaks @slow", () => { expect({ a: 1 }).toEqual({ a: 2 }) });
});
test("reads a file", async () => {
  const { readFileSync } = await import("node:fs");
  expect(readFileSync("helper.ts", "utf8")).toContain("double");
});
"#;

fn project() -> tempfile::TempDir {
  let dir = tempfile::tempdir().expect("dir");
  let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).expect("write");
  write("a.spec.ts", SPEC);
  write("helper.ts", "export const double = (n: number) => n * 2;");
  dir
}

/// The exit status and all that is printed.
fn test(dir: &Path, args: &[&str]) -> (Option<i32>, String) {
  let output = Command::new(env!("CARGO_BIN_EXE_ferrijs"))
    .arg("test")
    .args(args)
    .current_dir(dir)
    .env("NO_COLOR", "1")
    .output()
    .expect("runs");
  let text = [output.stdout, output.stderr].concat();
  (output.status.code(), String::from_utf8_lossy(&text).into_owned())
}

#[test]
fn it_runs_the_tests_of_a_directory_with_what_was_granted() {
  let dir = project();
  let (code, text) = test(dir.path(), &[]);
  assert_eq!(code, Some(1), "{text}");
  assert!(text.contains("2 failed") && text.contains("1 passed"), "{text}");
  assert!(text.contains("a.spec.ts:6:3 › cart › breaks @slow"), "{text}");

  let (code, text) = test(dir.path(), &["--allow-read", ".", "--grep-invert", "@slow"]);
  assert_eq!(code, Some(0), "{text}");
  assert!(text.contains("2 passed"), "{text}");
}

#[test]
fn files_and_lines_pick_tests_and_a_config_is_read() {
  let dir = project();
  let (code, text) = test(dir.path(), &["a.spec.ts:4"]);
  assert_eq!(code, Some(0), "{text}");
  assert!(text.contains("1 passed"), "{text}");

  let config = r#"{ "projects": [{ "name": "one", "grep": "adds" }, { "name": "two", "grep": "adds" }] }"#;
  std::fs::write(dir.path().join("tests.json"), config).expect("write");
  let (code, text) = test(dir.path(), &["--config", "tests.json", "--reporter", "json=out.json"]);
  assert_eq!(code, Some(0), "{text}");
  let report = std::fs::read_to_string(dir.path().join("out.json")).expect("a report");
  let report: serde_json::Value = serde_json::from_str(&report).expect("json");
  assert_eq!(report["stats"]["expected"], 2);
}

#[test]
fn what_cannot_run_is_told_apart_from_a_failed_test() {
  let dir = project();
  let (code, text) = test(dir.path(), &["--config", "none.json"]);
  assert_eq!(code, Some(2), "{text}");
  let empty = tempfile::tempdir().expect("dir");
  let (code, text) = test(empty.path(), &[]);
  assert!(code == Some(1) && text.contains("No tests found"), "{text}");
  assert_eq!(test(empty.path(), &["--pass-with-no-tests"]).0, Some(0));
}
