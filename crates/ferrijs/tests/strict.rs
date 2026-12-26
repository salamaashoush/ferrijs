//! What a realm for a script that is not trusted has, and the budget of processor time.

use std::time::{Duration, Instant};

use ferrijs::{Ended, Limits, Permissions, RunOptions, Runtime, ScriptErrorKind};

async fn eval(realm: &Runtime, source: &str) -> Result<serde_json::Value, String> {
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.map_err(|error| error.message)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_strict_realm_computes_and_reaches_nothing() {
  let realm = Runtime::builder().strict().build().await.expect("a realm");
  let absent = eval(
    &realm,
    "return ['process', 'require', 'fetch', 'Request', 'Response', 'WebSocket', 'fs'].filter((name) => name in globalThis)",
  );
  assert_eq!(absent.await, Ok(serde_json::json!([])));

  for source in [
    "return eval('1')",
    "return new Function('return 1')()",
    "return (() => {}).constructor('return 1')()",
    "return (async () => {}).constructor('return 1')()",
    "'use strict'; Array.prototype.map = 1",
    "'use strict'; Object.prototype.own = 1",
    "return await import('node:fs')",
    "return await import('path')",
    "return await import('./a.js')",
    "return await import('/etc/hosts')",
    "return await import('file:///etc/hosts')",
  ] {
    let answer = eval(&realm, source).await;
    assert!(answer.is_err(), "{source} answers {answer:?}");
  }

  let works = "const url = new URL('https://example.com/a?b=1');
    await new Promise((go) => setTimeout(go, 1));
    return [url.pathname, new TextEncoder().encode('é').length, performance.now() % 1, [1, 2].map((n) => n * 2)]";
  assert_eq!(eval(&realm, works).await, Ok(serde_json::json!(["/a", 2, 0, [2, 4]])));
}

#[tokio::test(flavor = "multi_thread")]
async fn strict_takes_back_what_was_granted_before_it() {
  let realm = Runtime::builder()
    .permissions(Permissions::all())
    .fs_global(true)
    .strict();
  let realm = realm.build().await.expect("a realm");
  assert_eq!(*realm.permissions().permissions(), Permissions::none());
  assert_eq!(eval(&realm, "return typeof fs").await, Ok("undefined".into()));
}

fn with_cpu(ms: u64) -> Limits {
  Limits {
    cpu: Some(Duration::from_millis(ms)),
    ..Limits::default()
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn work_past_the_processor_time_is_halted() {
  for source in [
    "while (true) {}",
    "while (true) await 0",
    "/(a|a)*b/.test('a'.repeat(40))",
    "while (true) await new Promise((go) => setTimeout(go, 0))",
  ] {
    let realm = Runtime::builder().limits(with_cpu(50)).build().await.expect("a realm");
    let started = Instant::now();
    let run = realm.eval_script(source, &[], RunOptions::default()).await;
    assert_eq!(run.ended, Ended::Halted, "{source}");
    let error = run.result.expect_err(source);
    assert_eq!(
      (error.kind, error.message.as_str()),
      (ScriptErrorKind::Timeout, "script exceeded its processor time of 50ms"),
      "{source}"
    );
    assert!(run.poisoned && realm.poisoned(), "{source}");
    assert!(started.elapsed() < Duration::from_secs(60), "{source}");
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_and_earlier_runs_use_none_of_it() {
  let realm = Runtime::builder().limits(with_cpu(300)).build().await.expect("a realm");
  let waits = "await new Promise((go) => setTimeout(go, 600)); return 'done'";
  assert_eq!(eval(&realm, waits).await, Ok("done".into()));
  // Each takes most of a budget, which the next has anew.
  let works = "const end = Date.now() + 100; while (Date.now() < end) {} return 'done'";
  for _ in 0..6 {
    assert_eq!(eval(&realm, works).await, Ok("done".into()));
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_has_its_own_budget_beside_one_that_has_none() {
  let realm = Runtime::builder().build().await.expect("a realm");
  let free = RunOptions::default();
  let bounded = RunOptions {
    cpu: Some(Duration::from_millis(400)),
    ..RunOptions::default()
  };
  // The first has worked for longer than the second may when that one begins.
  let first = realm.eval_script(
    "const end = Date.now() + 800; while (Date.now() < end) {} return 1",
    &[],
    free,
  );
  let second = async {
    tokio::time::sleep(Duration::from_millis(100)).await;
    realm.eval_script("return 2", &[], bounded).await
  };
  let (first, second) = tokio::join!(first, second);
  assert_eq!(first.result.expect("runs"), 1);
  assert_eq!(second.result.expect("runs"), 2);
}
