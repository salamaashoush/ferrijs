//! Progress reporter: compact per-test glyphs plus a live `[done/total]`
//! counter, then the full failure epilogue.
//!
//! `dot` mirrors Playwright's glyph set exactly; this one adds the
//! running count, which is what a long CI job actually wants to see.

use std::fmt::Write as _;

use crate::model::{TestOutcomeKind, TestStatus};
use crate::reporter::base::TestRecord;
use crate::reporter::term::{Term, will_retry};
use crate::reporter::{Reporter, ReporterEvent};

pub struct ProgressReporter {
  term: Term,
  count: usize,
}

impl ProgressReporter {
  #[must_use]
  pub const fn new(term: Term) -> Self {
    Self { term, count: 0 }
  }
}

#[async_trait::async_trait]
impl Reporter for ProgressReporter {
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
        self.term.out.write(&format!("\n{error}"));
        self.count = 0;
      },
      ReporterEvent::TestFinished { outcome } if !will_retry(outcome) => {
        let record = self.term.collector.record_of(outcome);
        let mut block = match record.map(TestRecord::outcome_kind) {
          Some(TestOutcomeKind::Skipped) => screen.dim("S"),
          Some(TestOutcomeKind::Flaky) => screen.yellow("~"),
          Some(TestOutcomeKind::Unexpected) if outcome.status == TestStatus::Interrupted => screen.red("!"),
          Some(TestOutcomeKind::Unexpected) => screen.red("F"),
          Some(TestOutcomeKind::Expected) | None => screen.green("."),
        };
        self.count += 1;
        if self.count.is_multiple_of(80) {
          let total = self.term.collector.run.total_tests;
          let _ = writeln!(block, " {}", screen.dim(&format!("{}/{total}", self.count)));
        }
        self.term.out.write_raw(&block);
      },
      ReporterEvent::RunFinished { .. } => {
        let lead = if self.count.is_multiple_of(80) { "\n" } else { "\n\n" };
        self.term.out.write(&format!("{lead}{}", self.term.epilogue(true)));
      },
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
  use crate::reporter::RunStatus;
  use crate::reporter::base::Out;

  fn outcome(name: &str, status: TestStatus) -> Arc<TestOutcome> {
    let failure = (status == TestStatus::Failed || status == TestStatus::TimedOut).then(|| TestFailure {
      name: None,
      message: format!("{name} broke"),
      stack: None,
      diff: None,
      snippet: None,
      screenshot: None,
      error_context: None,
    });
    Arc::new(TestOutcome {
      test_id: TestId {
        root_path: None,
        origin: None,
        repeat_each_index: 0,
        file: "tests/a.spec.ts".into(),
        suite: None,
        name: name.into(),
        line: Some(3),
        column: Some(1),
      },
      status,
      errors: failure.iter().cloned().collect(),
      error: failure,
      duration: Duration::from_millis(10),
      ..Default::default()
    })
  }

  async fn run(events: Vec<ReporterEvent>) -> String {
    let (out, held) = Out::buffer();
    let mut reporter = ProgressReporter::new(Term::plain(out));
    reporter
      .on_event(&ReporterEvent::RunStarted {
        total_tests: events.len(),
        num_workers: 1,
        metadata: serde_json::Value::Null,
        start_time: std::time::SystemTime::UNIX_EPOCH,
        preamble: std::sync::Arc::new(crate::reporter::api::RunPreamble::empty()),
      })
      .await;
    for event in &events {
      reporter.on_event(event).await;
    }
    reporter
      .on_event(&ReporterEvent::RunFinished {
        total: events.len(),
        passed: 0,
        failed: 0,
        skipped: 0,
        flaky: 0,
        duration: Duration::from_millis(300),
        status: RunStatus::Failed,
      })
      .await;
    held.lock().expect("buffer").clone()
  }

  /// The glyph row: the first non-empty line that is not the banner.
  /// `dot` prints a `Running N tests` header, `progress` does not.
  fn glyph_row(text: &str) -> String {
    text
      .lines()
      .find(|line| !line.trim().is_empty() && !line.contains("Running "))
      .unwrap_or_default()
      .to_string()
  }

  #[tokio::test]
  async fn one_glyph_per_test_in_outcome_order() {
    let text = run(vec![
      ReporterEvent::TestFinished {
        outcome: outcome("ok", TestStatus::Passed),
      },
      ReporterEvent::TestFinished {
        outcome: outcome("bad", TestStatus::Failed),
      },
      ReporterEvent::TestFinished {
        outcome: outcome("gone", TestStatus::Skipped),
      },
    ])
    .await;
    assert_eq!(glyph_row(&text), ".FS", "glyph row: {text:?}");
  }

  #[tokio::test]
  async fn a_failing_run_still_prints_the_failure_body() {
    // The whole point of the fix: a `dot`/`progress` run used to end with
    // counts and no diagnostics at all.
    let text = run(vec![ReporterEvent::TestFinished {
      outcome: outcome("bad", TestStatus::Failed),
    }])
    .await;
    assert!(text.contains("1) tests/a.spec.ts:3:1 › bad"), "{text}");
    assert!(text.contains("bad broke"), "the error body reaches the user: {text}");
    assert!(text.contains("1 failed"), "{text}");
  }

  #[tokio::test]
  async fn a_declared_failure_is_not_drawn_as_one() {
    let mut known = (*outcome("known", TestStatus::Failed)).clone();
    known.expected_status = ExpectedStatus::Fail;
    let text = run(vec![ReporterEvent::TestFinished {
      outcome: Arc::new(known),
    }])
    .await;
    assert_eq!(glyph_row(&text), ".", "{text:?}");
    assert!(!text.contains("1 failed"), "{text}");
  }

  #[tokio::test]
  async fn a_retrying_attempt_does_not_get_its_own_glyph() {
    let mut first = (*outcome("wobbles", TestStatus::Failed)).clone();
    first.attempt = 1;
    first.max_attempts = 2;
    let mut second = (*outcome("wobbles", TestStatus::Passed)).clone();
    second.attempt = 2;
    second.max_attempts = 2;
    let text = run(vec![
      ReporterEvent::TestFinished {
        outcome: Arc::new(first),
      },
      ReporterEvent::TestFinished {
        outcome: Arc::new(second),
      },
    ])
    .await;
    assert_eq!(glyph_row(&text).chars().count(), 1, "one test, one glyph: {text:?}");
    assert!(text.contains("1 flaky"), "{text}");
  }
}
