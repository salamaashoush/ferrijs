//! Turning test files into a plan and running it: discovery, one bundle
//! compiled to bytecode, a collection realm that snapshots registrations,
//! and one realm per worker that runs bodies by index.

use std::cell::Cell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use dashmap::DashMap;
use ferrijs::js::{Ctx, Object, Value};
use ferrijs::modules::{ModuleRegistry, NativeModule};
use ferrijs::{ConsoleEntry, ConsoleLevel, ConsoleOptions, ConsoleSink, Extension, ScriptError};
use ferrijs_bundle::{Bundler, BundlerOptions, BytecodeCache, CompileJob, CompiledModule};
use ferrijs_test_runner::config::{ProjectConfig, TestConfig, TestLocation};
use ferrijs_test_runner::discovery::{FileFilter, FileMatcher};
use ferrijs_test_runner::git_ignore::GitIgnore;
use ferrijs_test_runner::model::{TestInfo, TestPlan};
use tokio::sync::OnceCell;

use crate::host::TestApi;
use crate::loads::LoadReport;
use crate::test_api::{
  CollectedTests, Interrupt, collect_tests, count_registered, follow_plan, teardown_worker_fixtures_within,
};
use crate::translate::translate_tests;

/// Module label every test bundle is compiled under: it appears in stack
/// frames before source-map remap and namespaces the bytecode cache.
const BUNDLE_NAME: &str = "ferrijs-tests.js";

/// The specifiers the test surface is imported by: its own, then
/// Playwright's, so a suite written against `@playwright/test` links
/// against it unmodified.
pub const TEST_MODULE_SPECIFIERS: &[&str] = &["ferrijs/test", "@playwright/test", "playwright/test"];

/// Discovery globs when the config names none: Playwright's convention.
const DEFAULT_TEST_MATCH: &[&str] = &["**/*.spec.ts", "**/*.test.ts", "**/*.spec.js", "**/*.test.js"];

/// How a host builds the realm its tests run in: its own extensions and
/// permissions. The frontend adds the test surface to it.
pub trait RealmFactory: Send + Sync + 'static {
  fn builder(&self) -> ferrijs::Builder;

  /// [`Self::builder`], with what is to be closed when the realm is done with. This is what
  /// is asked for a realm.
  fn realm(&self) -> Realm {
    Realm::new(self.builder())
  }

  /// The fixtures of `test` that a plain script has as globals, and that it is therefore
  /// set up with.
  fn script_globals(&self) -> &'static [&'static str] {
    &[]
  }

  /// Change the options that a file and its suites give their tests with `test.use`, put
  /// together already and without those of the config: one that stands for others, say. It
  /// is asked once for each file and suite that gives any, when the plan is made.
  fn settle_use(&self, _options: &mut serde_json::Map<String, serde_json::Value>) {}

  /// Fill in the options that a test runs with, those of the config, its project and
  /// `test.use` put together: what one says only where no layer names another, as
  /// Playwright's `contextOptions` does. Fixtures see the result, while
  /// `testInfo.project.use` stays as it is written. It is asked once for a config, and for
  /// each test, hook and script that has options of its own.
  fn complete_use(&self, _options: &mut serde_json::Map<String, serde_json::Value>) {}

  /// The names of the details that are the host's own, of `test()`, of `describe()` and of
  /// `describe.configure()`, which has those of a file. [`Self::read_detail`] reads them.
  fn details(&self) -> &'static [&'static str] {
    &[]
  }

  /// What the detail `name` comes to when a test file gives it `value`: the descriptions of
  /// annotations, whose type is that name. A test has those of its file and of the blocks
  /// around it as well as its own. [`TestHost::unable`] may go by them.
  ///
  /// # Errors
  ///
  /// Returns what is wrong with the value, which fails the test file where it is written.
  ///
  /// [`TestHost::unable`]: ferrijs_test_runner::host::TestHost::unable
  fn read_detail(&self, _name: &str, _value: serde_json::Value) -> Result<Vec<String>, String> {
    Ok(Vec::new())
  }

  /// Whether the realm that the tests were collected in may be that of the first worker,
  /// which then need not evaluate every test file again. It was built before the run began,
  /// so say no where a realm built now would be another, as after a global setup that
  /// changed the environment. It is asked when the plan is made and when that worker starts.
  fn keeps_collection(&self) -> bool {
    false
  }

  /// Names that the test module is imported by besides [`TEST_MODULE_SPECIFIERS`].
  fn test_specifiers(&self) -> Vec<String> {
    Vec::new()
  }

  /// What the test module exports besides the API: members that [`Self::install_test`] sets
  /// on `test`.
  fn test_exports(&self) -> &'static [&'static str] {
    &[]
  }

  /// Add to the test API of a realm, before any test file runs in it. The realms that tests
  /// are collected in and run in are to get the same.
  ///
  /// # Errors
  ///
  /// Whatever it throws, with which the realm is not made.
  fn install_test(&self, _api: &TestApi<'_, '_>) -> ferrijs::js::Result<()> {
    Ok(())
  }
}

type Closing = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// A realm to build.
pub struct Realm {
  builder: ferrijs::Builder,
  close: Option<Box<dyn FnOnce() -> Closing + Send>>,
}

impl Realm {
  #[must_use]
  pub fn new(builder: ferrijs::Builder) -> Self {
    Self { builder, close: None }
  }

  /// Have `close` end what the scripts of the realm started and that has to be waited for,
  /// such as a process. It is called once the realm's fixtures are torn down, also for a
  /// realm that was halted or that did not come to be. An error fails the run.
  #[must_use]
  pub fn on_close<F, Fut>(mut self, close: F) -> Self
  where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), String>> + Send + 'static,
  {
    self.close = Some(Box::new(move || Box::pin(close())));
    self
  }
}

/// What is left to close of a realm.
struct RealmEnd(std::sync::Mutex<Option<Box<dyn FnOnce() -> Closing + Send>>>);

impl RealmEnd {
  fn take(&self) -> Option<Box<dyn FnOnce() -> Closing + Send>> {
    self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
  }

  async fn close(&self) -> Result<(), String> {
    match self.take() {
      Some(close) => close().await,
      None => Ok(()),
    }
  }

  async fn close_or_warn(&self) {
    if let Err(error) = self.close().await {
      tracing::warn!(target: "ferrijs_test", "closing a realm failed: {error}");
    }
  }
}

impl Drop for RealmEnd {
  /// Of a realm whose making was given up, as at a timeout: nobody is there to wait.
  fn drop(&mut self) {
    if let Some(close) = self.take()
      && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
      let end = Self(std::sync::Mutex::new(Some(close)));
      runtime.spawn(async move { end.close_or_warn().await });
    }
  }
}

impl<F> RealmFactory for F
where
  F: Fn() -> ferrijs::Builder + Send + Sync + 'static,
{
  fn builder(&self) -> ferrijs::Builder {
    self()
  }
}

/// The `ferrijs/test` module: `test` itself, carrying every export as a
/// property (Playwright's `module.exports = Object.assign(test, exports)`),
/// so `import test, { expect } from …` and `import { test } from …` both
/// work.
pub(crate) struct TestModule;

const EXPORTS: [&str; 6] = ["test", "describe", "expect", "mergeExpects", "mergeTests", "_baseTest"];

thread_local! {
  /// The host's exports of the module that is being declared: a declaration is told nothing
  /// of the realm it is for.
  static DECLARING: Cell<&'static [&'static str]> = const { Cell::new(&[]) };
}

/// The host's exports in this realm.
#[derive(rquickjs::JsLifetime)]
struct HostExports(&'static [&'static str]);

impl TestModule {
  pub(crate) fn members<'js>(ctx: &Ctx<'js>) -> ferrijs::js::Result<Object<'js>> {
    let ns = crate::test_api::namespace(ctx)?;
    let test: Value<'js> = ns.get("test")?;
    let module = test.as_object().cloned().unwrap_or(Object::new(ctx.clone())?);
    if !module.contains_key("test")? {
      module.set("test", test)?;
      for name in ["describe", "expect", "mergeExpects", "mergeTests"] {
        module.set(name, ns.get::<_, Value<'js>>(name)?)?;
      }
      module.set("_baseTest", ns.get::<_, Value<'js>>("baseTest")?)?;
    }
    Ok(module)
  }
}

impl rquickjs::module::ModuleDef for TestModule {
  fn declare(declare: &rquickjs::module::Declarations<'_>) -> ferrijs::js::Result<()> {
    for name in EXPORTS.iter().chain(DECLARING.get()).chain(&["default"]) {
      declare.declare(*name)?;
    }
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &rquickjs::module::Exports<'js>) -> ferrijs::js::Result<()> {
    let members = Self::members(ctx)?;
    let own = ctx.userdata::<HostExports>().map_or(&[][..], |own| own.0);
    for name in EXPORTS.iter().chain(own) {
      exports.export(*name, members.get::<_, Value<'js>>(*name)?)?;
    }
    exports.export("default", members)?;
    Ok(())
  }
}

/// The test surface as a realm extension: the module, and `test` /
/// `expect` installed before any test file runs.
pub struct TestExtension {
  host: Arc<dyn RealmFactory>,
  runs_no_tests: bool,
  interrupt: Interrupt,
}

impl TestExtension {
  /// With what `host` adds to the test API.
  #[must_use]
  pub fn new(host: Arc<dyn RealmFactory>) -> Self {
    Self {
      host,
      runs_no_tests: false,
      interrupt: Interrupt::default(),
    }
  }

  /// Have the realm of `builder` run tests, for a host that builds one itself: the test it
  /// is in fails with what nothing caught. Between tests, that goes to the hook that
  /// `builder` has already.
  #[must_use]
  pub fn add_to(self, builder: ferrijs::Builder) -> ferrijs::Builder {
    let interrupt = self.interrupt.clone();
    let of_host = builder.uncaught_hook();
    let builder = builder.extension(self).fail_on_unhandled_rejection(true);
    builder.on_uncaught(move |error| {
      let Err(error) = interrupt.raise(error) else { return };
      if let Some(hears) = &of_host {
        hears(error);
      } else {
        tracing::warn!(target: "ferrijs_test", "uncaught between tests: {}", error.message);
      }
    })
  }

  /// For a realm that runs scripts and no tests. `expect` and `test.extend` work there, and
  /// `test()` throws, since nothing would run what it declares.
  #[must_use]
  pub fn without_tests(mut self) -> Self {
    self.runs_no_tests = true;
    self
  }
}

impl Extension for TestExtension {
  fn name(&self) -> &'static str {
    "ferrijs-test"
  }

  fn modules(&self, registry: &mut ModuleRegistry) -> Result<(), String> {
    let names = TEST_MODULE_SPECIFIERS.iter().map(|name| (*name).to_owned());
    let own = self.host.test_exports();
    registry.register(NativeModule {
      specifiers: names.chain(self.host.test_specifiers()).collect(),
      declare: Arc::new(move |ctx, name| {
        let around = DECLARING.replace(own);
        let declared = rquickjs::Module::declare_def::<TestModule, _>(ctx, name);
        DECLARING.set(around);
        declared
      }),
      namespace: Arc::new(TestModule::members),
    })
  }

  fn install(&self, ctx: &Ctx<'_>) -> ferrijs::js::Result<()> {
    crate::test_api::install_test(ctx)?;
    crate::test_api::configure(
      ctx,
      self.host.script_globals(),
      self.runs_no_tests,
      self.interrupt.clone(),
    );
    crate::expect_api::install_expect(ctx)?;
    let _ = ctx.store_userdata(HostExports(self.host.test_exports()));
    let _ = ctx.store_userdata(crate::test_api::DetailsHost(Arc::clone(&self.host)));
    let api = TestApi {
      ctx,
      test: TestModule::members(ctx)?,
    };
    self.host.install_test(&api)
  }
}

/// Routes a realm's `console.*` to the test that printed it.
///
/// The console is installed once per realm, while the output belongs to
/// whichever test the realm is running; a line printed between tests
/// belongs to no test.
#[derive(Default)]
pub struct TestConsole {
  target: std::sync::Mutex<Target>,
}

#[derive(Default)]
enum Target {
  #[default]
  Nobody,
  Test(Arc<TestInfo>),
  /// What the host has for its realms, while tests are collected.
  Host(Arc<dyn ConsoleSink>),
}

impl std::fmt::Debug for TestConsole {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("TestConsole").finish_non_exhaustive()
  }
}

impl TestConsole {
  fn aim(&self, at: Target) {
    if let Ok(mut target) = self.target.lock() {
      *target = at;
    }
  }

  /// What is printed from here on is output of `test_info`, until [`Self::unbind`].
  pub fn bind(&self, test_info: Arc<TestInfo>) {
    self.aim(Target::Test(test_info));
  }

  /// What is printed from here on belongs to no test.
  pub fn unbind(&self) {
    self.aim(Target::Nobody);
  }
}

impl ConsoleSink for TestConsole {
  fn emit(&self, entry: &ConsoleEntry) {
    let Ok(target) = self.target.lock() else { return };
    let test_info = match &*target {
      Target::Nobody => return,
      Target::Test(test_info) => test_info,
      Target::Host(sink) => return sink.emit(entry),
    };
    // Node's split, which Playwright's reporters assume: warnings and
    // errors are stderr, everything else stdout.
    let stderr = matches!(entry.level, ConsoleLevel::Warn | ConsoleLevel::Error);
    test_info.emit_output(stderr, &entry.message);
  }
}

/// What a module registered, compared between the collection pass and
/// every worker. The fixture-set count matters as much as the test count:
/// a body resolves its fixtures by set index, so a chain built under a
/// condition would silently point at another chain's fixtures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registrations {
  tests: usize,
  fixture_sets: usize,
}

impl Registrations {
  fn of(collected: &CollectedTests) -> Self {
    Self {
      tests: collected.tests.len(),
      fixture_sets: collected.fixture_sets.len(),
    }
  }
}

/// Evaluate `bundle` in the realm `vm` drives, staging any multi-file
/// `ModuleGraph` and registering its source map first so every import links
/// natively and every error names the authored file.
async fn eval_bundle(
  vm: &ferrijs::VmHandle,
  bundle: &CompiledModule,
  is_timed: bool,
) -> Result<Vec<ferrijs::modules::ModuleTime>, ScriptError> {
  let bytecode = Arc::clone(&bundle.bytecode);
  let graph = bundle.graph.clone();
  let label = bundle.module_name.clone();
  let mapper = bundle.mapper();
  ferrijs::vm_with!(vm => |ctx| {
    crate::test_api::seal_base_fixtures(&ctx)?;
    if let Some(graph) = &graph {
      ferrijs::modules::stage_graph(&ctx, graph);
    }
    ferrijs::source_map::register_bundle(&ctx, mapper);
    if is_timed {
      return Box::pin(ferrijs::modules::eval_timed(&ctx, &bytecode, &label)).await;
    }
    ferrijs::eval_bytecode(&ctx, &bytecode, &label).await.map(|_| Vec::new())
  })
  .await?
}

/// The `use` block of a config.
struct ConfigUse {
  of: Option<Arc<TestConfig>>,
  /// What the options of a test go on top of.
  written: serde_json::Value,
  /// For a test that has none.
  completed: Arc<serde_json::Value>,
}

/// One worker's realm with the test bundle evaluated in it.
pub struct JsTestSession {
  realm: Arc<dyn RealmFactory>,
  runtime: ferrijs::Runtime,
  end: RealmEnd,
  console: Arc<TestConsole>,
  /// The `use` block of the worker's config, which most tests add nothing to. A worker that
  /// is kept warm may go on under another config.
  config_use: std::sync::Mutex<Option<ConfigUse>>,
}

impl JsTestSession {
  /// Build a realm from the host's factory with the test surface, and nothing evaluated in
  /// it. The one that tests are collected in is built as those of the workers are: a realm
  /// that differs is how the two come to disagree about what was registered.
  async fn open(realm: &Arc<dyn RealmFactory>) -> Result<Self, ScriptError> {
    let Realm { builder, close } = realm.realm();
    let end = RealmEnd(std::sync::Mutex::new(close));
    let console = Arc::new(TestConsole::default());
    if let Some(sink) = builder.console_sink() {
      console.aim(Target::Host(sink));
    }
    let builder = TestExtension::new(Arc::clone(realm)).add_to(builder);
    let builder = builder.console(ConsoleOptions {
      sink: Some(Arc::clone(&console) as Arc<dyn ConsoleSink>),
      ..ConsoleOptions::default()
    });
    match builder.build().await {
      Ok(runtime) => Ok(Self {
        realm: Arc::clone(realm),
        runtime,
        end,
        console,
        config_use: std::sync::Mutex::default(),
      }),
      Err(error) => {
        end.close_or_warn().await;
        Err(error)
      },
    }
  }

  /// Build the worker realm and evaluate the bundle. The registrations are
  /// checked against the collection pass: a mismatch means test files
  /// register nondeterministically (inside conditionals on ambient state),
  /// which would desync body indices from the plan.
  async fn load(
    realm: &Arc<dyn RealmFactory>,
    bundle: &CompiledModule,
    planned: &Arc<CollectedTests>,
  ) -> anyhow::Result<Self> {
    let session = Self::open(realm)
      .await
      .map_err(|e| anyhow::anyhow!("build the worker realm: {}", e.message))?;
    session.console.unbind();
    if let Err(error) = Self::evaluate(&session.vm_handle(), bundle, planned).await {
      session.end.close_or_warn().await;
      return Err(error);
    }
    Ok(session)
  }

  /// Make the realm that `planned` was collected in one of a worker.
  async fn follow(self, planned: &Arc<CollectedTests>) -> anyhow::Result<Self> {
    self.console.unbind();
    if let Err(error) = follow_plan(&self.vm_handle(), Arc::clone(planned)).await {
      self.end.close_or_warn().await;
      anyhow::bail!("prepare the worker realm: {}", error.message);
    }
    Ok(self)
  }

  async fn evaluate(
    vm: &ferrijs::VmHandle,
    bundle: &CompiledModule,
    planned: &Arc<CollectedTests>,
  ) -> anyhow::Result<()> {
    follow_plan(vm, Arc::clone(planned))
      .await
      .map_err(|e| anyhow::anyhow!("prepare the worker realm: {}", e.message))?;
    eval_bundle(vm, bundle, false).await.map_err(|e| {
      anyhow::anyhow!(
        "test bundle failed to load: {}",
        crate::bundle::format_error(bundle, &e)
      )
    })?;
    let expected = Registrations::of(planned);
    let (tests, fixture_sets) = count_registered(vm)
      .await
      .map_err(|e| anyhow::anyhow!("count the tests: {}", e.message))?;
    let registered = Registrations { tests, fixture_sets };
    if registered != expected {
      anyhow::bail!(
        "test registration is nondeterministic: collection saw {} tests and {} fixture sets, this worker \
         registered {} and {}; register tests and build `test.extend` / `mergeTests` chains unconditionally \
         at module top level",
        expected.tests,
        expected.fixture_sets,
        registered.tests,
        registered.fixture_sets
      );
    }
    Ok(())
  }

  /// Send this realm's `console.*` to `test_info`, until it is released.
  pub(crate) fn capture_console(&self, test_info: Arc<TestInfo>) {
    self.console.bind(test_info);
  }

  pub(crate) fn release_console(&self) {
    self.console.unbind();
  }

  /// The options of the worker's config, with `own` on top, and complete.
  pub(crate) fn use_options(&self, info: &TestInfo, own: Option<&serde_json::Value>) -> Arc<serde_json::Value> {
    let config = info.config_snapshot.as_ref();
    let mut known = self
      .config_use
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    let is_known = |known: &&mut ConfigUse| known.of.as_ref().map(Arc::as_ptr) == config.map(Arc::as_ptr);
    let known = if let Some(known) = known.as_mut().filter(is_known) {
      known
    } else {
      let options = config.map(|config| config.use_options.clone());
      let written = serde_json::Value::Object(options.unwrap_or_default());
      known.insert(ConfigUse {
        of: config.map(Arc::clone),
        completed: Arc::new(self.complete(written.clone())),
        written,
      })
    };
    match own {
      Some(own) => {
        let merged = ferrijs_test_runner::host::merge_use_options(Some(&known.written), Some(own));
        Arc::new(self.complete(merged))
      },
      None => Arc::clone(&known.completed),
    }
  }

  fn complete(&self, mut options: serde_json::Value) -> serde_json::Value {
    if let Some(options) = options.as_object_mut() {
      self.realm.complete_use(options);
    }
    options
  }

  #[must_use]
  pub fn vm_handle(&self) -> ferrijs::VmHandle {
    self.runtime.handle()
  }

  /// The realm's interrupt deadline, which the runner arms per test.
  #[must_use]
  pub fn deadline(&self) -> ferrijs::Deadline {
    self.runtime.deadline()
  }
}

/// A realm's interrupt deadline as the runner re-arms it, when a test asks
/// for more time (`test.slow()`, `testInfo.setTimeout()`).
pub(crate) struct RealmDeadline(pub(crate) ferrijs::Deadline);

impl ferrijs_test_runner::host::DeadlineControl for RealmDeadline {
  /// Zero is Playwright's word for no limit.
  fn arm(&self, timeout: std::time::Duration) {
    if timeout.is_zero() {
      self.0.disarm();
    } else {
      self.0.arm(timeout);
    }
  }

  fn disarm(&self) {
    self.0.disarm();
  }
}

/// One realm per worker index, owned by the plan that created it, so two
/// runs in one process never share or evict each other's realms.
pub struct SessionPool {
  realm: Arc<dyn RealmFactory>,
  bundle: Arc<CompiledModule>,
  planned: Arc<CollectedTests>,
  scripts: Vec<ScriptSource>,
  /// What tearing down the fixtures of a worker may take.
  teardown_limit: Option<std::time::Duration>,
  slots: DashMap<u32, Arc<OnceCell<Arc<JsTestSession>>>>,
  /// The realm of the collection, for the first worker that asks.
  spare: std::sync::Mutex<Option<JsTestSession>>,
}

impl SessionPool {
  /// Whether every file that the plan was made of is still what it was, for a host that
  /// keeps a plan to run it again.
  #[must_use]
  pub fn is_current(&self) -> bool {
    let scripts = self.scripts.iter().map(|script| &script.bundle);
    scripts
      .chain([&self.bundle])
      .all(|bundle| ferrijs_bundle::is_current(bundle))
  }

  pub(crate) fn settle_use(&self, options: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    let mut options = options?.clone();
    if let Some(options) = options.as_object_mut() {
      self.realm.settle_use(options);
    }
    Some(options)
  }

  pub(crate) fn script_globals(&self) -> &'static [&'static str] {
    self.realm.script_globals()
  }

  fn take_spare(&self) -> Option<JsTestSession> {
    let mut spare = self.spare.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    spare.take()
  }

  async fn make(&self) -> anyhow::Result<JsTestSession> {
    if let Some(spare) = self.take_spare() {
      if self.realm.keeps_collection() {
        return spare.follow(&self.planned).await;
      }
      spare.end.close_or_warn().await;
    }
    JsTestSession::load(&self.realm, &self.bundle, &self.planned).await
  }

  pub(crate) async fn get(
    self: &Arc<Self>,
    worker_index: u32,
    fixtures: &ferrijs_test_runner::FixturePool,
  ) -> Result<Arc<JsTestSession>, String> {
    let owner = fixtures
      .scope_root(ferrijs_test_runner::FixtureScope::Worker)
      .ok_or_else(|| "a test session needs a worker fixture scope".to_string())?;
    let cell = Arc::clone(
      &self
        .slots
        .entry(worker_index)
        .or_insert_with(|| Arc::new(OnceCell::new())),
    );
    cell
      .get_or_try_init(|| async {
        let session = Arc::new(self.make().await.map_err(|e| e.to_string())?);
        let key = format!("__js_session_{:p}", Arc::as_ptr(self));
        owner.inject(&key, Arc::clone(&session));
        let sessions = Arc::clone(self);
        owner.register_teardown(
          &key,
          Arc::clone(&session) as _,
          Arc::new(move |_| {
            let sessions = Arc::clone(&sessions);
            Box::pin(async move {
              let failures = sessions.teardown_worker(worker_index).await;
              if failures.is_empty() {
                Ok(())
              } else {
                Err(ferrijs_test_runner::model::TestFailure::msg(failures.join("\n")))
              }
            })
          }),
        );
        Ok::<_, String>(session)
      })
      .await
      .cloned()
  }

  /// Resume every suspended worker-scoped fixture and drop the realms.
  /// Call once after the run returns.
  pub async fn teardown(&self) {
    if let Some(spare) = self.take_spare() {
      spare.end.close_or_warn().await;
    }
    let workers: Vec<u32> = self.slots.iter().map(|entry| *entry.key()).collect();
    for worker in workers {
      for error in self.teardown_worker(worker).await {
        tracing::warn!(target: "ferrijs_test", worker, "worker fixture teardown failed: {error}");
      }
    }
  }

  /// Answers what failed.
  async fn teardown_worker(&self, worker: u32) -> Vec<String> {
    let Some((_, cell)) = self.slots.remove(&worker) else {
      return Vec::new();
    };
    let Some(session) = cell.get() else { return Vec::new() };
    let budget = crate::test_api::Budget {
      deadline: session.deadline(),
      limit: self.teardown_limit,
      cleans_up: true,
    };
    let torn_down = teardown_worker_fixtures_within(&session.vm_handle(), Some(budget)).await;
    let mut failures = match torn_down {
      Ok(failures) => failures.into_iter().map(|failure| failure.error.message).collect(),
      Err(error) => vec![error.message],
    };
    failures.extend(session.end.close().await.err());
    failures
  }
}

/// The compiled bundle and collection snapshot a plan is built from.
pub struct TsTestSource {
  pub bundle: Arc<CompiledModule>,
  pub collected: Arc<CollectedTests>,
  pub files: Vec<PathBuf>,
  pub scripts: Vec<ScriptSource>,
}

/// A plain script, which is compiled on its own: its top level is the body of one test, and
/// is not run when tests are collected.
#[derive(Clone)]
pub struct ScriptSource {
  pub file: PathBuf,
  pub bundle: Arc<CompiledModule>,
}

/// The files a plan is made of.
#[derive(Debug, Clone, Default)]
pub struct TestFiles {
  /// Those that declare tests.
  pub tests: Vec<PathBuf>,
  /// Those that are one test each. One that is among the test files as well is a script.
  pub scripts: Vec<PathBuf>,
}

impl From<Vec<PathBuf>> for TestFiles {
  fn from(tests: Vec<PathBuf>) -> Self {
    Self {
      tests,
      scripts: Vec::new(),
    }
  }
}

/// The JavaScript and TypeScript frontend: finds a project's test files,
/// bundles them, and turns them into a plan the runner executes.
pub struct JsFrontend {
  realm: Arc<dyn RealmFactory>,
  bundler: BundlerOptions,
  cache: BytecodeCache,
  /// What the last load took, for whoever wants to know.
  loads: Option<std::sync::Mutex<Option<LoadReport>>>,
}

impl JsFrontend {
  /// A frontend whose realms `realm` builds. Bundles are cached under the
  /// application name `app`.
  #[must_use]
  pub fn new(realm: Arc<dyn RealmFactory>, app: &str) -> Self {
    Self {
      realm,
      bundler: BundlerOptions::default(),
      cache: BytecodeCache::for_app(app),
      loads: None,
    }
  }

  /// Bundle with `options`: the host's virtual modules, aliases and
  /// tsconfig.
  #[must_use]
  pub fn with_bundler_options(mut self, options: BundlerOptions) -> Self {
    self.bundler = options;
    self
  }

  /// Keep bundles in `cache`, for a host that has one for what it bundles itself.
  #[must_use]
  pub fn with_cache(mut self, cache: BytecodeCache) -> Self {
    self.cache = cache;
    self
  }

  /// Time each module as the test files are loaded, for [`Self::load_report`]. A module that
  /// waits at its top level is then waited for before the next runs.
  #[must_use]
  pub fn with_load_report(mut self) -> Self {
    self.loads = Some(std::sync::Mutex::default());
    self
  }

  /// What the last [`Self::load`] or [`Self::plan`] took. `None` when it failed, before the
  /// first, and where [`Self::with_load_report`] did not ask for it.
  #[must_use]
  pub fn load_report(&self) -> Option<LoadReport> {
    let loads = self.loads.as_ref()?;
    loads.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
  }

  fn keep_report(&self, report: Option<LoadReport>) {
    if let Some(loads) = &self.loads {
      *loads.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = report;
    }
  }

  /// The test files `config` names, resolved against `cwd` (and
  /// `testDir` when set), with `testIgnore` and what a `.gitignore` names
  /// pruned. Playwright's default globs apply when the config names none.
  ///
  /// With projects, each has its own files, and these are those of all of
  /// them; the runner then gives each project only its own.
  #[must_use]
  pub fn discover(config: &TestConfig, cwd: &Path) -> Vec<PathBuf> {
    if config.projects.is_empty() {
      return files_of(config, cwd);
    }
    let mut files = Vec::new();
    for project in &config.projects {
      files.extend(files_of(&config.merge_project(project), cwd));
    }
    files.sort();
    files.dedup();
    files
  }

  /// Those of `files` that a run of `config` with `overrides` can have tests of. To compile
  /// and evaluate the others only to leave them out takes far longer than a small run does.
  /// All of them where a project depends on another, which runs whole.
  #[must_use]
  pub fn select(
    mut files: Vec<PathBuf>,
    config: &TestConfig,
    overrides: &ferrijs_test_runner::config::CliOverrides,
    cwd: &Path,
  ) -> Vec<PathBuf> {
    let is_chained = |project: &ProjectConfig| !project.dependencies.is_empty() || project.teardown.is_some();
    if config.projects.iter().any(is_chained) {
      return files;
    }
    if !overrides.test_files.is_empty() {
      let named = FileFilter::new(&overrides.test_files, cwd);
      // A line of no test file may be one of a module, which any of them may import.
      let is_of_a_test_file = |location: &TestLocation| {
        let file = FileFilter::new(std::slice::from_ref(&location.file), cwd);
        files.iter().any(|test| file.matches(test))
      };
      if overrides.locations.iter().all(is_of_a_test_file) {
        files.retain(|file| named.matches(file));
      }
    }
    if let Some(affected) = &overrides.affected_files {
      files.retain(|file| affected.contains(&ferrijs_test_runner::identity::comparable_path(file)));
    }
    files
  }

  /// Those of `files` that a file of `changed` reaches: it is one of them, or one of them
  /// imports it, however far away. [`files_changed_since`](crate::changed::files_changed_since)
  /// asks git for the files that have changed.
  ///
  /// # Errors
  ///
  /// When building a realm or bundling the files fails.
  pub async fn reached_by(
    &self,
    changed: &[PathBuf],
    files: &[PathBuf],
    config: &TestConfig,
    cwd: &Path,
  ) -> anyhow::Result<Vec<PathBuf>> {
    if changed.is_empty() || files.is_empty() {
      return Ok(Vec::new());
    }
    // For what it serves itself, which a bundle does not look for.
    let realm = JsTestSession::open(&self.realm)
      .await
      .map_err(|e| anyhow::anyhow!("build a realm: {}", e.message))?;
    let bundler = Bundler::new(
      self.bundler_options(config, cwd),
      Arc::clone(realm.runtime.registry()),
      self.cache.clone(),
    );
    let bundle = bundler.compile(files, cwd, BUNDLE_NAME).await;
    realm.end.close_or_warn().await;
    let bundle = bundle.map_err(|e| anyhow::anyhow!("bundle test files: {}", e.message))?;
    Ok(crate::changed::reached(files, changed, &bundle))
  }

  fn bundler_options(&self, config: &TestConfig, cwd: &Path) -> BundlerOptions {
    let options = self.bundler.clone();
    match &config.tsconfig {
      Some(tsconfig) => options.with_tsconfig(Some(tsconfig), cwd),
      None => options,
    }
  }

  /// Discover, bundle and collect: everything up to translation. `None`
  /// when no test file matches.
  ///
  /// # Errors
  ///
  /// When bundling, building the collection realm, or evaluating the
  /// bundle fails.
  pub async fn load(&self, config: &TestConfig, cwd: &Path) -> anyhow::Result<Option<TsTestSource>> {
    self.load_files(Self::discover(config, cwd), config, cwd).await
  }

  /// [`Self::load`] for `files` and no others, whatever `config` names.
  ///
  /// # Errors
  ///
  /// As [`Self::load`].
  pub async fn load_files(
    &self,
    files: impl Into<TestFiles>,
    config: &TestConfig,
    cwd: &Path,
  ) -> anyhow::Result<Option<TsTestSource>> {
    let Some((source, collection)) = self.collect(files.into(), config, cwd).await? else {
      return Ok(None);
    };
    collection.end.close_or_warn().await;
    Ok(Some(source))
  }

  /// [`Self::load_files`], with the realm that the tests were collected in.
  async fn collect(
    &self,
    TestFiles { mut tests, scripts }: TestFiles,
    config: &TestConfig,
    cwd: &Path,
  ) -> anyhow::Result<Option<(TsTestSource, JsTestSession)>> {
    tests.retain(|file| !scripts.contains(file));
    if tests.is_empty() && scripts.is_empty() {
      return Ok(None);
    }
    let collection = JsTestSession::open(&self.realm)
      .await
      .map_err(|e| anyhow::anyhow!("build the collection realm: {}", e.message))?;
    let files = TestFiles { tests, scripts };
    match self.load_in(&collection.runtime, files, config, cwd).await {
      Ok(source) => Ok(Some((source, collection))),
      Err(error) => {
        collection.end.close_or_warn().await;
        Err(error)
      },
    }
  }

  async fn load_in(
    &self,
    collection: &ferrijs::Runtime,
    files: TestFiles,
    config: &TestConfig,
    cwd: &Path,
  ) -> anyhow::Result<TsTestSource> {
    let mut options = self.bundler_options(config, cwd);
    // A realm has one copy of a module, whichever bundle brought it, so it has to have the
    // exports that the others use.
    if files.scripts.len() + usize::from(!files.tests.is_empty()) > 1 {
      options.prune_unused_exports = false;
    }
    let bundler = Bundler::new(options, Arc::clone(collection.registry()), self.cache.clone());
    self.keep_report(None);
    let mut stats = None;
    let bundle = if files.tests.is_empty() {
      bundler.compile_source("export {};\n", BUNDLE_NAME, None).await
    } else if self.loads.is_some() {
      let started = std::time::Instant::now();
      let compiled = bundler.compile_with_stats(&files.tests, cwd, BUNDLE_NAME);
      compiled.map(|(bundle, counted)| {
        stats = Some((started.elapsed(), counted));
        bundle
      })
    } else {
      bundler.compile(&files.tests, cwd, BUNDLE_NAME).await
    };
    let bundle = Arc::new(bundle.map_err(|e| anyhow::anyhow!("bundle test files: {}", e.message))?);
    let scripts = compile_scripts(&bundler, files.scripts, cwd).await?;
    let vm = collection.handle();
    let times = eval_bundle(&vm, &bundle, stats.is_some()).await.map_err(|e| {
      anyhow::anyhow!(
        "test bundle failed to load: {}",
        crate::bundle::format_error(&bundle, &e)
      )
    })?;
    if let Some((took, stats)) = &stats {
      self.keep_report(Some(crate::loads::report(&files.tests, &bundle, *took, stats, &times)));
    }
    let collected = collect_tests(&vm)
      .await
      .map_err(|e| anyhow::anyhow!("collect tests: {}", e.message))?;
    Ok(TsTestSource {
      bundle,
      collected: Arc::new(collected),
      files: files.tests,
      scripts,
    })
  }

  /// Discover, bundle, collect and translate: the plan to hand the runner,
  /// and the session pool to tear down after it.
  ///
  /// # Errors
  ///
  /// As [`Self::load`], and when the collected tests cannot be translated.
  pub async fn plan(&self, config: &TestConfig, cwd: &Path) -> anyhow::Result<Option<(TestPlan, Arc<SessionPool>)>> {
    self.plan_files(Self::discover(config, cwd), config, cwd).await
  }

  /// [`Self::plan`] for `files` and no others: those of one project, say, for
  /// [`TestRunner::set_project_plans`](ferrijs_test_runner::runner::TestRunner::set_project_plans).
  ///
  /// # Errors
  ///
  /// As [`Self::plan`].
  pub async fn plan_files(
    &self,
    files: impl Into<TestFiles>,
    config: &TestConfig,
    cwd: &Path,
  ) -> anyhow::Result<Option<(TestPlan, Arc<SessionPool>)>> {
    let Some((source, collection)) = self.collect(files.into(), config, cwd).await? else {
      return Ok(None);
    };
    let spare = if self.realm.keeps_collection() {
      Some(collection)
    } else {
      collection.end.close_or_warn().await;
      None
    };
    let pool = Arc::new(SessionPool {
      realm: Arc::clone(&self.realm),
      bundle: Arc::clone(&source.bundle),
      planned: Arc::clone(&source.collected),
      scripts: source.scripts.clone(),
      teardown_limit: (config.timeout > 0).then(|| std::time::Duration::from_millis(config.timeout)),
      slots: DashMap::new(),
      spare: std::sync::Mutex::new(spare),
    });
    let plan = translate_tests(&source, config, cwd, &pool)?;
    Ok(Some((plan, pool)))
  }
}

/// Each under a name of its own, which is how a position in it finds its file.
async fn compile_scripts(bundler: &Bundler, files: Vec<PathBuf>, cwd: &Path) -> anyhow::Result<Vec<ScriptSource>> {
  let name = |index: usize| format!("ferrijs-script-{index}.js");
  let jobs = files.iter().enumerate();
  let jobs = jobs.map(|(index, file)| CompileJob::new(vec![file.clone()], cwd, name(index)));
  let Ok(compiled) = bundler.compile_many(jobs.collect(), 0).await else {
    // Which of them it was, that error does not always say.
    let mut compiled = Vec::with_capacity(files.len());
    for (index, file) in files.into_iter().enumerate() {
      let bundle = bundler.compile(std::slice::from_ref(&file), cwd, &name(index)).await;
      let bundle = bundle.map_err(|e| anyhow::anyhow!("bundle the script {}: {}", file.display(), e.message))?;
      compiled.push(ScriptSource {
        file,
        bundle: Arc::new(bundle),
      });
    }
    return Ok(compiled);
  };
  let scripts = files.into_iter().zip(compiled).map(|(file, bundle)| ScriptSource {
    file,
    bundle: Arc::new(bundle),
  });
  Ok(scripts.collect())
}

/// The extensions Playwright collects a test file by.
const TEST_EXTENSIONS: &[&str] = &[
  "js", "ts", "mjs", "mts", "cjs", "cts", "jsx", "tsx", "mjsx", "mtsx", "cjsx", "ctsx",
];

fn has_test_extension(file: &Path) -> bool {
  file
    .extension()
    .and_then(|e| e.to_str())
    .is_some_and(|e| TEST_EXTENSIONS.contains(&e))
}

/// The test files of one project.
fn files_of(config: &TestConfig, cwd: &Path) -> Vec<PathBuf> {
  let base = config
    .test_dir
    .as_ref()
    .map_or_else(|| cwd.to_path_buf(), |dir| cwd.join(dir));
  let test_match = if config.test_match.is_empty() {
    FileMatcher::new(DEFAULT_TEST_MATCH)
  } else {
    FileMatcher::new(&config.test_match)
  };
  let test_ignore = FileMatcher::new(&config.test_ignore);
  let git = config.respects_git_ignore().then(|| GitIgnore::below(&base));
  let is_left_out = |path: &Path, is_folder: bool| {
    (is_folder && test_ignore.covers(path)) || git.as_ref().is_some_and(|git| git.ignores(path, is_folder))
  };
  let mut files = Vec::new();
  collect_files(&base, &is_left_out, &mut files);
  files.retain(|file| has_test_extension(file) && !test_ignore.matches(file) && test_match.matches(file));
  files
}

/// Every file under `dir`, in name order, as Playwright's `collectFiles`
/// walks it: `node_modules` is never entered, so a project's
/// dependencies cost nothing however many files they hold.
fn collect_files(dir: &Path, is_left_out: &impl Fn(&Path, bool) -> bool, files: &mut Vec<PathBuf>) {
  let Ok(read) = std::fs::read_dir(dir) else { return };
  let mut entries: Vec<_> = read.flatten().collect();
  entries.sort_by_key(std::fs::DirEntry::file_name);
  for entry in entries {
    let Ok(kind) = entry.file_type() else { continue };
    let path = entry.path();
    if kind.is_dir() {
      let name = entry.file_name();
      if name != "node_modules" && name != ".git" && !is_left_out(&path, true) {
        collect_files(&path, is_left_out, files);
      }
    } else if kind.is_file() && !is_left_out(&path, false) {
      files.push(path);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn entry(level: ConsoleLevel, message: &str) -> ConsoleEntry {
    ConsoleEntry {
      level,
      message: message.to_string(),
      ts_ms: 0,
    }
  }

  #[test]
  fn console_output_goes_to_the_test_that_printed_it() {
    let console = TestConsole::default();
    let test_info = Arc::new(TestInfo::new_anonymous());
    let output = Arc::clone(&test_info.output);

    console.emit(&entry(ConsoleLevel::Log, "module top level"));
    console.bind(Arc::clone(&test_info));
    console.emit(&entry(ConsoleLevel::Log, "hello"));
    console.emit(&entry(ConsoleLevel::Warn, "careful"));
    console.emit(&entry(ConsoleLevel::Error, "boom"));
    console.unbind();
    console.emit(&entry(ConsoleLevel::Log, "after the test"));

    let held = output.lock().expect("output");
    assert_eq!(held.stdout, "hello\n");
    assert_eq!(held.stderr, "careful\nboom\n", "warnings and errors are stderr");
  }
}
