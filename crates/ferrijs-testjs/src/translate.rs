//! Translate a [`CollectedTests`] snapshot into a core [`TestPlan`]:
//! remap registration locations to source files, resolve suite chains
//! (mode, annotations, `use` bags, hook lists), and wrap each body in
//! a `TestFn` that dispatches into the per-worker `QuickJS` session.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ferrijs_bundle::CompiledModule as CompiledBundle;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::test_api::{CollectedAnnotation, CollectedTests};
use ferrijs_test::config::TestConfig;
use ferrijs_test::host::DeadlineControl as _;
use ferrijs_test::model::{
  ExpectedStatus, HookDef, HookKind, SuiteDef, SuiteMode, TestAnnotation, TestCase, TestFailure, TestFn, TestId,
  TestInfo, TestPlan, TestPlanBuilder,
};

use crate::frontend::TsTestSource;
use ferrijs_test::host::{InfoBridge, static_annotation_pairs};
use ferrijs_test::host::{RunTestSpec, TestWorldData};

/// Resolved-per-suite chain data (ancestors included).
struct SuiteChain {
  /// `None` for file scope.
  path: Vec<String>,
  mode: Option<SuiteMode>,
  annotations: Vec<CollectedAnnotation>,
  use_options: Option<serde_json::Value>,
  retries: Option<u32>,
  timeout_ms: Option<u64>,
}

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

  fn place(&self, file: &str, line: u32, col: u32) -> Option<(String, u32)> {
    let (source, line, _) = crate::bundle::remap_frame(self.bundle, file, line, col)?;
    if let Some(shown) = self.known.borrow().get(&source) {
      return Some((shown.clone(), line));
    }
    let path = resolve_source(self.cwd, &source);
    let from = self.process_dir.as_deref().unwrap_or(self.cwd);
    let shown = path.strip_prefix(from).unwrap_or(&path).display().to_string();
    self.known.borrow_mut().insert(source, shown.clone());
    Some((shown, line))
  }

  fn file(&self, file: &str, line: u32, col: u32) -> Option<String> {
    self.place(file, line, col).map(|(file, _)| file)
  }
}

/// Where something that applies to tests was declared. At the top of a file it is for the
/// tests of that file alone, though one bundle holds many.
#[derive(PartialEq, Eq, Hash)]
enum Declared {
  In(String),
  Suite(usize),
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
  fn of(collected: &CollectedTests, sources: &Sources<'_>) -> Self {
    let declared = |suite: Option<usize>, at: (&str, u32, u32)| match suite {
      Some(suite) => Some(Declared::Suite(suite)),
      None => sources.file(at.0, at.1, at.2).map(Declared::In),
    };
    let mut scopes = Self {
      hooks: FxHashMap::default(),
      modifiers: FxHashMap::default(),
      files: file_scopes(collected, sources),
      plain: FileScope::default(),
    };
    for (index, hook) in collected.hooks.iter().enumerate() {
      if let Some(declared) = declared(hook.suite, (&hook.file, hook.line, hook.col)) {
        scopes.hooks.entry(declared).or_default().push(index);
      }
    }
    for (index, modifier) in collected.modifiers.iter().enumerate() {
      if let Some(declared) = declared(modifier.suite, (&modifier.file, modifier.line, modifier.col)) {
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

/// Pool fixture names for a JS-side requested name; scalars and custom
/// fixtures have no pool entry of their own.
fn pool_fixtures_for(name: &str) -> &'static [&'static str] {
  match name {
    "testInfo" => &["test_info"],
    _ => &[],
  }
}

const DEFAULT_REQUESTS: &[&str] = &["test_info"];

/// Compute the core fixture requests for a test: the union over the
/// body's and each-hooks' destructured names plus the transitive deps
/// of every custom fixture involved. `None` anywhere ⇒ the
/// conservative default (everything).
fn fixture_requests(
  collected: &CollectedTests,
  test_idx: usize,
  hook_idxs: &[usize],
  modifier_idxs: &[usize],
) -> Vec<String> {
  let test = &collected.tests[test_idx];
  let mut names: Vec<String> = Vec::new();
  let mut conservative = false;
  let mut add_requested = |req: &Option<Vec<String>>, conservative: &mut bool| match req {
    Some(list) => {
      for n in list {
        if !names.contains(n) {
          names.push(n.clone());
        }
      }
    },
    None => *conservative = true,
  };
  add_requested(&test.requested, &mut conservative);
  for &h in hook_idxs {
    add_requested(&collected.hooks[h].requested, &mut conservative);
  }
  for &m in modifier_idxs {
    add_requested(&collected.modifiers[m].requested, &mut conservative);
  }
  if conservative {
    return DEFAULT_REQUESTS.iter().map(|s| (*s).to_string()).collect();
  }

  // Every custom fixture the test pulls in (auto ones included), then
  // the deps of those that resolve to no registration — those are the
  // ones the pool has to provide. Resolution is super-scoped, so a
  // `page` override depending on `{ page }` asks the pool for the
  // built-in page rather than looping.
  let slots = collected.fixture_slots(test.fixture_set);
  let Ok(needed) = ferrijs_test::fixture_graph::resolution_order(&slots, &names, &|_| true) else {
    // Malformed graph (cycle / self-reference with no base). Request
    // everything so the VM-side resolver is the one that reports it.
    return DEFAULT_REQUESTS.iter().map(|s| (*s).to_string()).collect();
  };
  for pos in needed {
    for dep in &slots[pos].deps {
      if ferrijs_test::fixture_graph::resolve_dep(&slots, dep, Some(pos)).is_none() && !names.contains(dep) {
        names.push(dep.clone());
      }
    }
  }

  let mut out: Vec<String> = Vec::new();
  // The bridge and testInfo always need test_info.
  out.push("test_info".to_string());
  for n in &names {
    for pool in pool_fixtures_for(n) {
      if !out.contains(&(*pool).to_string()) {
        out.push((*pool).to_string());
      }
    }
  }
  out
}

/// Suite chain (self + ancestors, outer→inner) for a collected suite.
fn chain_for(collected: &CollectedTests, suite: Option<usize>) -> SuiteChain {
  let mut idxs: Vec<usize> = Vec::new();
  let mut cur = suite;
  while let Some(i) = cur {
    idxs.push(i);
    cur = collected.suites[i].parent;
  }
  idxs.reverse(); // outer → inner

  let mut chain = SuiteChain {
    path: Vec::new(),
    mode: None,
    annotations: Vec::new(),
    use_options: None,
    retries: None,
    timeout_ms: None,
  };
  for &i in &idxs {
    let s = &collected.suites[i];
    chain.path.push(s.name.clone());
    if let Some(mode) = &s.mode {
      chain.mode = Some(match mode.as_str() {
        "serial" => SuiteMode::Serial,
        _ => SuiteMode::Parallel,
      });
    }
    chain.annotations.extend(s.annotations.iter().cloned());
    if let Some(bag) = &s.use_options {
      merge_bag(&mut chain.use_options, bag);
    }
    if s.retries.is_some() {
      chain.retries = s.retries;
    }
    if s.timeout_ms.is_some() {
      chain.timeout_ms = s.timeout_ms;
    }
  }
  chain
}

/// The outermost serial scope enclosing `suite`, named as the core names a
/// suite (describe titles joined with ` > `): empty when the whole file is
/// serial, else the path to the first `describe` that made it so. Every
/// describe nested inside shares it, which is what keeps a serial block
/// with nested describes on one worker.
fn serial_scope(collected: &CollectedTests, file_mode: Option<SuiteMode>, suite: Option<usize>) -> Option<String> {
  if file_mode == Some(SuiteMode::Serial) {
    return Some(String::new());
  }
  let mut idxs: Vec<usize> = Vec::new();
  let mut cur = suite;
  while let Some(i) = cur {
    idxs.push(i);
    cur = collected.suites[i].parent;
  }
  idxs.reverse();
  let depth = idxs
    .iter()
    .position(|&i| collected.suites[i].mode.as_deref() == Some("serial"))?;
  Some(
    idxs[..=depth]
      .iter()
      .map(|&i| collected.suites[i].name.as_str())
      .collect::<Vec<_>>()
      .join(" > "),
  )
}

/// `beforeEach` and `afterEach` hooks of one test, in the order they run. A hook at the
/// top of `a.test.ts` is not for the tests of `b.test.ts`.
fn hooks_for(collected: &CollectedTests, scopes: &Scopes, around: &[Declared]) -> (Vec<usize>, Vec<usize>) {
  let (mut before, mut after) = (Vec::new(), Vec::new());
  for &hook in around.iter().filter_map(|scope| scopes.hooks.get(scope)).flatten() {
    match collected.hooks[hook].kind.as_str() {
      "beforeEach" => before.push(hook),
      "afterEach" => after.push(hook),
      _ => {},
    }
  }
  after.reverse(); // inner → outer
  (before, after)
}

/// Suite modifiers that apply to one test, outer scope first.
fn modifiers_for(scopes: &Scopes, around: &[Declared]) -> Vec<usize> {
  let applied = around.iter().filter_map(|scope| scopes.modifiers.get(scope));
  applied.flatten().copied().collect()
}

/// File-scope `test.use` bags + `describe.configure` for one file.
#[derive(Default)]
struct FileScope {
  use_options: Option<serde_json::Value>,
  mode: Option<SuiteMode>,
  retries: Option<u32>,
  timeout_ms: Option<u64>,
  /// `test.skip(true, 'reason')` written at file scope. Applies to
  /// every test in the file, whatever the declaration order — the same
  /// rule Playwright's file-suite `_staticAnnotations` has.
  annotations: Vec<CollectedAnnotation>,
}

fn file_scopes(collected: &CollectedTests, sources: &Sources<'_>) -> FxHashMap<String, FileScope> {
  let mut scopes: FxHashMap<String, FileScope> = FxHashMap::default();
  for a in &collected.file_annotations {
    if let Some(file) = sources.file(&a.file, a.line, a.col) {
      scopes.entry(file).or_default().annotations.push(a.annotation.clone());
    }
  }
  for u in &collected.file_use {
    if let Some(file) = sources.file(&u.file, u.line, u.col) {
      merge_bag(&mut scopes.entry(file).or_default().use_options, &u.options);
    }
  }
  for c in &collected.file_configure {
    let Some(file) = sources.file(&c.file, c.line, c.col) else {
      continue;
    };
    let scope = scopes.entry(file).or_default();
    if let Some(mode) = &c.mode {
      scope.mode = Some(match mode.as_str() {
        "serial" => SuiteMode::Serial,
        _ => SuiteMode::Parallel,
      });
    }
    scope.retries = c.retries.or(scope.retries);
    scope.timeout_ms = c.timeout_ms.or(scope.timeout_ms);
  }
  scopes
}

/// The body a test runs: one the test bundle registered, with the
/// modifiers and each-hooks that wrap it.
struct TestBody {
  test_idx: usize,
  modifiers: Vec<usize>,
  hooks_before: Vec<usize>,
  hooks_after: Vec<usize>,
}

/// Everything a test body closure needs, resolved at translation time.
struct TestFnParams {
  body: TestBody,
  sessions: Arc<crate::SessionPool>,
  /// The module the body's frames map through.
  bundle: Arc<CompiledBundle>,
  cwd: Arc<Path>,
  /// The root config's `use` block. Only the fallback: a run resolves
  /// the project's block off the worker's own config snapshot, because
  /// the plan is translated once and then filtered per project.
  config_use: Arc<serde_json::Value>,
  /// This test's own `use` bag — file `test.use` overlaid with its
  /// describe chain, nothing from any config layer.
  spec_use: Arc<serde_json::Value>,
  static_annotations: Arc<[(String, Option<String>)]>,
  tags: Arc<[String]>,
  title_path: Arc<[String]>,
  file: Arc<str>,
  title: Arc<str>,
  expected_status: ExpectedStatus,
}

/// The world one test runs in: its `use` bag and `testInfo`, with the
/// worker's fixture pool for host bindings that expose Rust fixtures.
fn build_world_data(pool: &ferrijs_test::FixturePool, test_info: &Arc<TestInfo>, p: &TestFnParams) -> TestWorldData {
  // Playwright's `use` precedence, resolved here rather than at
  // translation time: the worker's config snapshot is the project's
  // merged config (config, then project), and the spec's own bag is the
  // innermost layer.
  let config_use = test_info.config_snapshot.as_ref().map_or_else(
    || (*p.config_use).clone(),
    |c| serde_json::Value::Object(c.use_options.clone()),
  );
  let use_options = ferrijs_test::host::merge_use_options(Some(&config_use), Some(&p.spec_use));
  let mut world = ferrijs_test::host::world_data(ferrijs_test::host::WorldMeta {
    test_info,
    title: &p.title,
    title_path: &p.title_path,
    file: &p.file,
    line: u32::try_from(test_info.test_id.line.unwrap_or(0)).unwrap_or(0),
    tags: &p.tags,
    expected_status: p.expected_status,
    use_options,
  });
  world.pool = Some(pool.clone());
  world
}

/// Drops a worker's VM unless its test's run came back without a halt, so
/// the next test gets one rebuilt from the bundle rather than one whose
/// state is whatever the halt left behind.
///
/// It is a guard rather than a check after the run because the runner
/// drops the whole test future when its own timeout fires, and that timer
/// races the VM deadline it mirrors. When the runner wins, nothing after
/// the run executes, and a check there would leave the halted VM in place.
struct PoisonUnlessClean {
  sessions: Arc<crate::SessionPool>,
  worker_index: u32,
  clean: bool,
}

impl Drop for PoisonUnlessClean {
  fn drop(&mut self) {
    if !self.clean {
      self.sessions.poison(self.worker_index);
    }
  }
}

fn make_test_fn(p: TestFnParams) -> TestFn {
  let p = Arc::new(p);
  Arc::new(move |pool| {
    let p = Arc::clone(&p);
    Box::pin(async move {
      let test_info: Arc<TestInfo> = pool
        .get("test_info")
        .await
        .map_err(|e| e.context("fixture 'test_info' failed"))?;

      let session = p
        .sessions
        .get(test_info.worker_index, &pool)
        .await
        .map_err(|e| TestFailure::msg(format!("test session load failed: {e}")))?;

      let modifiers = pool
        .get("__test_modifiers")
        .await
        .map_err(|e| e.context("fixture '__test_modifiers' failed"))?;

      let world = build_world_data(&pool, &test_info, &p);

      let base_timeout = test_info.timeout;
      let source_map = Arc::new(crate::bundle::BundleSourceMap::new(
        Arc::clone(&p.bundle),
        Arc::clone(&p.cwd),
      ));
      let bridge = Arc::new(InfoBridge::new(
        Arc::clone(&test_info),
        modifiers,
        Arc::new(crate::frontend::RealmDeadline(session.deadline())),
        Arc::clone(&source_map) as _,
        Arc::clone(&p.cwd),
        base_timeout,
        p.static_annotations.to_vec(),
      ));

      // What the body prints is this test's output, from here until the
      // binding drops.
      let console = session.capture_console(Arc::clone(&test_info));
      crate::frontend::RealmDeadline(session.deadline()).arm(base_timeout);
      let mut halt = PoisonUnlessClean {
        sessions: Arc::clone(&p.sessions),
        worker_index: test_info.worker_index,
        clean: false,
      };
      let spec = RunTestSpec {
        test_idx: p.body.test_idx,
        modifiers: p.body.modifiers.clone(),
        hooks_before: p.body.hooks_before.clone(),
        hooks_after: p.body.hooks_after.clone(),
        source_label: p.file.to_string(),
      };
      let result = crate::test_api::run_test(&session.vm_handle(), spec, world, Arc::clone(&bridge) as _).await;
      halt.clean = !session.deadline().force_halted();
      session.deadline().disarm();
      drop(halt);
      drop(console);
      bridge.flush().await;

      match result {
        Ok(()) => Ok(()),
        Err(e) => Err(script_failure(
          &p.bundle,
          &source_map,
          &e,
          bridge.take_failure_context(),
        )),
      }
    })
  })
}

/// A thrown JS error as the runner's failure. With a stack, the stack
/// names the source position, so the message stays the error's own text;
/// without one, the message carries the location the bundle can map.
fn script_failure(
  bundle: &CompiledBundle,
  source_map: &crate::bundle::BundleSourceMap,
  e: &ferrijs::ScriptError,
  error_context: Option<String>,
) -> TestFailure {
  let stack = e
    .stack
    .as_deref()
    .filter(|stack| !stack.trim().is_empty())
    .map(|stack| source_map.resolve_stack(stack));
  TestFailure {
    message: if stack.is_some() {
      e.message.clone()
    } else {
      crate::bundle::format_error(bundle, e)
    },
    stack,
    diff: None,
    error_context,
  }
}

/// Shared translation inputs.
struct PlanCx<'a> {
  source: &'a TsTestSource,
  sources: Sources<'a>,
  scopes: Scopes,
  cwd_arc: Arc<Path>,
  config_use: Arc<serde_json::Value>,
  sessions: Arc<crate::SessionPool>,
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
  retries: Option<u32>,
}

/// `@word` tokens in a title are tags, the way `{ tag: [...] }` is
/// (Playwright: `testType.ts` reads both), so `--tag @smoke` and the
/// UI's tag filter see a test titled `logs in @smoke`.
fn title_tags(titles: &[String]) -> Vec<TestAnnotation> {
  titles
    .iter()
    .flat_map(|title| title.split_whitespace())
    .filter(|word| word.len() > 1 && word.starts_with('@'))
    .map(|tag| TestAnnotation::Tag(tag.to_string()))
    .collect()
}

fn resolve_meta(cx: &PlanCx<'_>, chain: &SuiteChain, fscope: &FileScope, test_idx: usize) -> TestMeta {
  let test = &cx.source.collected.tests[test_idx];
  let mut annotations: Vec<TestAnnotation> = Vec::new();
  let mut expected_status = ExpectedStatus::Pass;
  let mut seen_tags: Vec<String> = Vec::new();
  for tag in title_tags(&chain.path)
    .into_iter()
    .chain(title_tags(std::slice::from_ref(&test.title)))
  {
    if let TestAnnotation::Tag(name) = &tag
      && !seen_tags.contains(name)
    {
      seen_tags.push(name.clone());
      annotations.push(tag);
    }
  }
  // Suite chain first (skip/fixme/only propagate), then the test's
  // own. Registration-time `fail` flips the expectation.
  for a in fscope
    .annotations
    .iter()
    .chain(chain.annotations.iter())
    .chain(test.annotations.iter())
  {
    if a.kind == "fail" {
      expected_status = ExpectedStatus::Fail;
      continue;
    }
    if let Some(lowered) = lower_annotation(a) {
      annotations.push(lowered);
    }
  }

  // The spec's own bag: file `test.use` ⊕ describe chain (inner wins).
  // The config and project layers are overlaid under it at run time,
  // off the worker's config snapshot.
  let mut use_bag: Option<serde_json::Value> = None;
  if let Some(f) = &fscope.use_options {
    merge_bag(&mut use_bag, f);
  }
  if let Some(sb) = &chain.use_options {
    merge_bag(&mut use_bag, sb);
  }

  TestMeta {
    annotations,
    expected_status,
    use_bag,
    timeout_ms: test.timeout_ms.or(chain.timeout_ms).or(fscope.timeout_ms),
    retries: test.retries.or(chain.retries).or(fscope.retries),
  }
}

/// One collected test lowered to a core [`TestCase`], with its suite
/// registered on the builder.
fn lower_test(
  cx: &PlanCx<'_>,
  test_idx: usize,
  builder: &mut TestPlanBuilder,
  registered_suites: &mut FxHashSet<String>,
) -> anyhow::Result<TestCase> {
  let collected = &cx.source.collected;
  let bundle = &cx.source.bundle;
  let test = &collected.tests[test_idx];
  let (file, line) = cx
    .sources
    .place(&test.file, test.line, test.col)
    .ok_or_else(|| anyhow::anyhow!("test `{}` has no source-mapped location", test.title))?;
  let fscope = cx.scopes.file(&file);
  let chain = chain_for(collected, test.suite);

  // Suite identity: one core suite per (file, describe path). The id
  // joins the describe titles with `::`, the separator
  // `TestId::title_path` splits on, so a nested `describe` stays its own
  // segment for every consumer of the path — `testInfo.titlePath`, the
  // title path a step continues, the reporter's name, the stable id.
  // The display name keeps ` > `.
  let (suite_id, suite_name, suite_mode) = if chain.path.is_empty() {
    (file.clone(), file.clone(), fscope.mode.unwrap_or_default())
  } else {
    let name = chain.path.join(" > ");
    (
      format!("{file}::{}", chain.path.join("::")),
      name,
      chain.mode.or(fscope.mode).unwrap_or_default(),
    )
  };
  if registered_suites.insert(suite_id.clone()) {
    builder.add_suite(SuiteDef {
      id: suite_id.clone(),
      name: suite_name,
      file: file.clone(),
      mode: suite_mode,
      serial_scope: (suite_mode == SuiteMode::Serial)
        .then(|| serial_scope(collected, fscope.mode, test.suite))
        .flatten(),
    });
  }

  let meta = resolve_meta(cx, &chain, fscope, test_idx);
  let around = scopes_around(collected, &file, test.suite);
  let (hooks_before, hooks_after) = hooks_for(collected, &cx.scopes, &around);
  let modifiers = modifiers_for(&cx.scopes, &around);
  let requests = fixture_requests(
    collected,
    test_idx,
    &[hooks_before.as_slice(), hooks_after.as_slice()].concat(),
    &modifiers,
  );

  let id = TestId {
    root_path: None,
    repeat_each_index: 0,
    file: file.clone(),
    suite: Some(suite_id),
    name: test.title.clone(),
    line: Some(line as usize),
    column: None,
  };
  // One derivation, core's — the same vector the runner's `TestInfo`
  // carries and a step's title path continues.
  let title_path: Vec<String> = id.title_path();
  let tags: Vec<String> = meta
    .annotations
    .iter()
    .filter_map(|a| match a {
      TestAnnotation::Tag(t) => Some(t.clone()),
      _ => None,
    })
    .collect();

  let test_fn = make_test_fn(TestFnParams {
    body: TestBody {
      test_idx,
      modifiers,
      hooks_before,
      hooks_after,
    },
    sessions: Arc::clone(&cx.sessions),
    bundle: Arc::clone(bundle),
    cwd: Arc::clone(&cx.cwd_arc),
    config_use: Arc::clone(&cx.config_use),
    spec_use: Arc::new(meta.use_bag.clone().unwrap_or_else(|| serde_json::json!({}))),
    static_annotations: Arc::from(static_annotation_pairs(&meta.annotations)),
    tags: Arc::from(tags),
    title_path: Arc::from(title_path),
    file: Arc::from(file),
    title: Arc::from(test.title.as_str()),
    expected_status: meta.expected_status,
  });

  Ok(TestCase {
    metadata: None,
    id,
    test_fn,
    fixture_requests: requests,
    annotations: meta.annotations,
    timeout: meta.timeout_ms.map(Duration::from_millis),
    retries: meta.retries,
    expected_status: meta.expected_status,
    use_options: meta.use_bag,
  })
}

/// Register `beforeAll`/`afterAll` hooks as suite-scoped core hooks
/// running standalone (own fixtures object, no test context).
fn lower_all_hooks(
  source: &TsTestSource,
  config: &TestConfig,
  sources: &Sources<'_>,
  scopes: &Scopes,
  cwd_arc: &Arc<Path>,
  sessions: &Arc<crate::SessionPool>,
  builder: &mut TestPlanBuilder,
) {
  let collected = &source.collected;
  let bundle = &source.bundle;
  for (h_idx, h) in collected.hooks.iter().enumerate() {
    let kind = match h.kind.as_str() {
      "beforeAll" | "afterAll" => h.kind.clone(),
      _ => continue,
    };
    let Some(file) = sources.file(&h.file, h.line, h.col) else {
      continue;
    };
    // The hook's own `use` layers, exactly as a test in the same scope
    // sees them: the file's `test.use` then its describe chain's. The
    // config and project layers go under them at run time.
    let mut spec_use: Option<serde_json::Value> = scopes.file(&file).use_options.clone();
    let suite_id = match h.suite {
      Some(sidx) => {
        let chain = chain_for(collected, Some(sidx));
        if let Some(bag) = &chain.use_options {
          merge_bag(&mut spec_use, bag);
        }
        format!("{file}::{}", chain.path.join("::"))
      },
      None => file.clone(),
    };
    let spec_use = Arc::new(spec_use.unwrap_or_else(|| serde_json::json!({})));
    let config_use = Arc::new(serde_json::Value::Object(config.use_options.clone()));
    let hook_fn = suite_hook_fn(SuiteHookParams {
      hook_idx: h_idx,
      bundle: Arc::clone(bundle),
      cwd: Arc::clone(cwd_arc),
      sessions: Arc::clone(sessions),
      label: file,
      spec_use,
      config_use,
    });
    builder.add_hook(HookDef {
      suite_id,
      kind: match kind.as_str() {
        "beforeAll" => HookKind::BeforeAll(hook_fn),
        _ => HookKind::AfterAll(hook_fn),
      },
    });
  }
}

/// Everything one suite hook's closure captures.
struct SuiteHookParams {
  hook_idx: usize,
  bundle: Arc<CompiledBundle>,
  cwd: Arc<Path>,
  sessions: Arc<crate::SessionPool>,
  label: String,
  /// The hook's file + describe `use` bags.
  spec_use: Arc<serde_json::Value>,
  /// Root-config `use`, used only when the pool carries no per-project
  /// snapshot.
  config_use: Arc<serde_json::Value>,
}

/// Build the core hook closure: resolve the worker's session, lower a
/// standalone world for it, and run the registered hook in it.
fn suite_hook_fn(p: SuiteHookParams) -> ferrijs_test::model::SuiteHookFn {
  let p = Arc::new(p);
  Arc::new(move |pool| {
    let h_idx = p.hook_idx;
    let bundle = Arc::clone(&p.bundle);
    let cwd = Arc::clone(&p.cwd);
    let sessions = Arc::clone(&p.sessions);
    let label = p.label.clone();
    let spec_use = Arc::clone(&p.spec_use);
    let config_use = Arc::clone(&p.config_use);
    Box::pin(async move {
      // The suite pool carries the worker's per-project test_info
      // (config_snapshot = merged project config); the captured
      // `config_use` is the root config fallback.
      let cached_info = pool.try_get_cached::<TestInfo>("test_info");
      // A suite hook runs once per WORKER, so it belongs in that
      // worker's VM — module state a `beforeAll` seeds is invisible to
      // the tests of any other one.
      let session = sessions
        .get(cached_info.as_ref().map_or(0, |ti| ti.worker_index), &pool)
        .await
        .map_err(|e| TestFailure::msg(format!("test session load failed: {e}")))?;
      let test_info = cached_info
        .clone()
        .unwrap_or_else(|| Arc::new(TestInfo::new_anonymous()));
      let modifiers = Arc::new(ferrijs_test::model::TestModifiers::default());
      // The worker's per-project TestInfo, so a hook's assertions default
      // from the project's own `expect` block.
      let expect_config = cached_info
        .as_ref()
        .map_or_else(Arc::default, |ti| Arc::clone(&ti.expect));
      let world = TestWorldData {
        pool: Some(pool.clone()),
        use_options: ferrijs_test::host::merge_use_options(
          Some(
            &cached_info
              .as_ref()
              .and_then(|ti| ti.config_snapshot.as_ref())
              .map_or_else(
                || (*config_use).clone(),
                |c| serde_json::Value::Object(c.use_options.clone()),
              ),
          ),
          Some(&spec_use),
        ),
        expect: expect_config,
        info: ferrijs_test::host::world_data(ferrijs_test::host::WorldMeta {
          test_info: &test_info,
          title: "beforeAll/afterAll hook",
          title_path: &test_info.title_path,
          file: &test_info.test_id.file,
          line: 0,
          tags: &[],
          expected_status: ExpectedStatus::Pass,
          use_options: serde_json::Value::Null,
        })
        .info,
      };
      let source_map = Arc::new(crate::bundle::BundleSourceMap::new(
        Arc::clone(&bundle),
        Arc::clone(&cwd),
      ));
      let bridge = Arc::new(InfoBridge::new(
        test_info,
        modifiers,
        Arc::new(crate::frontend::RealmDeadline(session.deadline())),
        Arc::clone(&source_map) as _,
        Arc::clone(&cwd),
        Duration::from_secs(30),
        Vec::new(),
      ));
      crate::test_api::run_standalone_hook(
        &session.vm_handle(),
        h_idx,
        world,
        Arc::clone(&bridge) as _,
        label.clone(),
      )
      .await
      .map_err(|e| script_failure(&bundle, &source_map, &e, bridge.take_failure_context()))
    })
  })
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
  let chains: Vec<Vec<ferrijs_test::fixture_graph::FixtureSlot>> = (0..collected.fixture_sets.len())
    .map(|set| collected.fixture_slots(set))
    .collect();
  ferrijs_test::fixture_graph::validate_use_keys(keys.into_iter().map(String::as_str), &chains)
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
  validate_use_keys(config, &source.collected)?;
  let sources = Sources::new(&source.bundle, cwd);
  let cx = PlanCx {
    source,
    scopes: Scopes::of(&source.collected, &sources),
    sources,
    cwd_arc: Arc::from(cwd),
    // Effective config `use` bag every test starts from.
    config_use: Arc::new(serde_json::Value::Object(config.use_options.clone())),
    sessions: Arc::clone(sessions),
  };
  let mut builder = TestPlanBuilder::new();
  let mut registered_suites = FxHashSet::default();
  for test_idx in 0..source.collected.tests.len() {
    let case = lower_test(&cx, test_idx, &mut builder, &mut registered_suites)?;
    builder.add_test(case);
  }
  lower_all_hooks(
    source,
    config,
    &cx.sources,
    &cx.scopes,
    &cx.cwd_arc,
    &cx.sessions,
    &mut builder,
  );
  let mut plan = builder.build();
  plan.anchor(&ferrijs_test::identity::root(config));
  Ok(plan)
}
