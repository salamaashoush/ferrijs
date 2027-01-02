//! Translate a [`CollectedTests`] snapshot into a core [`TestPlan`]: remap registration
//! locations to source files, lower each file and `describe` to a suite with its hooks, and
//! have every body and hook run in the realm of its worker.

use std::borrow::Cow;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ferrijs_bundle::CompiledModule as CompiledBundle;
use rustc_hash::FxHashMap;

use crate::test_api::{
  Automatic, BASE_FIXTURE_SET, Budget, CollectedAnnotation, CollectedTest, CollectedTests, Opening, Phase,
  PhaseProgress, TestCode, TestSpec, Thrown, close_test, run_phase, run_suite_hook,
};
use ferrijs_test_runner::config::{Retries, TestConfig};
use ferrijs_test_runner::model::{
  ExpectedStatus, HookDef, HookFn, HookKind, Origin, Prepare, SuiteDef, SuiteHookFn, SuiteMode, TestAnnotation,
  TestCase, TestFailure, TestFn, TestId, TestInfo, TestModifiers, TestPlan, TestPlanBuilder,
};

use crate::frontend::{ScriptSource, TsTestSource};
use crate::imports::ImportGraph;
use ferrijs_test_runner::host::{InfoBridge, TestWorldData, static_annotation_pairs};

/// The files that positions in a bundle are of, by the paths reports name them with.
struct Sources<'a> {
  bundle: &'a CompiledBundle,
  cwd: &'a Path,
  /// What a path is shown relative to.
  process_dir: Option<PathBuf>,
  /// Each file is looked for on the disk once, whatever is declared in it.
  known: RefCell<FxHashMap<String, String>>,
}

impl<'a> Sources<'a> {
  fn new(bundle: &'a CompiledBundle, cwd: &'a Path) -> Self {
    Self {
      bundle,
      cwd,
      process_dir: std::env::current_dir().ok(),
      known: RefCell::default(),
    }
  }

  fn place(&self, file: &str, line: u32, col: u32) -> Option<(String, u32, u32)> {
    let (source, line, col) = crate::bundle::remap_frame(self.bundle, file, line, col)?;
    if let Some(shown) = self.known.borrow().get(&source) {
      return Some((shown.clone(), line, col));
    }
    let shown = self.shown(&resolve_source(self.cwd, &source));
    self.known.borrow_mut().insert(source, shown.clone());
    Some((shown, line, col))
  }

  fn shown(&self, path: &Path) -> String {
    let path = self.cwd.join(path);
    let from = self.process_dir.as_deref().unwrap_or(self.cwd);
    path.strip_prefix(from).unwrap_or(&path).display().to_string()
  }

  fn file(&self, file: &str, line: u32, col: u32) -> Option<String> {
    self.place(file, line, col).map(|(file, ..)| file)
  }
}

/// Where something that applies to tests was declared. At the top of a test file it is for the
/// tests of that file alone, though one bundle holds many, and at the top of another module for
/// those of each test file that imports it.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Declared {
  In(String),
  Suite(usize),
}

/// The test files that what is declared while a module is loaded is for.
struct Importers<'a> {
  sources: &'a Sources<'a>,
  graph: ImportGraph<'a>,
  /// The test files as [`Sources`] names them, and the place of each among them.
  shown: FxHashMap<String, (usize, String)>,
  known: RefCell<FxHashMap<String, Rc<[String]>>>,
}

impl<'a> Importers<'a> {
  fn of(source: &'a TsTestSource, sources: &'a Sources<'a>) -> Self {
    let graph = ImportGraph::of(&source.files, &source.bundle);
    let mut shown: FxHashMap<String, (usize, String)> = FxHashMap::default();
    for test in &source.collected.tests {
      let (file, line, col) = declared_at(test);
      let name = graph.name(file);
      if !shown.contains_key(name)
        && let Some(file) = sources.file(file, line, col)
      {
        shown.insert(name.to_owned(), (0, file));
      }
    }
    let shown = graph.entries.iter().enumerate().map(|(place, entry)| {
      // Of one that declares no test itself, no position tells the name.
      let file = shown.remove(entry).map(|(_, file)| file);
      let file = file.unwrap_or_else(|| sources.shown(Path::new(entry)));
      (entry.clone(), (place, file))
    });
    Self {
      sources,
      shown: shown.collect(),
      graph,
      known: RefCell::default(),
    }
  }

  /// In the order of the test files. The module itself, if none of them is known to lead to it.
  fn files(&self, file: &str, line: u32, col: u32) -> Rc<[String]> {
    let module = self.graph.name(file);
    if let Some(known) = self.known.borrow().get(module) {
      return Rc::clone(known);
    }
    let mut files: Vec<&(usize, String)> = if let Some(entry) = self.shown.get(module) {
      vec![entry]
    } else {
      let reaching = self.graph.reaching([module]);
      reaching.into_iter().filter_map(|id| self.shown.get(id)).collect()
    };
    files.sort();
    let mut files: Vec<String> = files.into_iter().map(|(_, file)| file.clone()).collect();
    if files.is_empty() {
      files.extend(self.sources.file(file, line, col));
    }
    let files: Rc<[String]> = files.into();
    self.known.borrow_mut().insert(module.to_owned(), Rc::clone(&files));
    files
  }

  /// Every test, once for each file that it is for, by the order of the files.
  fn tests(&self, collected: &CollectedTests) -> Vec<(usize, String)> {
    let places: FxHashMap<&str, usize> = self
      .shown
      .values()
      .map(|(place, file)| (file.as_str(), *place))
      .collect();
    let mut tests: Vec<(usize, String)> = Vec::with_capacity(collected.tests.len());
    for (index, test) in collected.tests.iter().enumerate() {
      let (file, line, col) = declared_at(test);
      tests.extend(self.files(file, line, col).iter().map(|file| (index, file.clone())));
    }
    tests.sort_by_key(|(_, file)| places.get(file.as_str()).copied().unwrap_or(usize::MAX));
    tests
  }
}

/// The position of a test in the module that was being loaded.
fn declared_at(test: &CollectedTest) -> (&str, u32, u32) {
  match &test.called_at {
    Some((file, line, col)) => (file, *line, *col),
    None => (&test.file, test.line, test.col),
  }
}

/// What applies to the tests of a bundle, by where it was declared, so that a test finds
/// its own without a look at everybody else's.
struct Scopes {
  hooks: FxHashMap<Declared, Vec<usize>>,
  modifiers: FxHashMap<Declared, Vec<usize>>,
  files: FxHashMap<String, FileScope>,
  /// Of a file that sets nothing.
  plain: FileScope,
}

impl Scopes {
  fn of(collected: &CollectedTests, importers: &Importers<'_>) -> Self {
    let declared = |suite: Option<usize>, at: (&str, u32, u32)| match suite {
      Some(suite) => vec![Declared::Suite(suite)],
      None => importers
        .files(at.0, at.1, at.2)
        .iter()
        .cloned()
        .map(Declared::In)
        .collect(),
    };
    let mut scopes = Self {
      hooks: FxHashMap::default(),
      modifiers: FxHashMap::default(),
      files: file_scopes(collected, importers),
      plain: FileScope::default(),
    };
    for (index, hook) in collected.hooks.iter().enumerate() {
      for declared in declared(hook.suite, (&hook.file, hook.line, hook.col)) {
        scopes.hooks.entry(declared).or_default().push(index);
      }
    }
    for (index, modifier) in collected.modifiers.iter().enumerate() {
      for declared in declared(modifier.suite, (&modifier.file, modifier.line, modifier.col)) {
        scopes.modifiers.entry(declared).or_default().push(index);
      }
    }
    scopes
  }

  fn file(&self, file: &str) -> &FileScope {
    self.files.get(file).unwrap_or(&self.plain)
  }
}

/// The scopes around a test, the file's first.
fn scopes_around(collected: &CollectedTests, file: &str, suite: Option<usize>) -> Vec<Declared> {
  let mut scopes: Vec<_> = std::iter::successors(suite, |suite| collected.suites[*suite].parent)
    .map(Declared::Suite)
    .collect();
  scopes.push(Declared::In(file.to_owned()));
  scopes.reverse();
  scopes
}

pub(crate) use ferrijs::source_map::resolve_source;

fn merge_bag(base: &mut Option<serde_json::Value>, incoming: &serde_json::Value) {
  match base {
    Some(serde_json::Value::Object(b)) => {
      if let serde_json::Value::Object(inc) = incoming {
        for (k, v) in inc {
          b.insert(k.clone(), v.clone());
        }
      }
    },
    _ => *base = Some(incoming.clone()),
  }
}

fn lower_annotation(a: &CollectedAnnotation) -> Option<TestAnnotation> {
  match a.kind.as_str() {
    "skip" => Some(TestAnnotation::Skip {
      reason: a.value.clone(),
      condition: None,
    }),
    "fixme" => Some(TestAnnotation::Fixme {
      reason: a.value.clone(),
      condition: None,
    }),
    "slow" => Some(TestAnnotation::Slow {
      reason: a.value.clone(),
      condition: None,
    }),
    "only" => Some(TestAnnotation::Only),
    "tag" => a.value.clone().map(TestAnnotation::Tag),
    "lock" => a.value.clone().map(TestAnnotation::Lock),
    "info" => Some(TestAnnotation::Info {
      type_name: a.value.clone().unwrap_or_default(),
      description: a.description.clone().unwrap_or_default(),
    }),
    // Registration-time `fail` flips ExpectedStatus instead.
    _ => None,
  }
}

/// File-scope `test.use` bags + `describe.configure` for one file.
#[derive(Default)]
struct FileScope {
  use_options: Option<serde_json::Value>,
  mode: Option<SuiteMode>,
  retries: Option<Retries>,
  timeout_ms: Option<u64>,
  /// `test.skip(true, 'reason')` written at file scope. Applies to
  /// every test in the file, whatever the declaration order — the same
  /// rule Playwright's file-suite `_staticAnnotations` has.
  annotations: Vec<CollectedAnnotation>,
}

fn file_scopes(collected: &CollectedTests, importers: &Importers<'_>) -> FxHashMap<String, FileScope> {
  let mut scopes: FxHashMap<String, FileScope> = FxHashMap::default();
  for a in &collected.file_annotations {
    for file in importers.files(&a.file, a.line, a.col).iter() {
      scopes
        .entry(file.clone())
        .or_default()
        .annotations
        .push(a.annotation.clone());
    }
  }
  for u in &collected.file_use {
    for file in importers.files(&u.file, u.line, u.col).iter() {
      merge_bag(&mut scopes.entry(file.clone()).or_default().use_options, &u.options);
    }
  }
  for c in &collected.file_configure {
    for file in importers.files(&c.file, c.line, c.col).iter() {
      let scope = scopes.entry(file.clone()).or_default();
      if let Some(mode) = &c.mode {
        scope.mode = Some(lower_mode(mode));
      }
      scope.retries = c.retries.clone().or_else(|| scope.retries.take());
      scope.timeout_ms = c.timeout_ms.or(scope.timeout_ms);
    }
  }
  scopes
}

/// Every custom fixture and built-in name that `requested` may name, checked here once
/// rather than before each attempt, with Playwright's messages
/// (`common/fixtures.ts:250-256`). A test that asks for a name nobody has fails with it
/// when its turn comes, and the others run.
struct Names<'a> {
  collected: &'a CollectedTests,
  chains: FxHashMap<usize, Vec<ferrijs_test_runner::fixture_graph::FixtureSlot>>,
}

impl Names<'_> {
  fn check(&mut self, fixture_set: usize, function: &str, requested: Option<&Vec<String>>) -> Result<(), String> {
    use ferrijs_test_runner::fixture_graph::{BUILTIN_FIXTURES, validate_requested};
    let is_builtin = |name: &str| name == "testInfo" || BUILTIN_FIXTURES.contains(&name);
    let Some(requested) = requested else { return Ok(()) };
    if requested.iter().all(|name| is_builtin(name)) {
      return Ok(());
    }
    let collected = self.collected;
    let slots = self
      .chains
      .entry(fixture_set)
      .or_insert_with(|| collected.fixture_slots(fixture_set));
    validate_requested(slots, requested, &is_builtin, function)
  }
}

/// What all tests of a plan run with.
struct Realm {
  sessions: Arc<crate::SessionPool>,
  bundle: Arc<CompiledBundle>,
  source_map: Arc<crate::bundle::BundleSourceMap>,
  cwd: Arc<Path>,
}

impl Realm {
  fn of(bundle: &Arc<CompiledBundle>, sessions: &Arc<crate::SessionPool>, cwd: &Arc<Path>) -> Self {
    Self {
      sessions: Arc::clone(sessions),
      bundle: Arc::clone(bundle),
      source_map: Arc::new(crate::bundle::BundleSourceMap::new(Arc::clone(bundle), Arc::clone(cwd))),
      cwd: Arc::clone(cwd),
    }
  }

  fn budget(session: &crate::JsTestSession, info: &TestInfo, cleans_up: bool) -> Budget {
    Budget {
      deadline: session.deadline(),
      limit: info.progress.remaining(),
      cleans_up,
    }
  }

  fn bridge(
    &self,
    session: &crate::JsTestSession,
    info: &Arc<TestInfo>,
    modifiers: Arc<TestModifiers>,
    annotations: Vec<(String, Option<String>)>,
  ) -> Arc<InfoBridge> {
    Arc::new(InfoBridge::new(
      Arc::clone(info),
      modifiers,
      Arc::new(crate::frontend::RealmDeadline(session.deadline())),
      Arc::clone(&self.source_map) as _,
      Arc::clone(&self.cwd),
      info.timeout,
      annotations,
    ))
  }

  /// What was thrown, as the runner's failure. The errors of an `AggregateError` follow it
  /// in the test's list.
  fn failure(&self, info: &TestInfo, thrown: &Thrown) -> TestFailure {
    let failure = self.lower(&thrown.error, thrown.aria_snapshot.clone());
    if !thrown.others.is_empty() {
      info.add_error(failure.clone());
      for other in &thrown.others {
        info.add_error(self.lower(other, None));
      }
    }
    failure
  }

  /// With a stack, the stack names the source position, so the message stays the error's
  /// own text; without one, the message carries the location the bundle can map.
  fn lower(&self, e: &ferrijs::ScriptError, error_context: Option<String>) -> TestFailure {
    let stack = e.stack.as_deref().filter(|stack| !stack.trim().is_empty());
    let stack = stack.map(|stack| self.source_map.resolve_stack(stack));
    TestFailure {
      name: e.name.clone(),
      message: if stack.is_some() {
        e.message.clone()
      } else {
        crate::bundle::format_error(&self.bundle, e)
      },
      stack,
      diff: None,
      snippet: None,
      screenshot: None,
      error_context,
    }
  }
}

/// One attempt at a test, until the realm is done with it.
struct OpenTest {
  realm: Arc<Realm>,
  session: Arc<crate::JsTestSession>,
  bridge: Arc<InfoBridge>,
  info: Arc<TestInfo>,
  spec: Arc<TestSpec>,
  progress: Arc<PhaseProgress>,
  /// What makes it the realm's current test, for the first of its phases to do.
  opening: std::sync::Mutex<Option<Opening>>,
}

/// What an open test is kept under in its fixture pool.
const OPEN_TEST: &str = "__js_test";

impl OpenTest {
  /// The test that `pool` is of.
  async fn of(pool: &ferrijs_test_runner::FixturePool, p: &TestParams) -> Result<Arc<Self>, TestFailure> {
    if let Some(refused) = &p.refused {
      return Err(TestFailure::msg(refused.clone()));
    }
    if let Some(open) = pool.try_get_cached::<Self>(OPEN_TEST) {
      return Ok(open);
    }
    let missing = |name: &str| TestFailure::msg(format!("the runner set up no `{name}`"));
    let info = pool
      .try_get_cached::<TestInfo>("test_info")
      .ok_or_else(|| missing("test_info"))?;
    let modifiers = pool
      .try_get_cached::<TestModifiers>("__test_modifiers")
      .ok_or_else(|| missing("__test_modifiers"))?;
    let session = p.realm.session(&info, pool).await?;
    let bridge = p.realm.bridge(&session, &info, modifiers, p.static_annotations.clone());
    let world = world_of(pool, &info, &session, p.spec_use.as_ref(), &p.tags, p.expected_status);
    let open = Arc::new(Self {
      realm: Arc::clone(&p.realm),
      session,
      bridge: Arc::clone(&bridge),
      spec: Arc::clone(&p.spec),
      progress: Arc::new(PhaseProgress::of(Arc::clone(&info.progress))),
      info,
      opening: std::sync::Mutex::new(Some(Opening { world, bridge })),
    });
    pool.inject(OPEN_TEST, Arc::clone(&open));
    let closing = Arc::clone(&open);
    pool.register_teardown(
      OPEN_TEST,
      Arc::clone(&open) as _,
      Arc::new(move |_| {
        let closing = Arc::clone(&closing);
        Box::pin(async move { closing.close().await })
      }),
    );
    // What it prints is its output, from here until it is closed.
    open.session.capture_console(Arc::clone(&open.info));
    Ok(open)
  }

  fn take_opening(&self) -> Option<Opening> {
    self
      .opening
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .take()
  }

  async fn run(&self, phase: Phase) -> Result<(), TestFailure> {
    let ended = run_phase(
      &self.session.vm_handle(),
      Realm::budget(&self.session, &self.info, matches!(phase, Phase::Hook(_))),
      Arc::clone(&self.spec),
      self.take_opening(),
      phase,
      Arc::clone(&self.progress),
    )
    .await;
    if self.progress.is_closed() {
      self.let_go().await;
    }
    if self.session.deadline().force_halted() {
      self.info.progress.retire_worker();
      // The runner's own clock runs out now, and it is the one to say so.
      if self.info.progress.remaining().is_some_and(|left| left < CLOCKS_APART) {
        std::future::pending::<()>().await;
      }
    }
    ended.map_err(|thrown| self.realm.failure(&self.info, &thrown))
  }

  async fn let_go(&self) {
    self.session.release_console();
    self.bridge.flush().await;
  }

  async fn close(&self) -> Result<(), TestFailure> {
    if self.progress.is_closed() {
      return Ok(());
    }
    if self.take_opening().is_some() {
      self.let_go().await;
      return Ok(());
    }
    let budget = Realm::budget(&self.session, &self.info, true);
    let closed = close_test(&self.session.vm_handle(), budget).await;
    self.let_go().await;
    if self.session.deadline().force_halted() {
      self.info.progress.retire_worker();
    }
    let failures = closed.map_err(|error| self.realm.lower(&error, None))?;
    let mut failures = failures.iter().map(|thrown| self.realm.failure(&self.info, thrown));
    let Some(first) = failures.next() else { return Ok(()) };
    failures.for_each(|other| self.info.add_error(other));
    Err(first)
  }
}

/// How far the clock that halts the realm and the runner's may be apart.
const CLOCKS_APART: Duration = Duration::from_millis(50);

impl Realm {
  async fn session(
    &self,
    info: &TestInfo,
    pool: &ferrijs_test_runner::FixturePool,
  ) -> Result<Arc<crate::JsTestSession>, TestFailure> {
    let session = self.sessions.get(info.worker_index, pool).await;
    session.map_err(|e| TestFailure::msg(format!("test session load failed: {e}")))
  }
}

/// What a function of a test is given: its options and `testInfo`, with the runner's
/// fixture pool for a host's bindings that expose Rust fixtures.
fn world_of(
  pool: &ferrijs_test_runner::FixturePool,
  info: &TestInfo,
  session: &crate::JsTestSession,
  spec_use: Option<&serde_json::Value>,
  tags: &[String],
  expected_status: ExpectedStatus,
) -> TestWorldData {
  let id = &info.test_id;
  let mut world = ferrijs_test_runner::host::world_data(ferrijs_test_runner::host::WorldMeta {
    test_info: info,
    title: &id.name,
    title_path: &info.title_path,
    file: id.source_file(),
    line: u32::try_from(id.line.unwrap_or(0)).unwrap_or(0),
    tags,
    expected_status,
    use_options: session.use_options(info, spec_use),
  });
  world.pool = Some(pool.clone());
  world
}

/// Everything the functions of one test need, resolved at translation time.
struct TestParams {
  realm: Arc<Realm>,
  spec: Arc<TestSpec>,
  /// This test's own `use` bag: file `test.use` overlaid with its describe chain, nothing
  /// from any config layer.
  spec_use: Option<serde_json::Value>,
  static_annotations: Vec<(String, Option<String>)>,
  tags: Vec<String>,
  expected_status: ExpectedStatus,
  /// The body is the last of it that runs in the realm.
  is_last: bool,
  /// Why it cannot run, where it asks for a fixture that nobody has.
  refused: Option<String>,
}

fn test_body(p: Arc<TestParams>) -> TestFn {
  Arc::new(move |pool| {
    let p = Arc::clone(&p);
    Box::pin(async move {
      let open = OpenTest::of(&pool, &p).await?;
      open.run(if p.is_last { Phase::LastBody } else { Phase::Body }).await
    })
  })
}

/// What comes before the hooks: they find the test in its pool. Where it has modifiers or
/// automatic fixtures they are gone through, since one that fails keeps the hooks from
/// running; else the first hook opens the test in the realm.
fn before_hooks(p: Arc<TestParams>, has_work: bool) -> TestFn {
  Arc::new(move |pool| {
    let p = Arc::clone(&p);
    Box::pin(async move {
      let open = OpenTest::of(&pool, &p).await?;
      if has_work { open.run(Phase::Open).await } else { Ok(()) }
    })
  })
}

/// A `beforeEach` or `afterEach` hook, which runs in whichever test is open.
fn each_hook(hook: usize) -> HookFn {
  Arc::new(move |pool, _| {
    Box::pin(async move {
      match pool.try_get_cached::<OpenTest>(OPEN_TEST) {
        Some(open) => open.run(Phase::Hook(hook)).await,
        None => Ok(()),
      }
    })
  })
}

/// A `beforeAll` or `afterAll` hook, which runs with the options of its scope and the
/// `testInfo` of the test it runs for.
fn suite_hook(realm: Arc<Realm>, hook: usize, label: String, own_use: Option<serde_json::Value>) -> SuiteHookFn {
  let own_use = Arc::new(own_use);
  Arc::new(move |pool| {
    let realm = Arc::clone(&realm);
    let own_use = Arc::clone(&own_use);
    let label = label.clone();
    Box::pin(async move {
      let info = pool
        .try_get_cached::<TestInfo>("test_info")
        .unwrap_or_else(|| Arc::new(TestInfo::new_anonymous()));
      let session = realm.session(&info, &pool).await?;
      let bridge = realm.bridge(&session, &info, Arc::default(), Vec::new());
      let world = world_of(
        &pool,
        &info,
        &session,
        own_use.as_ref().as_ref(),
        &info.tags,
        ExpectedStatus::Pass,
      );
      session.capture_console(Arc::clone(&info));
      let opening = Opening {
        world,
        bridge: Arc::clone(&bridge) as _,
      };
      let budget = Realm::budget(&session, &info, true);
      let ended = run_suite_hook(&session.vm_handle(), budget, hook, label, opening).await;
      session.release_console();
      bridge.flush().await;
      if session.deadline().force_halted() {
        info.progress.retire_worker();
      }
      ended.map_err(|thrown| realm.failure(&info, &thrown))
    })
  })
}

/// Annotation/use-bag/timing metadata resolved for one test.
struct TestMeta {
  annotations: Vec<TestAnnotation>,
  expected_status: ExpectedStatus,
  use_bag: Option<serde_json::Value>,
  /// Only what the spec itself asked for. A test that names no timeout
  /// leaves this unset so the runner applies the config's — the run's
  /// config, which is not always the one discovery was done under (a UI
  /// run sends its own `timeout`).
  timeout_ms: Option<u64>,
  retries: Option<Retries>,
}

/// `@word` tokens in a title are tags, the way `{ tag: [...] }` is
/// (Playwright: `testType.ts` reads both), so `--tag @smoke` and the
/// UI's tag filter see a test titled `logs in @smoke`.
fn title_tags(title: &str) -> impl Iterator<Item = &str> {
  title
    .split_whitespace()
    .filter(|word| word.len() > 1 && word.starts_with('@'))
}

fn resolve_meta(scope: &Scope, test: &CollectedTest) -> TestMeta {
  let mut annotations: Vec<TestAnnotation> = Vec::new();
  let mut expected_status = ExpectedStatus::Pass;
  let mut seen_tags: Vec<&str> = Vec::new();
  for tag in scope
    .path
    .iter()
    .map(String::as_str)
    .chain([test.title.as_str()])
    .flat_map(title_tags)
  {
    if !seen_tags.contains(&tag) {
      seen_tags.push(tag);
      annotations.push(TestAnnotation::Tag(tag.to_owned()));
    }
  }
  // Suite chain first (skip/fixme/only propagate), then the test's
  // own. Registration-time `fail` flips the expectation.
  for a in scope.annotations.iter().chain(test.annotations.iter()) {
    if a.kind == "fail" {
      expected_status = ExpectedStatus::Fail;
      continue;
    }
    annotations.extend(lower_annotation(a));
  }
  let is_skip = |annotation: &TestAnnotation| {
    matches!(
      annotation,
      TestAnnotation::Skip { condition: None, .. } | TestAnnotation::Fixme { condition: None, .. }
    )
  };
  if annotations.iter().any(is_skip) {
    expected_status = ExpectedStatus::Skip;
  }
  TestMeta {
    annotations,
    expected_status,
    // The config and project layers are overlaid under it at run time, off the worker's
    // config snapshot.
    use_bag: scope.settled_use.clone(),
    timeout_ms: test.timeout_ms.or(scope.timeout_ms),
    retries: test.retries.clone().or_else(|| scope.retries.clone()),
  }
}

/// A file or a `describe`, with what it says and what those around it do.
struct Scope {
  /// The suite of the plan.
  id: String,
  file: String,
  /// Titles of the `describe` blocks down to it, those that have one.
  path: Vec<String>,
  annotations: Vec<CollectedAnnotation>,
  /// As they were given, for the suites in it.
  use_options: Option<serde_json::Value>,
  /// As its tests have them.
  settled_use: Option<serde_json::Value>,
  retries: Option<Retries>,
  timeout_ms: Option<u64>,
  modifiers: Vec<usize>,
  has_before_each: bool,
  has_after_each: bool,
}

/// Lowers what a bundle registered, each scope once.
struct Lowering<'a> {
  collected: &'a CollectedTests,
  sources: Sources<'a>,
  declared: Scopes,
  names: Names<'a>,
  /// By fixture chain and what is asked of it: many tests ask for the same.
  needs: FxHashMap<(usize, Vec<String>), Vec<String>>,
  realm: Arc<Realm>,
  script_globals: &'static [&'static str],
  builder: TestPlanBuilder,
  /// Of a module that two files have, one for each.
  suites: FxHashMap<usize, Vec<Rc<Scope>>>,
  files: FxHashMap<String, Rc<Scope>>,
}

fn lower_mode(mode: &str) -> SuiteMode {
  match mode {
    "serial" => SuiteMode::Serial,
    "default" => SuiteMode::Ordered,
    _ => SuiteMode::Parallel,
  }
}

impl<'a> Lowering<'a> {
  /// Whether hooks of `kind` are declared right in a scope.
  fn declares(&self, at: &Declared, kind: &str) -> bool {
    let hooks = self.declared.hooks.get(at);
    hooks.is_some_and(|hooks| hooks.iter().any(|hook| self.collected.hooks[*hook].kind == kind))
  }

  fn file(&mut self, file: &str) -> Rc<Scope> {
    if let Some(known) = self.files.get(file) {
      return Rc::clone(known);
    }
    let at = Declared::In(file.to_owned());
    let said = self.declared.file(file);
    self.builder.add_suite(SuiteDef {
      id: file.to_owned(),
      parent: None,
      name: file.to_owned(),
      label: String::new(),
      file: file.to_owned(),
      mode: said.mode,
    });
    let scope = Rc::new(Scope {
      id: file.to_owned(),
      file: file.to_owned(),
      path: Vec::new(),
      annotations: said.annotations.clone(),
      use_options: said.use_options.clone(),
      settled_use: self.realm.sessions.settle_use(said.use_options.as_ref()),
      retries: said.retries.clone(),
      timeout_ms: said.timeout_ms,
      modifiers: self.declared.modifiers.get(&at).cloned().unwrap_or_default(),
      has_before_each: self.declares(&at, "beforeEach"),
      has_after_each: self.declares(&at, "afterEach"),
    });
    self.files.insert(file.to_owned(), Rc::clone(&scope));
    scope
  }

  fn suite(&mut self, index: usize, file: &str) -> Rc<Scope> {
    let mut known = self.suites.get(&index).into_iter().flatten();
    if let Some(known) = known.find(|scope| scope.file == file) {
      return Rc::clone(known);
    }
    let suite = &self.collected.suites[index];
    let around = match suite.parent {
      Some(parent) => self.suite(parent, file),
      None => self.file(file),
    };
    let at = Declared::Suite(index);
    let mut path = around.path.clone();
    if !suite.name.is_empty() {
      path.push(suite.name.clone());
    }
    let mut use_options = around.use_options.clone();
    if let Some(bag) = &suite.use_options {
      merge_bag(&mut use_options, bag);
    }
    let label = path.join(" > ");
    let id = format!("{}#{index}", around.file);
    self.builder.add_suite(SuiteDef {
      id: id.clone(),
      parent: Some(around.id.clone()),
      name: label.clone(),
      label,
      file: around.file.clone(),
      mode: suite.mode.as_deref().map(lower_mode),
    });
    let own = self.declared.modifiers.get(&at).into_iter().flatten();
    let scope = Rc::new(Scope {
      id,
      file: around.file.clone(),
      path,
      annotations: around.annotations.iter().chain(&suite.annotations).cloned().collect(),
      settled_use: self.realm.sessions.settle_use(use_options.as_ref()),
      use_options,
      retries: suite.retries.clone().or_else(|| around.retries.clone()),
      timeout_ms: suite.timeout_ms.or(around.timeout_ms),
      modifiers: around.modifiers.iter().chain(own).copied().collect(),
      has_before_each: around.has_before_each || self.declares(&at, "beforeEach"),
      has_after_each: around.has_after_each || self.declares(&at, "afterEach"),
    });
    self.suites.entry(index).or_default().push(Rc::clone(&scope));
    scope
  }

  fn hooks(&mut self) {
    let mut declared: Vec<(usize, Declared)> = Vec::new();
    for (at, hooks) in std::mem::take(&mut self.declared.hooks) {
      declared.extend(hooks.iter().map(|hook| (*hook, at.clone())));
    }
    declared.sort_by_key(|(hook, _)| *hook);
    for (index, at) in declared {
      // A scope without tests has none of its hooks either.
      let scopes = match at {
        Declared::Suite(suite) => self.suites.get(&suite).cloned().unwrap_or_default(),
        Declared::In(file) => self.files.get(&file).cloned().into_iter().collect(),
      };
      for scope in scopes {
        self.hook(index, &scope);
      }
    }
  }

  fn hook(&mut self, index: usize, scope: &Scope) {
    let of_scope = || {
      suite_hook(
        Arc::clone(&self.realm),
        index,
        scope.file.clone(),
        scope.settled_use.clone(),
      )
    };
    self.builder.add_hook(HookDef {
      suite_id: scope.id.clone(),
      kind: match self.collected.hooks[index].kind.as_str() {
        "beforeAll" => HookKind::BeforeAll(of_scope()),
        "afterAll" => HookKind::AfterAll(of_scope()),
        "beforeEach" => HookKind::BeforeEach(each_hook(index)),
        _ => HookKind::AfterEach(each_hook(index)),
      },
    });
  }

  /// Why a test cannot run: it, or something that runs with it, asks for a fixture nobody
  /// has.
  fn refused(&mut self, test: &CollectedTest, scope: &Scope) -> Option<String> {
    let functions = self.functions_of(test, scope);
    let mut checked = functions
      .iter()
      .map(|(function, requested)| self.names.check(test.fixture_set, function, *requested));
    checked.find_map(Result::err)
  }

  /// The functions that run for a test, as an error names them, and what each asks for.
  fn functions_of(&self, test: &'a CollectedTest, scope: &Scope) -> Vec<(Cow<'static, str>, Option<&'a Vec<String>>)> {
    let collected = self.collected;
    let mut functions = vec![(Cow::Borrowed("Test"), test.requested.as_ref())];
    if scope.has_before_each || scope.has_after_each {
      let around = scopes_around(collected, &scope.file, test.suite);
      let hooks = around.iter().filter_map(|at| self.declared.hooks.get(at)).flatten();
      for hook in hooks.map(|hook| &collected.hooks[*hook]) {
        if hook.kind.ends_with("Each") {
          functions.push((format!("{} hook", hook.kind).into(), hook.requested.as_ref()));
        }
      }
    }
    for modifier in scope.modifiers.iter().map(|modifier| &collected.modifiers[*modifier]) {
      functions.push((
        format!("{} modifier", modifier.kind).into(),
        modifier.requested.as_ref(),
      ));
    }
    functions
  }

  /// The runner's fixtures that the host's fixtures among those of a test take.
  fn needs_of(&mut self, test: &'a CollectedTest, scope: &Scope) -> Vec<String> {
    if self.collected.fixtures.iter().all(|fixture| fixture.needs.is_empty()) {
      return Vec::new();
    }
    let functions = self.functions_of(test, scope);
    let asked: Vec<String> = functions
      .iter()
      .filter_map(|(_, asked)| *asked)
      .flatten()
      .cloned()
      .collect();
    let of = (test.fixture_set, asked);
    if let Some(known) = self.needs.get(&of) {
      return known.clone();
    }
    let needs = self.collected.runner_needs(of.0, &of.1);
    self.needs.insert(of, needs.clone());
    needs
  }

  /// Lower a test for `file`, which it belongs to.
  fn test(&mut self, index: usize, file: String) -> anyhow::Result<()> {
    let test = &self.collected.tests[index];
    let (source, line, column) = self
      .sources
      .place(&test.file, test.line, test.col)
      .ok_or_else(|| anyhow::anyhow!("test `{}` has no source-mapped location", test.title))?;
    let scope = match test.suite {
      Some(suite) => self.suite(suite, &file),
      None => self.file(&file),
    };
    let origin = (source != file).then(|| {
      let called = test.called_at.as_ref();
      let called = called.and_then(|(file, line, col)| self.sources.place(file, *line, *col));
      Arc::new(Origin {
        file: source,
        called_at: called.map(|(_, line, col)| (line as usize, col as usize)),
      })
    });
    let meta = resolve_meta(&scope, test);
    // The titles joined with `::`, the separator `TestId::title_path` splits on, so that a
    // nested `describe` stays its own segment for every consumer of the path.
    let suite = if scope.path.is_empty() {
      file.clone()
    } else {
      format!("{file}::{}", scope.path.join("::"))
    };
    let id = TestId {
      file,
      suite: Some(suite),
      name: test.title.clone(),
      line: Some(line as usize),
      column: Some(column as usize),
      origin,
      ..TestId::default()
    };
    let tags = meta.annotations.iter().filter_map(|annotation| match annotation {
      TestAnnotation::Tag(tag) => Some(tag.clone()),
      _ => None,
    });
    let has_automatic = self
      .collected
      .fixture_sets
      .get(test.fixture_set)
      .is_some_and(|set| set.iter().any(|fixture| self.collected.fixtures[*fixture].auto));
    let has_work = has_automatic || !scope.modifiers.is_empty();
    let params = Arc::new(TestParams {
      realm: Arc::clone(&self.realm),
      spec: Arc::new(TestSpec {
        code: TestCode::Registered(index),
        modifiers: scope.modifiers.clone(),
        label: scope.file.clone(),
        automatic: Automatic::All,
      }),
      spec_use: meta.use_bag.clone(),
      static_annotations: static_annotation_pairs(&meta.annotations),
      tags: tags.collect(),
      expected_status: meta.expected_status,
      is_last: !scope.has_after_each,
      refused: self.refused(test, &scope),
    });
    let fixture_requests = self.needs_of(test, &scope);
    let has_hooks = scope.has_before_each || scope.has_after_each;
    let case = TestCase {
      id,
      declared: 0,
      prepare: has_hooks.then(|| Prepare {
        before_hooks: before_hooks(Arc::clone(&params), has_work),
        before_body: None,
      }),
      test_fn: test_body(params),
      fixture_requests,
      annotations: meta.annotations,
      timeout: meta.timeout_ms.map(Duration::from_millis),
      retries: meta.retries,
      expected_status: meta.expected_status,
      use_options: meta.use_bag,
      metadata: None,
    };
    self.builder.add_test_in(scope.id.clone(), case);
    Ok(())
  }
}

impl Lowering<'_> {
  /// A plain script is one test, named for its file, in a suite of its own.
  fn script(&mut self, script: &ScriptSource) {
    let file = self.sources.shown(&script.file);
    let stem = script.file.file_name().and_then(|name| name.to_str());
    let stem = stem
      .and_then(|name| name.split('.').next())
      .filter(|stem| !stem.is_empty());
    let title = stem.unwrap_or(&file).to_owned();
    self.builder.add_suite(SuiteDef {
      id: file.clone(),
      name: file.clone(),
      file: file.clone(),
      ..SuiteDef::default()
    });
    let tags: Vec<String> = title_tags(&title).map(str::to_owned).collect();
    let annotations: Vec<TestAnnotation> = tags.iter().cloned().map(TestAnnotation::Tag).collect();
    let requested: Vec<String> = self.script_globals.iter().map(|name| (*name).to_owned()).collect();
    let params = Arc::new(TestParams {
      realm: Arc::new(Realm::of(&script.bundle, &self.realm.sessions, &self.realm.cwd)),
      spec: Arc::new(TestSpec {
        code: TestCode::Script(Arc::clone(&script.bundle)),
        modifiers: Vec::new(),
        label: file.clone(),
        automatic: Automatic::All,
      }),
      spec_use: None,
      static_annotations: static_annotation_pairs(&annotations),
      tags,
      expected_status: ExpectedStatus::Pass,
      is_last: true,
      refused: self.names.check(BASE_FIXTURE_SET, "Script", Some(&requested)).err(),
    });
    let id = TestId {
      file: file.clone(),
      suite: Some(file.clone()),
      name: title,
      line: Some(1),
      ..TestId::default()
    };
    let body = test_body(params);
    let case = TestCase {
      fixture_requests: self.collected.runner_needs(BASE_FIXTURE_SET, &requested),
      annotations,
      ..TestCase::new(id, move |pool| body(pool))
    };
    self.builder.add_test_in(file, case);
  }
}

/// Decide what the open `use` keys of every config layer mean, now
/// that the fixture chains are known — Playwright's `FixturePool`
/// constructor check, which also runs after collection because the
/// pool is what answers it (`common/fixtures.ts:105-111`).
///
/// The keys of every project are checked together with the config's:
/// one plan serves every project, so a key only one project sets still
/// has to be understood here.
fn validate_use_keys(config: &TestConfig, collected: &CollectedTests) -> anyhow::Result<()> {
  let keys = config.open_use_keys();
  if keys.is_empty() {
    return Ok(());
  }
  let chains: Vec<Vec<ferrijs_test_runner::fixture_graph::FixtureSlot>> = (0..collected.fixture_sets.len())
    .map(|set| collected.fixture_slots(set))
    .collect();
  ferrijs_test_runner::fixture_graph::validate_use_keys(keys.into_iter().map(String::as_str), &chains)
    .map_err(|e| anyhow::anyhow!(e))
}

/// Build the [`TestPlan`] for a loaded test source.
///
/// # Errors
///
/// Fails when a registration has no source-mapped location (a bundle
/// without a source map), or when a `use` key names a fixture that was
/// not registered as an option.
pub fn translate_tests(
  source: &TsTestSource,
  config: &TestConfig,
  cwd: &Path,
  sessions: &Arc<crate::SessionPool>,
) -> anyhow::Result<TestPlan> {
  let collected = &*source.collected;
  validate_use_keys(config, collected)?;
  let sources = Sources::new(&source.bundle, cwd);
  let importers = Importers::of(source, &sources);
  let declared = Scopes::of(collected, &importers);
  let tests = importers.tests(collected);
  drop(importers);
  let cwd: Arc<Path> = Arc::from(cwd);
  let mut lowering = Lowering {
    collected,
    needs: FxHashMap::default(),
    declared,
    sources,
    names: Names {
      collected,
      chains: FxHashMap::default(),
    },
    realm: Arc::new(Realm::of(&source.bundle, sessions, &cwd)),
    script_globals: sessions.script_globals(),
    builder: TestPlanBuilder::new(),
    suites: FxHashMap::default(),
    files: FxHashMap::default(),
  };
  for (index, file) in tests {
    lowering.test(index, file)?;
  }
  lowering.hooks();
  for script in &source.scripts {
    lowering.script(script);
  }
  let mut plan = lowering.builder.build();
  plan.anchor(&ferrijs_test_runner::identity::root(config));
  Ok(plan)
}
