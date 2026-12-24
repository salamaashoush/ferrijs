#![allow(clippy::expect_used, clippy::panic)]
//! What keeps a realm busy, and a run that waits for it to be done.

use std::time::Duration;

use ferrijs::{Permissions, Run, RunOptions, Runtime};
use serde_json::json;

async fn run(source: &str) -> Run<serde_json::Value> {
  let rt = Runtime::builder()
    .permissions(Permissions::all())
    .build()
    .await
    .expect("realm");
  let options = RunOptions {
    timeout: Some(Duration::from_secs(5)),
    ..RunOptions::default().until_idle()
  };
  rt.eval_script(source, &[], options).await
}

fn printed(run: &Run<serde_json::Value>) -> Vec<&str> {
  run.console.iter().map(|entry| entry.message.as_str()).collect()
}

#[tokio::test]
async fn a_run_waits_for_what_it_left_behind() {
  let run = run(
    "setTimeout(() => { console.log('timer'); setTimeout(() => console.log('nested'), 1) }, 5);
     (async () => { await require('fs').promises.stat('.'); await null; console.log('file') })();
     return 'answered'",
  )
  .await;
  let mut lines = printed(&run);
  lines.sort_unstable();
  assert_eq!(lines, ["file", "nested", "timer"]);
  assert_eq!(run.result.expect("run"), json!("answered"));
}

#[tokio::test]
async fn an_unreferenced_timer_is_not_waited_for_but_fires_meanwhile() {
  let run = run(
    "const early = setInterval(() => console.log('early'), 2).unref(); setTimeout(() => clearInterval(early), 40);
     setTimeout(() => console.log('never'), 60000).unref(); AbortSignal.timeout(60000);
     const kept = setTimeout(() => console.log('kept'), 50); kept.unref(); kept.ref();
     return [kept.hasRef(), kept.unref().hasRef(), kept.ref().hasRef()]",
  )
  .await;
  let lines = printed(&run);
  assert!(lines.contains(&"early"), "{lines:?}");
  assert_eq!(lines.last(), Some(&"kept"));
  assert!(run.duration_ms < 4000);
  assert_eq!(run.result.expect("run"), json!([true, false, true]));
}

#[tokio::test]
async fn a_late_throw_ends_the_run_at_once() {
  let run = run("setTimeout(() => { throw new Error('late') }, 5); setTimeout(() => console.log('after'), 3000)").await;
  assert!(run.duration_ms < 2000);
  assert_eq!(printed(&run), Vec::<&str>::new());
  assert_eq!(run.result.expect_err("the throw").message, "late");
}

#[tokio::test]
async fn the_budget_covers_what_the_run_waits_for() {
  let rt = Runtime::builder().build().await.expect("realm");
  let options = RunOptions {
    timeout: Some(Duration::from_millis(50)),
    ..RunOptions::default().until_idle()
  };
  let run = rt.eval_script("setInterval(() => {}, 5)", &[], options).await;
  assert!(run.result.is_err());
}

#[tokio::test]
async fn a_handle_restarts_and_clears_by_number() {
  let run = run(
    "const order = []; const later = setTimeout(() => order.push('restarted'), 20);
     setTimeout(() => later.refresh().unref().ref(), 10); setTimeout(() => order.push('between'), 24);
     clearTimeout(+setTimeout(() => order.push('cleared'), 1)); clearTimeout(String(+setTimeout(() => order.push('cleared'), 1)));
     setTimeout(() => order.push('closed'), 1).close(); clearTimeout(12345); clearTimeout({}); clearTimeout(null);
     await new Promise((done) => setTimeout(done, 60)); return order",
  )
  .await;
  assert_eq!(run.result.expect("run"), json!(["between", "restarted"]));
}

#[tokio::test]
async fn promised_timers_tick_and_abort() {
  let run = run(
    "const timers = require('timers/promises'); const heard = [];
     for await (const value of timers.setInterval(1, 'tick')) if (heard.push(value) === 3) break;
     const stop = new AbortController(); setTimeout(() => stop.abort(), 1);
     const code = await timers.setTimeout(60000, null, { signal: stop.signal }).catch((error) => [error.name, error.code]);
     await timers.scheduler.wait(1);
     return [heard, code, await timers.setTimeout(1, 'value'), await timers.setImmediate('now'), require('timers').promises === timers]",
  )
  .await;
  assert_eq!(
    run.result.expect("run"),
    json!([
      ["tick", "tick", "tick"],
      ["AbortError", "ABORT_ERR"],
      "value",
      "now",
      true
    ])
  );
}
