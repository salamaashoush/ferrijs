#![allow(clippy::expect_used)]
//! What a run leaves in its realm runs after it, with no budget of a run's. None of
//! it may keep the realm for itself, and a realm that broke says so.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ferrijs::extension::FnExtension;
use ferrijs::{Limits, RunOptions, Runtime, ScriptErrorKind};
use rquickjs::function::Func;

async fn realm(limits: Limits) -> Runtime {
  Runtime::builder().limits(limits).build().await.expect("a realm")
}

fn brief() -> Limits {
  Limits {
    timeout: Some(Duration::from_millis(300)),
    ..Limits::default()
  }
}

async fn eval(realm: &Runtime, source: &str) -> ferrijs::Run<serde_json::Value> {
  let run = realm.eval_script(source, &[], RunOptions::default());
  tokio::time::timeout(Duration::from_secs(20), run)
    .await
    .expect("the realm answers")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_callback_that_never_ends_is_halted() {
  for left in [
    "setTimeout(() => { while (true) {} }, 10)",
    "setTimeout(() => { const again = () => { Promise.resolve().then(again) }; again() }, 10)",
  ] {
    let realm = realm(brief()).await;
    let first = eval(&realm, &format!("{left}; return 'done'")).await;
    assert_eq!(first.result.expect("runs"), "done");
    let started = Instant::now();
    while !realm.poisoned() {
      assert!(
        started.elapsed() < Duration::from_secs(10),
        "{left} still has the realm"
      );
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let next = eval(&realm, "return 1").await;
    assert!(next.poisoned && next.result.is_err());
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn callbacks_that_end_are_left_alone() {
  let realm = realm(brief()).await;
  let source = "
    globalThis.count = 0;
    const busy = (ms) => { const until = Date.now() + ms; while (Date.now() < until) {} };
    const timer = setInterval(() => { busy(100); if (++count === 6) clearInterval(timer) }, 1);
    return 'left'";
  assert_eq!(eval(&realm, source).await.result.expect("runs"), "left");
  tokio::time::sleep(Duration::from_millis(1200)).await;
  assert!(!realm.poisoned());
  assert_eq!(eval(&realm, "return count").await.result.expect("runs"), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_without_a_budget_takes_its_time() {
  let realm = realm(Limits {
    timeout: None,
    ..Limits::default()
  })
  .await;
  let source = "const until = Date.now() + 600; while (Date.now() < until) {} return 'over'";
  assert_eq!(eval(&realm, source).await.result.expect("runs"), "over");
}

#[tokio::test(flavor = "multi_thread")]
async fn running_out_of_memory_between_jobs_is_told() {
  let realm = realm(Limits {
    memory: 32 << 20,
    timeout: Some(Duration::from_secs(15)),
    ..Limits::default()
  })
  .await;
  let source = "
    const kept = []; const more = () => { kept.push(new Array(1000).fill(1)); return Promise.resolve().then(more) };
    more(); await new Promise(() => {})";
  let run = eval(&realm, source).await;
  let error = run.result.expect_err("no memory is left");
  assert_eq!(error.kind, ScriptErrorKind::MemoryLimit, "{error}");
  assert!(run.poisoned && realm.poisoned());
  assert!(eval(&realm, "return 1").await.poisoned);
}

/// Where it runs out differs with the last kilobyte. In a queue, in a promise, or before
/// there is an error to throw: it is told each time, and the run does not wait in vain.
#[tokio::test(flavor = "multi_thread")]
async fn running_out_of_memory_is_told_wherever_it_happens() {
  let source =
    "const kept = []; const more = () => { kept.push(new Array(1000).fill(1)); return Promise.resolve().then(more) };
    more(); await new Promise(() => {})";
  for step in 0..80 {
    let realm = realm(Limits {
      memory: (16 << 20) + step * 997,
      timeout: Some(Duration::from_secs(10)),
      ..Limits::default()
    })
    .await;
    let error = eval(&realm, source).await.result.expect_err("no memory is left");
    assert_eq!(error.kind, ScriptErrorKind::MemoryLimit, "at step {step}: {error}");
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_rust_holds_counts_against_the_limit() {
  let hold = |make: &str| {
    format!(
      "const text = 'x'.repeat(1 << 20), kept = [];
       for (let i = 0; i < 400; i++) kept.push({make});
       return kept.length"
    )
  };
  let small = || Limits {
    memory: 64 << 20,
    ..Limits::default()
  };
  for make in [
    "new Uint8Array(1 << 20)",
    "Buffer.alloc(1 << 20)",
    "Buffer.from(text)",
    "new TextEncoder().encode(text)",
    "new Blob([text])",
    "crypto.getRandomValues(new Uint8Array(65536)) && require('crypto').randomBytes(1 << 20)",
    "await new Response(text).arrayBuffer()",
    "[...Array(2000)].map(() => setTimeout(() => {}, 1e8))",
  ] {
    let realm = realm(small()).await;
    let run = eval(&realm, &hold(make)).await;
    let error = run.result.expect_err(make);
    assert_eq!(error.kind, ScriptErrorKind::MemoryLimit, "{make}: {error}");
  }

  // What is let go of makes room, also where only the collector finds that it was.
  let realm = realm(small()).await;
  let source = "
    let sum = 0;
    for (let i = 0; i < 400; i++) sum += Buffer.alloc(1 << 20).length;
    for (let i = 0; i < 400; i++) { const loop = { bytes: Buffer.alloc(1 << 20) }; loop.self = loop; sum += loop.bytes.length }
    for (let i = 0; i < 20000; i++) clearTimeout(setTimeout(() => {}, 1e8));
    await new Promise((resolve) => setTimeout(resolve, 5));
    return [sum >> 20, Buffer.alloc(40 << 20).length >> 20]";
  let run = eval(&realm, source).await;
  assert_eq!(run.result.expect("runs"), serde_json::json!([800, 40]));
}

/// The engine settles no promise with an error of its own, so whoever awaits the
/// function would wait until the deadline.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_breaks_after_a_timer_ends_at_once() {
  let limits = Limits {
    memory: 64 << 20,
    timeout: Some(Duration::from_secs(15)),
    ..Limits::default()
  };
  for (source, kind) in [
    ("new Uint8Array(100 << 20)", ScriptErrorKind::MemoryLimit),
    ("Buffer.alloc(100 << 20)", ScriptErrorKind::MemoryLimit),
    ("throw new TypeError('own')", ScriptErrorKind::Runtime),
  ] {
    let realm = realm(limits).await;
    let started = Instant::now();
    let run = eval(
      &realm,
      &format!("await new Promise((resolve) => setTimeout(resolve, 5)); {source}"),
    )
    .await;
    assert_eq!(run.result.expect_err(source).kind, kind, "{source}");
    assert!(started.elapsed() < Duration::from_secs(5), "{source}");
    assert_eq!(realm.poisoned(), kind == ScriptErrorKind::MemoryLimit, "{source}");
  }
}

/// The engine sees such a call as one step of ten thousand between two looks at the
/// clock.
#[tokio::test(flavor = "multi_thread")]
async fn native_calls_do_not_outlast_the_deadline() {
  for source in [
    "const items = Array.from({ length: 1e5 }, (_, at) => (at * 7919) % 100003); while (true) items.sort()",
    "const items = Array.from({ length: 1e5 }, (_, at) => (at * 7919) % 100003); while (true) { try { items.sort() } catch {} }",
    "const items = new Uint8Array(1 << 24); while (true) items.indexOf(1)",
    "setTimeout(() => { const items = new Uint8Array(1 << 24); while (true) items.indexOf(1) }, 5); await new Promise(() => {})",
  ] {
    let realm = realm(brief()).await;
    let started = Instant::now();
    let run = eval(&realm, source).await;
    assert_eq!(run.result.expect_err(source).kind, ScriptErrorKind::Timeout, "{source}");
    assert!(run.poisoned && realm.poisoned());
    assert!(
      started.elapsed() < Duration::from_secs(8),
      "{:?} {source}",
      started.elapsed()
    );
    drop(realm);
  }
  // Outside a run too.
  let realm = realm(brief()).await;
  let left = "setTimeout(() => { const items = new Uint8Array(1 << 24); while (true) items.indexOf(1) }, 20)";
  assert!(eval(&realm, left).await.result.is_ok());
  let started = Instant::now();
  while !realm.poisoned() {
    assert!(started.elapsed() < Duration::from_secs(8));
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

/// The budget of a run is its own. What spins already when it is submitted does not
/// get it, and the run does not answer from a realm that was halted before it began.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_lends_its_budget_to_nobody() {
  for spin in [
    "while (true) {}",
    "const items = new Uint8Array(1 << 24); while (true) items.indexOf(1)",
  ] {
    let spins = Arc::new(AtomicBool::new(false));
    let begun = Arc::clone(&spins);
    let tells = FnExtension::new("spins", move |ctx: &rquickjs::Ctx<'_>| {
      let begun = Arc::clone(&begun);
      let tell = Func::from(move || begun.store(true, Ordering::SeqCst));
      ctx.globals().set("spins", tell)
    });
    let realm = Runtime::builder().limits(brief()).extension(tells).build();
    let realm = realm.await.expect("a realm");
    let left = format!("setTimeout(() => {{ spins(); {spin} }}, 1); return 0");
    assert!(eval(&realm, &left).await.result.is_ok());
    // One that only begins while the run is there would be a part of it.
    let waited = Instant::now();
    while !spins.load(Ordering::SeqCst) {
      assert!(waited.elapsed() < Duration::from_secs(20), "the timer never came");
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let options = |timeout| RunOptions {
      timeout,
      ..RunOptions::default()
    };
    let started = Instant::now();
    let run = realm
      .eval_script("return 1", &[], options(Some(Duration::from_secs(15))))
      .await;
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert!(run.poisoned && realm.poisoned());
    let error = run.result.expect_err("no answer from a halted realm");
    assert!(error.message.contains("poisoned"), "{error}");
  }

  // A run may take longer than the realm's own limit, from its first turn on.
  let realm = realm(brief()).await;
  let options = RunOptions {
    timeout: Some(Duration::from_secs(15)),
    ..RunOptions::default()
  };
  let source = "
    const busy = (ms) => { const until = Date.now() + ms; while (Date.now() < until) {} };
    busy(600); await new Promise((go) => setTimeout(go, 5)); busy(600); return 'over'";
  let run = realm.eval_script(source, &[], options).await;
  assert_eq!(run.result.expect("runs"), "over");
}
