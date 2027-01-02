//! `failures` reporter — prints failures and successful retries as they
//! occur, followed by the final summary, with no progress output for
//! passing or skipped tests. Mirrors Playwright 1.65's `failures`
//! reporter.

use async_trait::async_trait;

use rustc_hash::FxHashMap;

use super::base::{TestKey, ms_to_string};
use super::term::{Term, as_expected};
use super::{Reporter, ReporterEvent};
use crate::model::TestStatus;

/// Terminal reporter that stays silent on passing and skipped tests,
/// printing each failure and successful retry as it occurs, followed by
/// the final summary.
pub struct FailuresReporter {
  term: Term,
  /// The attempts at one test share a number.
  numbers: FxHashMap<TestKey, usize>,
}

impl FailuresReporter {
  #[must_use]
  pub fn new(term: Term) -> Self {
    Self {
      term,
      numbers: FxHashMap::default(),
    }
  }
}

#[async_trait]
impl Reporter for FailuresReporter {
  fn reads_assertions(&self) -> bool {
    false
  }

  fn follows_steps(&self) -> bool {
    false
  }

  fn reads_preamble(&self) -> bool {
    false
  }

  fn prints_to_stdio(&self) -> bool {
    true
  }

  async fn on_event(&mut self, event: &ReporterEvent) {
    self.term.observe(event);
    let screen = self.term.screen();
    match event {
      ReporterEvent::RunError { error, .. } => {
        let error = screen.red(&self.term.style.error(error));
        self.term.out.write(&format!("\n{error}\n"));
      },
      ReporterEvent::TestOutput(output) => {
        self.term.test_output(output);
      },
      ReporterEvent::TestFinished { outcome } if outcome.status != TestStatus::Skipped => {
        let Some(record) = self.term.collector.record_of(outcome) else {
          return;
        };
        if !as_expected(outcome) {
          let next = self.numbers.len() + 1;
          let number = *self.numbers.entry(record.key.clone()).or_insert(next);
          self
            .term
            .out
            .write(&self.term.style.failure(record, Some(number), true));
        } else if outcome.attempt > 1 {
          let number = self.numbers.get(&record.key).copied();
          let header = self.term.style.header(record, "  ", number, false);
          let retry = outcome.attempt - 1;
          let took = ms_to_string(outcome.duration);
          self.term.out.write(&format!(
            "{}\n{}\n\n",
            screen.green(&header),
            screen.green(&format!("    Passed on retry #{retry} ({took})."))
          ));
        }
      },
      ReporterEvent::RunFinished { .. } => self.term.out.write(&self.term.epilogue(false)),
      _ => {},
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::time::Duration;

  use super::*;
  use crate::model::{ExpectedStatus, TestFailure, TestId, TestOutcome};
  use crate::reporter::base::Out;
  use crate::reporter::{RunStatus, TestOutputEvent};

  fn id(name: &str) -> TestId {
    TestId {
      root_path: None,
      origin: None,
      repeat_each_index: 0,
      file: "tests/auth.spec.ts".into(),
      suite: None,
      name: name.into(),
      line: Some(7),
      column: Some(3),
    }
  }

  fn passing(name: &str, attempt: u32, max_attempts: u32) -> Arc<TestOutcome> {
    Arc::new(TestOutcome {
      test_id: id(name),
      status: TestStatus::Passed,
      attempt,
      max_attempts,
      duration: Duration::from_millis(25),
      ..Default::default()
    })
  }

  fn failing(name: &str, attempt: u32, max_attempts: u32) -> Arc<TestOutcome> {
    let failure = TestFailure {
      name: None,
      message: format!("{name} failed on attempt {attempt}"),
      stack: None,
      diff: None,
      snippet: None,
      screenshot: None,
      error_context: None,
    };
    Arc::new(TestOutcome {
      test_id: id(name),
      status: TestStatus::Failed,
      attempt,
      max_attempts,
      errors: vec![failure.clone()],
      error: Some(failure),
      duration: Duration::from_millis(50),
      ..Default::default()
    })
  }

  fn skipped(name: &str) -> Arc<TestOutcome> {
    Arc::new(TestOutcome {
      test_id: id(name),
      status: TestStatus::Skipped,
      expected_status: ExpectedStatus::Skip,
      ..Default::default()
    })
  }

  async fn run(total: usize, events: Vec<ReporterEvent>) -> String {
    let (out, held) = Out::buffer();
    let mut reporter = FailuresReporter::new(Term::plain(out));
    reporter
      .on_event(&ReporterEvent::RunStarted {
        total_tests: total,
        num_workers: 2,
        metadata: serde_json::Value::Null,
        start_time: std::time::SystemTime::UNIX_EPOCH,
        preamble: Arc::new(crate::reporter::api::RunPreamble::empty()),
      })
      .await;
    for event in &events {
      reporter.on_event(event).await;
    }
    reporter
      .on_event(&ReporterEvent::RunFinished {
        total,
        passed: 0,
        failed: 0,
        skipped: 0,
        flaky: 0,
        duration: Duration::from_millis(400),
        status: RunStatus::Passed,
      })
      .await;
    held.lock().expect("buffer").clone()
  }

  #[tokio::test]
  async fn passing_and_skipped_tests_produce_no_progress_output() {
    let text = run(
      2,
      vec![
        ReporterEvent::TestStarted {
          project: String::new(),
          test_id: id("silent pass"),
          attempt: 1,
          tags: Vec::new(),
          worker_id: 0,
        },
        ReporterEvent::TestOutput(Arc::new(TestOutputEvent {
          project: String::new(),
          test_id: id("silent pass"),
          stderr: false,
          text: "noisy log\n".into(),
        })),
        ReporterEvent::TestFinished {
          outcome: passing("silent pass", 1, 1),
        },
        ReporterEvent::TestFinished {
          outcome: skipped("skipped test"),
        },
      ],
    )
    .await;
    assert!(!text.contains("silent pass"), "passing test must not print: {text}");
    assert!(!text.contains("skipped test"), "skipped test must not print: {text}");
    assert!(text.contains("noisy log"), "what a test prints is passed on: {text}");
    assert!(text.contains("1 passed"), "summary still prints: {text}");
    assert!(text.contains("1 skipped"), "summary still prints: {text}");
  }

  #[tokio::test]
  async fn prints_failures_and_successful_retries_as_they_occur() {
    let text = run(
      2,
      vec![
        ReporterEvent::TestFinished {
          outcome: failing("flaky login", 1, 2),
        },
        ReporterEvent::TestFinished {
          outcome: passing("flaky login", 2, 2),
        },
        ReporterEvent::TestFinished {
          outcome: failing("broken checkout", 1, 1),
        },
      ],
    )
    .await;
    let first_fail = text
      .find("1) tests/auth.spec.ts:7:3 › flaky login")
      .expect("first fail");
    let retry_pass = text.find("    Passed on retry #1 (25ms).").expect("retry pass");
    let second_fail = text
      .find("2) tests/auth.spec.ts:7:3 › broken checkout")
      .expect("second fail");
    assert!(first_fail < retry_pass && retry_pass < second_fail, "order: {text}");
    assert!(text.contains("flaky login failed on attempt 1"), "{text}");
    assert!(text.contains("broken checkout failed on attempt 1"), "{text}");
    assert!(text.contains("1 failed"), "{text}");
    assert!(text.contains("1 flaky"), "{text}");
  }

  #[tokio::test]
  async fn expected_failure_is_not_printed_as_failure() {
    let mut expected_fail = (*failing("known bug", 1, 1)).clone();
    expected_fail.expected_status = ExpectedStatus::Fail;
    let text = run(
      1,
      vec![ReporterEvent::TestFinished {
        outcome: Arc::new(expected_fail),
      }],
    )
    .await;
    assert!(!text.contains("known bug"), "{text}");
    assert!(text.contains("1 passed"), "{text}");
  }
}
