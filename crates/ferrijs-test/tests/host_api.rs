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
use ferrijs_test_runner::model::{ExpectedStatus, TestAnnotation, TestCase, TestFailure, TestOutcome, TestStatus};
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

/// Has a hammer and nothing else, and knows of a saw.
struct Workshop;

impl RealmFactory for Workshop {
  fn builder(&self) -> ferrijs::Builder {
    ferrijs::Runtime::builder()
  }

  fn details(&self) -> &'static [&'static str] {
    &["tools"]
  }

  fn read_detail(&self, name: &str, value: serde_json::Value) -> Result<Vec<String>, String> {
    assert_eq!(name, "tools");
    let tools: Vec<String> = serde_json::from_value(value).map_err(|error| error.to_string())?;
    match tools.iter().find(|tool| !["hammer", "saw"].contains(&tool.as_str())) {
      Some(unknown) => Err(format!("nobody knows a {unknown}")),
      None => Ok(tools),
    }
  }
}

fn tools(annotations: &[TestAnnotation]) -> Vec<&str> {
  let tools = annotations.iter().filter_map(|annotation| match annotation {
    TestAnnotation::Info { type_name, description } if type_name == "tools" => Some(description.as_str()),
    _ => None,
  });
  tools.collect()
}

impl TestHost for Workshop {
  fn unable(&self, test: &TestCase, _: &TestConfig) -> Vec<String> {
    let lacking = tools(&test.annotations).into_iter().filter(|tool| *tool != "hammer");
    lacking.map(|tool| format!("there is no {tool}")).collect()
  }

  fn start_worker(&self, _: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure> {
    Ok(Arc::new(Engines::default()))
  }
}

async fn run_in_workshop(spec: &str, overrides: CliOverrides) -> Result<(i32, Vec<Arc<TestOutcome>>), String> {
  let dir = tempfile::tempdir().unwrap();
  std::fs::write(dir.path().join("a.test.ts"), spec).unwrap();
  let config = TestConfig {
    test_dir: Some(dir.path().display().to_string()),
    config_dir: Some(dir.path().to_path_buf()),
    output_dir: dir.path().join("test-results"),
    workers: Some(1),
    reporter: vec![ReporterConfig::named("empty")],
    ..TestConfig::default()
  };
  let config = ferrijs_test_runner::config::resolve_config_from(config, &overrides);
  let frontend = JsFrontend::new(Arc::new(Workshop), "ferrijs-test-host");
  let files = vec![dir.path().join("a.test.ts")];
  let planned = frontend.plan_files(files, &config, dir.path()).await;
  let (plan, sessions) = planned.map_err(|error| error.to_string())?.unwrap();
  let outcomes = Outcomes::default();
  let mut runner = TestRunner::new(config, overrides).with_host(Arc::new(Workshop));
  runner.add_reporter(Box::new(outcomes.clone()));
  let code = Box::pin(runner.run(plan)).await;
  sessions.teardown().await;
  let outcomes = outcomes.0.lock().unwrap().clone();
  Ok((code, outcomes))
}

const TOOLS: &str = r#"
import { test, expect } from "ferrijs/test";
test.describe.configure({ tools: ["hammer"] });
test("of the file", () => {});
test.describe("sawing", { tools: ["saw"], tag: "@slow" }, () => {
  test.beforeAll(() => { throw new Error("not to be reached") });
  test("of the block", { tools: ["hammer"], tag: "@own", annotation: { type: "issue", description: "7" } }, () => {
    throw new Error("nor this");
  });
});
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_host_reads_details_of_its_own_and_says_which_tests_it_cannot_run() {
  let (code, outcomes) = Box::pin(run_in_workshop(TOOLS, CliOverrides::default())).await.unwrap();
  assert_eq!(code, exit::PASSED);
  let of = |name: &str| outcomes.iter().find(|outcome| outcome.test_id.name == name).unwrap();
  let runs = of("of the file");
  assert_eq!(
    (runs.status, tools(&runs.annotations)),
    (TestStatus::Passed, vec!["hammer"])
  );
  let skipped = of("of the block");
  assert_eq!(
    (skipped.status, skipped.expected_status),
    (TestStatus::Skipped, ExpectedStatus::Skip)
  );
  assert_eq!(tools(&skipped.annotations), ["hammer", "saw", "hammer"]);
  for kept in [
    TestAnnotation::Tag("@slow".into()),
    TestAnnotation::Tag("@own".into()),
    TestAnnotation::Info {
      type_name: "issue".into(),
      description: "7".into(),
    },
    TestAnnotation::Skip {
      reason: Some("there is no saw".into()),
      condition: None,
    },
  ] {
    assert!(skipped.annotations.contains(&kept), "{kept:?}");
  }
  let overrides = CliOverrides {
    ignored: IgnoredTests::Only,
    ..CliOverrides::default()
  };
  let (_, outcomes) = Box::pin(run_in_workshop(TOOLS, overrides)).await.unwrap();
  let ran: Vec<&str> = outcomes.iter().map(|outcome| outcome.test_id.name.as_str()).collect();
  assert_eq!(ran, ["of the block"]);
  assert_eq!(outcomes[0].status, TestStatus::Failed, "asked for, it is tried");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_detail_that_the_host_refuses_fails_the_file_at_its_line() {
  for declared in [
    "test('a', { tools: ['lathe'] }, () => {});",
    "test.describe('a', { tools: ['lathe'] }, () => {});",
    "test.describe.configure({ tools: ['lathe'] });",
  ] {
    let spec = format!("import {{ test }} from 'ferrijs/test';\n\n{declared}");
    let error = Box::pin(run_in_workshop(&spec, CliOverrides::default())).await;
    let error = error.expect_err(declared);
    assert!(error.contains("`tools`: nobody knows a lathe"), "{error}");
    assert!(error.contains("a.test.ts:3"), "{error}");
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_detail_that_cannot_be_read_says_why() {
  for (details, why) in [
    ("{ tag: 7 }", "test details `tag`: expected array, got number"),
    ("{ lock: [7] }", "test details `lock`: [0]: expected string, got number"),
    ("{ tools: { get saw() { throw new RangeError('mine') } } }", "mine"),
  ] {
    let spec = format!("import {{ test }} from 'ferrijs/test';\ntest('a', {details}, () => {{}});");
    let error = Box::pin(run_in_workshop(&spec, CliOverrides::default()))
      .await
      .unwrap_err();
    assert!(error.contains(why), "{details}: {error}");
  }
}
