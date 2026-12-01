//! Thread-per-core pinned VM executor ([`VmCluster`]).
//!
//! By default [`crate::Runtime`] spawns its VM event loop onto the ambient
//! multi-threaded Tokio work-stealing pool. That is convenient when a host has
//! a handful of realms, but under high concurrency a realm's `QuickJS` heap
//! migrates between OS threads on every wakeup — thrashing L1/L2 caches and
//! turning mimalloc's fast thread-local allocations into cross-thread frees.
//!
//! [`VmCluster`] runs `N` dedicated OS worker threads, each driving a
//! single-threaded Tokio runtime and [`tokio::task::LocalSet`]. Every realm
//! spawned on a cluster is permanently pinned to one shard thread for its
//! entire life — creation, every JS turn, every host callback, and teardown —
//! and uses a dedicated per-realm mimalloc heap
//! ([`crate::alloc::MiRealmAllocator`]). Realms are distributed across shards
//! by least active realm count with round-robin tie-breaking.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::mpsc;

use crate::error::ScriptError;
use crate::runtime::{Builder, Runtime};

/// A boxed factory producing a `!Send` local task to be spawned inside a shard
/// thread's [`tokio::task::LocalSet`].
pub(crate) type ShardJob = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()>>> + Send>;

struct Shard {
  tx: mpsc::UnboundedSender<ShardJob>,
  active: Arc<AtomicUsize>,
}

struct ClusterInner {
  shards: Vec<Shard>,
  cursor: AtomicUsize,
}

/// Decrements a shard's `active` realm counter when the realm's pinned loop
/// finishes.
pub(crate) struct ShardRealmGuard {
  active: Arc<AtomicUsize>,
}

impl Drop for ShardRealmGuard {
  fn drop(&mut self) {
    self.active.fetch_sub(1, Ordering::Relaxed);
  }
}

/// A fixed pool of pinned OS threads, each running a single-threaded Tokio
/// runtime and [`tokio::task::LocalSet`] for zero-migration JS realms.
///
/// Cheaply cloneable (`Arc`-backed). Realms spawned on a cluster keep their
/// shard thread alive until those realms themselves are dropped, even if every
/// external `VmCluster` handle is dropped first.
#[derive(Clone)]
pub struct VmCluster {
  inner: Arc<ClusterInner>,
}

impl std::fmt::Debug for VmCluster {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("VmCluster")
      .field("shards", &self.shards())
      .field("active_realms", &self.active_realms())
      .finish()
  }
}

impl VmCluster {
  /// Spawn a cluster with `shards` dedicated pinned OS worker threads (clamped
  /// to at least `1`).
  ///
  /// # Errors
  ///
  /// Returns any OS thread-spawn failure.
  pub fn new(shards: usize) -> std::io::Result<Self> {
    let count = shards.max(1);
    let mut list = Vec::with_capacity(count);
    for idx in 0..count {
      let (tx, mut rx) = mpsc::unbounded_channel::<ShardJob>();
      let active = Arc::new(AtomicUsize::new(0));
      let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<std::io::Result<()>>(1);
      std::thread::Builder::new()
        .name(format!("ferrijs-shard-{idx}"))
        .spawn(move || {
          let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => {
              let _ = ready_tx.send(Ok(()));
              rt
            },
            Err(err) => {
              let _ = ready_tx.send(Err(err));
              return;
            },
          };
          let local = tokio::task::LocalSet::new();
          rt.block_on(async move {
            local.spawn_local(async move {
              while let Some(job) = rx.recv().await {
                tokio::task::spawn_local(job());
              }
            });
            // Drive all spawned realm tasks to clean completion even after the
            // cluster's submission channel closes.
            local.await;
          });
        })?;
      if let Ok(Err(err)) = ready_rx.recv() {
        return Err(err);
      }
      list.push(Shard { tx, active });
    }
    Ok(Self {
      inner: Arc::new(ClusterInner {
        shards: list,
        cursor: AtomicUsize::new(0),
      }),
    })
  }

  /// Spawn a cluster sized to the machine's available parallelism (falling back
  /// to `1` if the OS query fails).
  ///
  /// # Errors
  ///
  /// Returns any OS thread-spawn failure.
  pub fn with_available_parallelism() -> std::io::Result<Self> {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    Self::new(cores)
  }

  /// Number of pinned shard threads in this cluster.
  #[must_use]
  pub fn shards(&self) -> usize {
    self.inner.shards.len()
  }

  /// Total number of live realms currently running across all shards.
  #[must_use]
  pub fn active_realms(&self) -> usize {
    self.inner.shards.iter().map(|s| s.active.load(Ordering::Relaxed)).sum()
  }

  /// Build and spawn a [`Runtime`] pinned to the least-loaded shard in this
  /// cluster.
  ///
  /// Equivalent to `builder.on_cluster(cluster.clone()).build().await`.
  ///
  /// # Errors
  ///
  /// Propagates any [`Builder::build`] error.
  pub async fn spawn(&self, builder: Builder) -> Result<Runtime, ScriptError> {
    builder.on_cluster(self.clone()).build().await
  }

  /// Pick the shard with the fewest active realms (round-robin tie-break) and
  /// submit `make_task` to run on that shard's `LocalSet`.
  pub(crate) fn submit_realm<F, Fut>(&self, make_task: F) -> Result<(), ScriptError>
  where
    F: FnOnce(ShardRealmGuard) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + 'static,
  {
    let shards = &self.inner.shards;
    let start = self.inner.cursor.fetch_add(1, Ordering::Relaxed) % shards.len();
    let mut best_idx = start;
    let mut best_load = shards[start].active.load(Ordering::Relaxed);
    for offset in 1..shards.len() {
      let idx = (start + offset) % shards.len();
      let load = shards[idx].active.load(Ordering::Relaxed);
      if load < best_load {
        best_load = load;
        best_idx = idx;
      }
    }
    let shard = &shards[best_idx];
    shard.active.fetch_add(1, Ordering::Relaxed);
    let guard = ShardRealmGuard {
      active: Arc::clone(&shard.active),
    };
    let job: ShardJob = Box::new(move || Box::pin(make_task(guard)));
    shard
      .tx
      .send(job)
      .map_err(|_| ScriptError::internal("VmCluster shard thread has exited"))
  }
}
