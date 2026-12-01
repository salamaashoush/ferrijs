//! Realms built ahead of need.
//!
//! A host that gives every request or every test a realm of its own pays
//! the realm's build on that request's clock. A pool builds them in the
//! background instead, so taking one is a queue pop, and refills itself
//! after every take. It moves the build off the latency path; it does not
//! make it cheaper, and a pool kept full spends that CPU whether or not a
//! request arrives to use it.
//!
//! A realm leaves the pool for good. There is no way to hand one back:
//! whatever ran in it is still in its heap, and a realm another request
//! could inherit is the isolation the pool exists to keep.
//!
//! Use [`RealmPool::builder`] to attach a pinned [`VmCluster`], pre-warm
//! realms (for example pre-linking a [`CompiledModule`]), or cap how long
//! idle realms sit in the ready queue via [`RealmPoolBuilder::max_idle`].

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::cluster::VmCluster;
use crate::error::ScriptError;
use crate::limits::RunOptions;
use crate::runtime::{Builder, Runtime};
use crate::source_map::CompiledModule;

type Factory = dyn Fn() -> Builder + Send + Sync;

/// Async hook run on each newly built realm before it enters the ready queue.
pub type WarmUpHook =
  Arc<dyn for<'a> Fn(&'a Runtime) -> Pin<Box<dyn Future<Output = Result<(), ScriptError>> + Send + 'a>> + Send + Sync>;

struct ReadyEntry {
  realm: Runtime,
  built_at: Instant,
}

struct Inner {
  factory: Box<Factory>,
  target: usize,
  cluster: Option<VmCluster>,
  max_idle: Option<Duration>,
  warm_up: Option<WarmUpHook>,
  state: Mutex<State>,
}

#[derive(Default)]
struct State {
  ready: VecDeque<ReadyEntry>,
  /// Builds in flight, counted against `target` so concurrent takes do
  /// not each start a full refill.
  building: usize,
}

/// Configures a [`RealmPool`] with optional [`VmCluster`] pinning, warm-up
/// hooks, and idle TTL eviction.
pub struct RealmPoolBuilder {
  factory: Box<Factory>,
  target: usize,
  cluster: Option<VmCluster>,
  max_idle: Option<Duration>,
  warm_up: Option<WarmUpHook>,
}

impl RealmPoolBuilder {
  /// Number of prebuilt realms to keep warm in the ready queue. Defaults to `1`.
  #[must_use]
  pub fn target(mut self, target: usize) -> Self {
    self.target = target;
    self
  }

  /// Pin every realm built by this pool onto `cluster`.
  #[must_use]
  pub fn cluster(mut self, cluster: VmCluster) -> Self {
    self.cluster = Some(cluster);
    self
  }

  /// Evict any ready realm that has sat unused longer than `ttl`.
  #[must_use]
  pub fn max_idle(mut self, ttl: Duration) -> Self {
    self.max_idle = Some(ttl);
    self
  }

  /// Run `hook` on every newly built realm (in the background when refilling)
  /// before handing it out.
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

  /// Pre-evaluate `module` on every realm before it becomes ready, so callers
  /// pay zero bytecode-load/link latency on `acquire()`.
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

  /// Start the pool and begin background pre-warming up to `target`.
  #[must_use]
  pub fn build(self) -> RealmPool {
    let pool = RealmPool {
      inner: Arc::new(Inner {
        factory: self.factory,
        target: self.target,
        cluster: self.cluster,
        max_idle: self.max_idle,
        warm_up: self.warm_up,
        state: Mutex::new(State::default()),
      }),
    };
    pool.refill();
    pool
  }
}

/// A queue of prebuilt realms, all from one [`Builder`] recipe.
#[derive(Clone)]
pub struct RealmPool {
  inner: Arc<Inner>,
}

impl std::fmt::Debug for RealmPool {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("RealmPool")
      .field("target", &self.inner.target)
      .field("ready", &self.ready())
      .field("max_idle", &self.inner.max_idle)
      .finish_non_exhaustive()
  }
}

impl RealmPool {
  /// A pool that keeps `target` realms ready, each built by `factory`,
  /// and starts filling at once. Must be called inside a Tokio runtime:
  /// the builds run as spawned tasks.
  pub fn new(target: usize, factory: impl Fn() -> Builder + Send + Sync + 'static) -> Self {
    Self::builder(factory).target(target).build()
  }

  /// Configure a pool with optional [`VmCluster`] pinning, warm-up hooks, and
  /// idle TTL eviction.
  #[must_use]
  pub fn builder(factory: impl Fn() -> Builder + Send + Sync + 'static) -> RealmPoolBuilder {
    RealmPoolBuilder {
      factory: Box::new(factory),
      target: 1,
      cluster: None,
      max_idle: None,
      warm_up: None,
    }
  }

  /// A realm no one has used: a ready one when there is one, otherwise
  /// one built now. Either way the pool starts topping itself back up.
  ///
  /// # Errors
  ///
  /// Only from an inline build or warm-up hook, the same failure
  /// [`Builder::build`] reports. A background build that fails is logged and
  /// not retried until the next take, so a broken recipe surfaces here rather
  /// than spinning.
  pub async fn acquire(&self) -> Result<Runtime, ScriptError> {
    let taken = self.pop_fresh();
    self.refill();
    match taken {
      Some(realm) => Ok(realm),
      None => build_and_warm(&self.inner).await,
    }
  }

  /// Evict any ready realms whose idle age exceeds `max_idle`, returning how
  /// many were dropped.
  pub fn evict_expired(&self) -> usize {
    let Some(ttl) = self.inner.max_idle else {
      return 0;
    };
    let now = Instant::now();
    let mut state = self.lock();
    let before = state.ready.len();
    state
      .ready
      .retain(|entry| now.saturating_duration_since(entry.built_at) <= ttl);
    before - state.ready.len()
  }

  /// How many realms are ready to hand out right now.
  #[must_use]
  pub fn ready(&self) -> usize {
    self.lock().ready.len()
  }

  fn pop_fresh(&self) -> Option<Runtime> {
    let now = Instant::now();
    let mut state = self.lock();
    while let Some(entry) = state.ready.pop_front() {
      if let Some(ttl) = self.inner.max_idle
        && now.saturating_duration_since(entry.built_at) > ttl
      {
        continue;
      }
      if entry.realm.poisoned() {
        continue;
      }
      return Some(entry.realm);
    }
    None
  }

  fn lock(&self) -> std::sync::MutexGuard<'_, State> {
    self.inner.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  fn refill(&self) {
    let missing = {
      let mut state = self.lock();
      let missing = self.inner.target.saturating_sub(state.ready.len() + state.building);
      state.building += missing;
      missing
    };
    for _ in 0..missing {
      let weak = Arc::downgrade(&self.inner);
      tokio::spawn(fill(weak));
    }
  }
}

async fn build_and_warm(inner: &Inner) -> Result<Runtime, ScriptError> {
  let mut builder = (inner.factory)();
  if let Some(cluster) = &inner.cluster {
    builder = builder.on_cluster(cluster.clone());
  }
  let realm = builder.build().await?;
  if let Some(warm_up) = &inner.warm_up {
    warm_up(&realm).await?;
    if realm.poisoned() {
      return Err(ScriptError::internal("warm-up hook poisoned the realm"));
    }
  }
  Ok(realm)
}

async fn fill(pool: Weak<Inner>) {
  let Some(inner) = pool.upgrade() else {
    return;
  };
  let built = build_and_warm(&inner).await;
  let mut state = inner.state.lock().unwrap_or_else(PoisonError::into_inner);
  state.building -= 1;
  match built {
    Ok(realm) => state.ready.push_back(ReadyEntry {
      realm,
      built_at: Instant::now(),
    }),
    Err(error) => tracing::warn!(target: "ferrijs::pool", "a pooled realm failed to build: {error}"),
  }
}
