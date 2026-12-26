//! A test's fixtures: which it needs, setting them up, and tearing them down.

use super::builders::optional_bridge;
use super::registry::{FixtureBox, PendingFixture, TestRegistry, WorkerFixture, with_test_registry};
use super::test_info::se;
use super::thrown::Thrown;
use super::{
  Arc, CatchResultExt, CollectedFixture, Ctx, FixtureScope, FixtureSlot, Function, Future, MaybePromise, Mutex, Object,
  Persistent, Promise, ScriptError, Value, fixture_graph, throw_script_error,
};

/// The `test.extend` chain for a fixture set, in extend order — the
/// input to [`fixture_graph`]'s Playwright-shaped resolution.
pub(crate) fn fixture_slots(reg: &TestRegistry, fixture_set: usize) -> Vec<FixtureSlot> {
  reg
    .fixture_sets
    .get(fixture_set)
    .map_or_default(Vec::as_slice)
    .iter()
    .map(|&i| {
      let f = &reg.fixtures[i];
      FixtureSlot {
        reg: i,
        name: f.name.clone(),
        deps: f.deps.clone(),
        auto: f.auto,
        scope: f.scope,
        option: f.option,
      }
    })
    .collect()
}

/// Every fixture registration in this VM, in registration order — the
/// table [`fixture_set_table`]'s indices point into.
pub(crate) fn fixture_table(reg: &TestRegistry) -> Vec<CollectedFixture> {
  reg
    .fixtures
    .iter()
    .map(|f| CollectedFixture {
      name: f.name.clone(),
      scope: f.scope,
      auto: f.auto,
      option: f.option,
      deps: f.deps.clone(),
      needs: f.host.map_or(&[], |host| host.needs),
    })
    .collect()
}

/// The fixtures a function gets without asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Automatic {
  All,
  /// Those of the worker, for `beforeAll` and `afterAll` hooks (`worker/fixtureRunner.ts`).
  Worker,
}

/// Set up what a function of the current test asks for, those that are automatic with the
/// first, in the order they depend on each other. A factory runs until it has called
/// `use()`. Worker-scoped fixtures are set up once for a realm. `begins` is called first
/// where there is anything to set up.
pub(super) async fn set_up_fixtures<'js>(
  ctx: &Ctx<'js>,
  world_obj: &Object<'js>,
  requested: &[String],
  automatic: Automatic,
  source_label: &str,
  begins: impl FnOnce(),
) -> Result<(), Thrown> {
  let missing = with_test_registry(ctx, |r| {
    let set = r.current.as_ref()?.fixture_set;
    if r.fixture_sets.get(set).is_none_or(Vec::is_empty) {
      return None;
    }
    let order = match setup_order(r, set, automatic, requested, world_obj) {
      Ok(order) => order,
      Err(error) => return Some(Err(error)),
    };
    let current = r.current.as_mut()?;
    let missing: Vec<usize> = order
      .iter()
      .copied()
      .filter(|reg| !current.resolved.contains(reg))
      .collect();
    (!missing.is_empty()).then(|| Ok((missing, Arc::clone(&current.use_options))))
  })?;
  let Some(missing) = missing else { return Ok(()) };
  let (missing, use_options) = missing.map_err(ScriptError::internal)?;
  begins();
  for reg in missing {
    resolve_one_fixture(ctx, world_obj, reg, &use_options, source_label).await?;
    with_test_registry(ctx, |r| {
      if let Some(current) = r.current.as_mut() {
        current.resolved.push(reg);
      }
    })?;
  }
  Ok(())
}

/// The registrations behind `requested` in the order they are set up. Many tests ask for
/// the same, so it is worked out once for each list of names.
fn setup_order(
  reg: &mut TestRegistry,
  set: usize,
  automatic: Automatic,
  requested: &[String],
  world_obj: &Object<'_>,
) -> Result<Arc<[usize]>, String> {
  if let Some((_, order)) = reg
    .setup_orders
    .get(&(set, automatic))
    .and_then(|known| known.iter().find(|(names, _)| names.as_slice() == requested))
  {
    return Ok(Arc::clone(order));
  }
  let slots = fixture_slots(reg, set);
  // What a test's world has before any fixture is set up, `testInfo` and what a host put
  // there: an override of it has a base to depend on, where any other is a fixture that
  // names itself.
  let is_builtin = |name: &str| world_obj.contains_key(name).unwrap_or(false);
  let of_scope = |scope: FixtureScope| {
    let automatic = fixture_graph::auto_slots(&slots, FixtureScope::Test).into_iter();
    automatic.map(|pos| &slots[pos]).filter(move |slot| slot.scope == scope)
  };
  let mut names: Vec<String> = of_scope(FixtureScope::Worker).map(|slot| slot.name.clone()).collect();
  if automatic == Automatic::All {
    names.extend(of_scope(FixtureScope::Test).map(|slot| slot.name.clone()));
  }
  names.extend_from_slice(requested);
  let order = fixture_graph::dependency_order(&slots, &names, &is_builtin)?;
  let order: Arc<[usize]> = order.into_iter().map(|pos| slots[pos].reg).collect();
  let known = reg.setup_orders.entry((set, automatic)).or_default();
  known.push((requested.to_vec(), Arc::clone(&order)));
  Ok(order)
}

async fn resolve_one_fixture<'js>(
  ctx: &Ctx<'js>,
  world_obj: &Object<'js>,
  reg_idx: usize,
  use_options: &serde_json::Value,
  source_label: &str,
) -> Result<(), Thrown> {
  enum Plan {
    CachedWorker(Persistent<Value<'static>>),
    Static(Option<Persistent<Value<'static>>>),
    Factory {
      factory: Persistent<Function<'static>>,
      worker_scoped: bool,
    },
    Host(crate::host::HostFixture),
  }
  let (name, option, plan, setup) = with_test_registry(ctx, |r| {
    let f = &r.fixtures[reg_idx];
    let plan = if let Some(cached) = r.worker_fixtures.get(&reg_idx) {
      Plan::CachedWorker(cached.value.clone())
    } else if let Some(host) = f.host {
      Plan::Host(host)
    } else if let Some(factory) = &f.factory {
      Plan::Factory {
        factory: factory.clone(),
        worker_scoped: f.scope == FixtureScope::Worker,
      }
    } else {
      Plan::Static(f.static_value.clone())
    };
    (
      f.name.clone(),
      f.option,
      plan,
      FixtureSetup {
        timeout_ms: f.timeout_ms,
        title: f.title.clone(),
        boxed: f.boxed,
      },
    )
  })?;

  // An option fixture named in a `use` bag takes that value whatever
  // its declaration was: Playwright replaces the registration's `fn`
  // with the override, and a value that came out of a config file is
  // never a factory (`common/fixtures.ts:98-101`).
  let override_v = option.then(|| use_options.get(&name)).flatten();

  match (plan, override_v) {
    (Plan::CachedWorker(value), _) => {
      let v = value.restore(ctx).map_err(se)?;
      world_obj.set(name.as_str(), v).map_err(se)?;
      Ok(())
    },
    (_, Some(json)) => {
      let v = crate::convert::json_to_js(ctx, json).map_err(se)?;
      world_obj.set(name.as_str(), v).map_err(se)?;
      Ok(())
    },
    (Plan::Static(value), None) => {
      let v: Value<'_> = match value {
        Some(saved) => saved.restore(ctx).map_err(se)?,
        None => Value::new_undefined(ctx.clone()),
      };
      world_obj.set(name.as_str(), v).map_err(se)?;
      Ok(())
    },
    (Plan::Host(host), None) => {
      Box::pin(setup.around(ctx, &name, || {
        make_host_fixture(ctx, world_obj, reg_idx, host, source_label)
      }))
      .await
    },
    (Plan::Factory { factory, worker_scoped }, None) => {
      Box::pin(setup.around(ctx, &name, || {
        run_fixture_factory(ctx, world_obj, reg_idx, &name, factory, worker_scoped, source_label)
      }))
      .await
    },
  }
}

async fn make_host_fixture<'js>(
  ctx: &Ctx<'js>,
  world_obj: &Object<'js>,
  reg_idx: usize,
  host: crate::host::HostFixture,
  source_label: &str,
) -> Result<(), Thrown> {
  let (pool, use_options) = with_test_registry(ctx, |r| {
    let current = r.current.as_ref();
    current.map_or_default(|current| (current.pool.clone(), Arc::clone(&current.use_options)))
  })?;
  let made = (host.make)(crate::host::FixtureRequest {
    ctx: ctx.clone(),
    fixtures: world_obj.clone(),
    pool,
    use_options,
  });
  let value = made
    .await
    .catch(ctx)
    .map_err(|e| Thrown::caught(ctx, e, source_label))?;
  if host.scope == FixtureScope::Worker && !host.each_test {
    let kept = WorkerFixture {
      value: Persistent::save(ctx, value.clone()),
      gate_resolve: None,
      done_rx: None,
    };
    with_test_registry(ctx, |r| r.worker_fixtures.insert(reg_idx, kept))?;
  }
  world_obj.set(host.name, value).map_err(se)?;
  Ok(())
}

/// What a fixture's step is called: `{ title }` when it has one, the
/// fixture's own name otherwise, quoted inside `Fixture "…"`
/// (`worker/fixtureRunner.ts:48-50`).
pub(super) fn fixture_step_title(title: Option<&str>, name: &str) -> String {
  format!("Fixture \"{}\"", title.unwrap_or(name))
}

/// The `{ timeout, title, box }` half of a fixture's option bag.
struct FixtureSetup {
  timeout_ms: Option<u64>,
  title: Option<String>,
  boxed: Option<FixtureBox>,
}

impl FixtureSetup {
  /// Run a fixture's setup as Playwright runs it: inside a step titled
  /// `Fixture "name"`, under its own timeout.
  ///
  /// `box: 'self'` opens no step — the fixture still runs, it just does
  /// not appear — and `box: true` keeps the step but marks it grouped,
  /// which is what keeps a framework's own fixtures out of the way of a
  /// test's steps (`worker/fixtureRunner.ts:47-53`).
  async fn around<F, Fut>(&self, ctx: &Ctx<'_>, name: &str, body: F) -> Result<(), Thrown>
  where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), Thrown>>,
  {
    let run = async {
      match self.timeout_ms {
        Some(ms) if ms > 0 => {
          match ferrijs_expect::pause::run_within(std::time::Duration::from_millis(ms), body()).await {
            Ok(r) => r,
            Err(_) => Err(se(format!("fixture `{name}` setup timed out after {ms}ms")).into()),
          }
        },
        _ => body().await,
      }
    };
    if self.boxed == Some(FixtureBox::SelfOnly) {
      return run.await;
    }
    let Some(bridge) = optional_bridge(ctx) else {
      // No test is running (collection, a worker-scope setup outside a
      // test): the fixture still resolves, it just has nothing to
      // attach a step to.
      return run.await;
    };
    let mut spec = ferrijs_test_runner::step::StepSpec::new(fixture_step_title(self.title.as_deref(), name));
    spec.category = ferrijs_test_runner::model::StepCategory::Fixture;
    if self.boxed == Some(FixtureBox::Group) {
      // Upstream marks a boxed fixture's step `group: 'configuration'`
      // for one a user registered (`worker/fixtureRunner.ts:52`).
      // There is no framework-registered boxed fixture, so that
      // is the only group reachable here.
      spec.metadata = Some(serde_json::json!({ "group": "configuration" }));
    }
    let mut thrown = None;
    let outcome = ferrijs_test_runner::step::run(&*bridge, spec, |_run| async {
      run.await.map_err(|error| {
        let message = error.error.message.clone();
        thrown = Some(error);
        ferrijs_test_runner::step::StepBodyError::new("Error", message)
      })
    })
    .await;
    outcome.map_err(|failure| thrown.unwrap_or_else(|| se(failure.message()).into()))
  }
}

/// A fixture function's third argument: the running test's `testInfo`
/// for a test-scoped fixture, and for a worker-scoped one the worker's
/// part of it (`workerIndex`, `parallelIndex`, `project`), which every
/// test in the worker shares. `undefined` when no test is running.
fn fixture_info<'js>(ctx: &Ctx<'js>, worker_scoped: bool) -> Result<Value<'js>, ScriptError> {
  let saved = with_test_registry(ctx, |r| r.current.as_ref().map(|c| c.test_info.clone()))?;
  let Some(info) = saved else {
    return Ok(Value::new_undefined(ctx.clone()));
  };
  let info = info.restore(ctx).map_err(se)?;
  if !worker_scoped {
    return Ok(info.into_value());
  }
  let worker = Object::new(ctx.clone()).map_err(se)?;
  for key in ["workerIndex", "parallelIndex", "project", "config"] {
    let value: Value<'js> = info.get(key).map_err(se)?;
    if !value.is_undefined() {
      worker.set(key, value).map_err(se)?;
    }
  }
  Ok(worker.into_value())
}

/// Run one `use()`-handshake factory to its suspension point: call
/// `factory(fixtures, use, info)`, drive it on the VM schedular, and wait
/// until it either calls `use(value)` (setup done, factory parked on
/// the gate promise) or settles without doing so (error).
async fn run_fixture_factory<'js>(
  ctx: &Ctx<'js>,
  world_obj: &Object<'js>,
  reg_idx: usize,
  name: &str,
  factory: Persistent<Function<'static>>,
  worker_scoped: bool,
  source_label: &str,
) -> Result<(), Thrown> {
  let factory = factory.restore(ctx).map_err(se)?;
  let (setup_tx, mut setup_rx) = tokio::sync::oneshot::channel::<()>();
  let setup_slot: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>> = Arc::new(Mutex::new(Some(setup_tx)));

  let use_name = name.to_string();
  let use_fn = Function::new(
    ctx.clone(),
    // `use()` with no value is a fixture that provides nothing, only
    // setup and teardown around the test: its value is `undefined`.
    move |ctx: Ctx<'js>, value: rquickjs::function::Opt<Value<'js>>| -> rquickjs::Result<Promise<'js>> {
      let value = value.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
      let (gate, resolve, _reject) = Promise::new(&ctx)?;
      let resolve_saved = Persistent::save(&ctx, resolve);
      let value_saved = Persistent::save(&ctx, value.clone());
      let world = with_test_registry(&ctx, |r| {
        if worker_scoped {
          r.worker_fixtures.insert(
            reg_idx,
            WorkerFixture {
              value: value_saved,
              gate_resolve: Some(resolve_saved),
              done_rx: None,
            },
          );
        } else if let Some(c) = r.current.as_mut() {
          c.pending.push(PendingFixture {
            name: use_name.clone(),
            gate_resolve: Some(resolve_saved),
            done_rx: None,
          });
        }
        r.current.as_ref().map(|c| c.world.clone())
      })
      .map_err(|e| throw_script_error(&ctx, &e))?;
      if let Some(w) = world {
        let w = w.restore(&ctx)?;
        w.set(use_name.as_str(), value)?;
      }
      let tx = setup_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
      if let Some(tx) = tx {
        let _ = tx.send(());
      }
      Ok(gate)
    },
  )
  .map_err(se)?;

  let info = fixture_info(ctx, worker_scoped)?;
  let called: rquickjs::Result<MaybePromise<'_>> = factory.call((world_obj.clone(), use_fn, info));
  let mp = called.catch(ctx).map_err(|e| Thrown::caught(ctx, e, source_label))?;
  let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<Result<(), Thrown>>();
  let fut = mp.into_future::<Value<'_>>();
  let ctx2 = ctx.clone();
  let label = source_label.to_string();
  ctx.spawn(async move {
    let ended = fut.await.catch(&ctx2);
    let r = ended.map(drop).map_err(|e| Thrown::caught(&ctx2, e, &label));
    let _ = done_tx.send(r);
  });

  // A factory that settles without a call of `use()` closes the first channel, and the other
  // says how it ended.
  let is_set_up = tokio::select! {
    setup = &mut setup_rx => setup.is_ok(),
    done = &mut done_rx => return Err(never_used(name, done)),
  };
  if !is_set_up {
    return Err(never_used(name, done_rx.await));
  }

  // Park the completion receiver for teardown.
  with_test_registry(ctx, |r| {
    if worker_scoped {
      if let Some(w) = r.worker_fixtures.get_mut(&reg_idx) {
        w.done_rx = Some(done_rx);
      }
    } else if let Some(c) = r.current.as_mut()
      && let Some(p) = c.pending.iter_mut().rev().find(|p| p.name == name)
    {
      p.done_rx = Some(done_rx);
    }
  })?;
  Ok(())
}

/// Why a fixture was not set up: what it threw, or that it did not call `use()`.
fn never_used(name: &str, done: Result<Result<(), Thrown>, tokio::sync::oneshot::error::RecvError>) -> Thrown {
  match done {
    Ok(Err(thrown)) => thrown,
    _ => se(format!("fixture `{name}` factory finished without calling use()")).into(),
  }
}

/// Resume suspended test-scoped fixture factories, the last first, and await their teardown
/// halves. One that fails does not keep the others from running; answers every failure.
pub(super) async fn teardown_test_fixtures(ctx: &Ctx<'_>) -> Vec<Thrown> {
  let mut failures = Vec::new();
  while let Ok(Some(PendingFixture {
    gate_resolve, done_rx, ..
  })) = with_test_registry(ctx, |r| r.current.as_mut().and_then(|c| c.pending.pop()))
  {
    failures.extend(resume(ctx, gate_resolve, done_rx).await.err());
  }
  failures
}

/// Let a factory go on after its `use()`, and wait for its end.
async fn resume(
  ctx: &Ctx<'_>,
  gate: Option<Persistent<Function<'static>>>,
  done: Option<tokio::sync::oneshot::Receiver<Result<(), Thrown>>>,
) -> Result<(), Thrown> {
  if let Some(gate) = gate {
    let gate = gate.restore(ctx).map_err(se)?;
    let called: rquickjs::Result<()> = gate.call((Value::new_undefined(ctx.clone()),));
    called
      .catch(ctx)
      .map_err(|e| Thrown::caught(ctx, e, "fixture teardown"))?;
  }
  match done {
    Some(done) => done.await.unwrap_or(Ok(())),
    None => Ok(()),
  }
}

/// Resume every suspended worker-scoped fixture factory, once a worker's tests are over.
/// Answers every failure.
///
/// # Errors
///
/// When the VM has shut down or the test registry is missing.
pub async fn teardown_worker_fixtures(vm: &ferrijs::VmHandle) -> Result<Vec<Thrown>, ScriptError> {
  teardown_worker_fixtures_within(vm, None).await
}

/// With a limit, which a realm that was halted runs again for.
pub(crate) async fn teardown_worker_fixtures_within(
  vm: &ferrijs::VmHandle,
  budget: Option<super::Budget>,
) -> Result<Vec<Thrown>, ScriptError> {
  ferrijs::vm_with!(vm => |ctx| {
    if let Some(budget) = &budget {
      budget.begin();
    }
    let mut failures = Vec::new();
    loop {
      // Highest registration index first: within an extend chain that is
      // reverse setup order, so an override is torn down before the
      // super it shadows (hash order would be arbitrary).
      let entry = with_test_registry(&ctx, |r| {
        let last = r.worker_fixtures.keys().copied().max();
        last.and_then(|last| r.worker_fixtures.remove(&last))
      })?;
      let Some(WorkerFixture { gate_resolve, done_rx, .. }) = entry else { break };
      failures.extend(resume(&ctx, gate_resolve, done_rx).await.err());
    }
    Ok(failures)
  })
  .await?
}
