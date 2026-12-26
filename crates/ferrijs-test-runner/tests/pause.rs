//! Limits stand still while the process is held. A process has one clock, so this is one test.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrijs_test_runner::config::{CliOverrides, TestConfig};
use ferrijs_test_runner::exit;
use ferrijs_test_runner::fixture::{ArcValue, FixtureDef, FixtureScope};
use ferrijs_test_runner::host::{AttemptHost, AttemptStart, HostFuture, TestHost, WorkerHost, WorkerStart};
use ferrijs_test_runner::model::{SuiteDef, TestCase, TestFailure, TestId, TestOutcome, TestPlanBuilder, TestStatus};
use ferrijs_test_runner::pause;
use ferrijs_test_runner::reporter::{Reporter, ReporterEvent};
use ferrijs_test_runner::runner::TestRunner;
use ferrijs_test_runner::step::{current_test, step};

const LIMIT: Duration = Duration::from_millis(300);
const HELD: Duration = Duration::from_millis(700);

async fn hold() {
  let _held = pause::park();
  tokio::time::sleep(HELD).await;
}

tokio::task_local! {
  static OWNER: String;
}

struct Host;

impl TestHost for Host {
  fn start_worker(&self, _: &WorkerStart) -> Result<Arc<dyn WorkerHost>, TestFailure> {
    Ok(Arc::new(Self))
  }
}

impl WorkerHost for Host {
  fn start_attempt(&self, attempt: &AttemptStart<'_>) -> Option<Arc<dyn AttemptHost>> {
    Some(Arc::new(Owned(attempt.test.id.name.clone())))
  }
}

struct Owned(String);

impl AttemptHost for Owned {
  fn scope<'a>(&'a self, code: HostFuture<'a, Result<(), TestFailure>>) -> HostFuture<'a, Result<(), TestFailure>> {
    Box::pin(OWNER.scope(self.0.clone(), code))
  }
}

struct Outcomes(Arc<Mutex<Vec<Arc<TestOutcome>>>>);

#[async_trait::async_trait]
impl Reporter for Outcomes {
  async fn on_event(&mut self, event: &ReporterEvent) {
    if let ReporterEvent::TestFinished { outcome } = event {
      self.0.lock().unwrap().push(Arc::clone(outcome));
    }
  }
}

fn owner() -> String {
  OWNER.with(Clone::clone)
}

#[tokio::test(flavor = "multi_thread")]
async fn time_held_counts_for_no_limit_and_a_hang_after_it_still_ends() {
  let mut builder = TestPlanBuilder::new();
  builder.add_suite(SuiteDef {
    id: "f".into(),
    name: "f".into(),
    file: "f".into(),
    ..SuiteDef::default()
  });
  let mut add =
    |name: &str, body: fn(ferrijs_test_runner::FixturePool) -> HostFuture<'static, Result<(), TestFailure>>| {
      let id = TestId {
        file: "f".into(),
        suite: Some("f".into()),
        name: name.into(),
        ..TestId::default()
      };
      builder.add_test(TestCase::new(id, body));
    };
  add("held", |pool| {
    Box::pin(async move {
      assert_eq!(*pool.get::<String>("slow").await?, "held");
      hold().await;
      step("a step", async {
        assert_eq!(
          (owner(), current_test().unwrap().test_id.name.clone()),
          ("held".into(), "held".into())
        );
        hold().await;
        Ok(())
      })
      .await
    })
  });
  add("hangs", |_| {
    Box::pin(async {
      hold().await;
      std::future::pending().await
    })
  });
  add("fails in a step", |_| {
    Box::pin(async { step("a step", async { Err::<(), _>(TestFailure::msg("no")) }).await })
  });
  let slow = FixtureDef {
    name: "slow".into(),
    scope: FixtureScope::Test,
    dependencies: Vec::new(),
    setup: Arc::new(|_| {
      Box::pin(async {
        hold().await;
        Ok(Arc::new(owner()) as ArcValue)
      })
    }),
    teardown: None,
    timeout: LIMIT,
    auto: false,
  };
  let config = TestConfig {
    timeout: u64::try_from(LIMIT.as_millis()).unwrap(),
    workers: Some(1),
    config_dir: Some(std::env::temp_dir().join("ferrijs-test-pause")),
    output_dir: std::env::temp_dir().join("ferrijs-test-pause/results"),
    ..TestConfig::default()
  };
  let outcomes = Arc::new(Mutex::new(Vec::new()));
  let mut runner = TestRunner::new(config, CliOverrides::default())
    .with_fixtures([("slow".to_owned(), slow)].into_iter().collect())
    .with_host(Arc::new(Host));
  runner.add_reporter(Box::new(Outcomes(Arc::clone(&outcomes))));
  let running = Box::pin(runner.run(builder.build()));
  let code = tokio::time::timeout(Duration::from_secs(30), running)
    .await
    .expect("the run ends");

  assert_eq!(code, exit::FAILED);
  let outcomes = outcomes.lock().unwrap();
  let of = |name: &str| outcomes.iter().find(|outcome| outcome.test_id.name == name).unwrap();
  assert_eq!(of("held").status, TestStatus::Passed, "{:?}", of("held").error);
  assert_eq!(of("held").steps.last().unwrap().title, "a step");
  assert_eq!(of("hangs").status, TestStatus::TimedOut);
  assert_eq!(of("fails in a step").steps[0].error.as_deref(), Some("no"));
  assert!(pause::parked() >= HELD * 4 && !pause::is_parked());

  // One that holds within another ends nothing.
  let outer = pause::park();
  drop(pause::park());
  assert!(pause::is_parked());
  drop(outer);
  assert!(!pause::is_parked());
}
