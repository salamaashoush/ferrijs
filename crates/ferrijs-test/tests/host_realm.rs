//! What a host has of the realms of its tests: their end, plain scripts, and tests it goes
//! through itself.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrijs::js::{CatchResultExt, Function, MaybePromise, Object, This, Value};
use ferrijs_test::test_api::{RealmTest, Thrown, current_test, fixture_set_of, teardown_worker_fixtures};
use ferrijs_test::{
  HostFixture, JsFrontend, Realm, RealmFactory, SessionPool, TestApi, TestConsole, TestExtension, TestFiles,
};
use ferrijs_test_runner::config::{CliOverrides, ReporterConfig, TestConfig};
use ferrijs_test_runner::dispatcher::TestAssignment;
use ferrijs_test_runner::exit;
use ferrijs_test_runner::fixture::FixtureScope;
use ferrijs_test_runner::host::{DeadlineControl, FixtureDefs, InfoBridge, SourceMap, TestWorldData};
use ferrijs_test_runner::model::{TestInfo, TestOutcome, TestStatus};
use ferrijs_test_runner::reporter::{Reporter, ReporterEvent};
use ferrijs_test_runner::runner::TestRunner;
use ferrijs_test_runner::worker::WarmWorker;

#[derive(Clone, Debug, Default)]
struct Acme {
  opened: Arc<AtomicU32>,
  closed: Arc<AtomicU32>,
  refuses_to_close: bool,
}

impl Acme {
  fn counts(&self) -> (u32, u32) {
    (self.opened.load(Ordering::SeqCst), self.closed.load(Ordering::SeqCst))
  }
}

impl RealmFactory for Acme {
  fn builder(&self) -> ferrijs::Builder {
    ferrijs::Runtime::builder()
  }

  fn realm(&self) -> Realm {
    self.opened.fetch_add(1, Ordering::SeqCst);
    let (closed, refuses) = (Arc::clone(&self.closed), self.refuses_to_close);
    Realm::new(self.builder()).on_close(move || async move {
      tokio::time::sleep(Duration::from_millis(5)).await;
      closed.fetch_add(1, Ordering::SeqCst);
      if refuses {
        Err("a process is left".to_owned())
      } else {
        Ok(())
      }
    })
  }

  fn script_globals(&self) -> &'static [&'static str] {
    &["page"]
  }

  fn install_test(&self, api: &TestApi<'_, '_>) -> ferrijs::js::Result<()> {
    let options: Object<'_> = api.ctx().eval("({ locale: ['en-US', { option: true }] })")?;
    api.add_fixtures(&options)?;
    api.add_fixture(HostFixture {
      name: "page",
      scope: FixtureScope::Test,
      each_test: false,
      is_step: false,
      takes: &["locale"],
      needs: &[],
      make: |request| {
        Box::pin(async move {
          let page = Object::new(request.ctx.clone())?;
          page.set("locale", request.fixtures.get::<_, Value<'_>>("locale")?)?;
          Ok(page.into_value())
        })
      },
    })?;
    api.add_fixture(HostFixture {
      name: "engine",
      scope: FixtureScope::Worker,
      each_test: true,
      is_step: false,
      takes: &[],
      needs: &[],
      make: |request| {
        Box::pin(async move {
          let globals = request.ctx.globals();
          let engine = match globals.get::<_, Option<Object<'_>>>("theEngine")? {
            Some(engine) => engine,
            None => Object::new(request.ctx.clone())?,
          };
          engine.set("locale", request.use_options["locale"].as_str())?;
          engine.set("made", engine.get::<_, Option<u32>>("made")?.unwrap_or(0) + 1)?;
          globals.set("theEngine", engine.clone())?;
          Ok(engine.into_value())
        })
      },
    })
  }

  fn settle_use(&self, options: &mut serde_json::Map<String, serde_json::Value>) {
    let Some(all) = options.get("contextOptions").and_then(|all| all.as_object()).cloned() else {
      return;
    };
    for (name, value) in all {
      options.entry(name).or_insert(value);
    }
  }
}

#[derive(Clone, Default)]
struct Outcomes(Arc<Mutex<Vec<Arc<TestOutcome>>>>);

#[async_trait::async_trait]
impl Reporter for Outcomes {
  async fn on_event(&mut self, event: &ReporterEvent) {
    if let ReporterEvent::TestFinished { outcome } = event {
      self.0.lock().unwrap().push(Arc::clone(outcome));
    }
  }
}

fn config(dir: &Path) -> TestConfig {
  TestConfig {
    test_dir: Some(dir.display().to_string()),
    config_dir: Some(dir.to_path_buf()),
    output_dir: dir.join("test-results"),
    workers: Some(1),
    retries: 1.into(),
    reporter: vec![ReporterConfig::named("empty")],
    ..TestConfig::default()
  }
}

fn write(dir: &Path, files: &[(&str, &str)]) -> Vec<PathBuf> {
  let write = |(name, text): &(&str, &str)| {
    std::fs::write(dir.join(name), text).unwrap();
    dir.join(name)
  };
  files.iter().map(write).collect()
}

async fn run(host: &Acme, dir: &Path, files: TestFiles) -> (i32, Vec<Arc<TestOutcome>>, Arc<SessionPool>) {
  let frontend = JsFrontend::new(Arc::new(host.clone()), "ferrijs-test-host");
  let config = config(dir);
  let (plan, sessions) = frontend.plan_files(files, &config, dir).await.unwrap().unwrap();
  let outcomes = Outcomes::default();
  let mut runner = TestRunner::new(config, CliOverrides::default());
  runner.add_reporter(Box::new(outcomes.clone()));
  let code = Box::pin(runner.run(plan)).await;
  sessions.teardown().await;
  let outcomes = outcomes.0.lock().unwrap().clone();
  (code, outcomes, sessions)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_fixture_takes_what_a_suite_makes_of_an_option() {
  let dir = tempfile::tempdir().unwrap();
  let spec = r#"
import { test, expect } from "ferrijs/test";
test("as it is", ({ page }) => { expect(page.locale).toBe("en-US") });
const german = test.extend({ locale: async ({}, use) => { await use("de-DE") } });
german("overridden", ({ page }) => { expect(page.locale).toBe("de-DE") });
"#;
  let files = write(dir.path(), &[("a.test.ts", spec)]);
  let (code, outcomes, _) = Box::pin(run(&Acme::default(), dir.path(), files.into())).await;
  assert_eq!((code, outcomes.len()), (exit::PASSED, 2), "{outcomes:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fixture_of_the_worker_may_take_one_that_each_test_has_anew() {
  let dir = tempfile::tempdir().unwrap();
  let spec = r#"
import { test as base, expect } from "ferrijs/test";
let logins = 0;
const test = base.extend<{}, { login: any }>({
  login: [async ({ engine }, use) => { await use({ engine, count: ++logins }) }, { scope: "worker" }],
});
test.describe.configure({ mode: "default" });
test("plain", ({ engine, login }) => {
  expect([engine.locale ?? null, engine.made, login.count]).toEqual([null, 1, 1]);
});
test.describe(() => {
  test.use({ contextOptions: { locale: "it-IT" } });
  test.beforeAll(({ engine }) => { expect(engine.locale).toBe("it-IT") });
  test("settled", ({ engine, login, locale }) => {
    expect([engine.locale, locale, login.count]).toEqual(["it-IT", "it-IT", 1]);
    expect(engine.made).toBeGreaterThan(1);
    expect(login.engine).toBe(engine);
  });
  test.describe(() => {
    test.use({ locale: "de-DE" });
    test("its own", ({ engine, page }) => {
      expect([engine.locale, page.locale]).toEqual(["de-DE", "de-DE"]);
    });
  });
});
"#;
  let files = write(dir.path(), &[("a.test.ts", spec)]);
  let (code, outcomes, _) = Box::pin(run(&Acme::default(), dir.path(), files.into())).await;
  let errors: Vec<_> = outcomes.iter().flat_map(|outcome| &outcome.errors).collect();
  assert_eq!((code, outcomes.len()), (exit::PASSED, 3), "{errors:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_warm_worker_has_the_options_of_the_config_it_goes_on_under() {
  let dir = tempfile::tempdir().unwrap();
  let spec = "import { test, expect } from 'ferrijs/test';\n\
    test('it', ({ locale }) => { expect(locale).toBe('it-IT') });\n\
    test('de', ({ locale }) => { expect(locale).toBe('de-DE') });\n";
  let files = write(dir.path(), &[("a.test.ts", spec)]);
  let frontend = JsFrontend::new(Arc::new(Acme::default()), "ferrijs-test-host");
  let under = |locale: &str| {
    let options = serde_json::json!({ "locale": locale });
    Arc::new(TestConfig {
      use_options: options.as_object().unwrap().clone(),
      ..config(dir.path())
    })
  };
  let first = under("it-IT");
  let (plan, sessions) = frontend.plan_files(files, &first, dir.path()).await.unwrap().unwrap();
  let made = WarmWorker::new(0, &first, FixtureDefs::default(), None, None, None);
  let mut worker = made.unwrap();
  for (test, config) in plan.suites[0].tests.iter().zip([first, under("de-DE")]) {
    worker.set_config(&config).unwrap();
    let test = TestAssignment {
      test: test.clone(),
      attempt: 1,
      scope: Arc::clone(&plan.suites[0].scope),
    };
    let ran = Box::pin(worker.run_test(&test)).await;
    assert_eq!(ran.outcome.status, TestStatus::Passed, "{:?}", ran.outcome.error);
  }
  assert_eq!(Box::pin(worker.shut_down()).await, [""; 0]);
  sessions.teardown().await;
}

struct Completing;

impl RealmFactory for Completing {
  fn builder(&self) -> ferrijs::Builder {
    ferrijs::Runtime::builder()
  }

  fn install_test(&self, api: &TestApi<'_, '_>) -> ferrijs::js::Result<()> {
    let options = "({ locale: ['en-US', { option: true }], zone: ['UTC', { option: true }],\
      contextOptions: [{}, { option: true }] })";
    api.add_fixtures(&api.ctx().eval::<Object<'_>, _>(options)?)
  }

  fn complete_use(&self, options: &mut serde_json::Map<String, serde_json::Value>) {
    let all = options.get("contextOptions").and_then(|all| all.as_object()).cloned();
    for (name, value) in all.unwrap_or_default() {
      options.entry(name).or_insert(value);
    }
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn options_are_completed_once_every_layer_is_there() {
  let dir = tempfile::tempdir().unwrap();
  let spec = r#"
import { test, expect } from "ferrijs/test";
test("of the config", ({ locale, zone }) => {
  expect([locale, zone]).toEqual(["de-DE", "of config"]);
  expect(test.info().project.use.zone).toBeUndefined();
});
test.describe(() => {
  test.use({ contextOptions: { locale: "it-IT", zone: "of suite" } });
  test("a name of any layer comes first", ({ locale, zone }) => {
    expect([locale, zone]).toEqual(["de-DE", "of suite"]);
  });
});
test.describe(() => {
  test.use({ contextOptions: { other: 1 } });
  test("a later one replaces it whole", ({ zone }) => { expect(zone).toBe("UTC") });
});
test.describe(() => {
  test.use({ zone: "named" });
  test("its own name", ({ zone }) => { expect(zone).toBe("named") });
});
test("the config is as it was", ({ zone }) => { expect(zone).toBe("of config") });
"#;
  let files = write(dir.path(), &[("a.test.ts", spec)]);
  let options = serde_json::json!({ "locale": "de-DE", "contextOptions": { "zone": "of config" } });
  let config = TestConfig {
    use_options: options.as_object().unwrap().clone(),
    ..config(dir.path())
  };
  let frontend = JsFrontend::new(Arc::new(Completing), "ferrijs-test-host");
  let (plan, sessions) = frontend.plan_files(files, &config, dir.path()).await.unwrap().unwrap();
  let outcomes = Outcomes::default();
  let mut runner = TestRunner::new(config, CliOverrides::default());
  runner.add_reporter(Box::new(outcomes.clone()));
  let code = Box::pin(runner.run(plan)).await;
  sessions.teardown().await;
  let outcomes = outcomes.0.lock().unwrap();
  let errors: Vec<_> = outcomes.iter().flat_map(|outcome| &outcome.errors).collect();
  assert_eq!((code, outcomes.len()), (exit::PASSED, 5), "{errors:?}");
}

/// Lets the collection's realm go on as a worker's until it is told not to.
#[derive(Clone, Debug, Default)]
struct Keeping {
  acme: Acme,
  changed: Arc<std::sync::atomic::AtomicBool>,
  printed: Arc<Mutex<Vec<String>>>,
}

impl ferrijs::ConsoleSink for Keeping {
  fn emit(&self, entry: &ferrijs::ConsoleEntry) {
    self.printed.lock().unwrap().push(entry.message.clone());
  }
}

impl RealmFactory for Keeping {
  fn builder(&self) -> ferrijs::Builder {
    self.acme.builder().console(ferrijs::ConsoleOptions {
      sink: Some(Arc::new(self.clone())),
      ..ferrijs::ConsoleOptions::default()
    })
  }

  fn realm(&self) -> Realm {
    self.acme.opened.fetch_add(1, Ordering::SeqCst);
    let closed = Arc::clone(&self.acme.closed);
    Realm::new(self.builder()).on_close(move || async move {
      closed.fetch_add(1, Ordering::SeqCst);
      Ok(())
    })
  }

  fn keeps_collection(&self) -> bool {
    !self.changed.load(Ordering::SeqCst)
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_realm_of_the_collection_is_the_first_workers_if_the_host_says_so() {
  let spec = "import { test, expect } from 'ferrijs/test';\n\
    console.log('collecting');\n\
    let turns = 0;\n\
    const mine = test.extend({ own: [async ({}, use) => { await use(++turns) }, { scope: 'worker' }] });\n\
    mine('one', ({ own }) => { expect(own).toBe(1); console.log('in a test') });\n\
    mine('two', ({ own }) => { expect([own, turns]).toEqual([1, 1]) });\n";
  for (is_changed, realms) in [(false, 1), (true, 2)] {
    let dir = tempfile::tempdir().unwrap();
    let files = write(dir.path(), &[("a.test.js", spec)]);
    let host = Keeping::default();
    let frontend = JsFrontend::new(Arc::new(host.clone()), "ferrijs-test-host");
    let config = config(dir.path());
    let (plan, sessions) = frontend.plan_files(files, &config, dir.path()).await.unwrap().unwrap();
    assert_eq!(host.acme.counts(), (1, 0), "it is kept");
    host.changed.store(is_changed, Ordering::SeqCst);
    let outcomes = Outcomes::default();
    let mut runner = TestRunner::new(config, CliOverrides::default());
    runner.add_reporter(Box::new(outcomes.clone()));
    let code = Box::pin(runner.run(plan)).await;
    assert_eq!(code, exit::PASSED, "{:?}", outcomes.0.lock().unwrap());
    sessions.teardown().await;
    assert_eq!(host.acme.counts(), (realms, realms));
    assert_eq!(
      *host.printed.lock().unwrap(),
      ["collecting"],
      "a test's output is its own"
    );
    let one = Arc::clone(&outcomes.0.lock().unwrap()[0]);
    assert_eq!(one.stdout, "in a test\n");
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_that_never_runs_closes_the_realm_it_kept() {
  let dir = tempfile::tempdir().unwrap();
  let files = write(
    dir.path(),
    &[("a.test.js", "import { test } from 'ferrijs/test'; test('a', () => {});")],
  );
  let host = Keeping::default();
  let frontend = JsFrontend::new(Arc::new(host.clone()), "ferrijs-test-host");
  let config = config(dir.path());
  let (_, sessions) = frontend.plan_files(files, &config, dir.path()).await.unwrap().unwrap();
  sessions.teardown().await;
  assert_eq!(host.acme.counts(), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_scripts_run_beside_test_files() {
  let dir = tempfile::tempdir().unwrap();
  let shared = "export const one = 1;\nexport const two = 2;\n";
  write(dir.path(), &[("shared.ts", shared)]);
  let tests = write(
    dir.path(),
    &[(
      "a.test.ts",
      "import { test, expect } from 'ferrijs/test';\nimport { one } from './shared';\n\
       test('declared', () => { expect(one).toBe(1); expect(typeof page).toBe('undefined') });\n",
    )],
  );
  let scripts = write(
    dir.path(),
    &[
      (
        "visit.script.ts",
        "import { two } from './shared';\nimport { expect } from 'ferrijs/test';\n\
         await test.step('look', async () => { expect([page.locale, two]).toEqual(['en-US', 2]) });\n\
         if (test.info().retry === 0) throw new Error('once');\n",
      ),
      ("wrong.ts", "const a: number = 1;\n\nthrow new TypeError('no luck');\n"),
    ],
  );
  let host = Acme::default();
  let files = TestFiles {
    tests: tests.iter().chain(&scripts).cloned().collect(),
    scripts,
  };
  let (code, outcomes, sessions) = Box::pin(run(&host, dir.path(), files)).await;
  let last = |name: &str| {
    let mut of = outcomes.iter().filter(|outcome| outcome.test_id.name == name);
    Arc::clone(of.next_back().unwrap_or_else(|| panic!("no {name}: {outcomes:?}")))
  };
  assert_eq!(
    last("declared").status,
    TestStatus::Passed,
    "{:?}",
    last("declared").error
  );
  let visit = last("visit");
  assert!(
    matches!(visit.status, TestStatus::Passed | TestStatus::Flaky) && visit.attempt == 2,
    "a retry runs the top level again: {visit:?}"
  );
  let wrong = last("wrong");
  let error = wrong.error.as_ref().unwrap();
  assert_eq!(error.headline(), "TypeError: no luck");
  assert!(error.stack.as_deref().unwrap().contains("wrong.ts:3:"), "{error:?}");
  assert!(wrong.test_id.file.ends_with("wrong.ts"));
  assert_eq!(code, exit::FAILED);

  let (opened, closed) = host.counts();
  assert!(
    opened >= 2 && opened == closed,
    "every realm is closed: {opened}, {closed}"
  );

  assert!(sessions.is_current());
  std::fs::write(dir.path().join("shared.ts"), "export const one = 1, two = 3;\n").unwrap();
  assert!(!sessions.is_current(), "what a file imports counts as well");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_of_scripts_alone_says_which_one_is_no_script() {
  let dir = tempfile::tempdir().unwrap();
  let scripts = write(
    dir.path(),
    &[("good.js", "page.locale;"), ("bad.js", "import './nowhere';")],
  );
  let host = Acme::default();
  let files = |scripts: &[PathBuf]| TestFiles {
    scripts: scripts.to_vec(),
    ..TestFiles::default()
  };
  let (code, outcomes, _) = Box::pin(run(&host, dir.path(), files(&scripts[..1]))).await;
  assert_eq!((code, outcomes.len()), (exit::PASSED, 1), "{outcomes:?}");

  let frontend = JsFrontend::new(Arc::new(host.clone()), "ferrijs-test-host");
  let config = config(dir.path());
  let planned = frontend.plan_files(files(&scripts), &config, dir.path());
  let error = planned.await.err().unwrap().to_string();
  assert!(error.contains("bad.js") && error.contains("nowhere"), "{error}");
  let (opened, closed) = host.counts();
  assert_eq!(opened, closed, "also where there is no plan");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_realm_that_does_not_close_fails_the_run() {
  let dir = tempfile::tempdir().unwrap();
  let files = write(
    dir.path(),
    &[(
      "a.test.js",
      "import { test } from 'ferrijs/test';\ntest('t', () => {});\n",
    )],
  );
  let host = Acme {
    refuses_to_close: true,
    ..Acme::default()
  };
  let (code, outcomes, _) = Box::pin(run(&host, dir.path(), files.into())).await;
  assert_eq!(outcomes[0].status, TestStatus::Passed);
  assert_eq!(code, exit::INFRASTRUCTURE);
}

struct Nothing;

impl DeadlineControl for Nothing {
  fn arm(&self, _: Duration) {}
  fn disarm(&self) {}
}

impl SourceMap for Nothing {
  fn remap(&self, _: u32, _: u32) -> Option<(String, u32, u32)> {
    None
  }
}

const STEPS: &str = r#"
import { test, expect } from "ferrijs/test";
globalThis.log = [];
globalThis.chain = test.extend({
  cart: async ({ page, prefix }, use) => { log.push(prefix + page.locale); await use([1]); log.push("down") },
});
globalThis.step = function () { this.cart.push(2); expect.soft(this.cart).toEqual([]) };
globalThis.stuck = function () { setTimeout(() => { throw new Error("in a timer") }, 1); return new Promise(() => {}) };
globalThis.late = async function () { Promise.reject(new Error("at the end")) };
"#;

/// Brings a fixture once the test API is there, though it is added before.
struct Late;

impl ferrijs::Extension for Late {
  fn name(&self) -> &'static str {
    "late"
  }

  fn requires(&self) -> &[&str] {
    &["ferrijs-test"]
  }

  fn install_async<'js>(
    &self,
    ctx: ferrijs::js::Ctx<'js>,
  ) -> std::pin::Pin<Box<dyn Future<Output = ferrijs::js::Result<()>> + 'js>> {
    Box::pin(async move {
      tokio::task::yield_now().await;
      let late: Object<'js> = ctx.eval("({ late: ['of the extension', { option: true }] })")?;
      TestApi::of(&ctx)?.add_fixtures(&late)
    })
  }
}

struct WithLate;

impl RealmFactory for WithLate {
  fn builder(&self) -> ferrijs::Builder {
    ferrijs::Runtime::builder().extension(Late)
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_extension_adds_fixtures_until_test_files_run() {
  let dir = tempfile::tempdir().unwrap();
  let spec = r#"
import { test, expect } from "ferrijs/test";
test.describe.configure({ lock: ["db", "port"] });
test("has them", { lock: "db" }, ({ late }) => {
  expect(late).toBe("of the extension");
  expect(test.info().locks).toEqual(["db", "port"]);
});
let refused = "";
try { defineFixtures({ later: 1 }) } catch (error) { refused = error.message }
test("no more", () => { expect(refused).toContain("sealed") });
"#;
  let files = write(dir.path(), &[("a.test.ts", spec)]);
  let cache = dir.path().join("cache");
  let frontend = JsFrontend::new(Arc::new(WithLate), "ferrijs-test-host");
  let frontend = frontend.with_cache(ferrijs_bundle::BytecodeCache::at(&cache));
  let config = config(dir.path());
  let (plan, sessions) = frontend.plan_files(files, &config, dir.path()).await.unwrap().unwrap();
  let outcomes = Outcomes::default();
  let mut runner = TestRunner::new(config, CliOverrides::default());
  runner.add_reporter(Box::new(outcomes.clone()));
  let code = Box::pin(runner.run(plan)).await;
  sessions.teardown().await;
  assert_eq!(code, exit::PASSED, "{:?}", outcomes.0.lock().unwrap());
  assert!(
    std::fs::read_dir(&cache).unwrap().next().is_some(),
    "the bundle is kept there"
  );
}

async fn realm(extension: TestExtension) -> ferrijs::Runtime {
  extension.add_to(ferrijs::Runtime::builder()).build().await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_ends_the_worker_fixtures_of_its_own_realm() {
  let console = Arc::new(TestConsole::default());
  let builder = ferrijs::Runtime::builder().console(ferrijs::ConsoleOptions {
    sink: Some(Arc::clone(&console) as _),
    ..ferrijs::ConsoleOptions::default()
  });
  let extension = TestExtension::new(Arc::new(Acme::default()));
  let runtime = extension.add_to(builder).build().await.unwrap();
  let vm = runtime.handle();
  let info = Arc::new(TestInfo::new_anonymous());
  let bridge = Arc::new(InfoBridge::new(
    Arc::clone(&info),
    Arc::default(),
    Arc::new(Nothing),
    Arc::new(Nothing),
    Arc::from(Path::new(".")),
    Duration::ZERO,
    Vec::new(),
  ));
  let declare = "const { test } = await import('ferrijs/test');\n\
    globalThis.chain = test.extend({ db: [async ({}, use) => {\n\
      console.log('up'); await use(1); console.log('down'); throw new Error('still in use');\n\
    }, { scope: 'worker' }] })";
  let declared = runtime.eval_script(declare, &[], ferrijs::RunOptions::default()).await;
  declared.result.unwrap();

  console.bind(Arc::clone(&info));
  ferrijs::vm_with!(vm => |ctx| {
    let chain: Value<'_> = ctx.globals().get("chain").unwrap();
    let set = fixture_set_of(&ctx, &chain).unwrap();
    let test = RealmTest::open(&ctx, TestWorldData::default(), bridge as _, set).unwrap();
    test.set_up(&["db".to_owned()], "steps.js").await.unwrap();
    assert!(test.close().await.is_empty(), "it is the worker's");
  })
  .await
  .unwrap();
  console.unbind();
  let left = teardown_worker_fixtures(&vm).await.unwrap();
  assert_eq!(left.len(), 1, "{left:?}");
  assert_eq!(left[0].error.message, "still in use");
  assert!(teardown_worker_fixtures(&vm).await.unwrap().is_empty(), "once");
  assert_eq!(info.output.lock().unwrap().stdout, "up\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_goes_through_a_test_step_by_step() {
  let dir = tempfile::tempdir().unwrap();
  let files = write(dir.path(), &[("steps.js", STEPS)]);
  let runtime = realm(TestExtension::new(Arc::new(Acme::default()))).await;
  let vm = runtime.handle();
  let bundler = ferrijs_bundle::Bundler::new(
    ferrijs_bundle::BundlerOptions::default(),
    Arc::clone(runtime.registry()),
    ferrijs_bundle::BytecodeCache::disabled(),
  );
  let module = bundler.compile(&files, dir.path(), "steps.js").await.unwrap();
  assert!(
    ferrijs_bundle::is_current(&module) && !module.inputs.is_empty(),
    "known without a cache"
  );
  ferrijs::vm_with!(vm => |ctx| {
    ferrijs::eval_bytecode(&ctx, &module.bytecode, "steps.js").await.map(drop)
  })
  .await
  .unwrap()
  .unwrap();

  let info = Arc::new(TestInfo::new_anonymous());
  let bridge = Arc::new(InfoBridge::new(
    Arc::clone(&info),
    Arc::default(),
    Arc::new(Nothing),
    Arc::new(Nothing),
    Arc::from(dir.path()),
    Duration::ZERO,
    Vec::new(),
  ));
  ferrijs::vm_with!(vm => |ctx| {
    assert!(RealmTest::current(&ctx).unwrap().is_none());
    assert!(current_test(&ctx).is_none());
    let chain: Value<'_> = ctx.globals().get("chain").unwrap();
    let set = fixture_set_of(&ctx, &chain).unwrap();
    assert!(set > 0);
    let world = TestWorldData::default();
    assert!(RealmTest::open(&ctx, world.clone(), Arc::clone(&bridge) as _, 99).is_err());
    let test = RealmTest::open(&ctx, world.clone(), Arc::clone(&bridge) as _, set).unwrap();
    assert!(RealmTest::open(&ctx, world, bridge as _, set).is_err(), "one at a time");
    test.fixtures().set("prefix", "in ").unwrap();
    test.set_up(&["cart".to_owned()], "steps.js").await.unwrap();
    let missing = test.set_up(&["nobody".to_owned()], "steps.js").await.unwrap_err();
    assert!(missing.error.message.contains("nobody"), "{missing:?}");
  })
  .await
  .unwrap();

  let call = async |name: &'static str| {
    let called = ferrijs::vm_with!(vm => |ctx| {
      let test = RealmTest::current(&ctx).unwrap().unwrap();
      let step: Function<'_> = ctx.globals().get(name).unwrap();
      let step = async {
        let called = step.call::<_, MaybePromise<'_>>((This(test.fixtures().clone()),)).catch(&ctx);
        let ended = match called {
          Ok(promise) => promise.into_future::<()>().await.catch(&ctx),
          Err(error) => Err(error),
        };
        ended.map_err(|error| Thrown::caught(&ctx, error, "steps.js"))
      };
      test.race(step).await.map_err(|thrown| thrown.error.message)
    });
    let ended = tokio::time::timeout(Duration::from_secs(20), called).await;
    ended.expect("it is interrupted").unwrap()
  };
  assert_eq!(call("step").await, Ok(()));
  assert_eq!(call("stuck").await, Err("in a timer".to_owned()));
  assert_eq!(call("late").await, Ok(()));

  let same = Arc::clone(&info);
  ferrijs::vm_with!(vm => |ctx| {
    let kept = current_test(&ctx).unwrap();
    assert!(Arc::ptr_eq(&kept, &same));
    let left = RealmTest::current(&ctx).unwrap().unwrap().close().await;
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].error.message, "at the end");
    assert!(RealmTest::current(&ctx).unwrap().is_none());
    let log: Vec<String> = ctx.globals().get("log").unwrap();
    assert_eq!(log, ["in en-US", "down"]);
  })
  .await
  .unwrap();
  assert_eq!(info.all_errors().len(), 1, "the soft failure");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_realm_without_tests_says_so_and_has_the_rest() {
  let runtime = realm(TestExtension::new(Arc::new(Acme::default())).without_tests()).await;
  let run = async |code: &str| {
    let ran = runtime.eval_script(code, &[], ferrijs::RunOptions::default()).await;
    ran.result.map_err(|error| error.message)
  };
  let head = "const { test, expect } = await import('ferrijs/test');";
  let works = "expect(1).toBe(1); return typeof test.extend({ a: 1 }).step";
  assert_eq!(run(&format!("{head}{works}")).await.unwrap(), "function");
  for call in [
    "test('t', () => {})",
    "test.describe('d', () => {})",
    "test.beforeEach(() => {})",
    "test.use({ locale: 'de' })",
    "test.skip()",
  ] {
    let refused = run(&format!("{head}{call}")).await.unwrap_err();
    assert!(refused.contains("where no tests are run"), "{call}: {refused}");
  }
}
