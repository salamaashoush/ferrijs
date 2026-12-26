//! What a host adds to `test`: fixtures made in Rust, options, exports and module names.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrijs::js::{Function, Object, Value};
use ferrijs_test::{HostFixture, JsFrontend, RealmFactory, TestApi};
use ferrijs_test_runner::config::{CliOverrides, IgnoredTests, ReporterConfig, TestConfig};
use ferrijs_test_runner::exit;
use ferrijs_test_runner::fixture::{ArcValue, FixtureDef, FixtureScope};
use ferrijs_test_runner::host::{FixtureDefs, TestHost, WorkerHost, WorkerStart};
use ferrijs_test_runner::model::{TestFailure, TestOutcome, TestStatus};
use ferrijs_test_runner::reporter::{Reporter, ReporterEvent};
use ferrijs_test_runner::runner::TestRunner;

/// Slower than a test may take: it is the worker's, and not on the test's time.
const START: Duration = Duration::from_millis(700);

/// How many engines were started.
#[derive(Clone, Default)]
struct Engines(Arc<AtomicU32>);

impl TestHost for Engines {
  fn start_worker(&self, _: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure> {
    Ok(Arc::new(self.clone()))
  }
}

impl WorkerHost for Engines {
  fn fixtures(&self) -> FixtureDefs {
    let started = Arc::clone(&self.0);
    let engine = FixtureDef {
      name: "engine".into(),
      scope: FixtureScope::Worker,
      dependencies: Vec::new(),
      setup: Arc::new(move |_| {
        let started = Arc::clone(&started);
        Box::pin(async move {
          tokio::time::sleep(START).await;
          Ok(Arc::new(started.fetch_add(1, Ordering::SeqCst) + 1) as ArcValue)
        })
      }),
      teardown: None,
      timeout: Duration::ZERO,
      auto: false,
    };
    FixtureDefs::from_iter([("engine".to_owned(), engine)])
  }
}

struct Acme;

impl RealmFactory for Acme {
  fn builder(&self) -> ferrijs::Builder {
    ferrijs::Runtime::builder()
  }

  fn test_specifiers(&self) -> Vec<String> {
    vec!["acme/test".into()]
  }

  fn test_exports(&self) -> &'static [&'static str] {
    &["twice"]
  }

  fn install_test(&self, api: &TestApi<'_, '_>) -> ferrijs::js::Result<()> {
    let ctx = api.ctx();
    let twice = Function::new(ctx.clone(), |n: f64| n * 2.0)?;
    api.test().set("twice", twice)?;
    let options: Object<'_> = ctx.eval("({ color: ['red', { option: true }] })")?;
    api.add_fixtures(&options)?;
    api.add_fixture(HostFixture {
      name: "engine",
      scope: FixtureScope::Test,
      each_test: false,
      is_step: false,
      takes: &[],
      needs: &["engine"],
      make: |request| {
        Box::pin(async move {
          let pool = request.pool.expect("the test's pool");
          let engine = pool.get::<u32>("engine").await.expect("an engine");
          let made = Object::new(request.ctx.clone())?;
          made.set("number", *engine)?;
          made.set("color", request.use_options["color"].as_str())?;
          Ok(made.into_value())
        })
      },
    })?;
    api.add_fixture(HostFixture {
      name: "broken",
      scope: FixtureScope::Test,
      each_test: false,
      is_step: true,
      takes: &[],
      needs: &[],
      make: |request| {
        Box::pin(async move {
          let error: Value<'_> = request.ctx.eval("new TypeError('no such engine')")?;
          Err(request.ctx.throw(error))
        })
      },
    })
  }
}

const SPEC: &str = r#"
import base, { test, expect, twice } from "acme/test";
import { test as same } from "ferrijs/test";
test("sees the engine", ({ engine, color }) => {
  expect([engine.number, engine.color ?? null, color]).toEqual([1, null, "red"]);
  expect(twice(4)).toBe(8);
  expect(base).toBe(test);
  expect(same).toBe(test);
});
test.describe(() => {
  test.use({ color: "blue" });
  test("has its options", ({ engine, color }) => { expect([engine.color, color]).toEqual(["blue", "blue"]) });
});
const louder = test.extend<{ engine: any }>({
  engine: async ({ engine }, use) => { await use({ number: engine.number + 100 }) },
});
louder("overrides it", ({ engine }) => { expect(engine.number).toBe(101) });
test("breaks", ({ broken }) => {});
test.skip("left out", ({ engine }) => { expect(engine.number).toBe(1) });
"#;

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

async fn run(dir: &Path, overrides: CliOverrides) -> (i32, Vec<(String, TestStatus)>, Vec<Arc<TestOutcome>>) {
  std::fs::write(dir.join("a.test.ts"), SPEC).unwrap();
  std::fs::write(dir.join("b.test.ts"), "this is no script").unwrap();
  let config = TestConfig {
    test_dir: Some(dir.display().to_string()),
    config_dir: Some(dir.to_path_buf()),
    output_dir: dir.join("test-results"),
    workers: Some(1),
    timeout: 500,
    reporter: vec![ReporterConfig::named("empty")],
    ..TestConfig::default()
  };
  let config = ferrijs_test_runner::config::resolve_config_from(config, &overrides);
  let frontend = JsFrontend::new(Arc::new(Acme), "ferrijs-test-host");
  let files = vec![dir.join("a.test.ts")];
  let (plan, sessions) = frontend.plan_files(files, &config, dir).await.unwrap().unwrap();
  let outcomes = Outcomes::default();
  let mut runner = TestRunner::new(config, overrides).with_host(Arc::new(Engines::default()));
  runner.add_reporter(Box::new(outcomes.clone()));
  let code = Box::pin(runner.run(plan)).await;
  sessions.teardown().await;
  let outcomes = outcomes.0.lock().unwrap().clone();
  let ended = outcomes
    .iter()
    .map(|outcome| (outcome.test_id.name.clone(), outcome.status))
    .collect();
  (code, ended, outcomes)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suite_uses_what_the_host_adds_as_its_own() {
  let dir = tempfile::tempdir().unwrap();
  let (code, ended, outcomes) = Box::pin(run(dir.path(), CliOverrides::default())).await;
  let status = |name: &str| ended.iter().find(|(test, _)| test == name).unwrap().1;
  for name in ["sees the engine", "has its options", "overrides it"] {
    let outcome = outcomes.iter().find(|outcome| outcome.test_id.name == name).unwrap();
    assert_eq!(status(name), TestStatus::Passed, "{name}: {:?}", outcome.error);
  }
  assert_eq!(status("left out"), TestStatus::Skipped);
  let broken = outcomes
    .iter()
    .find(|outcome| outcome.test_id.name == "breaks")
    .unwrap();
  assert_eq!(broken.error.as_ref().unwrap().headline(), "TypeError: no such engine");
  assert_eq!(code, exit::FAILED);
}

#[tokio::test(flavor = "multi_thread")]
async fn ignored_tests_run_alone_or_with_the_others_when_asked() {
  let dir = tempfile::tempdir().unwrap();
  let ignored = |ignored| CliOverrides {
    ignored,
    ..CliOverrides::default()
  };
  let (code, ended, _) = Box::pin(run(dir.path(), ignored(IgnoredTests::Only))).await;
  assert_eq!(
    (code, ended),
    (exit::PASSED, vec![("left out".to_owned(), TestStatus::Passed)])
  );
  let (_, ended, _) = Box::pin(run(dir.path(), ignored(IgnoredTests::Include))).await;
  assert_eq!(ended.len(), 5);
  assert!(ended.iter().all(|(_, status)| *status != TestStatus::Skipped));
}
