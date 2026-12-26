//! A test that panics, seen from its report; and two runs that share an output directory.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::path::Path;
use std::sync::{Arc, Mutex};

use ferrijs_test_runner::config::{CliOverrides, ReporterConfig, TestConfig};
use ferrijs_test_runner::exit;
use ferrijs_test_runner::fixture::Fixture;
use ferrijs_test_runner::model::{SuiteDef, TestCase, TestFailure, TestId, TestOutcome, TestPlan, TestPlanBuilder};
use ferrijs_test_runner::reporter::{
  Reporter, ReporterEvent, ReporterFactory, ReporterMode, create_reporters_mode, set_reporter_factory,
};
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

fn plan(case: TestCase) -> TestPlan {
  let mut builder = TestPlanBuilder::new();
  builder.add_suite(SuiteDef {
    id: "f".into(),
    name: "f".into(),
    file: "f".into(),
    ..SuiteDef::default()
  });
  builder.add_test(case);
  builder.build()
}

fn id() -> TestId {
  TestId {
    file: "f".into(),
    suite: Some("f".into()),
    name: "test".into(),
    ..TestId::default()
  }
}

fn config(dir: &Path, preserve_output: &str) -> TestConfig {
  TestConfig {
    config_dir: Some(dir.to_path_buf()),
    output_dir: dir.join("out"),
    preserve_output: preserve_output.into(),
    reporter: vec![ReporterConfig::named("empty")],
    ..TestConfig::default()
  }
}

fn total(items: &[u8]) -> u8 {
  assert!(!items.is_empty(), "nothing in the cart");
  items.iter().sum()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panic_names_its_line_and_the_frames_of_the_suite() {
  let dir = tempfile::tempdir().unwrap();
  let case = TestCase::new(id(), |pool| async move {
    let fixture = Fixture::new(1_u8).on_teardown_result(|_| async { Err("still in use") });
    let (value, teardown) = fixture.into_parts();
    let value = Arc::new(value);
    pool.inject("port", Arc::clone(&value));
    pool.register_teardown("port", value, teardown.unwrap());
    total(&[]);
    Ok(())
  });
  let outcomes = Outcomes::default();
  let mut runner = TestRunner::new(config(dir.path(), "always"), CliOverrides::default());
  runner.add_reporter(Box::new(outcomes.clone()));
  assert_eq!(Box::pin(runner.run(plan(case))).await, exit::FAILED);

  let outcome = Arc::clone(&outcomes.0.lock().unwrap()[0]);
  let messages: Vec<&str> = outcome.errors.iter().map(|error| error.message.as_str()).collect();
  assert_eq!(messages[0], "panicked: nothing in the cart");
  assert!(messages[1].contains("still in use"), "{messages:?}");
  let stack = outcome.errors[0].stack.as_deref().unwrap();
  let first = stack.lines().next().unwrap();
  assert!(
    first.starts_with("at ") && first.contains("tests/panics.rs:") || first.contains("tests\\panics.rs:"),
    "{stack}"
  );
  assert!(
    !stack.contains("tokio::") && !stack.contains("core::panicking"),
    "{stack}"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_leaves_the_files_of_another_in_its_directory() {
  let dir = tempfile::tempdir().unwrap();
  let trace = ferrijs_test_runner::artifacts::traces_dir(&dir.path().join("out"), 0).join("live.json");
  let (path, root) = (trace.clone(), dir.path().to_path_buf());
  let case = TestCase::new(id(), move |_| {
    let (path, root) = (path.clone(), root.clone());
    async move {
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, "{}").unwrap();
      let other = TestCase::new(id(), |_| async { Ok(()) });
      let mut runner = TestRunner::new(config(&root, "never"), CliOverrides::default());
      let code = Box::pin(runner.run(plan(other))).await;
      if code != exit::PASSED || !path.exists() {
        return Err(TestFailure::msg("the other run took the file"));
      }
      Ok(())
    }
  });
  let mut runner = TestRunner::new(config(dir.path(), "always"), CliOverrides::default());
  assert_eq!(Box::pin(runner.run(plan(case))).await, exit::PASSED);
  assert!(!trace.exists(), "the last run takes it away");
}

struct Asked(Arc<Mutex<Vec<ReporterMode>>>);

impl ReporterFactory for Asked {
  fn create(&self, entry: &ReporterConfig, _: &TestConfig, mode: ReporterMode) -> Option<Box<dyn Reporter>> {
    (entry.name == "mine").then(|| {
      self.0.lock().unwrap().push(mode);
      Box::new(Outcomes::default()) as Box<dyn Reporter>
    })
  }
}

#[test]
fn a_factory_hears_what_its_reporter_is_for() {
  let asked = Arc::default();
  set_reporter_factory(Arc::new(Asked(Arc::clone(&asked))));
  let mine = [ReporterConfig::named("mine")];
  for mode in [ReporterMode::Merge, ReporterMode::Test] {
    let _ = create_reporters_mode(&mine, &TestConfig::default(), mode);
  }
  assert_eq!(*asked.lock().unwrap(), [ReporterMode::Merge, ReporterMode::Test]);
}
