//! Integration tests for synchronous VM dispatch, batched pumps, weak
//! identity caching, zero-copy binary transfers, incremental `ReadableStream`
//! bridging, native `AbortSignal` subscription, per-run console sinks,
//! disabled console capture, and `process.env` overlays.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use ferrijs::host::{Pump, WeakIdentityCache};
use ferrijs::rquickjs::{Class, Object, Value};
use ferrijs::{
  ConsoleEntry, ConsoleOptions, ConsoleSink, ProcessOptions, RunOptions, Runtime, set_process_env_overlay,
};

#[derive(Debug, Default)]
struct VecSink(Mutex<Vec<String>>);

impl ConsoleSink for VecSink {
  fn emit(&self, entry: &ConsoleEntry) {
    self.0.lock().unwrap().push(entry.message.clone());
  }
}

#[tokio::test]
async fn with_sync_runs_inline_without_inner_future() {
  let rt = Runtime::builder().without_fetch().build().await.unwrap();
  let sum: i32 = rt
    .with_sync(|ctx| ctx.eval::<i32, _>("20 + 22").unwrap())
    .await
    .unwrap();
  assert_eq!(sum, 42);

  let handle = rt.handle();
  let product: i32 = handle
    .with_sync(|ctx| ctx.eval::<i32, _>("6 * 7").unwrap())
    .await
    .unwrap();
  assert_eq!(product, 42);
}

#[tokio::test]
async fn pump_start_batched_coalesces_burst() {
  let rt = Runtime::builder().without_fetch().build().await.unwrap();
  let batches = Arc::new(Mutex::new(Vec::<Vec<i32>>::new()));
  let seen = Arc::clone(&batches);
  let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
  let done_tx = Arc::new(Mutex::new(Some(done_tx)));

  let pump = rt
    .with_sync(move |ctx| {
      Pump::start_batched(ctx, 64, 16, move |_ctx, items: &mut Vec<i32>| {
        let mut guard = seen.lock().unwrap();
        guard.push(items.clone());
        let total: usize = guard.iter().map(Vec::len).sum();
        if total == 20
          && let Some(tx) = done_tx.lock().unwrap().take()
        {
          let _ = tx.send(());
        }
        Ok(())
      })
    })
    .await
    .unwrap();

  for i in 0..20 {
    pump.try_send(i).unwrap();
  }
  done_rx.await.unwrap();

  let flat: Vec<i32> = batches.lock().unwrap().iter().flatten().copied().collect();
  assert_eq!(flat, (0..20).collect::<Vec<_>>());
}

#[tokio::test]
async fn weak_identity_cache_preserves_identity_and_allows_gc() {
  let rt = Runtime::builder().without_fetch().build().await.unwrap();
  let ok: bool = rt
    .with_sync(|ctx| {
      let mut cache = WeakIdentityCache::<u32>::new();
      let obj = cache
        .get_or_insert_with(ctx, 1, || {
          let o = Object::new(ctx.clone())?;
          o.set("id", 1)?;
          Ok(o)
        })
        .unwrap();
      let same = cache
        .get_or_insert_with(ctx, 1, || unreachable!("should hit cache"))
        .unwrap();
      let eq = obj == same;
      drop(obj);
      drop(same);

      // Force a GC cycle so the unreferenced target is collected; the WeakRef
      // should then deref to undefined and prune the entry.
      ctx.run_gc();
      let swept = cache.sweep(ctx);
      let miss = cache.get(ctx, &1).is_none();
      eq && swept == 1 && miss && cache.is_empty()
    })
    .await
    .unwrap();
  assert!(ok);
}

#[tokio::test]
async fn zero_copy_vec_and_bytes_transfer_to_js() {
  let rt = Runtime::builder().without_fetch().build().await.unwrap();
  let ok: bool = rt
    .with_sync(|ctx| {
      let vec_ta = ferrijs::value::vec_to_uint8array(ctx, vec![10, 20, 30, 40]).unwrap();
      ctx.globals().set("v", vec_ta).unwrap();

      let empty_ab = ferrijs::value::vec_to_arraybuffer(ctx, Vec::new()).unwrap();
      ctx.globals().set("emptyAb", empty_ab).unwrap();

      #[cfg(feature = "bytes")]
      {
        let mut bm = bytes::BytesMut::from(&b"hello"[..]);
        bm.extend_from_slice(b" world");
        let unique_bytes = bm.freeze();
        let b_ta = ferrijs::value::bytes_to_uint8array(ctx, unique_bytes).unwrap();
        ctx.globals().set("bUnique", b_ta).unwrap();

        let shared = bytes::Bytes::from_static(b"shared");
        let b_shared = ferrijs::value::bytes_to_uint8array(ctx, shared.clone()).unwrap();
        ctx.globals().set("bShared", b_shared).unwrap();
      }

      ctx
        .eval::<bool, _>(
          r"
            v instanceof Uint8Array
            && v.length === 4
            && v[0] === 10 && v[3] === 40
            && (v[1] = 99, v[1] === 99)
            && emptyAb instanceof ArrayBuffer
            && emptyAb.byteLength === 0
            && new TextDecoder().decode(bUnique) === 'hello world'
            && new TextDecoder().decode(bShared) === 'shared'
          ",
        )
        .unwrap()
    })
    .await
    .unwrap();
  assert!(ok);
}

#[tokio::test]
async fn stream_to_channel_streams_chunks_and_cancels_on_early_drop() {
  let rt = Runtime::builder().without_fetch().build().await.unwrap();

  let mut rx = rt
    .with_sync(|ctx| {
      let stream: Value<'_> = ctx
        .eval(
          r"
            new ReadableStream({
              start(controller) {
                controller.enqueue(new TextEncoder().encode('chunk-1'));
                controller.enqueue(new TextEncoder().encode('chunk-2'));
                controller.close();
              }
            })
          ",
        )
        .unwrap();
      ferrijs::value::stream_to_channel(ctx, stream, 2).unwrap()
    })
    .await
    .unwrap();

  let mut chunks = Vec::new();
  while let Some(item) = rx.recv().await {
    chunks.push(String::from_utf8(item.unwrap()).unwrap());
  }
  assert_eq!(chunks, vec!["chunk-1", "chunk-2"]);

  // Verify early drop of the Rust receiver triggers `cancel()` on the JS stream.
  let rx2 = rt
    .with_sync(|ctx| {
      let stream: Value<'_> = ctx
        .eval(
          r"
            globalThis.__cancelled = false;
            new ReadableStream({
              pull(controller) {
                controller.enqueue(new Uint8Array([1, 2, 3]));
              },
              cancel() {
                globalThis.__cancelled = true;
              }
            })
          ",
        )
        .unwrap();
      ferrijs::value::stream_to_channel(ctx, stream, 1).unwrap()
    })
    .await
    .unwrap();
  drop(rx2);

  // Give the event loop a turn to observe the closed receiver and call cancel().
  let mut cancelled = false;
  for _ in 0..20 {
    cancelled = rt
      .with_sync(|ctx| ctx.eval::<bool, _>("globalThis.__cancelled").unwrap())
      .await
      .unwrap();
    if cancelled {
      break;
    }
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
  }
  assert!(cancelled, "dropping channel receiver should cancel the ReadableStream");
}

#[tokio::test]
async fn abort_signal_native_subscribe_notifies_and_does_not_leak() {
  let rt = Runtime::builder().without_fetch().build().await.unwrap();

  // First: signal that IS aborted delivers immediately on watch channel.
  let mut rx = rt
    .with_sync(|ctx| {
      ctx.eval::<(), _>("globalThis.__ac = new AbortController();").unwrap();
      let signal: Class<'_, ferrijs::std::abort::AbortSignal<'_>> = ctx.eval("globalThis.__ac.signal").unwrap();
      signal.borrow_mut().subscribe()
    })
    .await
    .unwrap();

  assert!(!*rx.borrow());

  rt.with_sync(|ctx| {
    ctx.eval::<(), _>("globalThis.__ac.abort('stop');").unwrap();
  })
  .await
  .unwrap();

  rx.changed().await.unwrap();
  assert!(*rx.borrow());

  // Second: signal that is NEVER aborted leaves zero GC cycles on teardown
  // (verified by `--features js-dump-leaks`).
  let rx_idle = rt
    .with_sync(|ctx| {
      ctx.eval::<(), _>("globalThis.__idle = new AbortController();").unwrap();
      let signal: Class<'_, ferrijs::std::abort::AbortSignal<'_>> = ctx.eval("globalThis.__idle.signal").unwrap();
      signal.borrow_mut().subscribe()
    })
    .await
    .unwrap();
  assert!(!*rx_idle.borrow());
  drop(rx_idle);
}

#[tokio::test]
async fn per_run_console_sink_and_disabled_console() {
  let rt = Runtime::builder()
    .without_fetch()
    .console(ConsoleOptions::disabled())
    .build()
    .await
    .unwrap();

  // Disabled console skips capture and produces empty Vec.
  let run = rt
    .eval_script(
      "console.log('ignored', { a: 1 }); return 1;",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!(1));
  assert!(run.console.is_empty());

  // Per-run sink temporarily enables routing and restores disabled state after.
  let sink = Arc::new(VecSink::default());
  let run = rt
    .eval_script(
      "console.log('captured-by-sink'); return 2;",
      &[],
      RunOptions::default().with_console_sink(Arc::clone(&sink) as Arc<dyn ConsoleSink>),
    )
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!(2));
  assert!(run.console.is_empty());
  assert_eq!(sink.0.lock().unwrap().as_slice(), &["captured-by-sink"]);

  // Subsequent run goes back to disabled (sink receives nothing more).
  let run = rt
    .eval_script("console.log('ignored-again'); return 3;", &[], RunOptions::default())
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!(3));
  assert_eq!(sink.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn process_extra_env_and_overlay_are_seen() {
  let rt = Runtime::builder()
    .without_fetch()
    .process(ProcessOptions {
      extra_env: vec![("BASE_URL".into(), "http://127.0.0.1:8080".into())],
      ..ProcessOptions::default()
    })
    .build()
    .await
    .unwrap();

  let run = rt
    .eval_script(
      "return [process.env.BASE_URL, Object.keys(process.env)];",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    run.result.unwrap(),
    serde_json::json!(["http://127.0.0.1:8080", ["BASE_URL"]])
  );

  rt.with_sync(|ctx| {
    set_process_env_overlay(ctx, &[("BASE_URL", "http://127.0.0.1:9090"), ("RUN_ID", "42")]).unwrap();
  })
  .await
  .unwrap();

  let run = rt
    .eval_script(
      "return [process.env.BASE_URL, process.env.RUN_ID, Object.keys(process.env)];",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    run.result.unwrap(),
    serde_json::json!(["http://127.0.0.1:9090", "42", ["BASE_URL", "RUN_ID"]])
  );
}
