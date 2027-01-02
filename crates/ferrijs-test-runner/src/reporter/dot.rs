//! Dot reporter — single-character status per test, line-wrapped at
//! 80 columns, then the full failure epilogue. Mirrors Playwright's
//! `dot` reporter at
//! `packages/playwright/src/reporters/dot.ts`.

use async_trait::async_trait;

use super::term::{Term, will_retry};
use super::{Reporter, ReporterEvent};
use crate::model::{TestOutcomeKind, TestStatus};

/// Renders one character per finished test:
///   `·` expected, `F` failed, `T` timed out, `°` skipped, `±` flaky, and
///   `×` for an attempt that is followed by another.
/// Line-wraps at 80 characters, then prints the numbered failure bodies
/// and the run summary.
pub struct DotReporter {
  term: Term,
  counter: usize,
}

impl DotReporter {
  #[must_use]
  pub const fn new(term: Term) -> Self {
    Self { term, counter: 0 }
  }
}

#[async_trait]
impl Reporter for DotReporter {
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
      ReporterEvent::RunStarted { .. } => self.term.out.write(&format!("{}\n", self.term.starting_message())),
      ReporterEvent::RunError { error, .. } => {
        let error = screen.red(&self.term.style.error(error));
        self.term.out.write(&format!("\n{error}"));
        self.counter = 0;
      },
      ReporterEvent::TestOutput(output) => {
        self.term.test_output(output);
      },
      ReporterEvent::TestFinished { outcome } => {
        let record = self.term.collector.record_of(outcome);
        let glyph = match record.map(super::base::TestRecord::outcome_kind) {
          _ if will_retry(outcome) => screen.dim("\u{d7}"),
          Some(TestOutcomeKind::Skipped) => screen.yellow("\u{b0}"),
          Some(TestOutcomeKind::Flaky) => screen.yellow("\u{b1}"),
          Some(TestOutcomeKind::Unexpected) if outcome.status == TestStatus::TimedOut => screen.red("T"),
          Some(TestOutcomeKind::Unexpected) => screen.red("F"),
          Some(TestOutcomeKind::Expected) | None => screen.green("\u{b7}"),
        };
        let wrap = if self.counter == 80 { "\n" } else { "" };
        self.counter = self.counter % 80 + 1;
        self.term.out.write_raw(&format!("{wrap}{glyph}"));
      },
      ReporterEvent::RunFinished { .. } => self.term.out.write(&format!("\n{}", self.term.epilogue(true))),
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
    let mut reporter = DotReporter::new(Term::plain(out));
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
    assert_eq!(glyph_row(&text), "·F°", "glyph row: {text:?}");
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
    assert_eq!(glyph_row(&text), "·", "{text:?}");
    assert!(!text.contains("1 failed"), "{text}");
  }

  #[tokio::test]
  async fn an_attempt_that_is_followed_by_another_is_told_apart() {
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
    assert_eq!(glyph_row(&text), "\u{d7}\u{b1}", "{text:?}");
    assert!(text.contains("1 flaky"), "{text}");
  }
}
