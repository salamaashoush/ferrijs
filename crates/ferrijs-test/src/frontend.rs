//! Turning test files into a plan and running it: discovery, one bundle
//! compiled to bytecode, a collection realm that snapshots registrations,
//! and one realm per worker that runs bodies by index.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dashmap::DashMap;
use ferrijs::js::{Ctx, Object, Value};
use ferrijs::modules::{ModuleRegistry, NativeModule};
use ferrijs::{ConsoleEntry, ConsoleLevel, ConsoleOptions, ConsoleSink, Extension, ScriptError};
use ferrijs_bundle::{Bundler, BundlerOptions, BytecodeCache, CompiledModule};
use ferrijs_test_runner::config::TestConfig;
use ferrijs_test_runner::discovery::FileMatcher;
use ferrijs_test_runner::git_ignore::GitIgnore;
use ferrijs_test_runner::model::{TestInfo, TestPlan};
use tokio::sync::OnceCell;

use crate::host::TestApi;
use crate::test_api::{CollectedTests, Interrupt, collect_tests, count_registered, follow_plan};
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
struct TestModule;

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
  fn members<'js>(ctx: &Ctx<'js>) -> ferrijs::js::Result<Object<'js>> {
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
}

impl TestExtension {
  /// With what `host` adds to the test API.
  #[must_use]
  pub fn new(host: Arc<dyn RealmFactory>) -> Self {
    Self { host }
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
    crate::expect_api::install_expect(ctx)?;
    let _ = ctx.store_userdata(HostExports(self.host.test_exports()));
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
  target: std::sync::Mutex<Option<Arc<TestInfo>>>,
}

impl std::fmt::Debug for TestConsole {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("TestConsole").finish_non_exhaustive()
  }
}

impl TestConsole {
  fn bind(&self, test_info: Arc<TestInfo>) {
    if let Ok(mut target) = self.target.lock() {
      *target = Some(test_info);
    }
  }

  fn unbind(&self) {
    if let Ok(mut target) = self.target.lock() {
      *target = None;
    }
  }
}

impl ConsoleSink for TestConsole {
  fn emit(&self, entry: &ConsoleEntry) {
    let Ok(target) = self.target.lock() else { return };
    let Some(test_info) = target.as_ref() else { return };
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

/// Build a realm from the host's factory with the test surface and
/// `console`'s sink.
async fn build_realm(
  realm: &Arc<dyn RealmFactory>,
  console: Option<Arc<TestConsole>>,
  interrupt: Interrupt,
) -> Result<ferrijs::Runtime, ScriptError> {
  let builder = realm.builder().extension(TestExtension::new(Arc::clone(realm)));
  let of_host = builder.uncaught_hook();
  let mut builder = builder.fail_on_unhandled_rejection(true).on_uncaught(move |error| {
    let Err(error) = interrupt.raise(error) else { return };
    if let Some(hears) = &of_host {
      hears(error);
    } else {
      tracing::warn!(target: "ferrijs_test", "uncaught between tests: {}", error.message);
    }
  });
  if let Some(console) = console {
    builder = builder.console(ConsoleOptions {
      sink: Some(console as Arc<dyn ConsoleSink>),
      ..ConsoleOptions::default()
    });
  }
  builder.build().await
}

/// Evaluate `bundle` in the realm `vm` drives, staging any multi-file
/// `ModuleGraph` and registering its source map first so every import links
/// natively and every error names the authored file.
async fn eval_bundle(vm: &ferrijs::VmHandle, bundle: &CompiledModule) -> Result<(), ScriptError> {
  let bytecode = Arc::clone(&bundle.bytecode);
  let graph = bundle.graph.clone();
  let label = bundle.module_name.clone();
  let mapper = bundle.mapper();
  ferrijs::vm_with!(vm => |ctx| {
    if let Some(graph) = &graph {
      ferrijs::modules::stage_graph(&ctx, graph);
    }
    ferrijs::source_map::register_bundle(&ctx, mapper);
    ferrijs::eval_bytecode(&ctx, &bytecode, &label).await.map(drop)
  })
  .await?
}

/// One worker's realm with the test bundle evaluated in it.
pub struct JsTestSession {
  runtime: ferrijs::Runtime,
  console: Arc<TestConsole>,
  /// The `use` block of the worker's config, which most tests add nothing to.
  config_use: std::sync::OnceLock<Arc<serde_json::Value>>,
}

impl JsTestSession {
  /// Build the worker realm and evaluate the bundle. The registrations are
  /// checked against the collection pass: a mismatch means test files
  /// register nondeterministically (inside conditionals on ambient state),
  /// which would desync body indices from the plan.
  async fn load(
    realm: &Arc<dyn RealmFactory>,
    bundle: &CompiledModule,
    planned: &Arc<CollectedTests>,
  ) -> anyhow::Result<Self> {
    let console = Arc::new(TestConsole::default());
    let interrupt = Interrupt::default();
    let runtime = build_realm(realm, Some(Arc::clone(&console)), interrupt.clone())
      .await
      .map_err(|e| anyhow::anyhow!("build the worker realm: {}", e.message))?;
    let vm = runtime.handle();
    follow_plan(&vm, Arc::clone(planned), interrupt)
      .await
      .map_err(|e| anyhow::anyhow!("prepare the worker realm: {}", e.message))?;
    eval_bundle(&vm, bundle).await.map_err(|e| {
      anyhow::anyhow!(
        "test bundle failed to load: {}",
        crate::bundle::format_error(bundle, &e)
      )
    })?;
    let expected = Registrations::of(planned);
    let (tests, fixture_sets) = count_registered(&vm)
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
    Ok(Self {
      runtime,
      console,
      config_use: std::sync::OnceLock::new(),
    })
  }

  /// Send this realm's `console.*` to `test_info`, until it is released.
  pub(crate) fn capture_console(&self, test_info: Arc<TestInfo>) {
    self.console.bind(test_info);
  }

  pub(crate) fn release_console(&self) {
    self.console.unbind();
  }

  /// The options of the worker's config, with `own` on top.
  pub(crate) fn use_options(&self, info: &TestInfo, own: Option<&serde_json::Value>) -> Arc<serde_json::Value> {
    let of_config = self.config_use.get_or_init(|| {
      let options = info.config_snapshot.as_ref().map(|config| config.use_options.clone());
      Arc::new(serde_json::Value::Object(options.unwrap_or_default()))
    });
    match own {
      Some(own) => Arc::new(ferrijs_test_runner::host::merge_use_options(Some(of_config), Some(own))),
      None => Arc::clone(of_config),
    }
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
  slots: DashMap<u32, Arc<OnceCell<Arc<JsTestSession>>>>,
}

impl SessionPool {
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
        let session = Arc::new(
          JsTestSession::load(&self.realm, &self.bundle, &self.planned)
            .await
            .map_err(|e| e.to_string())?,
        );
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
    // Nothing runs any more in a realm that was halted.
    let Some(session) = cell.get().filter(|session| !session.deadline().force_halted()) else {
      return Vec::new();
    };
    match crate::test_api::teardown_worker_fixtures(&session.vm_handle()).await {
      Ok(failures) => failures.into_iter().map(|failure| failure.error.message).collect(),
      Err(error) => vec![error.message],
    }
  }
}

/// The compiled bundle and collection snapshot a plan is built from.
pub struct TsTestSource {
  pub bundle: Arc<CompiledModule>,
  pub collected: Arc<CollectedTests>,
  pub files: Vec<PathBuf>,
}

/// The JavaScript and TypeScript frontend: finds a project's test files,
/// bundles them, and turns them into a plan the runner executes.
pub struct JsFrontend {
  realm: Arc<dyn RealmFactory>,
  bundler: BundlerOptions,
  cache: BytecodeCache,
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
    }
  }

  /// Bundle with `options`: the host's virtual modules, aliases and
  /// tsconfig.
  #[must_use]
  pub fn with_bundler_options(mut self, options: BundlerOptions) -> Self {
    self.bundler = options;
    self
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
    files: Vec<PathBuf>,
    config: &TestConfig,
    cwd: &Path,
  ) -> anyhow::Result<Option<TsTestSource>> {
    if files.is_empty() {
      return Ok(None);
    }
    // The collection realm is built exactly as a worker's is: a realm that
    // differs is how the two come to disagree about what was registered.
    let collection = build_realm(&self.realm, None, Interrupt::default())
      .await
      .map_err(|e| anyhow::anyhow!("build the collection realm: {}", e.message))?;
    let mut options = self.bundler.clone();
    if let Some(tsconfig) = &config.tsconfig {
      options = options.with_tsconfig(Some(tsconfig), cwd);
    }
    let bundler = Bundler::new(options, Arc::clone(collection.registry()), self.cache.clone());
    let bundle = Arc::new(
      bundler
        .compile(&files, cwd, BUNDLE_NAME)
        .await
        .map_err(|e| anyhow::anyhow!("bundle test files: {}", e.message))?,
    );
    let vm = collection.handle();
    eval_bundle(&vm, &bundle).await.map_err(|e| {
      anyhow::anyhow!(
        "test bundle failed to load: {}",
        crate::bundle::format_error(&bundle, &e)
      )
    })?;
    let collected = collect_tests(&vm)
      .await
      .map_err(|e| anyhow::anyhow!("collect tests: {}", e.message))?;
    Ok(Some(TsTestSource {
      bundle,
      collected: Arc::new(collected),
      files,
    }))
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
    files: Vec<PathBuf>,
    config: &TestConfig,
    cwd: &Path,
  ) -> anyhow::Result<Option<(TestPlan, Arc<SessionPool>)>> {
    let Some(source) = self.load_files(files, config, cwd).await? else {
      return Ok(None);
    };
    let pool = Arc::new(SessionPool {
      realm: Arc::clone(&self.realm),
      bundle: Arc::clone(&source.bundle),
      planned: Arc::clone(&source.collected),
      slots: DashMap::new(),
    });
    let plan = translate_tests(&source, config, cwd, &pool)?;
    Ok(Some((plan, pool)))
  }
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
