//! A realm's own limit stands still while the process is held.
#![allow(clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use ferrijs_test::ParkedClock;
use ferrijs_test_runner::pause;

#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_is_held_has_the_time_after_it() {
  let limits = ferrijs::Limits {
    timeout: Some(Duration::from_millis(300)),
    ..ferrijs::Limits::default()
  };
  let builder = ferrijs::Runtime::builder().limits(limits);
  let realm = builder
    .pause_clock(Arc::new(ParkedClock))
    .build()
    .await
    .expect("a realm");
  let run = realm.eval_script(
    "const until = Date.now() + 900; while (Date.now() < until) {} return 'done'",
    &[],
    ferrijs::RunOptions::default(),
  );
  let held = async {
    let _held = pause::park();
    tokio::time::sleep(Duration::from_millis(1000)).await;
  };
  let (run, ()) = tokio::join!(run, held);
  assert_eq!(run.result.expect("in time"), "done");
  let run = realm.eval_script("while (true) {}", &[], ferrijs::RunOptions::default());
  assert!(run.await.result.is_err());
}
