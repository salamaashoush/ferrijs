#![allow(clippy::expect_used, clippy::unwrap_used)]
//! The host API an extension is written with: state found by its type,
//! script callbacks kept and called later (from the realm's thread or
//! any other), the current context for synchronous host code, and a
//! pump that delivers a host's events into the realm from another task.

use std::time::Duration;

use ferrijs::host::{self, Callback, Pump, SendCallback};
use ferrijs::rquickjs::{Ctx, Function, Promise};
use ferrijs::{FnExtension, JsResultExt, RunOptions, Runtime, vm_try};

#[derive(Default)]
struct Counter(u32);

/// The listeners a script registered, and the pump that feeds them.
#[derive(Default)]
struct Listeners(Vec<Callback>);

#[derive(Clone)]
struct Events(Pump<String>);

// A native function rquickjs calls receives its context by value.
#[allow(clippy::needless_pass_by_value)]
fn on_event<'js>(ctx: Ctx<'js>, listener: Function<'js>) {
  let listener = Callback::save(&ctx, listener);
  host::with_or_default(&ctx, |listeners: &mut Listeners| listeners.0.push(listener));
}

fn install(ctx: &Ctx<'_>) -> ferrijs::rquickjs::Result<()> {
  ctx.globals().set(
    "bump",
    Function::new(ctx.clone(), |ctx: Ctx<'_>| {
      host::with_or_default(&ctx, |counter: &mut Counter| {
        counter.0 += 1;
        counter.0
      })
    })?,
  )?;
  ctx.globals().set("onEvent", Function::new(ctx.clone(), on_event)?)?;
  let pump = Pump::start(ctx, 16, |ctx, message: String| {
    let listeners = host::with(ctx, |listeners: &mut Listeners| listeners.0.clone()).unwrap_or_default();
    for listener in listeners {
      listener.call::<_, ()>(ctx, (message.clone(),))?;
    }
    Ok(())
  });
  host::set(ctx, Events(pump));
  Ok(())
}

async fn realm() -> Runtime {
  Runtime::builder()
    .extension(FnExtension::new("host", install))
    .build()
    .await
    .expect("runtime")
}

#[tokio::test]
async fn state_is_found_by_type_and_survives_between_runs() {
  let realm = realm().await;
  let first = realm
    .eval_script("return [bump(), bump()]", &[], RunOptions::default())
    .await;
  assert_eq!(first.result.unwrap(), serde_json::json!([1, 2]));
  let second = realm.eval_script("return bump()", &[], RunOptions::default()).await;
  assert_eq!(second.result.unwrap(), serde_json::json!(3));

  let vm = realm.handle();
  let taken = vm_try!(vm => |ctx| {
    let taken = host::take::<Counter>(&ctx).map(|counter| counter.0);
    let after = host::with(&ctx, |counter: &mut Counter| counter.0);
    host::set(&ctx, Counter(10));
    Ok::<_, ferrijs::ScriptError>((taken, after, host::with(&ctx, |counter: &mut Counter| counter.0)))
  })
  .await
  .unwrap();
  assert_eq!(taken, (Some(3), None, Some(10)));
}

#[tokio::test]
async fn a_callback_is_called_later_and_its_promise_awaited() {
  let realm = realm().await;
  let vm = realm.handle();
  let out = vm_try!(vm => |ctx| {
    let add: Function<'_> = ctx.eval("(a, b) => a + b").or_script_error(&ctx)?;
    let slow: Function<'_> = ctx.eval("async (x) => { await null; return x * 2 }").or_script_error(&ctx)?;
    let early: Function<'_> = ctx.eval("async () => { throw new Error('early') }").or_script_error(&ctx)?;
    let (add, slow, early) = (Callback::save(&ctx, add), Callback::save(&ctx, slow), Callback::save(&ctx, early));
    let sum: i32 = add.call(&ctx, (2, 3)).or_script_error(&ctx)?;
    let doubled = slow.call_async(&ctx, (21,)).await.or_script_error(&ctx)?;
    let failed = early.call_async(&ctx, ()).await.or_script_error(&ctx).unwrap_err();
    Ok::<_, ferrijs::ScriptError>((sum, doubled.as_int(), failed.message))
  })
  .await
  .unwrap();
  assert_eq!(out, (5, Some(42), "early".to_string()));
}

async fn events(realm: &Runtime) -> Pump<String> {
  let vm = realm.handle();
  vm_try!(vm => |ctx| {
    Ok::<_, ferrijs::ScriptError>(host::get::<Events>(&ctx).expect("installed").0)
  })
  .await
  .unwrap()
}

#[tokio::test]
async fn a_pump_delivers_during_a_run_and_between_runs() {
  let realm = realm().await;
  let pump = events(&realm).await;

  // During a run: the script parks until another task's events arrive.
  let sender = pump.clone();
  tokio::spawn(async move {
    tokio::time::sleep(Duration::from_millis(20)).await;
    sender.send("first".into()).await.unwrap();
    sender.send("second".into()).await.unwrap();
  });
  let run = realm
    .eval_script(
      "globalThis.seen = [];
       await new Promise((resolve) => onEvent((e) => { seen.push(e); if (seen.length === 2) resolve(); }));
       return seen;",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!(["first", "second"]));

  // Between runs: delivered with no run in progress, seen by the next.
  pump.try_send("between".into()).unwrap();
  tokio::time::sleep(Duration::from_millis(50)).await;
  let run = realm.eval_script("return seen", &[], RunOptions::default()).await;
  assert_eq!(run.result.unwrap(), serde_json::json!(["first", "second", "between"]));
}

#[tokio::test]
async fn a_throwing_listener_fails_the_run_it_interrupts() {
  let realm = realm().await;
  let pump = events(&realm).await;
  let sender = pump.clone();
  tokio::spawn(async move {
    tokio::time::sleep(Duration::from_millis(20)).await;
    sender.send("boom".into()).await.unwrap();
  });
  let run = realm
    .eval_script(
      "onEvent((e) => { throw new Error('listener: ' + e) });
       await new Promise(() => {});",
      &[],
      RunOptions {
        timeout: Some(Duration::from_secs(5)),
        ..RunOptions::default()
      },
    )
    .await;
  assert_eq!(run.result.unwrap_err().message, "listener: boom");
}

#[tokio::test]
async fn a_full_pump_says_so() {
  let realm = Runtime::builder()
    .extension(FnExtension::new("tiny", |ctx: &Ctx<'_>| {
      let pump = Pump::start(ctx, 1, |_ctx, _message: u32| Ok(()));
      host::set(ctx, pump);
      Ok(())
    }))
    .build()
    .await
    .expect("runtime");
  let vm = realm.handle();
  let pump = vm_try!(vm => |ctx| {
    Ok::<_, ferrijs::ScriptError>(host::get::<Pump<u32>>(&ctx).expect("installed"))
  })
  .await
  .unwrap();
  // The loop only drains while it is polled; a burst outruns it.
  let results: Vec<_> = (0..64).map(|n| pump.try_send(n)).collect();
  assert!(results.contains(&Err(host::SendError::Full)), "{results:?}");
}

/// A library that knows nothing of script: it asks a `Send + Sync` trait
/// object, synchronously, from inside the future that drives it.
trait Oracle: Send + Sync {
  fn ask(&self, n: i32) -> i32;
}

struct ScriptOracle(SendCallback);

impl Oracle for ScriptOracle {
  fn ask(&self, n: i32) -> i32 {
    host::with_current(|ctx| self.0.call::<_, i32>(ctx, (n,)))
      .expect("asked from inside a host call")
      .expect("the script answers")
  }
}

fn sum_of_answers(oracle: &dyn Oracle, upto: i32) -> i32 {
  (1..=upto).map(|n| oracle.ask(n)).sum()
}

// A native function rquickjs calls receives its context by value.
#[allow(clippy::needless_pass_by_value)]
fn consult<'js>(ctx: Ctx<'js>, answer: Function<'js>) -> ferrijs::rquickjs::Result<Promise<'js>> {
  let oracle = ScriptOracle(SendCallback::save(&ctx, answer)?);
  let (promise, resolve, _reject) = ctx.promise()?;
  let work = host::scoped(&ctx, async move {
    // Parked once, so the second poll has to find the context again.
    tokio::task::yield_now().await;
    let first = sum_of_answers(&oracle, 3);
    tokio::task::yield_now().await;
    first + sum_of_answers(&oracle, 1)
  });
  ctx.spawn(async move {
    let total = work.await;
    let _ = resolve.call::<_, ()>((total,));
  });
  Ok(promise)
}

#[tokio::test]
async fn synchronous_host_code_calls_script_through_the_current_context() {
  assert!(host::with_current(|_| ()).is_none(), "no context outside a host call");
  let realm = Runtime::builder()
    .extension(FnExtension::new("oracle", |ctx: &Ctx<'_>| {
      ctx.globals().set("consult", Function::new(ctx.clone(), consult)?)
    }))
    .build()
    .await
    .expect("runtime");
  let run = realm
    .eval_script("return await consult((n) => n * 10)", &[], RunOptions::default())
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!(70));

  let entered = realm
    .handle()
    .with(|ctx| {
      Box::pin(async move {
        let inside = host::enter(&ctx, || host::with_current(|ctx| ctx.eval::<i32, _>("6 * 7").unwrap()));
        (inside, host::with_current(|_| ()).is_some())
      })
    })
    .await
    .unwrap();
  assert_eq!(entered, (Some(42), false), "the scope ends with the call");
}

#[derive(Clone)]
struct Kept(SendCallback);

// A native function rquickjs calls receives its context by value.
#[allow(clippy::needless_pass_by_value)]
fn keep<'js>(ctx: Ctx<'js>, function: Function<'js>) -> ferrijs::rquickjs::Result<()> {
  host::set(&ctx, Kept(SendCallback::save(&ctx, function)?));
  Ok(())
}

async fn keeping_realm() -> Runtime {
  Runtime::builder()
    .extension(FnExtension::new("keep", |ctx: &Ctx<'_>| {
      ctx.globals().set("keep", Function::new(ctx.clone(), keep)?)
    }))
    .build()
    .await
    .expect("runtime")
}

async fn kept(realm: &Runtime) -> SendCallback {
  realm
    .handle()
    .with(|ctx| Box::pin(async move { host::get::<Kept>(&ctx).expect("kept").0 }))
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_callback_is_called_from_another_thread_on_the_realms_loop() {
  fn send_and_sync<T: Send + Sync>() {}
  send_and_sync::<SendCallback>();

  let realm = keeping_realm().await;
  let run = realm
    .eval_script(
      "globalThis.calls = 0; keep((n) => { calls++; return n + 1; })",
      &[],
      RunOptions::default(),
    )
    .await;
  assert!(run.is_ok(), "{:?}", run.err());
  let callback = kept(&realm).await;

  let answers = std::thread::spawn(move || {
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .unwrap();
    runtime.block_on(async {
      let mut answers = Vec::new();
      for n in [1, 41] {
        let clone = callback.clone();
        let answer = clone
          .dispatch(move |_ctx, function| function.and_then(|f| f.call::<_, i32>((n,))).unwrap())
          .await
          .unwrap();
        answers.push(answer);
      }
      // The last handle is dropped here, off the realm's thread.
      drop(callback);
      answers
    })
  })
  .join()
  .unwrap();
  assert_eq!(answers, vec![2, 42]);

  host_state_cleared(&realm).await;
  let calls = realm.eval_script("return calls", &[], RunOptions::default()).await;
  assert_eq!(calls.result.unwrap(), serde_json::json!(2));
}

/// Drops the realm's own handle, so the one the other thread dropped was
/// the function's last.
async fn host_state_cleared(realm: &Runtime) {
  realm
    .handle()
    .with(|ctx| {
      Box::pin(async move {
        drop(host::take::<Kept>(&ctx));
      })
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_send_callback_refuses_another_realm_and_outlives_its_own_safely() {
  let realm = keeping_realm().await;
  let run = realm.eval_script("keep(() => 1)", &[], RunOptions::default()).await;
  assert!(run.is_ok());
  let callback = kept(&realm).await;

  let other = Runtime::builder().build().await.expect("runtime");
  let probe = callback.clone();
  let refused = other
    .handle()
    .with(move |ctx| Box::pin(async move { probe.restore(&ctx).is_err() }))
    .await
    .unwrap();
  assert!(refused, "another realm's context never reaches the function");

  host_state_cleared(&realm).await;
  drop(realm);
  tokio::task::yield_now().await;
  let gone = callback.dispatch(|_ctx, function| function.is_ok()).await;
  assert!(gone.is_err(), "the realm is gone");
  // Dropping the last handle now can only leak the function.
  drop(callback);
}
