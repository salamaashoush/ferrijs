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

fn write(dir: &Path, files: &[(&str, &str)]) {
  for (name, text) in files {
    std::fs::write(dir.join(name), text).expect("write");
  }
}

#[test]
fn a_file_that_is_not_named_is_not_even_read() {
  let dir = tempfile::tempdir().expect("dir");
  let test_of = |name: &str| format!("import {{ test }} from 'ferrijs/test'; test('{name}', () => {{}});");
  let (one, two) = (test_of("one"), test_of("two"));
  write(
    dir.path(),
    &[
      ("a.test.ts", &one),
      ("b.test.ts", &two),
      ("broken.test.ts", "this is no script"),
    ],
  );
  let (code, text) = test(dir.path(), &["a.test.ts", "b.test"]);
  assert_eq!(code, Some(0), "{text}");
  assert!(text.contains("2 passed"), "{text}");
  assert_ne!(test(dir.path(), &[]).0, Some(0));

  // A project that another depends on runs whole, whatever is named.
  std::fs::remove_file(dir.path().join("broken.test.ts")).expect("remove");
  let config = r#"{ "projects": [
    { "name": "first", "testMatch": "b.test.ts" },
    { "name": "then", "testMatch": "a.test.ts", "dependencies": ["first"] }] }"#;
  write(dir.path(), &[("tests.json", config)]);
  let (code, text) = test(dir.path(), &["--config", "tests.json", "a.test.ts"]);
  assert_eq!(code, Some(0), "{text}");
  assert!(text.contains("2 passed"), "{text}");
}

fn git(dir: &Path, args: &[&str]) {
  let identity = ["-c", "user.name=Salama Ashoush", "-c", "user.email=salama@example.com"];
  let done = Command::new("git")
    .args(identity)
    .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
    .args(args)
    .current_dir(dir)
    .output()
    .expect("git");
  assert!(
    done.status.success(),
    "{args:?}: {}",
    String::from_utf8_lossy(&done.stderr)
  );
}

#[test]
fn only_what_a_change_reaches_runs() {
  let dir = tempfile::tempdir().expect("dir");
  let head = "import { test } from 'ferrijs/test';";
  let cart = format!("{head} import {{ total }} from './cart'; test('cart', () => {{ total }});");
  let user = format!("{head} import './user.cjs'; test('user', () => {{}});");
  let alone = format!("{head} test('alone', () => {{}});");
  write(
    dir.path(),
    &[
      ("cart.test.ts", &cart),
      ("user.test.ts", &user),
      ("alone.test.ts", &alone),
      ("cart.ts", "export { sum as total } from './deep';"),
      ("deep.ts", "export const sum = 1;"),
      ("user.cjs", "module.exports = require('./name.cjs');"),
      ("name.cjs", "module.exports = 'salama';"),
      ("notes.txt", "nothing imports this"),
    ],
  );
  let passed = |args: &[&str]| {
    let (code, text) = test(dir.path(), args);
    assert_eq!(code, Some(0), "{args:?}: {text}");
    let ran = ["cart", "user", "alone"]
      .into_iter()
      .filter(|name| text.contains(&format!("› {name} (")));
    ran.collect::<Vec<_>>()
  };
  let (code, text) = test(dir.path(), &["--only-changed"]);
  assert_eq!(code, Some(2), "{text}");
  assert!(text.contains("cannot tell which files have changed"), "{text}");

  git(dir.path(), &["init", "-q"]);
  git(dir.path(), &["add", "."]);
  git(dir.path(), &["commit", "-q", "-m", "first"]);
  assert!(
    passed(&["--only-changed"]).is_empty(),
    "nothing has, which is no failure"
  );

  write(
    dir.path(),
    &[("deep.ts", "export const sum = 2;"), ("notes.txt", "still nothing")],
  );
  assert_eq!(passed(&["--only-changed"]), ["cart"], "through what it imports");
  git(dir.path(), &["commit", "-q", "-a", "-m", "second"]);
  assert_eq!(passed(&["--only-changed"]), [""; 0]);
  write(dir.path(), &[("name.cjs", "module.exports = 'sashoush';")]);
  assert_eq!(passed(&["--only-changed"]), ["user"], "through require as well");
  assert_eq!(passed(&["--only-changed", "HEAD~1"]), ["cart", "user"]);
  assert_eq!(passed(&["cart.test.ts", "--only-changed", "HEAD~1"]), ["cart"]);

  write(dir.path(), &[("new.test.ts", &alone)]);
  assert_eq!(
    passed(&["--only-changed"]),
    ["user", "alone"],
    "one that git does not know"
  );
  std::fs::remove_file(dir.path().join("new.test.ts")).expect("remove");
  write(dir.path(), &[("tsconfig.json", "{}")]);
  assert_eq!(
    passed(&["--only-changed"]),
    ["cart", "user", "alone"],
    "what every file goes by"
  );

  let (code, text) = test(dir.path(), &["--only-changed", "nobody"]);
  assert_eq!(code, Some(2), "{text}");
  assert!(text.contains("nobody"), "{text}");
}
