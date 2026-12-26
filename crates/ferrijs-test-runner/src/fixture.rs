//! Fixture system: dependency-injected, scoped, auto-teardown.
//!
//! Built-in fixtures: `browser` (worker scope), `context` (test scope), `page` (test scope).
//! Custom fixtures can depend on built-ins and each other, forming a DAG.
//!
//! Uses lock-free `DashMap` for fixture values — zero contention on concurrent reads.

use std::any::Any;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use rustc_hash::FxHashMap;

use crate::model::TestFailure;

// ── Types ──

/// Fixture lifecycle scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FixtureScope {
  /// Created fresh for each test, torn down after.
  Test,
  /// Shared across all tests in a single worker.
  Worker,
  /// Shared across all workers (global setup/teardown).
  Global,
}

impl FixtureScope {
  /// The name this scope is written as in a `{ scope: … }` option bag
  /// and printed as in a diagnostic.
  #[must_use]
  pub fn label(self) -> &'static str {
    match self {
      Self::Test => "test",
      Self::Worker => "worker",
      Self::Global => "global",
    }
  }

  /// Parse the name a host wrote, or `None` when it is not a scope.
  #[must_use]
  pub fn from_label(name: &str) -> Option<Self> {
    match name {
      "test" => Some(Self::Test),
      "worker" => Some(Self::Worker),
      "global" => Some(Self::Global),
      _ => None,
    }
  }

  /// Widening rank: a fixture may depend only on one that lives at
  /// least as long as it does (`Test` < `Worker` < `Global`).
  #[must_use]
  pub fn rank(self) -> u8 {
    match self {
      Self::Test => 0,
      Self::Worker => 1,
      Self::Global => 2,
    }
  }
}

/// What a fixture can be: anything that tests may share.
pub trait FixtureValue: Any + Send + Sync {
  /// The name of its type, which `Any` does not keep, for whoever asks for another.
  fn type_name(&self) -> &'static str;
}

impl<T: Any + Send + Sync> FixtureValue for T {
  fn type_name(&self) -> &'static str {
    std::any::type_name::<T>()
  }
}

/// A fixture's value, of whatever type it is: `Arc::new(value) as ArcValue`.
pub type ArcValue = Arc<dyn FixtureValue>;

/// The value, if it is a `T`.
///
/// # Errors
///
/// Gives back the value that is none.
pub fn downcast<T: Any + Send + Sync>(value: ArcValue) -> Result<Arc<T>, ArcValue> {
  let any: Arc<dyn Any + Send + Sync> = Arc::clone(&value) as _;
  any.downcast().map_err(|_| value)
}

/// Async setup function: receives the `FixturePool` (to resolve deps), returns the value.
pub type SetupFn =
  Arc<dyn Fn(FixturePool) -> Pin<Box<dyn Future<Output = crate::Result<ArcValue>> + Send>> + Send + Sync>;

/// Async teardown function: receives the Arc value to clean up.
type TeardownFuture = Pin<Box<dyn Future<Output = crate::Result<()>> + Send>>;
pub type TeardownFn = Arc<dyn Fn(ArcValue) -> TeardownFuture + Send + Sync>;

struct Teardown {
  name: String,
  value: ArcValue,
  callback: TeardownFn,
  pending: tokio::sync::Mutex<Option<TeardownFuture>>,
}

/// A fixture value paired with an optional teardown, for a Rust fixture
/// that needs cleanup when its scope ends:
///
/// ```ignore
/// let db = DbHandle::connect().await?;
/// let (value, teardown) = Fixture::new(db)
///     .on_teardown(|db| async move { db.drop_schema().await })
///     .into_parts();
/// ```
///
/// The teardown receives the shared `Arc<T>` when the fixture's scope
/// tears down (reverse setup order, like Playwright fixture cleanup).
pub struct Fixture<T> {
  value: T,
  teardown: Option<FixtureTeardown<T>>,
}

type FixtureTeardown<T> = Box<dyn FnOnce(Arc<T>) -> TeardownFuture + Send>;

impl<T: Any + Send + Sync> Fixture<T> {
  pub fn new(value: T) -> Self {
    Self { value, teardown: None }
  }

  /// Attach an async teardown, run when the fixture's scope ends.
  #[must_use]
  pub fn on_teardown<F, Fut>(mut self, teardown: F) -> Self
  where
    F: FnOnce(Arc<T>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
  {
    self.teardown = Some(Box::new(move |value| {
      let ending = teardown(value);
      Box::pin(async move {
        ending.await;
        Ok(())
      })
    }));
    self
  }

  /// [`Self::on_teardown`] that may fail, which fails the test, or the run where the fixture
  /// is not the test's own. The fixtures under it are torn down all the same.
  #[must_use]
  pub fn on_teardown_result<F, Fut, E>(mut self, teardown: F) -> Self
  where
    F: FnOnce(Arc<T>) -> Fut + Send + 'static,
    Fut: Future<Output = std::result::Result<(), E>> + Send + 'static,
    E: std::fmt::Display + 'static,
  {
    self.teardown = Some(Box::new(move |value| {
      let ending = teardown(value);
      Box::pin(async move { crate::model::IntoTestResult::into_test_result(ending.await) })
    }));
    self
  }

  /// Split into the value and a teardown a [`FixtureDef`] can carry.
  #[must_use]
  pub fn into_parts(self) -> (T, Option<TeardownFn>) {
    let teardown = self.teardown.map(|f| {
      let cell = std::sync::Mutex::new(Some(f));
      Arc::new(move |value: ArcValue| -> TeardownFuture {
        let f = cell.lock().ok().and_then(|mut guard| guard.take());
        match (f, downcast::<T>(value)) {
          (Some(f), Ok(typed)) => f(typed),
          _ => Box::pin(async {
            Err(TestFailure::msg(
              "fixture teardown was consumed or received the wrong value type",
            ))
          }),
        }
      }) as TeardownFn
    });
    (self.value, teardown)
  }
}

impl<T: Any + Send + Sync> From<T> for Fixture<T> {
  fn from(value: T) -> Self {
    Self::new(value)
  }
}

/// Definition of a fixture.
#[derive(Clone)]
pub struct FixtureDef {
  pub name: String,
  pub scope: FixtureScope,
  /// Names of fixtures this one depends on.
  pub dependencies: Vec<String>,
  pub setup: SetupFn,
  pub teardown: Option<TeardownFn>,
  /// Timeout for setup.
  pub timeout: Duration,
  /// Playwright `auto: true` semantic — the fixture must resolve for
  /// every test (and every hook at the matching scope) regardless of
  /// whether the body asks for it. The worker enumerates all auto
  /// fixtures at scope-entry time and resolves them before the test
  /// body runs.
  pub auto: bool,
}

// ── Fixture Pool ──

/// Runtime cache of instantiated fixtures with scoped lifecycle management.
///
/// Uses lock-free `DashMap` for fixture values — concurrent reads never block.
/// Each scope level (global, worker, test) has its own pool instance.
/// Child pools inherit from parent pools for cross-scope fixture access.
#[derive(Clone)]
pub struct FixturePool {
  inner: Arc<FixturePoolInner>,
}

struct FixturePoolInner {
  /// Cached fixture values — lock-free concurrent map.
  values: DashMap<String, ArcValue>,
  /// Fixture definitions (shared reference).
  defs: Arc<FxHashMap<String, FixtureDef>>,
  /// The same definitions as the workspace's one fixture graph sees
  /// them, so ordering, cycles, auto fixtures and the scope rule are
  /// decided by `fixture_graph` here exactly as they are for a JS
  /// `test.extend` chain or a BDD scenario.
  slots: Arc<[crate::fixture_graph::FixtureSlot]>,
  /// Teardown stack: LIFO order for cleanup. `std::sync::Mutex` — only locked briefly.
  teardown_stack: std::sync::Mutex<Vec<Arc<Teardown>>>,
  teardown_lock: tokio::sync::Mutex<()>,
  /// What failed of the teardowns so far, for the call that ends them.
  teardown_errors: std::sync::Mutex<Vec<String>>,
  /// Parent pool (for cross-scope access).
  parent: Option<FixturePool>,
  /// The names defined here, in a pool that leaves all else of its own scope to its parent,
  /// which then has it once for every such child.
  overlaid: Option<rustc_hash::FxHashSet<String>>,
  /// This pool's scope.
  scope: FixtureScope,
}

impl FixturePool {
  /// Create a new root fixture pool.
  #[must_use]
  pub fn new(defs: FxHashMap<String, FixtureDef>, scope: FixtureScope) -> Self {
    let slots: Arc<[_]> = slots_of(&defs).into();
    Self {
      inner: Arc::new(FixturePoolInner {
        values: DashMap::new(),
        defs: Arc::new(defs),
        slots,
        teardown_stack: std::sync::Mutex::new(Vec::new()),
        teardown_lock: tokio::sync::Mutex::new(()),
        teardown_errors: std::sync::Mutex::default(),
        parent: None,
        overlaid: None,
        scope,
      }),
    }
  }

  /// Create a child pool that inherits parent fixtures for cross-scope access.
  #[must_use]
  pub fn child(&self, scope: FixtureScope) -> Self {
    Self {
      inner: Arc::new(FixturePoolInner {
        values: DashMap::new(),
        defs: Arc::clone(&self.inner.defs),
        slots: Arc::clone(&self.inner.slots),
        teardown_stack: std::sync::Mutex::new(Vec::new()),
        teardown_lock: tokio::sync::Mutex::new(()),
        teardown_errors: std::sync::Mutex::default(),
        parent: Some(self.clone()),
        overlaid: None,
        scope,
      }),
    }
  }

  /// Register a teardown to run when this pool's scope ends (reverse
  /// registration order). The `#[fixture]` macro calls this for
  /// [`Fixture`]-returning bodies; the teardown retains this exact value
  /// even if its cache entry is replaced before cleanup starts.
  pub fn register_teardown(&self, name: &str, value: ArcValue, teardown: TeardownFn) {
    let mut stack = self
      .inner
      .teardown_stack
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    stack.push(Arc::new(Teardown {
      name: name.to_string(),
      value,
      callback: teardown,
      pending: tokio::sync::Mutex::new(None),
    }));
  }

  /// Create a child pool with additional or overridden fixture definitions.
  ///
  /// This is the core building block for per-test fixture graphs: worker/global
  /// fixtures live in the parent pool, while test-scoped fixtures can be
  /// specialized for a single test execution without mutating shared state.
  #[must_use]
  pub fn child_with_defs(&self, defs: FxHashMap<String, FixtureDef>, scope: FixtureScope) -> Self {
    if defs.is_empty() {
      return self.child(scope);
    }
    let mut merged = (*self.inner.defs).clone();
    merged.extend(defs);
    let slots: Arc<[_]> = slots_of(&merged).into();
    Self {
      inner: Arc::new(FixturePoolInner {
        values: DashMap::new(),
        defs: Arc::new(merged),
        slots,
        teardown_stack: std::sync::Mutex::new(Vec::new()),
        teardown_lock: tokio::sync::Mutex::new(()),
        teardown_errors: std::sync::Mutex::default(),
        parent: Some(self.clone()),
        overlaid: None,
        scope,
      }),
    }
  }

  /// A child that has `defs` for itself, and shares whatever else is of its scope with this
  /// pool: the fixtures of a worker, for the hooks of one of its scopes.
  pub(crate) fn child_overlay(&self, defs: FxHashMap<String, FixtureDef>, scope: FixtureScope) -> Self {
    let names = defs.keys().cloned().collect();
    let mut child = self.child_with_defs(defs, scope);
    if let Some(inner) = Arc::get_mut(&mut child.inner) {
      inner.overlaid = Some(names);
    }
    child
  }

  /// The pool above that `name`, a fixture of `scope`, belongs to rather than to this one.
  fn owner_above(&self, name: &str, scope: FixtureScope) -> Option<&Self> {
    let parent = self.inner.parent.as_ref()?;
    let is_shared = scope == self.inner.scope && self.inner.overlaid.as_ref().is_some_and(|own| !own.contains(name));
    (scope.rank() > self.inner.scope.rank() || is_shared).then_some(parent)
  }

  #[must_use]
  pub fn scope_root(&self, scope: FixtureScope) -> Option<Self> {
    let mut current = Some(self);
    let mut owner = None;
    while let Some(pool) = current {
      if pool.inner.scope == scope {
        owner = Some(pool.clone());
      }
      current = pool.inner.parent.as_ref();
    }
    owner
  }

  /// Get or lazily create a fixture by name.
  ///
  /// Returns `Arc<T>` since fixture values are shared and not cloneable.
  /// Dependencies are set up first, in the order `fixture_graph` gives.
  pub fn get<T: Any + Send + Sync>(&self, name: &str) -> Pin<Box<dyn Future<Output = crate::Result<Arc<T>>> + Send>> {
    let pool = self.clone();
    let name = name.to_string();
    Box::pin(async move {
      ensure_resolved(&pool, &name).await?;
      let value = pool
        .cached_value(&name)
        .ok_or_else(|| TestFailure::msg(format!("fixture '{name}' not defined")))?;
      downcast::<T>(value).map_err(|value| {
        TestFailure::msg(format!(
          "fixture '{name}' is a `{}`, but it was requested as a `{}`",
          (*value).type_name(),
          std::any::type_name::<T>()
        ))
      })
    })
  }

  /// The value of `name` if this pool or any parent has resolved it.
  fn cached_value(&self, name: &str) -> Option<ArcValue> {
    if let Some(val) = self.inner.values.get(name) {
      return Some(Arc::clone(val.value()));
    }
    self.inner.parent.as_ref().and_then(|p| p.cached_value(name))
  }

  /// Whether one of `requests` is one of `wanted`, or takes one, directly or not.
  #[must_use]
  pub fn requests_any(&self, requests: &[String], wanted: &[&str]) -> bool {
    let mut seen = rustc_hash::FxHashSet::default();
    let mut names: Vec<&str> = requests.iter().map(String::as_str).collect();
    while let Some(name) = names.pop() {
      if wanted.contains(&name) {
        return true;
      }
      if seen.insert(name)
        && let Some(fixture) = self.inner.defs.get(name)
      {
        names.extend(fixture.dependencies.iter().map(String::as_str));
      }
    }
    false
  }

  /// Whether this pool or one around it defines a fixture `name`, or has its value.
  #[must_use]
  pub fn has_fixture(&self, name: &str) -> bool {
    self.inner.defs.contains_key(name) || self.is_provided(name)
  }

  /// Whether `name` exists without a registration of its own here — an
  /// injected value, or a definition a parent pool owns. It is what
  /// separates a legitimate override from a self-reference with nothing
  /// underneath it.
  fn is_provided(&self, name: &str) -> bool {
    self.inner.values.contains_key(name)
      || self
        .inner
        .parent
        .as_ref()
        .is_some_and(|p| p.inner.defs.contains_key(name) || p.is_provided(name))
  }

  /// Synchronously get an already-resolved fixture from the cache.
  /// Returns None if the fixture hasn't been resolved yet.
  /// Lock-free `DashMap` read — no async needed.
  /// Used by NAPI lazy fixture getters to avoid redundant async resolution.
  #[must_use]
  pub fn try_get_cached<T: Any + Send + Sync>(&self, name: &str) -> Option<Arc<T>> {
    if let Some(val) = self.inner.values.get(name) {
      downcast::<T>(Arc::clone(val.value())).ok()
    } else if let Some(parent) = &self.inner.parent {
      parent.try_get_cached::<T>(name)
    } else {
      None
    }
  }

  /// Inject a pre-created fixture value into the pool (skips setup).
  /// Lock-free `DashMap` insert — no async needed.
  pub fn inject<T: Any + Send + Sync>(&self, name: &str, value: Arc<T>) {
    self.inner.values.insert(name.to_string(), value as ArcValue);
  }

  /// [`Self::inject`] a value whose type only its users know.
  pub fn inject_any(&self, name: &str, value: ArcValue) {
    self.inner.values.insert(name.to_string(), value);
  }

  /// Resolve a fixture by name without knowing its concrete type.
  ///
  /// # Errors
  ///
  /// Returns an error when no fixture is registered as `name`, when its
  /// dependencies form a cycle or name a missing fixture, or when its
  /// setup or a dependency's fails or times out.
  pub async fn resolve(&self, name: &str) -> crate::Result<()> {
    ensure_resolved(self, name).await
  }

  pub(crate) async fn resolve_worker_dependencies(&self, names: &[String]) -> crate::Result<()> {
    if self.inner.slots.is_empty() {
      return Ok(());
    }
    let order = crate::fixture_graph::dependency_order(&self.inner.slots, names, &|name| self.is_provided(name))
      .map_err(TestFailure::msg)?;
    for pos in order {
      let slot = &self.inner.slots[pos];
      if slot.scope == FixtureScope::Worker {
        self.resolve(&slot.name).await?;
      }
    }
    Ok(())
  }

  /// Names of every fixture marked `auto: true` whose scope matches the
  /// argument or any narrower scope (Test fixtures get included for
  /// Test pools; Worker auto fixtures get included for Worker pools).
  /// Walks the parent chain so worker-scope auto fixtures are visible
  /// from a test-scope child pool.
  #[must_use]
  pub fn auto_fixture_names_for(&self, scope: FixtureScope) -> Vec<String> {
    let mut names: Vec<String> = crate::fixture_graph::auto_slots(&self.inner.slots, scope)
      .into_iter()
      .map(|pos| self.inner.slots[pos].name.clone())
      .collect();
    if let Some(parent) = &self.inner.parent {
      for n in parent.auto_fixture_names_for(scope) {
        if !names.contains(&n) {
          names.push(n);
        }
      }
    }
    names
  }

  /// Tear down all fixtures in this pool (reverse order), whatever becomes of each. A call
  /// that is dropped midway leaves the rest to the next.
  ///
  /// # Errors
  ///
  /// Returns what every teardown that failed had to say.
  pub async fn teardown_all(&self) -> crate::Result<()> {
    let _cleanup = self.inner.teardown_lock.lock().await;
    loop {
      let item = self
        .inner
        .teardown_stack
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .last()
        .cloned();
      let Some(item) = item else { break };
      let mut pending = item.pending.lock().await;
      tracing::debug!(target: "ferrijs_test_runner::fixture", fixture = item.name, "tearing down fixture");
      let future = pending.get_or_insert_with(|| teardown_future(Arc::clone(&item.callback), Arc::clone(&item.value)));
      let result = future.await;
      pending.take();
      if let Err(error) = result {
        self
          .teardown_errors()
          .push(format!("fixture '{}' teardown failed: {error}", item.name));
      }
      self
        .inner
        .values
        .remove_if(&item.name, |_, current| Arc::ptr_eq(current, &item.value));
      self
        .inner
        .teardown_stack
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|entry| !Arc::ptr_eq(entry, &item));
    }
    let errors = std::mem::take(&mut *self.teardown_errors());
    if errors.is_empty() {
      Ok(())
    } else {
      Err(TestFailure::msg(errors.join("; ")))
    }
  }

  fn teardown_errors(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
    let errors = self.inner.teardown_errors.lock();
    errors.unwrap_or_else(std::sync::PoisonError::into_inner)
  }

  /// [`Self::teardown_all`], giving up on a fixture that takes longer than `limit` (zero for
  /// none) and going on with those under it.
  pub(crate) async fn teardown_within(&self, limit: Duration) -> Vec<String> {
    let mut errors = Vec::new();
    loop {
      if self.has_no_teardown() {
        return errors;
      }
      let ended = if limit.is_zero() {
        Ok(self.teardown_all().await)
      } else {
        crate::budget::run_within(limit, self.teardown_all()).await
      };
      if let Ok(ended) = ended {
        errors.extend(ended.err().map(|error| error.message));
        return errors;
      }
      let stuck = self.abandon_teardown().unwrap_or_default();
      errors.push(format!(
        "Tearing down fixture '{stuck}' exceeded the timeout of {}ms.",
        limit.as_millis()
      ));
    }
  }

  /// Give up on the fixture that a dropped [`Self::teardown_all`] was at, for the next call
  /// to go on with those under it. Answers its name.
  pub(crate) fn abandon_teardown(&self) -> Option<String> {
    let mut stack = self
      .inner
      .teardown_stack
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Teardown { name, .. } = &*stack.pop()?;
    tracing::warn!(target: "ferrijs_test_runner::fixture", fixture = name, "gave up tearing down the fixture");
    Some(name.clone())
  }

  /// Whether nothing was set up here that has to be torn down.
  pub(crate) fn has_no_teardown(&self) -> bool {
    let stack = self.inner.teardown_stack.lock();
    stack.unwrap_or_else(std::sync::PoisonError::into_inner).is_empty()
  }
}

fn teardown_future(callback: TeardownFn, value: ArcValue) -> TeardownFuture {
  Box::pin(async move {
    let ended = crate::panics::catch_panic(async move { callback(value).await }).await;
    ended.unwrap_or_else(|panicked| {
      Err(TestFailure {
        stack: panicked.stack,
        ..TestFailure::msg(format!("fixture teardown panicked: {}", panicked.message))
      })
    })
  })
}

/// Ensure a fixture is resolved (trigger creation without needing a
/// concrete type), together with everything it depends on.
///
/// Ordering, cycles, the self-reference rule and the scope rule all come
/// from [`crate::fixture_graph`] — the same code a JS `test.extend`
/// chain and a BDD scenario resolve through.
fn ensure_resolved(pool: &FixturePool, name: &str) -> Pin<Box<dyn Future<Output = crate::Result<()>> + Send>> {
  let pool = pool.clone();
  let name = name.to_string();
  Box::pin(async move {
    if pool.cached_value(&name).is_some() {
      return Ok(());
    }
    // Not ours: a parent scope owns it (or nobody does).
    let Some(def) = pool.inner.defs.get(name.as_str()) else {
      return match &pool.inner.parent {
        Some(parent) => ensure_resolved(parent, &name).await,
        None => Err(TestFailure::msg(format!("fixture '{name}' not defined"))),
      };
    };
    if let Some(parent) = pool.owner_above(&name, def.scope) {
      return ensure_resolved(parent, &name).await;
    }

    let order =
      crate::fixture_graph::dependency_order(&pool.inner.slots, std::slice::from_ref(&name), &|n| pool.is_provided(n))
        .map_err(TestFailure::msg)?;
    for pos in order {
      let slot = &pool.inner.slots[pos];
      if pool.cached_value(&slot.name).is_some() {
        continue;
      }
      if let Some(parent) = pool.owner_above(&slot.name, slot.scope) {
        ensure_resolved(parent, &slot.name).await?;
        continue;
      }
      set_up(&pool, &slot.name).await?;
    }
    Ok(())
  })
}

/// Run one fixture's setup in this pool, cache the value and park its
/// teardown. Every path into a fixture goes through here.
async fn set_up(pool: &FixturePool, name: &str) -> crate::Result<()> {
  let def = pool
    .inner
    .defs
    .get(name)
    .ok_or_else(|| TestFailure::msg(format!("fixture '{name}' not defined")))?;
  let setup = Arc::clone(&def.setup);
  let teardown = def.teardown.as_ref().map(Arc::clone);
  let timeout = def.timeout;
  // A failure names the fixture as specs know it, which an internal key
  // standing in for it does not.
  let known_as = def.name.clone();

  tracing::debug!(target: "ferrijs_test_runner::fixture", fixture = name, "setting up fixture");
  let result = if timeout.is_zero() {
    setup(pool.clone()).await
  } else {
    crate::pause::run_within(timeout, setup(pool.clone()))
      .await
      .map_err(|_| {
        TestFailure::msg(format!(
          "Fixture \"{known_as}\" timeout of {}ms exceeded during setup.",
          timeout.as_millis()
        ))
      })?
  };
  let arc_val = result.map_err(|e| TestFailure::msg(format!("fixture '{known_as}' setup failed: {e}")))?;

  if let Some(td) = teardown {
    pool.register_teardown(name, Arc::clone(&arc_val), td);
  }
  pool.inner.values.insert(name.to_string(), arc_val);
  Ok(())
}

/// Lower fixture definitions into the graph's slots. Name order, since a
/// Rust registration table is keyed by name and holds exactly one entry
/// per name — the shadowing chains a `test.extend` builds have no Rust
/// equivalent, and a stable order keeps setup sequences reproducible.
fn slots_of(defs: &FxHashMap<String, FixtureDef>) -> Vec<crate::fixture_graph::FixtureSlot> {
  let mut names: Vec<&String> = defs.keys().collect();
  names.sort_unstable();
  names
    .into_iter()
    .enumerate()
    .map(|(reg, name)| {
      let def = &defs[name];
      crate::fixture_graph::FixtureSlot {
        reg,
        name: name.clone(),
        deps: def.dependencies.clone(),
        auto: def.auto,
        scope: def.scope,
        // A Rust `#[fixture]` has no option form: its value comes from
        // the function, never from a `use` block.
        option: false,
      }
    })
    .collect()
}

/// Fixtures the worker puts into its pools itself rather than through a
/// [`FixtureDef`] in [`builtin_fixtures`], at the scope each lives in, so
/// a `#[fixture]` may depend on them and the scope rule still holds (a
/// worker fixture cannot take `test_info`).
const INJECTED_FIXTURES: &[(&str, FixtureScope)] =
  &[("request", FixtureScope::Worker), ("test_info", FixtureScope::Test)];

/// Validate that fixture definitions form a DAG (no cycles) and that no
/// fixture depends on one that does not outlive it.
///
/// # Errors
///
/// The reason from [`crate::fixture_graph`], which is the same text a JS
/// chain or a BDD scenario would report for the same shape.
pub(crate) fn validate_dag<'a>(
  defs: &FxHashMap<String, FixtureDef>,
  given: impl Iterator<Item = &'a String>,
) -> Result<(), String> {
  let mut slots = slots_of(defs);
  let given = given.map(|name| (name.as_str(), FixtureScope::Global));
  for (name, scope) in INJECTED_FIXTURES
    .iter()
    .map(|(name, scope)| (*name, *scope))
    .chain(given)
  {
    if !defs.contains_key(name) {
      slots.push(crate::fixture_graph::FixtureSlot {
        reg: slots.len(),
        name: name.to_string(),
        deps: Vec::new(),
        auto: false,
        scope,
        option: false,
      });
    }
  }
  let names: Vec<String> = slots.iter().map(|s| s.name.clone()).collect();
  crate::fixture_graph::dependency_order(&slots, &names, &|_| false).map(|_| ())
}

#[cfg(test)]
mod setup_tests {
  use super::*;
  use std::sync::atomic::{AtomicUsize, Ordering};

  #[tokio::test]
  async fn worker_prerequisites_are_lazy_shared_and_outside_the_body_budget() {
    let starts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&starts);
    let worker = FixtureDef {
      name: "browser".into(),
      scope: FixtureScope::Worker,
      dependencies: vec![],
      setup: Arc::new(move |_| {
        let count = Arc::clone(&count);
        Box::pin(async move {
          tokio::time::sleep(Duration::from_millis(200)).await;
          count.fetch_add(1, Ordering::SeqCst);
          Ok(Arc::new(42_u32) as ArcValue)
        })
      }),
      teardown: None,
      timeout: Duration::ZERO,
      auto: false,
    };
    let page = FixtureDef {
      name: "page".into(),
      scope: FixtureScope::Test,
      dependencies: vec!["browser".into()],
      setup: Arc::new(|_| Box::pin(async { Err(TestFailure::msg("test setup must stay lazy")) })),
      teardown: None,
      timeout: Duration::from_secs(1),
      auto: false,
    };
    let parent = FixturePool::new(FxHashMap::from_iter([("browser".into(), worker)]), FixtureScope::Worker);
    let pool = parent.child_with_defs(FxHashMap::from_iter([("page".into(), page)]), FixtureScope::Test);
    pool.resolve_worker_dependencies(&[]).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    pool.resolve_worker_dependencies(&["page".into()]).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(pool.try_get_cached::<u32>("page").is_none());
    pool.resolve_worker_dependencies(&["page".into()]).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    // A rerun setup takes 200ms; a cached read fits in 100ms even on a
    // 3-vCPU macOS runner, where a 1ms budget timed out.
    let browser = tokio::time::timeout(Duration::from_millis(100), pool.get::<u32>("browser"))
      .await
      .unwrap()
      .unwrap();
    assert_eq!(*browser, 42);
  }

  fn def(name: &str, scope: FixtureScope, dependencies: &[&str]) -> FixtureDef {
    FixtureDef {
      name: name.into(),
      scope,
      dependencies: dependencies.iter().map(|d| (*d).to_string()).collect(),
      setup: Arc::new(|_| Box::pin(async { Ok(Arc::new(()) as ArcValue) })),
      teardown: None,
      timeout: Duration::ZERO,
      auto: false,
    }
  }

  #[test]
  fn fixtures_may_depend_on_the_worker_injected_request_and_test_info() {
    let defs = FxHashMap::from_iter([
      (
        "app_version".into(),
        def("app_version", FixtureScope::Worker, &["request"]),
      ),
      (
        "titled".into(),
        def("titled", FixtureScope::Test, &["test_info", "app_version"]),
      ),
    ]);
    assert_eq!(validate_dag(&defs, std::iter::empty()), Ok(()));
  }

  #[test]
  fn a_worker_fixture_cannot_take_test_info() {
    let defs = FxHashMap::from_iter([("bad".into(), def("bad", FixtureScope::Worker, &["test_info"]))]);
    let err = validate_dag(&defs, std::iter::empty()).unwrap_err();
    assert!(err.contains("\"bad\"") && err.contains("\"test_info\""), "{err}");
  }

  #[test]
  fn an_unknown_dependency_is_still_named() {
    let defs = FxHashMap::from_iter([("lonely".into(), def("lonely", FixtureScope::Test, &["nobody"]))]);
    assert_eq!(
      validate_dag(&defs, std::iter::empty()).unwrap_err(),
      "Fixture \"lonely\" has unknown parameter \"nobody\"."
    );
  }

  #[test]
  fn a_request_reaches_what_its_fixtures_take() {
    let defs = FxHashMap::from_iter([
      ("page".into(), def("page", FixtureScope::Test, &["context"])),
      ("context".into(), def("context", FixtureScope::Test, &["page"])),
      ("cart".into(), def("cart", FixtureScope::Test, &["page"])),
      ("clock".into(), def("clock", FixtureScope::Test, &[])),
    ]);
    let pool = FixturePool::new(defs, FixtureScope::Global).child(FixtureScope::Test);
    let reaches = |request: &str| pool.requests_any(&[request.to_owned()], &["context", "browser"]);
    assert!(reaches("context") && reaches("page") && reaches("cart") && reaches("browser"));
    assert!(!reaches("clock") && !reaches("nobody"));
  }

  #[tokio::test]
  async fn a_wrong_request_names_both_types() {
    let mut names = def("names", FixtureScope::Test, &[]);
    names.setup = Arc::new(|_| Box::pin(async { Ok(Arc::new(vec!["salama".to_owned()]) as ArcValue) }));
    let pool = FixturePool::new(FxHashMap::from_iter([("names".into(), names)]), FixtureScope::Test);
    pool.inject("port", Arc::new(80_u16));
    assert_eq!(
      pool.get::<Vec<u8>>("names").await.unwrap_err().message,
      "fixture 'names' is a `alloc::vec::Vec<alloc::string::String>`, but it was requested as a \
       `alloc::vec::Vec<u8>`"
    );
    let port = pool.get::<u32>("port").await.unwrap_err();
    assert_eq!(
      port.message,
      "fixture 'port' is a `u16`, but it was requested as a `u32`"
    );
    assert_eq!(*pool.get::<u16>("port").await.unwrap(), 80);
  }
}
