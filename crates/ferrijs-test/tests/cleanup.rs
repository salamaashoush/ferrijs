//! What still runs after a test that never let go, and what a failure says.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::path::Path;
use std::sync::{Arc, Mutex};

use ferrijs_test::JsFrontend;
use ferrijs_test_runner::config::{CliOverrides, ProjectConfig, ReporterConfig, TestConfig};
use ferrijs_test_runner::model::{TestOutcome, TestStatus};
use ferrijs_test_runner::reporter::{Reporter, ReporterEvent};
use ferrijs_test_runner::runner::TestRunner;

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

async fn run(dir: &Path, spec: &str, config: TestConfig) -> Vec<Arc<TestOutcome>> {
  std::fs::write(dir.join("a.test.ts"), spec).unwrap();
  let config = TestConfig {
    test_dir: Some(dir.display().to_string()),
    config_dir: Some(dir.to_path_buf()),
    output_dir: dir.join("test-results"),
    workers: Some(1),
    reporter: vec![ReporterConfig::named("empty")],
    ..config
  };
  let frontend = JsFrontend::new(
    Arc::new(|| ferrijs::Runtime::builder().permissions(ferrijs::Permissions::all())),
    "ferrijs-test-cleanup",
  );
  let (plan, sessions) = frontend.plan(&config, dir).await.unwrap().unwrap();
  let outcomes = Outcomes::default();
  let mut runner = TestRunner::new(config, CliOverrides::default());
  runner.add_reporter(Box::new(outcomes.clone()));
  Box::pin(runner.run(plan)).await;
  sessions.teardown().await;
  outcomes.0.lock().unwrap().clone()
}

/// What tests wrote with `say`, which outlives their realm.
fn said(dir: &Path) -> Vec<String> {
  let log = std::fs::read_to_string(dir.join("log")).unwrap_or_default();
  log.lines().map(str::to_owned).collect()
}

fn preamble(dir: &Path) -> String {
  let log = serde_json::json!(dir.join("log"));
  format!(
    "import {{ test as base, expect }} from 'ferrijs/test';\nimport {{ appendFileSync }} from 'node:fs';\n\
     const say = (line) => appendFileSync({log}, line + '\\n');\n\
     const test = base.extend({{\n\
       own: async ({{}}, use) => {{ await use(1); say('fixture down') }},\n\
       shared: [async ({{}}, use) => {{ await use(1); say('worker down') }}, {{ scope: 'worker' }}],\n\
     }});\n"
  )
}

fn brief(timeout: u64) -> TestConfig {
  TestConfig {
    timeout,
    ..TestConfig::default()
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_that_never_yields_is_cleaned_up_after() {
  let dir = tempfile::tempdir().unwrap();
  let spec = preamble(dir.path())
    + "test.afterEach(async () => { await new Promise((done) => setTimeout(done, 5)); say('afterEach ' + test.info().status) });
test.afterAll(() => { say('afterAll') });
test('spins', ({ own, shared }) => { for (;;); });
test('next', () => { say('next') });
";
  let outcomes = Box::pin(run(dir.path(), &spec, brief(300))).await;
  let statuses: Vec<_> = outcomes.iter().map(|outcome| outcome.status).collect();
  assert_eq!(statuses, [TestStatus::TimedOut, TestStatus::Passed], "{outcomes:?}");
  assert_ne!(
    outcomes[0].worker_index, outcomes[1].worker_index,
    "the realm is not used again"
  );
  let expected = [
    "afterEach timedOut",
    "fixture down",
    "afterAll",
    "worker down",
    "next",
    "afterEach passed",
    "afterAll",
  ];
  assert_eq!(said(dir.path()), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_never_yields_leaves_the_fixtures_to_be_torn_down() {
  for hook in ["beforeEach", "afterEach"] {
    let dir = tempfile::tempdir().unwrap();
    let spec = preamble(dir.path())
      + &format!("test.{hook}(({{ own, shared }}) => {{ while (true) {{}} }});\ntest('t', ({{ own }}) => {{}});\n");
    let outcomes = Box::pin(run(dir.path(), &spec, brief(300))).await;
    assert_eq!(outcomes[0].status, TestStatus::TimedOut, "{hook}: {outcomes:?}");
    assert_eq!(said(dir.path()), ["fixture down", "worker down"], "{hook}");
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_teardown_that_never_yields_ends_as_well() {
  let dir = tempfile::tempdir().unwrap();
  let spec = preamble(dir.path())
    + "const stuck = test.extend({
  last: [async ({ shared }, use) => { await use(1); say('spinning'); for (;;); }, { scope: 'worker' }],
});
stuck('t', ({ last }) => {});
";
  let start = std::time::Instant::now();
  Box::pin(run(dir.path(), &spec, brief(300))).await;
  assert!(
    start.elapsed() < std::time::Duration::from_secs(10),
    "{:?}",
    start.elapsed()
  );
  assert_eq!(said(dir.path())[0], "spinning");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_says_what_caused_it_and_begins_at_the_line_of_the_suite() {
  let dir = tempfile::tempdir().unwrap();
  let spec = "import { test, expect } from 'ferrijs/test';
test('caused', () => {
  const deepest = new TypeError('no route', { cause: 'the cable' });
  throw new Error('cannot load', { cause: new Error('no answer', { cause: deepest }) });
});
test('round', () => { const error = new Error('a'); error.cause = error; throw error });
test('expects', () => { expect(1).toBe(2) });
test('softly', () => { expect.soft(1).toBe(2) });
test('caught', () => {
  let error: any;
  try { expect(1).toBe(2) } catch (thrown) { error = thrown }
  expect([error.name, Object.keys(error)]).toEqual(['Error', ['matcherResult']]);
  expect(error.stack.trim().split('\\n')[0]).not.toContain('native');
});
test('parses', () => { JSON.parse('{') });
";
  let outcomes = Box::pin(run(dir.path(), spec, TestConfig::default())).await;
  let stack = |name: &str| {
    let outcome = outcomes.iter().find(|outcome| outcome.test_id.name == name).unwrap();
    let error = outcome.error.as_ref().unwrap();
    (error.message.clone(), error.stack.clone().unwrap())
  };
  let (message, text) = stack("caused");
  assert_eq!(message, "cannot load");
  assert!(text.lines().next().unwrap().contains("a.test.ts:4:"), "{text}");
  let causes: Vec<&str> = text.lines().filter(|line| line.starts_with("[cause]")).collect();
  let expected = [
    "[cause]: Error: no answer",
    "[cause]: TypeError: no route",
    "[cause]: the cable",
  ];
  assert_eq!(causes, expected, "{text}");
  assert!(
    text.contains("a.test.ts:3:"),
    "the place of a cause is of the source: {text}"
  );
  assert!(stack("round").1.matches("[cause]").count() < 10);

  for (name, line) in [("expects", "a.test.ts:7:"), ("softly", "a.test.ts:8:")] {
    let (_, expects) = stack(name);
    assert!(expects.lines().next().unwrap().contains(line), "{name}: {expects}");
    let outcome = outcomes.iter().find(|outcome| outcome.test_id.name == name).unwrap();
    let headline = outcome.error.as_ref().unwrap().headline().into_owned();
    assert!(headline.starts_with("Error: expect("), "{name}: {headline}");
  }
  let caught = outcomes
    .iter()
    .find(|outcome| outcome.test_id.name == "caught")
    .unwrap();
  assert_eq!(caught.status, TestStatus::Passed, "{:?}", caught.error);
  let (_, parses) = stack("parses");
  assert!(
    parses.contains("native"),
    "of a call the suite made itself, it is told: {parses}"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_info_has_the_whole_project() {
  let dir = tempfile::tempdir().unwrap();
  let spec = "import { test, expect } from 'ferrijs/test';
test('t', () => {
  const { project } = test.info();
  expect([project.name, project.use.baseURL, project.retries, project.timeout, project.repeatEach])
    .toEqual(['acme', 'https://example.com', 2, 4000, 1]);
  expect(project.testDir).toBeTruthy();
  project.metadata = { own: 1 };
  expect(test.info().project.metadata).toEqual({ own: 1 });
  expect(test.info().config.projects.length).toBe(1);
  (test.info() as any).config = 'mine';
  expect([test.info().config, Object.keys(test.info()).includes('config')]).toEqual(['mine', true]);
});
test('another', () => {
  expect([typeof test.info().config, test.info().project.metadata.own]).toEqual(['object', undefined]);
});
";
  let project: ProjectConfig = serde_json::from_value(serde_json::json!({
    "name": "acme", "retries": 2, "timeout": 4000, "use": { "baseURL": "https://example.com" },
  }))
  .unwrap();
  let config = TestConfig {
    projects: vec![project],
    ..TestConfig::default()
  };
  let outcomes = Box::pin(run(dir.path(), spec, config)).await;
  assert_eq!(outcomes.len(), 2);
  for outcome in &outcomes {
    assert_eq!(outcome.status, TestStatus::Passed, "{:?}", outcome.error);
  }
}
