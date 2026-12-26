//! The phases of a test as the runner has them: what comes before its hooks, each hook, the
//! body, and closing it.
//!
//! A phase is one job of the realm's loop. A test without hooks is a single one, since each
//! costs a round trip between the runner's task and the realm's.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ferrijs_test_runner::model::AttemptProgress;
use rquickjs::promise::MaybePromise;
use rquickjs::{CatchResultExt, Object, Value};

use super::builders::truthy;
use super::fixtures::{Automatic, set_up_fixtures, teardown_test_fixtures};
use super::registry::{fold_pushed_annotations, with_test_registry};
use super::test_info::{base_test, expect_status, open_current, se, show_timeout};
use super::thrown::Thrown;
use super::{Arc, Ctx, Function, Persistent, ScriptError, TEST_SKIP_SENTINEL, TestHostBridge, TestWorldData};

/// What a test runs.
#[derive(Clone)]
pub(crate) enum TestCode {
  /// The body that was registered at this place.
  Registered(usize),
  /// The top level of a plain script.
  Script(Arc<ferrijs_bundle::CompiledModule>),
}

/// The test a phase is of, by where the realm has it.
#[derive(Clone)]
pub(crate) struct TestSpec {
  pub(crate) code: TestCode,
  /// Suite modifiers (`test.skip(callback)` and friends) that apply to it, outer scope
  /// first. They come before the hooks, as in Playwright (`worker/workerMain.ts`): one of
  /// them decides whether the hooks should run at all.
  pub(crate) modifiers: Vec<usize>,
  /// Its place in the plan's bundle, for errors that have none of their own.
  pub(crate) label: String,
  pub(crate) automatic: Automatic,
}

/// How long the realm may be busy with a phase before it is halted.
pub(crate) struct Budget {
  pub(crate) deadline: ferrijs::Deadline,
  pub(crate) limit: Option<Duration>,
  /// It cleans up, which a realm that was halted does as well.
  pub(crate) cleans_up: bool,
}

impl Budget {
  /// Set from inside the loop, once what ran before has let go of it: from outside, it
  /// would give more time to one that is about to be halted.
  pub(crate) fn begin(&self) {
    match self.limit {
      Some(limit) => self.deadline.arm(limit),
      None => self.deadline.disarm(),
    }
    if self.cleans_up && self.deadline.force_halted() {
      self.deadline.resume();
    }
  }
}

/// What makes a test the current one of a realm.
pub(crate) struct Opening {
  pub(crate) world: TestWorldData,
  pub(crate) bridge: Arc<dyn TestHostBridge>,
}

/// What a phase does once the test is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
  /// Nothing more.
  Open,
  /// A `beforeEach` or `afterEach` hook.
  Hook(usize),
  Body,
  /// The body, with nothing after it but to close the test, which is done at once where no
  /// fixture is to be torn down.
  LastBody,
}

/// How far a test has come, for who is not there to see a phase of it end.
pub(crate) struct PhaseProgress {
  attempt: Arc<AttemptProgress>,
  is_closed: AtomicBool,
}

impl PhaseProgress {
  pub(crate) fn of(attempt: Arc<AttemptProgress>) -> Self {
    Self {
      attempt,
      is_closed: AtomicBool::new(false),
    }
  }

  /// The realm is done with the test.
  pub(crate) fn is_closed(&self) -> bool {
    self.is_closed.load(Ordering::Relaxed)
  }
}

struct Current<'js> {
  world: Object<'js>,
  info: Object<'js>,
  bridge: Arc<dyn TestHostBridge>,
}

fn current<'js>(ctx: &Ctx<'js>) -> Result<Current<'js>, ScriptError> {
  let current = with_test_registry(ctx, |r| {
    let current = r.current.as_ref()?;
    Some((
      current.world.clone(),
      current.test_info.clone(),
      Arc::clone(&current.bridge),
    ))
  })?;
  let (world, info, bridge) = current.ok_or_else(|| se("no current test"))?;
  Ok(Current {
    world: world.restore(ctx).map_err(se)?,
    info: info.restore(ctx).map_err(se)?,
    bridge,
  })
}

/// Go through a phase of the test of `spec`, which `opening` makes the realm's current one
/// first. It stays that, whatever comes of the phase, until it is closed.
pub(crate) async fn run_phase(
  vm: &ferrijs::VmHandle,
  budget: Budget,
  spec: Arc<TestSpec>,
  opening: Option<Opening>,
  phase: Phase,
  progress: Arc<PhaseProgress>,
) -> Result<(), Thrown> {
  ferrijs::vm_with!(vm => |ctx| {
    budget.begin();
    let is_new = opening.is_some();
    if let Some(Opening { world, bridge }) = opening {
      open_current(&ctx, world, bridge)?;
    }
    let interrupt = with_test_registry(&ctx, |r| r.interrupt.clone())?;
    let ended = interrupt.race(go_through(&ctx, &spec, is_new, phase, &progress)).await;
    if matches!(spec.code, TestCode::Script(_)) {
      clear_script_globals(&ctx);
    }
    // A halted realm closes the test in a job of its own, which lets it run again.
    let is_halted = budget.deadline.force_halted();
    if phase == Phase::LastBody && !is_halted && with_test_registry(&ctx, |r| r.current.as_ref().is_some_and(|c| c.pending.is_empty()))? {
      let closed = close_current(&ctx).await;
      budget.deadline.disarm();
      progress.is_closed.store(true, Ordering::Relaxed);
      return ended.and_then(|()| closed.into_iter().next().map_or(Ok(()), Err));
    }
    ended
  })
  .await?
}

async fn go_through(
  ctx: &Ctx<'_>,
  spec: &TestSpec,
  is_new: bool,
  phase: Phase,
  progress: &PhaseProgress,
) -> Result<(), Thrown> {
  let on = current(ctx)?;
  if is_new {
    begin(ctx, spec, &on, progress).await?;
  }
  match phase {
    Phase::Open => Ok(()),
    Phase::Hook(hook) => {
      let (func, requested) = with_test_registry(ctx, |r| {
        let func = r.hooks.get(hook).map(|hook| hook.func.clone());
        (func, r.hook_requests(hook).cloned().unwrap_or_default())
      })?;
      let func = func.ok_or_else(|| se(format!("hook index {hook} out of range")))?;
      set_up(ctx, spec, &on, &requested, progress).await?;
      call(ctx, func, (on.world, on.info.into_value()), &spec.label).await?;
      Ok(())
    },
    Phase::Body | Phase::LastBody => {
      let test = match &spec.code {
        TestCode::Registered(test) => *test,
        TestCode::Script(script) => return drive_script(ctx, spec, &on, script, progress).await,
      };
      let (body, requested) = with_test_registry(ctx, |r| {
        let body = r.tests.get(test).map(|test| (test.func.clone(), test.each_arg.clone()));
        (body, r.test_requests(test).cloned().unwrap_or_default())
      })?;
      let (func, row) = body.ok_or_else(|| se(format!("test index {test} out of range")))?;
      set_up(ctx, spec, &on, &requested, progress).await?;
      let second = match &row {
        Some(row) => crate::convert::json_to_js(ctx, row).map_err(se)?,
        None => on.info.into_value(),
      };
      call(ctx, func, (on.world, second), &spec.label).await?;
      Ok(())
    },
  }
}

/// Automatic fixtures and suite modifiers.
async fn begin<'js>(
  ctx: &Ctx<'js>,
  spec: &TestSpec,
  on: &Current<'js>,
  progress: &PhaseProgress,
) -> Result<(), Thrown> {
  if let TestCode::Registered(test) = spec.code {
    let registered = with_test_registry(ctx, |r| {
      let registered = r.tests.get(test).map(|test| (test.fixture_set, test.func.clone()));
      if let (Some(current), Some((set, _))) = (r.current.as_mut(), &registered) {
        current.fixture_set = *set;
      }
      registered
    })?;
    let (_, func) = registered.ok_or_else(|| se(format!("test index {test} out of range")))?;
    let func = func.restore(ctx).map_err(se)?;
    on.info.set("fn", func).map_err(se)?;
  }
  set_up(ctx, spec, on, &[], progress).await?;
  for &modifier in &spec.modifiers {
    let requested = with_test_registry(ctx, |r| r.modifier_requests(modifier).cloned().unwrap_or_default())?;
    set_up(ctx, spec, on, &requested, progress).await?;
    apply_suite_modifier(ctx, modifier, on, &spec.label).await?;
  }
  Ok(())
}

/// Set up what a function of the test asks for and nothing before it has.
async fn set_up<'js>(
  ctx: &Ctx<'js>,
  spec: &TestSpec,
  on: &Current<'js>,
  requested: &[String],
  progress: &PhaseProgress,
) -> Result<(), Thrown> {
  let sets_up = || progress.attempt.set_up_fixtures(true);
  let ended = set_up_fixtures(ctx, &on.world, requested, spec.automatic, &spec.label, sets_up).await;
  progress.attempt.set_up_fixtures(false);
  ended
}

async fn call<'js>(
  ctx: &Ctx<'js>,
  func: Persistent<Function<'static>>,
  args: (Object<'js>, Value<'js>),
  label: &str,
) -> Result<Value<'js>, Thrown> {
  let func = func.restore(ctx).map_err(se)?;
  let called: rquickjs::Result<MaybePromise<'js>> = func.call(args);
  let settled = match called {
    Ok(promise) => promise.into_future::<Value<'js>>().await,
    Err(error) => Err(error),
  };
  settled.catch(ctx).map_err(|error| Thrown::caught(ctx, error, label))
}

/// Evaluate one suite modifier with the test's fixtures and apply it.
///
/// Playwright wraps the callback so its result becomes
/// `testInfo._modifier(type, location, [!!result, description])`
/// (`worker/workerMain.ts:545-548`): the truthy return is the condition, and the
/// description came from the registration. A `skip`/`fixme` therefore aborts the test
/// exactly as the runtime form does, through the sentinel the worker recognises.
async fn apply_suite_modifier<'js>(
  ctx: &Ctx<'js>,
  modifier: usize,
  on: &Current<'js>,
  label: &str,
) -> Result<(), Thrown> {
  let registered = with_test_registry(ctx, |r| {
    let modifier = r.modifiers.get(modifier)?;
    Some((
      modifier.kind.clone(),
      modifier.description.clone(),
      modifier.func.clone(),
    ))
  })?;
  let (kind, description, func) = registered.ok_or_else(|| se(format!("modifier index {modifier} out of range")))?;
  let answer = call(ctx, func, (on.world.clone(), on.info.clone().into_value()), label).await?;
  if !truthy(&answer) {
    return Ok(());
  }
  on.bridge.annotate(kind.clone(), description.clone());
  match kind.as_str() {
    "skip" | "fixme" => {
      on.bridge.set_skip(description.clone());
      expect_status(ctx, "skipped").map_err(se)?;
      let description = description.unwrap_or_default();
      return Err(se(format!("{TEST_SKIP_SENTINEL}{description}")).into());
    },
    "fail" => {
      on.bridge.set_expected_failure();
      expect_status(ctx, "failed").map_err(se)?;
    },
    "slow" => {
      on.bridge.set_slow();
      show_timeout(ctx, on.bridge.as_ref()).map_err(se)?;
    },
    other => return Err(se(format!("unknown suite modifier `{other}`")).into()),
  }
  Ok(())
}

/// Tear down the current test's fixtures and let go of it. Answers what failed, and what
/// nothing caught in the meantime.
pub(super) async fn close_current(ctx: &Ctx<'_>) -> Vec<Thrown> {
  fold_pushed_annotations(ctx);
  let mut failures = teardown_test_fixtures(ctx).await;
  let late = with_test_registry(ctx, |r| {
    r.current = None;
    r.interrupt.close()
  });
  failures.extend(late.ok().flatten().map(Thrown::from));
  failures
}

/// End the realm's current test, if it has one.
pub(crate) async fn close_test(vm: &ferrijs::VmHandle, budget: Budget) -> Result<Vec<Thrown>, ScriptError> {
  ferrijs::vm_with!(vm => |ctx| {
    budget.begin();
    let is_open = with_test_registry(&ctx, |r| r.current.is_some())?;
    let failures = if is_open { close_current(&ctx).await } else { Vec::new() };
    budget.deadline.disarm();
    Ok(failures)
  })
  .await?
}

/// Run one `beforeAll` or `afterAll` hook, with fixtures and a `testInfo` of its own.
pub(crate) async fn run_suite_hook(
  vm: &ferrijs::VmHandle,
  budget: Budget,
  hook: usize,
  label: String,
  Opening { world, bridge }: Opening,
) -> Result<(), Thrown> {
  ferrijs::vm_with!(vm => |ctx| {
    budget.begin();
    open_current(&ctx, world, bridge)?;
    let interrupt = with_test_registry(&ctx, |r| {
      // The chain the hook was registered on, so that one declared on an extended object
      // can ask for that chain's fixtures.
      let set = r.hooks.get(hook).map(|hook| hook.fixture_set);
      if let (Some(current), Some(set)) = (r.current.as_mut(), set) {
        current.fixture_set = set;
      }
      r.interrupt.clone()
    })?;
    let spec = TestSpec { code: TestCode::Registered(0), modifiers: Vec::new(), label, automatic: Automatic::Worker };
    let progress = PhaseProgress::of(Arc::default());
    let ended = interrupt.race(go_through(&ctx, &spec, false, Phase::Hook(hook), &progress)).await;
    let closed = close_current(&ctx).await;
    budget.deadline.disarm();
    ended.and_then(|()| closed.into_iter().next().map_or(Ok(()), Err))
  })
  .await?
}

/// Run a plain script as the body of the open test. The fixtures that the host has a script
/// see are globals for as long, and so is the base `test`. Its module is made from the
/// bytecode each time, so that a retry starts from a fresh top level.
async fn drive_script<'js>(
  ctx: &Ctx<'js>,
  spec: &TestSpec,
  on: &Current<'js>,
  script: &ferrijs_bundle::CompiledModule,
  progress: &PhaseProgress,
) -> Result<(), Thrown> {
  let names = with_test_registry(ctx, |r| r.script_globals)?;
  let requested: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
  set_up(ctx, spec, on, &requested, progress).await?;
  let globals = ctx.globals();
  for name in names {
    let value: Value<'_> = on.world.get(*name).map_err(se)?;
    globals.set(*name, value).map_err(se)?;
  }
  globals.set("test", base_test(ctx).map_err(se)?).map_err(se)?;

  if let Some(graph) = &script.graph {
    ferrijs::modules::stage_graph(ctx, graph);
  }
  crate::call_site::register_bundle(ctx, script.mapper());
  let caught = |error| Thrown::caught(ctx, error, &spec.label);
  // SAFETY: `script.bytecode` was produced by `Module::write` by this
  // exact rquickjs/QuickJS build, in this process or restored from the
  // bytecode disk cache whose ABI tag guarantees an ABI-identical
  // toolchain wrote it: the precondition `Module::load` documents. QuickJS
  // creates a new module at every load, so a retry evaluates it afresh.
  #[expect(unsafe_code, reason = "rquickjs declares loading module bytecode unsafe")]
  let declared = unsafe { rquickjs::Module::load(ctx.clone(), &script.bytecode) }
    .catch(ctx)
    .map_err(caught)?;
  let (_, promise) = declared.eval().catch(ctx).map_err(caught)?;
  promise.into_future::<()>().await.catch(ctx).map_err(caught)
}

/// A later test in the same VM must not find this run's page.
fn clear_script_globals(ctx: &Ctx<'_>) {
  let globals = ctx.globals();
  let names = with_test_registry(ctx, |r| r.script_globals).unwrap_or_default();
  for name in names.iter().chain(&["test"]) {
    let _ = globals.remove(*name);
  }
}
