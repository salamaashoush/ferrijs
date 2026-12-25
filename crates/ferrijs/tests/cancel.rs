#![allow(clippy::expect_used)]
//! A run that is asked to stop before it is made to.

use std::time::{Duration, Instant};

use ferrijs::js::{Ctx, Function};
use ferrijs::value::settle;
use ferrijs::{Cancel, Ended, JsResultExt, Run, RunOptions, Runtime, ScriptErrorKind};

async fn realm() -> Runtime {
  Runtime::builder().build().await.expect("a realm")
}

async fn call(realm: &Runtime, source: &str, options: RunOptions) -> Run<String> {
  let source = source.to_owned();
  let cancel = options.cancel.clone().unwrap_or_default();
  let body: ferrijs::RunBody<String> = Box::new(move |ctx: Ctx<'_>| {
    Box::pin(async move {
      let handler: Function<'_> = ctx.eval(source).or_script_error(&ctx)?;
      let signal = cancel.signal(&ctx).or_script_error(&ctx)?;
      let answer = handler.call((signal,)).or_script_error(&ctx)?;
      settle(&ctx, answer).await?.get().or_script_error(&ctx)
    })
  });
  tokio::time::timeout(Duration::from_secs(20), realm.run(options, body))
    .await
    .expect("the run ends")
}

fn within(timeout: u64, grace: u64) -> RunOptions {
  RunOptions {
    timeout: Some(Duration::from_millis(timeout)),
    grace: Some(Duration::from_millis(grace)),
    cancel: Some(Cancel::new()),
    ..RunOptions::default()
  }
}

const LISTENS: &str = "(signal) => new Promise((resolve) => signal.addEventListener('abort', () => {
  globalThis.why = signal.reason.name; resolve('stopped') }))";

#[tokio::test(flavor = "multi_thread")]
async fn one_that_stops_in_time_leaves_the_realm_alive() {
  let realm = realm().await;
  let run = call(&realm, LISTENS, within(30, 5000)).await;
  assert_eq!(run.ended, Ended::Stopped);
  assert_eq!(run.result.expect_err("late").kind, ScriptErrorKind::Timeout);
  assert!(run.duration_ms < 3000 && !run.poisoned && !realm.poisoned());
  let why = call(&realm, "() => globalThis.why", within(1000, 1000)).await;
  assert_eq!(why.ended, Ended::Finished);
  assert_eq!(why.result.expect("runs"), "TimeoutError");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_host_cancels_from_another_thread_or_before() {
  let realm = realm().await;
  let options = within(60_000, 5000);
  let cancel = options.cancel.clone().expect("one");
  let later = cancel.clone();
  std::thread::spawn(move || {
    std::thread::sleep(Duration::from_millis(30));
    later.cancel();
  });
  let run = call(&realm, LISTENS, options).await;
  assert_eq!(
    (run.ended, run.result.expect_err("cancelled").kind),
    (Ended::Stopped, ScriptErrorKind::Cancelled)
  );
  assert!(cancel.is_asked());

  let mut options = within(60_000, 5000);
  options.cancel = Some(cancel);
  let source = "async (signal) => { globalThis.known = signal.aborted; await new Promise((go) => setTimeout(go, 1)); return 'over' }";
  let run = call(&realm, source, options).await;
  assert_eq!(run.ended, Ended::Stopped);
  let known = call(&realm, "() => String(globalThis.known)", within(1000, 1000)).await;
  assert_eq!(known.result.expect("runs"), "true");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_does_not_stop_is_halted() {
  for source in [
    "() => new Promise(() => {})",
    "() => { while (true) {} }",
    "async () => { while (true) await 0 }",
    "async () => { while (true) await new Promise((go) => setTimeout(go, 1)) }",
  ] {
    let realm = realm().await;
    let started = Instant::now();
    let run = call(&realm, source, within(50, 100)).await;
    assert_eq!(run.ended, Ended::Halted, "{source}");
    assert_eq!(run.result.expect_err(source).kind, ScriptErrorKind::Timeout);
    assert!(run.poisoned && realm.poisoned());
    assert!(started.elapsed() < Duration::from_secs(5), "{source}");
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn other_runs_go_on_beside_one_that_stopped() {
  let realm = realm().await;
  let slow = "async () => { await new Promise((go) => setTimeout(go, 400)); return 'mine' }";
  let (other, late) = tokio::join!(
    call(&realm, slow, within(10_000, 10)),
    call(&realm, LISTENS, within(30, 5000))
  );
  assert_eq!(late.ended, Ended::Stopped);
  assert_eq!(
    (other.ended, other.result.expect("runs").as_str()),
    (Ended::Finished, "mine")
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_ends_by_itself_says_so() {
  let realm = realm().await;
  let run = call(&realm, "() => 'quick'", within(1000, 1000)).await;
  assert_eq!(
    (run.ended, run.result.expect("runs").as_str()),
    (Ended::Finished, "quick")
  );
  let run = call(&realm, "() => { throw new Error('own') }", within(1000, 1000)).await;
  assert_eq!(
    (run.ended, run.result.expect_err("throws").kind),
    (Ended::Finished, ScriptErrorKind::Runtime)
  );
  let halted = realm
    .eval_script(
      "while (true) {}",
      &[],
      RunOptions {
        timeout: Some(Duration::from_millis(50)),
        ..RunOptions::default()
      },
    )
    .await;
  assert_eq!(halted.ended, Ended::Halted);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_is_over_before_its_host_looks_was_stopped_all_the_same() {
  let realm = realm().await;
  let options = within(60_000, 5000);
  let cancel = options.cancel.clone().expect("one");
  let body: ferrijs::RunBody<()> = Box::new(move |_| {
    cancel.cancel();
    Box::pin(async { Ok(()) })
  });
  let run = realm.run(options, body).await;
  assert_eq!(run.ended, Ended::Stopped);
  assert_eq!(run.result.expect_err("cancelled").kind, ScriptErrorKind::Cancelled);
}
