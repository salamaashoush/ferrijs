use ferrijs_test_runner::config::Retries;

use super::collect::CollectedTests;
use super::{
  Arc, Ctx, FixtureScope, Function, FxHashMap, JsLifetime, Object, Persistent, RefCell, ScriptError, TestHostBridge,
  Value,
};

/// Suite execution mode requested via `describe.serial` /
/// `describe.parallel` / `describe.configure({ mode })`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectedSuiteMode {
  Serial,
  Parallel,
  /// In order, but a failure does not end the others.
  Default,
}

/// One registration-time annotation (`test.skip('t', fn)` forms,
/// `TestDetails` tags/annotations, suite-level `describe.skip`/`fixme`/
/// `only`). Lowered to core `TestAnnotation`s by the glue crate.
#[derive(Debug, Clone)]
pub struct CollectedAnnotation {
  /// `skip` | `fixme` | `fail` | `slow` | `only` | `tag` | `info`
  pub kind: String,
  /// Tag name for `tag`, annotation type for `info`, reason otherwise.
  pub value: Option<String>,
  /// `info` annotation description.
  pub description: Option<String>,
}

pub(crate) struct TestReg {
  pub(crate) title: String,
  pub(crate) suite: Option<usize>,
  pub(crate) func: Persistent<Function<'static>>,
  pub(crate) annotations: Vec<CollectedAnnotation>,
  pub(crate) timeout_ms: Option<u64>,
  pub(crate) retries: Option<Retries>,
  /// Destructured fixture names from the body's parameter list. `None`
  /// when the body takes no destructuring pattern (conservative default
  /// applies in the glue).
  pub(crate) requested: Option<Vec<String>>,
  pub(crate) fixture_set: usize,
  /// The `test.each` row for this expansion, passed as the body's
  /// second argument at invocation.
  pub(crate) each_arg: Option<serde_json::Value>,
  /// Bundled-output location of the registration call (remapped to the
  /// original source by the glue via the bundle's source map).
  pub(crate) file: String,
  pub(crate) line: u32,
  pub(crate) col: u32,
  pub(crate) called_at: Option<(String, u32, u32)>,
}

pub(crate) struct SuiteReg {
  pub(crate) name: String,
  pub(crate) parent: Option<usize>,
  pub(crate) mode: Option<CollectedSuiteMode>,
  pub(crate) annotations: Vec<CollectedAnnotation>,
  pub(crate) use_options: Option<serde_json::Value>,
  pub(crate) retries: Option<Retries>,
  pub(crate) timeout_ms: Option<u64>,
  pub(crate) file: String,
  pub(crate) line: u32,
  pub(crate) col: u32,
}

pub(crate) struct TestHookReg {
  /// `beforeAll` | `afterAll` | `beforeEach` | `afterEach`
  pub(crate) kind: String,
  pub(crate) suite: Option<usize>,
  /// The `test.extend` chain of the object the hook was registered on.
  /// A `beforeAll` runs with no test, so it is the only thing that can
  /// tell it which chain's fixtures it may ask for.
  pub(crate) fixture_set: usize,
  pub(crate) func: Persistent<Function<'static>>,
  pub(crate) requested: Option<Vec<String>>,
  pub(crate) file: String,
  pub(crate) line: u32,
  pub(crate) col: u32,
}

/// What `{ box }` asks for on a fixture.
///
/// Distinct from `test.step`'s `box`, which re-attributes an error to
/// the step's own call site. A fixture's decides whether the fixture
/// appears as a step at all, and under what grouping
/// (`playwright/src/worker/fixtureRunner.ts:47-53`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FixtureBox {
  /// `box: 'self'` — the fixture opens no step of its own.
  SelfOnly,
  /// `box: true` — the step exists but is grouped away from the test's
  /// own steps.
  Group,
}

pub(crate) struct FixtureReg {
  pub(crate) name: String,
  pub(crate) scope: FixtureScope,
  pub(crate) auto: bool,
  pub(crate) option: bool,
  /// `{ timeout }` — the setup's own budget, separate from the test's.
  pub(crate) timeout_ms: Option<u64>,
  /// `{ title }` — what the step is called instead of the fixture name.
  pub(crate) title: Option<String>,
  /// `{ box }`. Deliberately NOT inherited when a registration shadows
  /// another (`common/fixtures.ts:152`): an override is visible by
  /// default even when what it overrides was boxed.
  pub(crate) boxed: Option<FixtureBox>,
  pub(crate) factory: Option<Persistent<Function<'static>>>,
  pub(crate) static_value: Option<Persistent<Value<'static>>>,
  /// Made in Rust, in place of either.
  pub(crate) host: Option<crate::host::HostFixture>,
  /// Destructured dependency names from the factory's first parameter.
  pub(crate) deps: Vec<String>,
}

/// A file-scope `test.use(bag)` — applies to every test in the calling
/// FILE, which is only known after source-map remap, so the raw bundled
/// location travels with the bag.
pub(crate) struct FileUseReg {
  pub(crate) options: serde_json::Value,
  pub(crate) file: String,
  pub(crate) line: u32,
  pub(crate) col: u32,
}

/// A file-scope `describe.configure({...})`.
pub(crate) struct FileConfigureReg {
  pub(crate) mode: Option<CollectedSuiteMode>,
  pub(crate) retries: Option<Retries>,
  pub(crate) timeout_ms: Option<u64>,
  pub(crate) file: String,
  pub(crate) line: u32,
  pub(crate) col: u32,
}

/// A test-scoped custom fixture whose factory is suspended inside
/// `await use(value)` — resumed (LIFO) after the body settles.
pub(crate) struct PendingFixture {
  pub(crate) name: String,
  /// Resolver of the gate promise `use()` returned; calling it resumes
  /// the factory for teardown.
  pub(crate) gate_resolve: Option<Persistent<Function<'static>>>,
  /// Signals the factory future settled (teardown done / setup threw).
  pub(crate) done_rx: Option<tokio::sync::oneshot::Receiver<Result<(), super::thrown::Thrown>>>,
}

/// A worker-scoped custom fixture: value cached for every test in this
/// VM, factory suspended until end-of-run teardown. Keyed by
/// registration index, not name — an override and the super it shadows
/// share a name but are two distinct fixtures with two distinct values.
pub(crate) struct WorkerFixture {
  pub(crate) value: Persistent<Value<'static>>,
  pub(crate) gate_resolve: Option<Persistent<Function<'static>>>,
  pub(crate) done_rx: Option<tokio::sync::oneshot::Receiver<Result<(), super::thrown::Thrown>>>,
}

/// The test currently executing in this VM (one at a time per worker).
pub(crate) struct CurrentTest {
  pub(crate) world: Persistent<Object<'static>>,
  pub(crate) test_info: Persistent<Object<'static>>,
  pub(crate) bridge: Arc<dyn TestHostBridge>,
  pub(crate) pending: Vec<PendingFixture>,
  pub(crate) annotations: AnnotationsMirror,
  /// The `test.extend` chain its fixtures are of.
  pub(crate) fixture_set: usize,
  pub(crate) use_options: Arc<serde_json::Value>,
  pub(crate) pool: Option<ferrijs_test_runner::FixturePool>,
  /// The registrations it has set up already.
  pub(crate) resolved: Vec<usize>,
}

/// `testInfo.annotations` as Playwright has it: one array the test may
/// push to. It mirrors what the host recorded (declared annotations,
/// `annotate()`, `test.skip()` and the like); entries a body pushed itself
/// are handed to the host when the test ends ([`fold_pushed_annotations`]).
#[derive(Clone)]
pub(crate) struct AnnotationsMirror {
  array: Persistent<rquickjs::Array<'static>>,
  /// The entries copied from the host, by identity, so a fold leaves them
  /// out however the body reordered the array.
  mirrored: Persistent<rquickjs::Array<'static>>,
}

impl AnnotationsMirror {
  pub(super) fn new(ctx: &Ctx<'_>) -> rquickjs::Result<Self> {
    Ok(Self {
      array: Persistent::save(ctx, rquickjs::Array::new(ctx.clone())?),
      mirrored: Persistent::save(ctx, rquickjs::Array::new(ctx.clone())?),
    })
  }

  /// The array, with whatever the host recorded since the last look
  /// appended.
  pub(super) fn sync<'js>(
    &self,
    ctx: &Ctx<'js>,
    bridge: &dyn TestHostBridge,
  ) -> rquickjs::Result<rquickjs::Array<'js>> {
    let array = self.array.clone().restore(ctx)?;
    let mirrored = self.mirrored.clone().restore(ctx)?;
    for (kind, description) in bridge.annotations().into_iter().skip(mirrored.len()) {
      let entry = Object::new(ctx.clone())?;
      entry.set("type", kind)?;
      if let Some(description) = description {
        entry.set("description", description)?;
      }
      array.set(array.len(), entry.clone())?;
      mirrored.set(mirrored.len(), entry)?;
    }
    Ok(array)
  }
}

/// Hand the host every annotation the running test pushed onto
/// `testInfo.annotations` itself.
pub(super) fn fold_pushed_annotations(ctx: &Ctx<'_>) {
  let Ok(Some((mirror, bridge))) = with_test_registry(ctx, |r| {
    r.current
      .as_ref()
      .map(|c| (c.annotations.clone(), Arc::clone(&c.bridge)))
  }) else {
    return;
  };
  let (Ok(array), Ok(mirrored)) = (mirror.sync(ctx, bridge.as_ref()), mirror.mirrored.clone().restore(ctx)) else {
    return;
  };
  let mirrored: Vec<Object<'_>> = mirrored.iter::<Object<'_>>().flatten().collect();
  for entry in array.iter::<Object<'_>>().flatten() {
    if mirrored.contains(&entry) {
      continue;
    }
    let Ok(type_name) = entry.get::<_, String>("type") else {
      continue;
    };
    bridge.annotate(type_name, entry.get::<_, Option<String>>("description").ok().flatten());
  }
}

/// A `test.skip(callback[, description])` registered at file or
/// describe scope — Playwright's `suite._modifiers`
/// (`common/testType.ts:232`). The callback is evaluated with the
/// test's fixtures and its truthy return applies the modifier.
pub(crate) struct ModifierReg {
  /// `skip` | `fixme` | `fail` | `slow`
  pub(crate) kind: String,
  /// The suite it was declared in; `None` = file scope.
  pub(crate) suite: Option<usize>,
  pub(crate) func: Persistent<Function<'static>>,
  pub(crate) description: Option<String>,
  /// Fixture names destructured from the callback's parameter.
  pub(crate) requested: Option<Vec<String>>,
  pub(crate) file: String,
  pub(crate) line: u32,
  pub(crate) col: u32,
}

/// A file-scope static annotation and where it was written.
pub(crate) struct FileAnnotationReg {
  pub(crate) annotation: CollectedAnnotation,
  pub(crate) file: String,
  pub(crate) line: u32,
  pub(crate) col: u32,
}

/// Names, and the registrations to set up for them.
pub(crate) type SetupOrder = (Vec<String>, Arc<[usize]>);

#[derive(Default)]
pub(crate) struct TestRegistry {
  pub(crate) tests: Vec<TestReg>,
  pub(crate) suites: Vec<SuiteReg>,
  pub(crate) hooks: Vec<TestHookReg>,
  pub(crate) fixtures: Vec<FixtureReg>,
  /// Fixture visibility sets built by `test.extend` chains. Set 0 is
  /// the base `test` (no custom fixtures); each extend appends a new
  /// set = parent set + the new registrations (later same-name entries
  /// shadow earlier ones).
  pub(crate) fixture_sets: Vec<Vec<usize>>,
  pub(crate) modifiers: Vec<ModifierReg>,
  /// `test.skip(true, 'reason')` at FILE scope — Playwright's
  /// `suite._staticAnnotations` on the file suite, which applies to
  /// every test in the file regardless of declaration order. The
  /// describe-scope form lands on [`SuiteReg::annotations`] instead.
  /// Carries its call site because one bundle holds many files, so the
  /// glue has to remap it the way it remaps a root hook.
  pub(crate) file_annotations: Vec<FileAnnotationReg>,
  pub(crate) file_use: Vec<FileUseReg>,
  pub(crate) file_configure: Vec<FileConfigureReg>,
  pub(crate) has_only: bool,
  /// Set once every extension has been installed. `defineFixtures`
  /// appends to the base set in place, and a `test.extend` chain COPIES
  /// the base set at the moment it is built — so a contribution made
  /// after a suite has started deriving chains would reach some of them
  /// and not others. Sealing turns that into a refusal.
  pub(crate) base_sealed: bool,
  /// Suite nesting during registration (indices into `suites`).
  pub(crate) describe_stack: Vec<usize>,
  pub(crate) current: Option<CurrentTest>,
  /// What ends that test early.
  pub(crate) interrupt: super::interrupt::Interrupt,
  /// The orders of [`super::fixtures::set_up_fixtures`].
  pub(crate) setup_orders: FxHashMap<(usize, super::fixtures::Automatic), Vec<SetupOrder>>,
  /// What the plan this realm runs was made of. Where a test was declared and what it asks
  /// for is known from it, at the same index, so a worker does not look again.
  pub(crate) planned: Option<Arc<CollectedTests>>,
  pub(crate) worker_fixtures: FxHashMap<usize, WorkerFixture>,
  /// What every `testInfo` is given.
  pub(crate) documents: Option<super::test_info::Documents>,
  /// The fixtures that a plain script has as globals.
  pub(crate) script_globals: &'static [&'static str],
  /// Nothing collects what is declared here, so nothing may be.
  pub(crate) runs_no_tests: bool,
}

impl TestRegistry {
  pub(super) fn new() -> Self {
    Self {
      fixture_sets: vec![Vec::new()],
      ..Self::default()
    }
  }

  /// The fixtures a test asks for by name.
  pub(crate) fn test_requests(&self, test: usize) -> Option<&Vec<String>> {
    match &self.planned {
      Some(planned) => planned.tests.get(test)?.requested.as_ref(),
      None => self.tests.get(test)?.requested.as_ref(),
    }
  }

  pub(crate) fn hook_requests(&self, hook: usize) -> Option<&Vec<String>> {
    match &self.planned {
      Some(planned) => planned.hooks.get(hook)?.requested.as_ref(),
      None => self.hooks.get(hook)?.requested.as_ref(),
    }
  }

  pub(crate) fn modifier_requests(&self, modifier: usize) -> Option<&Vec<String>> {
    match &self.planned {
      Some(planned) => planned.modifiers.get(modifier)?.requested.as_ref(),
      None => self.modifiers.get(modifier)?.requested.as_ref(),
    }
  }
}

/// Whether what is registered now is what a plan was made of already.
fn is_planned(ctx: &Ctx<'_>) -> bool {
  with_test_registry(ctx, |r| r.planned.is_some()).unwrap_or(false)
}

/// The fixtures that what is being registered asks for, unless the plan has them.
pub(super) fn requests<'js>(ctx: &Ctx<'js>, func: &Function<'js>) -> Option<Vec<String>> {
  if is_planned(ctx) {
    return None;
  }
  destructured_keys(ctx, func)
}

/// Context userdata holding the test registry. Single-threaded VM ⇒
/// `RefCell`, never `Arc`/`Mutex`.
#[derive(JsLifetime)]
pub(super) struct TestRegistryUserData(pub(super) RefCell<TestRegistry>);

pub(crate) fn with_test_registry<R>(ctx: &Ctx<'_>, f: impl FnOnce(&mut TestRegistry) -> R) -> Result<R, ScriptError> {
  let ud = ctx
    .userdata::<TestRegistryUserData>()
    .ok_or_else(|| ScriptError::internal("test registry not installed".to_string()))?;
  let mut reg = ud.0.borrow_mut();
  Ok(f(&mut reg))
}

// ── Location capture ─────────────────────────────────────────────────

type Position = (String, u32, u32);

/// Bundled-output `(file, line, col)` of the innermost JS frame in a fresh
/// stack trace — the user's registration call site. The glue remaps the
/// position to the original `.ts`/`.js` via the bundle's source map (or staged
/// `ModuleGraph` module).
pub(super) fn capture_location(ctx: &Ctx<'_>) -> (String, u32, u32) {
  if is_planned(ctx) {
    return (String::new(), 0, 0);
  }
  super::call_site::capture_frame(ctx).unwrap_or_else(|| (String::new(), 0, 0))
}

/// The position of the calling code, and where in the module that is being loaded it was
/// called from, if that is another.
pub(super) fn capture_call(ctx: &Ctx<'_>) -> (Position, Option<Position>) {
  if is_planned(ctx) {
    return (Position::default(), None);
  }
  let mut frames = super::call_site::capture_frames(ctx);
  // A module runs on a stack of its own, but a script on that of who requires it.
  let script = frames
    .iter()
    .position(|(file, ..)| ferrijs::modules::is_script_running(ctx, file));
  frames.truncate(script.map_or(frames.len(), |script| script + 1));
  let module = frames.last().map_or_default(|(file, ..)| file.clone());
  let mut frames = frames.into_iter();
  let position = frames.next().unwrap_or_default();
  let called_at = (position.0 != module).then(|| frames.find(|(file, ..)| *file == module));
  (position, called_at.flatten())
}

/// The position in the module whose loading the calling code is part of: where that module
/// declares something itself, or calls a function of another that does.
pub(super) fn capture_module(ctx: &Ctx<'_>) -> Position {
  let (position, called_at) = capture_call(ctx);
  called_at.unwrap_or(position)
}

// ── Fixture inference ────────────────────────────────────────────────

/// Destructured keys of a function's first parameter, from its source
/// (`Function.prototype.toString`). `None` when the first parameter is
/// not an object pattern (or a rest element makes the set unknowable).
pub(crate) fn destructured_keys<'js>(ctx: &Ctx<'js>, func: &Function<'js>) -> Option<Vec<String>> {
  let src = function_source(ctx, func)?;
  parse_destructured_keys(&src)
}

fn function_source<'js>(_ctx: &Ctx<'js>, func: &Function<'js>) -> Option<String> {
  let to_string: Function<'_> = func.as_object()?.get("toString").ok()?;
  to_string
    .call::<_, String>((rquickjs::function::This(func.clone()),))
    .ok()
}

pub(super) fn parse_destructured_keys(src: &str) -> Option<Vec<String>> {
  use std::sync::OnceLock;

  use regex::Regex;
  static EMPTY_RE: OnceLock<Option<Regex>> = OnceLock::new();
  static RE: OnceLock<Option<Regex>> = OnceLock::new();
  if let Some(re) = EMPTY_RE
    .get_or_init(|| Regex::new(r"(?s)^\s*(?:async\s+)?(?:function\b[^(]*)?\(\s*\)").ok())
    .as_ref()
    && re.is_match(src)
  {
    // `() => {}` — provably parameterless, so provably fixtureless.
    return Some(Vec::new());
  }
  let re = RE
    .get_or_init(|| Regex::new(r"(?s)^\s*(?:async\s+)?(?:function\b[^(]*)?\(\s*\{([^}]*)\}").ok())
    .as_ref()?;
  let caps = re.captures(src)?;
  let mut out = Vec::new();
  for raw in caps[1].split(',') {
    let part = raw.trim();
    if part.is_empty() {
      continue;
    }
    if part.starts_with("...") {
      return None;
    }
    let key = part
      .split(':')
      .next()
      .unwrap_or(part)
      .split('=')
      .next()
      .unwrap_or(part)
      .trim();
    if !key.is_empty() {
      out.push(key.to_string());
    }
  }
  Some(out)
}
