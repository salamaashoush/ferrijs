//! Multi-core replicated stateless runtime ([`ShardedRuntime`]).
//!
//! A single [`Runtime`] executes JavaScript on one event loop: concurrent
//! calls into the same realm serialize on that realm's VM thread. For
//! stateless or read-only-setup workloads — HTTP mock handlers, serverless
//! endpoints, parallel data transforms, rule evaluators — [`ShardedRuntime`]
//! replicates `K` identical realms across a pinned [`VmCluster`], routes every
//! call to the **least-inflight** shard, and automatically replaces any shard
//! poisoned by a timeout or memory fault without interrupting healthy shards.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use rquickjs::Ctx;

use crate::cluster::VmCluster;
use crate::error::ScriptError;
use crate::limits::RunOptions;
use crate::pool::WarmUpHook;
use crate::runtime::{Builder, Run, RunBody, Runtime};
use crate::source_map::CompiledModule;

type Factory = Arc<dyn Fn() -> Builder + Send + Sync>;

struct ShardSlot {
  runtime: RwLock<Arc<Runtime>>,
  inflight: AtomicUsize,
  replacing: AtomicBool,
}

struct InflightGuard<'a> {
  counter: &'a AtomicUsize,
}

impl Drop for InflightGuard<'_> {
  fn drop(&mut self) {
    self.counter.fetch_sub(1, Ordering::Relaxed);
  }
}

struct ShardedInner {
  factory: Factory,
  warm_up: Option<WarmUpHook>,
  cluster: VmCluster,
  shards: Vec<ShardSlot>,
  cursor: AtomicUsize,
}

/// Configures a [`ShardedRuntime`].
pub struct ShardedRuntimeBuilder {
  factory: Factory,
  shards: Option<usize>,
  cluster: Option<VmCluster>,
  warm_up: Option<WarmUpHook>,
}

impl ShardedRuntimeBuilder {
  /// Number of replicated realms to keep active across the cluster. Defaults
  /// to the cluster's shard count (or the machine's available parallelism).
  #[must_use]
  pub fn shards(mut self, shards: usize) -> Self {
    self.shards = Some(shards.max(1));
    self
  }

  /// Reuse an existing [`VmCluster`] instead of spawning a private one.
  #[must_use]
  pub fn cluster(mut self, cluster: VmCluster) -> Self {
    self.cluster = Some(cluster);
    self
  }

  /// Run `hook` on every shard at startup and whenever a poisoned shard is
  /// replaced.
  #[must_use]
  pub fn warm_up<F>(mut self, hook: F) -> Self
  where
    F: for<'a> Fn(&'a Runtime) -> Pin<Box<dyn Future<Output = Result<(), ScriptError>> + Send + 'a>>
      + Send
      + Sync
      + 'static,
  {
    self.warm_up = Some(Arc::new(hook));
    self
  }

  /// Pre-evaluate `module` on every shard at startup and on replacement.
  #[must_use]
  pub fn warm_module(self, module: CompiledModule) -> Self {
    self.warm_up(move |rt| {
      let module = module.clone();
      Box::pin(async move {
        let run = rt.eval_module(&module, &[], RunOptions::default()).await;
        run.result.map(|_| ())
      })
    })
  }

  /// Build all shards in parallel across the cluster.
  ///
  /// # Errors
  ///
  /// When creating the cluster, building any shard, or running its warm-up
  /// hook fails.
  pub async fn build(self) -> Result<ShardedRuntime, ScriptError> {
    let cluster = if let Some(c) = self.cluster {
      c
    } else {
      let count = self
        .shards
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get));
      VmCluster::new(count).map_err(|e| ScriptError::internal(format!("VmCluster init: {e}")))?
    };
    let shard_count = self.shards.unwrap_or_else(|| cluster.shards()).max(1);

    // Build all shards concurrently so startup scales across cores too.
    let mut futs = Vec::with_capacity(shard_count);
    for _ in 0..shard_count {
      let factory = Arc::clone(&self.factory);
      let warm_up = self.warm_up.clone();
      let cluster = cluster.clone();
      futs.push(build_shard(factory, warm_up, cluster));
    }
    let built = futures_util::future::try_join_all(futs).await?;
    let shards = built
      .into_iter()
      .map(|rt| ShardSlot {
        runtime: RwLock::new(Arc::new(rt)),
        inflight: AtomicUsize::new(0),
        replacing: AtomicBool::new(false),
      })
      .collect();

    Ok(ShardedRuntime {
      inner: Arc::new(ShardedInner {
        factory: self.factory,
        warm_up: self.warm_up,
        cluster,
        shards,
        cursor: AtomicUsize::new(0),
      }),
    })
  }
}

async fn build_shard(
  factory: Factory,
  warm_up: Option<WarmUpHook>,
  cluster: VmCluster,
) -> Result<Runtime, ScriptError> {
  let rt = factory().on_cluster(cluster).build().await?;
  if let Some(hook) = warm_up {
    hook(&rt).await?;
    if rt.poisoned() {
      return Err(ScriptError::internal("shard warm-up hook poisoned the realm"));
    }
  }
  Ok(rt)
}

/// A multi-core replicated pool of identical pinned [`Runtime`] shards with
/// least-inflight routing and automatic poisoned-shard replacement.
///
/// Cheaply cloneable (`Arc`-backed).
#[derive(Clone)]
pub struct ShardedRuntime {
  inner: Arc<ShardedInner>,
}

impl std::fmt::Debug for ShardedRuntime {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ShardedRuntime")
      .field("shards", &self.shards())
      .field("cluster", &self.inner.cluster)
      .finish_non_exhaustive()
  }
}

impl ShardedRuntime {
  /// Configure a new [`ShardedRuntime`] built from `factory`.
  #[must_use]
  pub fn builder(factory: impl Fn() -> Builder + Send + Sync + 'static) -> ShardedRuntimeBuilder {
    ShardedRuntimeBuilder {
      factory: Arc::new(factory),
      shards: None,
      cluster: None,
      warm_up: None,
    }
  }

  /// Number of replicated realms in this sharded runtime.
  #[must_use]
  pub fn shards(&self) -> usize {
    self.inner.shards.len()
  }

  /// The underlying pinned [`VmCluster`].
  #[must_use]
  pub fn cluster(&self) -> &VmCluster {
    &self.inner.cluster
  }

  /// Pick the healthy shard with the fewest in-flight calls (round-robin
  /// tie-break).
  fn pick(&self) -> (usize, Arc<Runtime>, InflightGuard<'_>) {
    let shards = &self.inner.shards;
    let start = self.inner.cursor.fetch_add(1, Ordering::Relaxed) % shards.len();

    let mut best_idx = start;
    let mut best_rt = shards[start]
      .runtime
      .read()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .clone();
    let mut best_score = score(&best_rt, shards[start].inflight.load(Ordering::Relaxed));

    for offset in 1..shards.len() {
      let idx = (start + offset) % shards.len();
      let load = shards[idx].inflight.load(Ordering::Relaxed);
      // Fast skip if even a healthy shard at this load could not beat `best_score`.
      if load >= best_score {
        continue;
      }
      let rt = shards[idx]
        .runtime
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
      let s = score(&rt, load);
      if s < best_score {
        best_score = s;
        best_idx = idx;
        best_rt = rt;
      }
    }

    shards[best_idx].inflight.fetch_add(1, Ordering::Relaxed);
    let guard = InflightGuard {
      counter: &shards[best_idx].inflight,
    };
    (best_idx, best_rt, guard)
  }

  fn maybe_replace(&self, idx: usize) {
    let slot = &self.inner.shards[idx];
    if slot
      .replacing
      .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
      .is_err()
    {
      return;
    }
    let inner = Arc::clone(&self.inner);
    tokio::spawn(async move {
      match build_shard(Arc::clone(&inner.factory), inner.warm_up.clone(), inner.cluster.clone()).await {
        Ok(fresh) => {
          let mut guard = inner.shards[idx]
            .runtime
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
          *guard = Arc::new(fresh);
        },
        Err(err) => {
          tracing::warn!(target: "ferrijs::sharded", shard = idx, "failed to replace poisoned shard: {err}");
        },
      }
      inner.shards[idx].replacing.store(false, Ordering::Release);
    });
  }

  /// Run `body` on the least-inflight shard under the run bracket. If the run
  /// poisons the shard, a fresh replacement is spawned automatically.
  pub async fn run<T: Send + 'static>(&self, options: RunOptions, body: RunBody<T>) -> Run<T> {
    let (idx, rt, _guard) = self.pick();
    let run = rt.run(options, body).await;
    if run.poisoned {
      self.maybe_replace(idx);
    }
    run
  }

  /// Evaluate a script on the least-inflight shard.
  pub async fn eval_script(
    &self,
    source: &str,
    args: &[serde_json::Value],
    options: RunOptions,
  ) -> Run<serde_json::Value> {
    let (idx, rt, _guard) = self.pick();
    let run = rt.eval_script(source, args, options).await;
    if run.poisoned {
      self.maybe_replace(idx);
    }
    run
  }

  /// Evaluate a precompiled ES module on the least-inflight shard.
  pub async fn eval_module(
    &self,
    module: &CompiledModule,
    args: &[serde_json::Value],
    options: RunOptions,
  ) -> Run<serde_json::Value> {
    let (idx, rt, _guard) = self.pick();
    let run = rt.eval_module(module, args, options).await;
    if run.poisoned {
      self.maybe_replace(idx);
    }
    run
  }

  /// Run `f` on the least-inflight shard outside any run bracket.
  ///
  /// # Errors
  ///
  /// Propagates [`Runtime::with`] errors.
  pub async fn with<R, F>(&self, f: F) -> Result<R, ScriptError>
  where
    R: Send + 'static,
    F: for<'js> FnOnce(Ctx<'js>) -> Pin<Box<dyn Future<Output = R> + Send + 'js>> + Send + 'static,
  {
    let (_idx, rt, _guard) = self.pick();
    rt.with(f).await
  }

  /// Synchronous fast path for [`Self::with`] on the least-inflight shard.
  ///
  /// # Errors
  ///
  /// Propagates [`Runtime::with_sync`] errors.
  pub async fn with_sync<R, F>(&self, f: F) -> Result<R, ScriptError>
  where
    R: Send + 'static,
    F: for<'js> FnOnce(&Ctx<'js>) -> R + Send + 'static,
  {
    let (_idx, rt, _guard) = self.pick();
    rt.with_sync(f).await
  }
}

#[inline]
fn score(rt: &Runtime, inflight: usize) -> usize {
  if rt.poisoned() {
    usize::MAX / 2 + inflight.min(usize::MAX / 4)
  } else {
    inflight
  }
}
