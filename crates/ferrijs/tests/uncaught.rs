#![allow(clippy::expect_used, clippy::unwrap_used)]
//! An exception nothing caught fails the run it happened in, as Node
//! exits on it, and reaches the host's hook when no run is there.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ferrijs::extension::FnExtension;
use ferrijs::{RunOptions, Runtime, ScriptError, ScriptErrorKind};
use rquickjs::Ctx;
use rquickjs::function::Func;

async fn failure(source: &str) -> ScriptError {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.expect_err("the run should fail")
}

#[tokio::test]
async fn every_source_of_an_uncaught_throw_fails_the_run() {
  for (source, message) in [
    (
      "setTimeout(() => { throw new TypeError('timer') }, 0); await new Promise((r) => setTimeout(r, 20));",
      "timer",
    ),
    (
      "let n = 0; const id = setInterval(() => { if (++n === 2) throw new Error('interval') }, 1); await new Promise((r) => setTimeout(r, 50)); clearInterval(id);",
      "interval",
    ),
    (
      "queueMicrotask(() => { throw new Error('microtask') }); await null;",
      "microtask",
    ),
    (
      "process.nextTick(() => { throw new Error('tick') }); await null;",
      "tick",
    ),
    (
      "setImmediate(() => { throw new Error('immediate') }); await new Promise((r) => setTimeout(r, 10));",
      "immediate",
    ),
  ] {
    let error = failure(source).await;
    assert_eq!(error.kind, ScriptErrorKind::Runtime, "{source}");
    assert_eq!(error.message, message, "{source}");
  }
}

#[tokio::test]
async fn the_thrown_error_keeps_its_name() {
  let error =
    failure("setTimeout(() => { throw new TypeError('typed') }, 0); await new Promise((r) => setTimeout(r, 20));")
      .await;
  assert_eq!(error.name.as_deref(), Some("TypeError"));
}

/// Not yet: rquickjs reads a settled promise without marking it handled,
/// so a rejection Rust consumed would read as unhandled.
#[tokio::test]
async fn an_unhandled_rejection_does_not_fail_the_run() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_script(
      "Promise.reject(new Error('a'));
       (async () => { throw new Error('b') })();
       await new Promise((r) => setTimeout(r, 10));
       return 'fine';",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!("fine"));
}

#[tokio::test]
async fn a_run_waiting_on_work_the_throw_cut_short_fails_at_once() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let started = Instant::now();
  let run = realm
    .eval_script(
      "await new Promise((resolve) => setTimeout(() => { throw new Error('never resolves'); resolve(); }, 0));",
      &[],
      RunOptions {
        timeout: Some(Duration::from_secs(10)),
        ..RunOptions::default()
      },
    )
    .await;
  assert_eq!(run.result.unwrap_err().message, "never resolves");
  assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
  assert!(!run.poisoned);
  let next = realm.eval_script("return 1", &[], RunOptions::default()).await;
  assert_eq!(next.result.unwrap(), serde_json::json!(1));
}

#[tokio::test]
async fn a_timeout_inside_a_callback_is_reported_as_the_timeout() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_script(
      "await new Promise((resolve) => setTimeout(() => { for (;;) {} }, 0));",
      &[],
      RunOptions {
        timeout: Some(Duration::from_millis(100)),
        ..RunOptions::default()
      },
    )
    .await;
  assert_eq!(run.result.unwrap_err().kind, ScriptErrorKind::Timeout);
}

#[tokio::test]
async fn outside_a_run_the_hook_hears_it() {
  let heard: Arc<Mutex<Vec<String>>> = Arc::default();
  let sink = Arc::clone(&heard);
  let realm = Runtime::builder()
    .on_uncaught(move |error| sink.lock().unwrap().push(error.message))
    .build()
    .await
    .expect("runtime");
  let run = realm
    .eval_script(
      "setTimeout(() => { throw new Error('after the run') }, 30);
       setTimeout(() => queueMicrotask(() => { throw new Error('queued after') }), 30);
       return 'done';",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!("done"));
  let deadline = Instant::now() + Duration::from_secs(5);
  while heard.lock().unwrap().len() < 2 && Instant::now() < deadline {
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  let mut heard = heard.lock().unwrap().clone();
  heard.sort();
  assert_eq!(heard, ["after the run", "queued after"]);
}

#[tokio::test]
async fn a_script_that_listens_for_uncaught_exceptions_takes_them() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_script(
      "const heard = [];
       process.on('uncaughtExceptionMonitor', (error) => heard.push('monitor ' + error.message));
       process.on('uncaughtException', (error, origin) => heard.push(error.message + ' ' + origin));
       setTimeout(() => { throw new Error('timer') }, 0);
       process.nextTick(() => { throw new Error('tick') });
       await new Promise((resolve) => setTimeout(resolve, 30));
       return heard;",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    run.result.unwrap(),
    serde_json::json!([
      "monitor tick",
      "tick uncaughtException",
      "monitor timer",
      "timer uncaughtException"
    ])
  );
}

#[tokio::test]
async fn what_an_uncaught_exception_listener_throws_fails_the_run() {
  let error = failure(
    "process.on('uncaughtException', () => { throw new Error('from the listener') });
     setTimeout(() => { throw new Error('first') }, 0);
     await new Promise((resolve) => setTimeout(resolve, 30));",
  )
  .await;
  assert_eq!(error.message, "from the listener");
}

async fn strict() -> Runtime {
  let builder = Runtime::builder().fail_on_unhandled_rejection(true);
  builder.build().await.expect("runtime")
}

#[tokio::test]
async fn a_rejection_nobody_listens_to_fails_the_run_where_the_host_says_so() {
  for (source, name, message) in [
    ("Promise.reject(new TypeError('a'));", "TypeError", "a"),
    ("(async () => { throw new RangeError('b') })();", "RangeError", "b"),
    (
      "Promise.reject('c');",
      "UnhandledPromiseRejection",
      "This error originated either by throwing inside of an async function without a catch block, or by rejecting a \
       promise which was not handled with .catch(). The promise rejected with the reason \"c\".",
    ),
  ] {
    let source = format!("{source} await new Promise((r) => setTimeout(r, 10));");
    let run = strict().await.eval_script(&source, &[], RunOptions::default()).await;
    let error = run.result.expect_err(&source);
    assert_eq!((error.name.as_deref(), error.message.as_str()), (Some(name), message));
  }
}

#[tokio::test]
async fn a_rejection_that_is_listened_to_in_time_is_nobodys_business() {
  let run = strict()
    .await
    .eval_script(
      "const assert = require('assert');
       const late = Promise.reject(1); queueMicrotask(() => late.catch(() => {}));
       try { await (async () => { throw 2 })() } catch {}
       await Promise.allSettled([Promise.reject(3), assert.rejects(Promise.reject(new Error('4')))]);
       await assert.rejects(async () => { throw new Error('5') });
       for (let after = 0; after < 6; after++) {
         await assert.rejects(Promise.reject(new Error('7')), { message: '7' });
         for (let ticks = 0; ticks < after; ticks++) await null;
         await assert.rejects(Promise.reject(new Error('8')), { message: '8' });
       }
       const { readable, writable } = new TransformStream();
       const writer = writable.getWriter(); writer.closed; await readable.cancel(6);
       await new Promise((r) => setTimeout(r, 10));
       return 'fine'",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!("fine"));
}

#[tokio::test]
async fn process_hears_of_rejections_first_whatever_the_host_says() {
  for realm in [strict().await, Runtime::builder().build().await.expect("runtime")] {
    let run = realm
      .eval_script(
        "const said = [];
         process.on('unhandledRejection', (reason, promise) => said.push(['unhandled', reason, promise instanceof Promise]));
         process.on('rejectionHandled', (promise) => said.push(['handled', promise === late]));
         const late = Promise.reject('late');
         await new Promise((r) => setTimeout(r, 5));
         late.catch(() => {});
         await new Promise((r) => setTimeout(r, 5));
         return said",
        &[],
        RunOptions::default(),
      )
      .await;
    let expected = serde_json::json!([["unhandled", "late", true], ["handled", true]]);
    assert_eq!(run.result.unwrap(), expected);
  }
}

/// What the realm was in the middle of is let go of as it ends, and that is no
/// time to call its iterators: their `return` is the script's.
#[tokio::test]
async fn no_script_runs_as_a_realm_ends() {
  let calls = Arc::new(Mutex::new(Vec::new()));
  let hears = Arc::clone(&calls);
  let tell = FnExtension::new("tell", move |ctx: &Ctx<'_>| {
    let hears = Arc::clone(&hears);
    ctx
      .globals()
      .set("tell", Func::from(move |what: String| hears.lock().unwrap().push(what)))
  });
  let builder = Runtime::builder().fail_on_unhandled_rejection(true).extension(tell);
  let realm = builder.build().await.expect("runtime");
  let run = realm
    .eval_script(
      "const { pipeline } = require('stream');
       const source = { [Symbol.asyncIterator]: () => ({
         next: async () => (tell('next'), { value: 1, done: false }), return: () => tell('return') }) };
       const full = () => new WritableStream({ write: () => new Promise(() => {}) });
       pipeline(source, full(), () => {});
       pipeline(new ReadableStream({ pull: (c) => c.enqueue(1) }), full(), () => {});
       await new Promise((r) => setTimeout(r, 5));
       return 'left'",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!("left"));
  drop(realm);
  // The loop ends on its own task, and the realm lets go of the function last.
  let ended = Instant::now();
  while Arc::strong_count(&calls) > 1 && ended.elapsed() < Duration::from_secs(5) {
    tokio::time::sleep(Duration::from_millis(1)).await;
  }
  assert_eq!(Arc::strong_count(&calls), 1);
  assert_eq!(*calls.lock().unwrap(), ["next", "next"]);
}

#[tokio::test]
async fn what_is_thrown_and_is_no_error_is_shown_as_the_console_shows_it() {
  for (source, name, message) in [
    ("throw { a: 1 }", None, "{ a: 1 }"),
    ("throw 'x'", None, "x"),
    (
      "throw new DOMException('gone', 'AbortError')",
      Some("AbortError"),
      "gone",
    ),
  ] {
    let error = failure(source).await;
    assert_eq!((error.name.as_deref(), error.message.as_str()), (name, message));
  }
}
