//! Integration tests for thread-per-core `VmCluster`, per-realm mimalloc
//! heaps, `ShardedRuntime` least-inflight routing and poison recovery,
//! upgraded `RealmPool` (warm-up + idle TTL), minimal realm profiles, and
//! context-keyed `host::local` state.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::time::Duration;

use ferrijs::{Limits, RealmPool, RunOptions, Runtime, ShardedRuntime, VmCluster};

#[tokio::test]
async fn vm_cluster_pins_realm_to_one_os_thread_and_tracks_active_realms() {
  let cluster = VmCluster::new(4).unwrap();
  assert_eq!(cluster.shards(), 4);
  assert_eq!(cluster.active_realms(), 0);

  let mut realms = Vec::new();
  for _ in 0..4 {
    let rt = cluster.spawn(Runtime::builder().minimal()).await.unwrap();
    realms.push(rt);
  }
  assert_eq!(cluster.active_realms(), 4);

  // Each realm must stay pinned to one OS thread across repeated dispatches,
  // and the 4 realms must spread across all 4 distinct shard threads.
  let mut shard_threads = HashSet::new();
  for rt in &realms {
    let first_tid = rt.with_sync(|_| std::thread::current().id()).await.unwrap();
    for _ in 0..20 {
      let tid = rt.with_sync(|_| std::thread::current().id()).await.unwrap();
      assert_eq!(tid, first_tid, "cluster realm must never migrate OS threads");
    }
    shard_threads.insert(first_tid);
  }
  assert_eq!(shard_threads.len(), 4);

  // Dynamic per-run limit override works on cluster-pinned realms too.
  let run = realms[0]
    .eval_script(
      "const a = []; for (let i = 0; i < 1000000; i++) a.push('x'.repeat(1024)); return a.length;",
      &[],
      RunOptions {
        memory: Some(2 * 1024 * 1024),
        ..RunOptions::default()
      },
    )
    .await;
  assert!(run.result.is_err());
  assert!(run.poisoned);

  drop(realms);
  for _ in 0..40 {
    if cluster.active_realms() == 0 {
      break;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  assert_eq!(cluster.active_realms(), 0);
}

#[tokio::test]
async fn sharded_runtime_fans_out_in_parallel_and_replaces_poisoned_shards() {
  let sharded = ShardedRuntime::builder(|| {
    Runtime::builder().minimal().limits(Limits {
      timeout: Some(Duration::from_millis(40)),
      ..Limits::default()
    })
  })
  .shards(4)
  .warm_up(|rt| {
    Box::pin(async move {
      let run = rt
        .eval_script("globalThis.WARMED = 100;", &[], RunOptions::default())
        .await;
      run.result.map(|_| ())
    })
  })
  .build()
  .await
  .unwrap();

  assert_eq!(sharded.shards(), 4);

  // Run 32 concurrent evaluations across the 4 shards.
  let futs = (0..32i64).map(|i| {
    let s = sharded.clone();
    async move {
      let run = s
        .eval_script(
          "return globalThis.WARMED + args[0];",
          &[serde_json::json!(i)],
          RunOptions::default(),
        )
        .await;
      run.result.unwrap().as_i64().unwrap()
    }
  });
  let results = futures_util::future::join_all(futs).await;
  assert_eq!(results, (100..132).collect::<Vec<_>>());

  // Poison one shard with an infinite loop timeout.
  let poisoned = sharded.eval_script("while (true) {}", &[], RunOptions::default()).await;
  assert!(poisoned.poisoned);

  // Healthy shards keep serving immediately, and the poisoned shard is
  // replaced in the background with its warm-up re-applied.
  for _ in 0..16 {
    let run = sharded
      .eval_script("return globalThis.WARMED;", &[], RunOptions::default())
      .await;
    assert_eq!(run.result.unwrap(), serde_json::json!(100));
  }
}

#[tokio::test]
async fn realm_pool_builder_supports_cluster_warmup_and_idle_ttl() {
  let cluster = VmCluster::new(2).unwrap();
  let pool = RealmPool::builder(|| Runtime::builder().minimal())
    .target(2)
    .cluster(cluster.clone())
    .max_idle(Duration::from_millis(60))
    .warm_up(|rt| {
      Box::pin(async move {
        let run = rt
          .eval_script("globalThis.PREWARMED = 'yes';", &[], RunOptions::default())
          .await;
        run.result.map(|_| ())
      })
    })
    .build();

  // Wait for background fill to populate the pool.
  for _ in 0..50 {
    if pool.ready() == 2 {
      break;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  assert_eq!(pool.ready(), 2);

  let realm = pool.acquire().await.unwrap();
  let run = realm
    .eval_script("return globalThis.PREWARMED;", &[], RunOptions::default())
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!("yes"));
  drop(realm);

  // Wait past `max_idle` and verify expired ready realms are evicted.
  tokio::time::sleep(Duration::from_millis(90)).await;
  let evicted = pool.evict_expired();
  assert!(evicted >= 1, "expected at least one idle realm to expire");
}

#[tokio::test]
async fn minimal_realm_omits_optional_globals_and_runs_scripts() {
  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt
    .eval_script(
      r"
        return {
          hasProcess: typeof process !== 'undefined',
          hasRequire: typeof require !== 'undefined',
          hasSetTimeout: typeof setTimeout !== 'undefined',
          hasFetch: typeof fetch !== 'undefined',
          sum: 21 + 21,
        };
      ",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    run.result.unwrap(),
    serde_json::json!({
      "hasProcess": false,
      "hasRequire": false,
      "hasSetTimeout": false,
      "hasFetch": false,
      "sum": 42,
    })
  );
}

#[test]
fn host_local_isolates_multiple_contexts_in_one_runtime() {
  let rt = ferrijs::rquickjs::Runtime::new().unwrap();
  let ctx_a = ferrijs::rquickjs::Context::full(&rt).unwrap();
  let ctx_b = ferrijs::rquickjs::Context::full(&rt).unwrap();

  ctx_a.with(|ctx| {
    ferrijs::host::local::set(&ctx, String::from("alpha"));
  });
  ctx_b.with(|ctx| {
    ferrijs::host::local::set(&ctx, String::from("beta"));
  });

  ctx_a.with(|ctx| {
    assert_eq!(ferrijs::host::local::get::<String>(&ctx).as_deref(), Some("alpha"));
    assert_eq!(ferrijs::host::local::clear(&ctx), 1);
    assert_eq!(ferrijs::host::local::get::<String>(&ctx), None);
  });
  ctx_b.with(|ctx| {
    assert_eq!(ferrijs::host::local::get::<String>(&ctx).as_deref(), Some("beta"));
    assert_eq!(ferrijs::host::local::take::<String>(&ctx).as_deref(), Some("beta"));
  });
}
