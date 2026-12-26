#![allow(clippy::expect_used)]
//! `--strict` runs a file that is not trusted.

use std::process::Command;

/// What `main` prints, or why it failed.
fn run(main: &str, source: &str, args: &[&str]) -> Result<String, String> {
  let dir = tempfile::tempdir().expect("dir");
  std::fs::write(dir.path().join("secret.js"), "export const secret = 'hunter'").expect("write");
  std::fs::write(dir.path().join("secret.json"), r#"{"secret":"hunter"}"#).expect("write");
  let file = dir.path().join(main);
  std::fs::write(&file, source).expect("write");
  let output = Command::new(env!("CARGO_BIN_EXE_ferrijs"))
    .args(["run", "--strict"])
    .args(args)
    .arg(file)
    .output()
    .expect("runs");
  let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
  if output.status.success() {
    Ok(text(&output.stdout))
  } else {
    Err(text(&output.stderr))
  }
}

#[test]
fn a_script_and_a_module_run() {
  let names = "['process', 'require', 'module', '__filename', 'fetch'].filter((name) => name in globalThis).length";
  assert_eq!(run("a.js", &format!("console.log({names})"), &[]), Ok("0".into()));
  let typed = format!("const count: number = {names}; console.log(count); export {{}}");
  assert_eq!(run("a.ts", &typed, &[]), Ok("0".into()));
}

#[test]
fn no_other_file_is_read_into_it() {
  for source in [
    "import { secret } from './secret.js'; console.log(secret)",
    "import data from './secret.json'; console.log(data.secret)",
    "export * from './secret.js'",
    "console.log((await import('./secret.js')).secret); export {}",
    "import fs from 'node:fs'; console.log(typeof fs)",
  ] {
    let answer = run("a.mjs", source, &[]);
    assert!(
      answer.as_ref().is_err_and(|said| !said.contains("hunter")),
      "{source}: {answer:?}"
    );
  }
}

#[test]
fn processor_time_is_bounded_and_grants_are_refused() {
  let halted = run("a.js", "while (true) {}", &["--cpu", "1"]).expect_err("halted");
  assert!(halted.contains("processor time of 1000ms"), "{halted}");
  let refused = run("a.js", "1", &["--allow-all"]).expect_err("refused");
  assert!(refused.contains("cannot be used with"), "{refused}");
}
