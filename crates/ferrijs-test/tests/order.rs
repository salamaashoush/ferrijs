//! Hooks, fixtures, retries and `testInfo` run in the order, and say what, they do under
//! Playwright. `fixtures/order` has the specs, and what Playwright 1.64 logged for each with
//! one worker, one retry and a timeout of three seconds.

#![allow(clippy::expect_used, reason = "a test says so by failing")]

use std::path::Path;
use std::sync::Arc;

use ferrijs_test::JsFrontend;
use ferrijs_test_runner::config::{CliOverrides, TestConfig};
use ferrijs_test_runner::runner::TestRunner;

/// The log without what is no part of the order: which number a worker has, and how an
/// assertion words its failure.
fn normal(log: &str) -> Vec<String> {
  let mut workers: Vec<String> = Vec::new();
  log
    .lines()
    .map(|line| {
      let mut words: Vec<String> = line.split(' ').map(str::to_owned).collect();
      for at in 1..words.len() {
        if words[at - 1] == "worker" {
          let known = workers.iter().position(|worker| *worker == words[at]);
          let index = known.unwrap_or(workers.len());
          if known.is_none() {
            workers.push(words[at].clone());
          }
          words[at] = format!("#{index}");
        }
      }
      let line = words.join(" ");
      let received = line.replace("expect(received).toBe(expected) // Object.is equality", "expect");
      received.replace("expect(value).toBe() failed", "expect")
    })
    .collect()
}

async fn check(name: &str) {
  let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/order");
  let read = |extension: &str| {
    std::fs::read_to_string(fixtures.join(format!("{name}.{extension}"))).expect("a recorded fixture")
  };
  let dir = tempfile::tempdir().expect("temp dir");
  let log = dir.path().join("log");
  std::fs::write(&log, "").expect("write the log");
  let place = serde_json::to_string(&log).expect("a path in UTF-8");
  let spec = read("spec.ts").replace("process.env.ORDER_LOG!", &place);
  std::fs::write(dir.path().join(format!("{name}.spec.ts")), spec).expect("write the spec");

  let config = TestConfig {
    test_dir: Some(dir.path().display().to_string()),
    config_dir: Some(dir.path().to_path_buf()),
    output_dir: dir.path().join("results"),
    workers: Some(1),
    retries: 1.into(),
    timeout: 3000,
    reporter: Vec::new(),
    ..TestConfig::default()
  };
  let realm = || ferrijs::Runtime::builder().permissions(ferrijs::Permissions::all());
  let (plan, sessions) = JsFrontend::new(Arc::new(realm), "ferrijs-test-order")
    .plan(&config, dir.path())
    .await
    .expect("plan")
    .expect("a test file");
  TestRunner::new(config, CliOverrides::default()).run(plan).await;
  sessions.teardown().await;
  let ours = normal(&std::fs::read_to_string(&log).expect("read the log"));
  let theirs = normal(&read("log"));
  assert!(
    ours == theirs,
    "Playwright:\n{}\n\nferrijs:\n{}",
    theirs.join("\n"),
    ours.join("\n")
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn scopes() {
  Box::pin(check("scopes")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn serial() {
  Box::pin(check("serial")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hooks() {
  Box::pin(check("hooks")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn modes() {
  Box::pin(check("modes")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failures() {
  Box::pin(check("failures")).await;
}
