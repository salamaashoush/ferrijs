#![allow(clippy::expect_used)]
//! A script that is the whole program: what it hears of its process.

use std::process::{Command, Output};

fn run(source: &str) -> Output {
  let dir = tempfile::tempdir().expect("dir");
  let file = dir.path().join("main.cjs");
  std::fs::write(&file, source).expect("write");
  Command::new(env!("CARGO_BIN_EXE_ferrijs"))
    .args(["run", "-A"])
    .arg(file)
    .output()
    .expect("runs")
}

fn lines(output: &Output) -> Vec<String> {
  let text = String::from_utf8_lossy(&output.stdout);
  text.lines().map(str::to_owned).collect()
}

#[test]
fn before_exit_is_asked_until_there_is_no_more_to_do() {
  let output = run(
    "let asked = 0; process.on('exit', (code) => console.log('exit', code));
     process.on('beforeExit', () => { console.log('before', ++asked);
       if (asked < 3) setTimeout(() => console.log('more'), 1); else process.exitCode = 4 })",
  );
  assert_eq!(
    lines(&output),
    ["before 1", "more", "before 2", "more", "before 3", "exit 4"],
    "{output:?}"
  );
  assert_eq!(output.status.code(), Some(4));
}

#[test]
fn a_failure_before_the_exit_is_one_of_the_program() {
  let output = run("process.on('beforeExit', () => { throw new Error('no such luck') })");
  assert_eq!(output.status.code(), Some(1));
  assert!(
    String::from_utf8_lossy(&output.stderr).contains("no such luck"),
    "{output:?}"
  );
}

#[test]
#[cfg(unix)]
fn a_signal_is_heard_while_somebody_listens_and_ends_the_program_after() {
  use std::os::unix::process::ExitStatusExt as _;

  let output = run(
    "process.on('SIGUSR2', (...said) => { console.log(...said);
       process.removeAllListeners('SIGUSR2'); process.kill(process.pid, 'SIGUSR2') });
     process.kill(process.pid, 'SIGUSR2'); setTimeout(() => console.log('still here'), 5000)",
  );
  let number = output.status.signal().expect("ended by a signal");
  assert_eq!(lines(&output), [format!("SIGUSR2 {number}")], "{output:?}");
}
