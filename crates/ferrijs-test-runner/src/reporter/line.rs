//! `line` reporter — one self-rewriting status line for the whole run,
//! with failures printed above it as they happen. Mirrors Playwright's
//! `packages/playwright/src/reporters/line.ts`.
//!
//! On a TTY the status line is erased and redrawn in place, so a run of
//! ten thousand tests scrolls nothing until something fails. Without a
//! TTY (CI logs, a pipe) each update is simply appended — the cursor
//! movement would render as garbage.

use std::fmt::Write as _;

use crate::model::{TestOutcomeKind, TestStatus};
use crate::reporter::term::{Term, fit, running_key, will_retry};
use crate::reporter::{Reporter, ReporterEvent};

/// Move up one line and clear it: how the status line is replaced.
const ERASE_LINE: &str = "\u{1b}[1A\u{1b}[2K";

pub struct LineReporter {
  term: Term,
  current: usize,
  failures: usize,
  /// A status line is on screen and must be erased before anything else is
  /// written.
  line_pending: bool,
  /// Those that run now, by [`running_key`]. A skipped test ends without a start.
  running: rustc_hash::FxHashSet<String>,
  /// Test the last streamed output chunk belonged to, so consecutive
  /// chunks from one test share a header.
  last_output_test: Option<String>,
}

impl LineReporter {
  #[must_use]
  pub const fn new(term: Term) -> Self {
    Self {
      term,
      current: 0,
      failures: 0,
      line_pending: false,
      running: rustc_hash::FxHashSet::with_hasher(rustc_hash::FxBuildHasher),
      last_output_test: None,
    }
  }

  /// The escape that takes back the status line, when there is one to
  /// take back and a terminal that understands it.
  fn erase(&mut self) -> &'static str {
    if self.term.screen().tty && self.line_pending {
      self.line_pending = false;
      ERASE_LINE
    } else {
      ""
    }
  }

  fn next_test(&mut self, title: &str, retry: u32) {
    self.current += 1;
    let line = self.status_line(title, retry);
    self.term.out.write_raw(&line);
  }

  fn status_line(&mut self, title: &str, retry: u32) -> String {
    let erase = self.erase();
    let screen = self.term.screen();
    let retries = if retry > 0 { " (retries)" } else { "" };
    let prefix = format!("[{}/{}]{retries} ", self.current, self.term.collector.run.total_tests);
    let suffix = match retry {
      0 => String::new(),
      retry => screen.yellow(&format!(" (retry #{retry})")),
    };
    let text = format!("{title}{suffix}");
    let text = if screen.tty {
      fit(&text, screen.width.saturating_sub(prefix.len()))
    } else {
      std::borrow::Cow::Borrowed(text.as_str())
    };
    self.line_pending = true;
    format!("{erase}{prefix}{text}\n")
  }
}

#[async_trait::async_trait]
impl Reporter for LineReporter {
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

      ReporterEvent::TestStarted {
        test_id,
        project,
        attempt,
        ..
      } => {
        self.running.insert(running_key(test_id, project));
        let tags = self.term.tags_of(test_id, project);
        let title = self.term.style.title_of(test_id, project, tags);
        self.next_test(&title, attempt.saturating_sub(1));
      },

      ReporterEvent::TestOutput(output) => {
        let mut block = self.erase().to_string();
        let tags = self.term.tags_of(&output.test_id, &output.project);
        let name = self.term.style.title_of(&output.test_id, &output.project, tags);
        if self.last_output_test.as_deref() != Some(name.as_str()) {
          let _ = writeln!(block, "{}", screen.dim(&name));
          self.last_output_test = Some(name);
        }
        self.term.out.write_raw(&block);
        self.term.test_output(output);
      },

      ReporterEvent::RunError { error, .. } => {
        let erase = self.erase();
        let error = screen.red(&self.term.style.error(error));
        self.term.out.write(&format!("{erase}{error}\n"));
      },

      ReporterEvent::TestFinished { outcome } => {
        if !self
          .running
          .remove(&running_key(&outcome.test_id, &outcome.project_name))
        {
          let title = self.term.style.title(outcome);
          self.next_test(&title, outcome.attempt.saturating_sub(1));
        }
        // A failure only prints once the test is done retrying —
        // otherwise every attempt of a flaky test claims a number.
        let Some(record) = self.term.collector.record_of(outcome).filter(|_| !will_retry(outcome)) else {
          return;
        };
        let told = matches!(
          record.outcome_kind(),
          TestOutcomeKind::Unexpected | TestOutcomeKind::Flaky
        );
        if !told && outcome.status != TestStatus::Interrupted {
          return;
        }
        self.failures += 1;
        let body = self.term.style.failure(record, Some(self.failures), false);
        let erase = self.erase();
        self.term.out.write(&format!("{erase}{body}"));
      },

      // The failures already went out above the status line as each test
      // ended; the epilogue only re-states the counts.
      ReporterEvent::RunFinished { .. } => {
        let erase = self.erase();
        self.term.out.write(&format!("{erase}{}", self.term.epilogue(false)));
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
  use crate::model::{TestFailure, TestId, TestOutcome};
  use crate::reporter::base::Out;
  use crate::reporter::{RunStatus, TestOutputEvent};

  fn id(name: &str) -> TestId {
    TestId {
      root_path: None,
      origin: None,
      repeat_each_index: 0,
      file: "tests/pay.spec.ts".into(),
      suite: None,
      name: name.into(),
      line: Some(11),
      column: Some(1),
    }
  }

  fn passing(name: &str) -> Arc<TestOutcome> {
    Arc::new(TestOutcome {
      test_id: id(name),
      duration: Duration::from_millis(40),
      ..Default::default()
    })
  }

  fn failing(name: &str) -> Arc<TestOutcome> {
    let failure = TestFailure {
      name: None,
      message: "card declined".into(),
      stack: None,
      diff: None,
      snippet: None,
      screenshot: None,
      error_context: None,
    };
    Arc::new(TestOutcome {
      test_id: id(name),
      status: TestStatus::Failed,
      errors: vec![failure.clone()],
      error: Some(failure),
      ..Default::default()
    })
  }

  async fn run(events: Vec<ReporterEvent>) -> String {
    let (out, held) = Out::buffer();
    let mut reporter = LineReporter::new(Term::plain(out));
    reporter
      .on_event(&ReporterEvent::RunStarted {
        total_tests: 2,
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
        total: 2,
        passed: 1,
        failed: 1,
        skipped: 0,
        flaky: 0,
        duration: Duration::from_millis(500),
        status: RunStatus::Failed,
      })
      .await;
    held.lock().expect("buffer").clone()
  }

  #[tokio::test]
  async fn a_skipped_test_counts_though_it_never_starts() {
    let (out, held) = Out::buffer();
    let mut reporter = LineReporter::new(Term::plain(out));
    let outcome = TestOutcome {
      test_id: TestId {
        file: "a.spec.ts".into(),
        name: "gone".into(),
        ..TestId::default()
      },
      status: TestStatus::Skipped,
      ..TestOutcome::default()
    };
    reporter
      .on_event(&ReporterEvent::TestFinished {
        outcome: std::sync::Arc::new(outcome),
      })
      .await;
    let text = held.lock().expect("the text").clone();
    assert!(text.contains("[1/0] a.spec.ts › gone"), "{text}");
  }

  #[tokio::test]
  async fn the_status_line_counts_through_the_run() {
    let text = run(vec![
      ReporterEvent::TestStarted {
        project: String::new(),
        test_id: id("charges"),
        attempt: 1,
        tags: Vec::new(),
        worker_id: 0,
      },
      ReporterEvent::TestFinished {
        outcome: passing("charges"),
      },
      ReporterEvent::TestStarted {
        project: String::new(),
        test_id: id("refunds"),
        attempt: 1,
        tags: Vec::new(),
        worker_id: 0,
      },
      ReporterEvent::TestFinished {
        outcome: passing("refunds"),
      },
    ])
    .await;

    assert!(text.contains("[1/2] tests/pay.spec.ts:11:1 › charges"), "{text}");
    assert!(text.contains("[2/2] tests/pay.spec.ts:11:1 › refunds"), "{text}");
    // Without a TTY there is no cursor movement to garble a CI log.
    assert!(!text.contains('\u{1b}'), "no escapes off a terminal: {text:?}");
  }

  #[tokio::test]
  async fn a_retry_is_labelled_on_the_status_line() {
    let text = run(vec![ReporterEvent::TestStarted {
      project: String::new(),
      test_id: id("charges"),
      attempt: 2,
      tags: Vec::new(),
      worker_id: 0,
    }])
    .await;
    assert!(text.contains("(retries)"), "{text}");
    assert!(text.contains("(retry #1)"), "{text}");
  }

  #[tokio::test]
  async fn a_failure_prints_a_numbered_body_as_it_happens() {
    let text = run(vec![ReporterEvent::TestFinished {
      outcome: failing("charges"),
    }])
    .await;
    assert!(text.contains("1) tests/pay.spec.ts:11:1 › charges"), "{text}");
    assert!(text.contains("card declined"), "{text}");
    assert!(
      text.contains("1 failed"),
      "the epilogue still states the counts: {text}"
    );
  }

  #[tokio::test]
  async fn a_test_still_being_retried_does_not_claim_a_number() {
    let mut first = (*failing("charges")).clone();
    first.attempt = 1;
    first.max_attempts = 2;
    let text = run(vec![ReporterEvent::TestFinished {
      outcome: Arc::new(first),
    }])
    .await;
    assert!(
      !text.contains("1) tests/pay.spec.ts"),
      "the failure body waits for the last attempt: {text}"
    );
  }

  #[tokio::test]
  async fn streamed_output_is_printed_under_its_test() {
    let text = run(vec![
      ReporterEvent::TestOutput(Arc::new(TestOutputEvent {
        project: String::new(),
        test_id: id("charges"),
        stderr: false,
        text: "talking to the gateway\n".into(),
      })),
      ReporterEvent::TestOutput(Arc::new(TestOutputEvent {
        project: String::new(),
        test_id: id("charges"),
        stderr: false,
        text: "still going\n".into(),
      })),
    ])
    .await;
    assert!(text.contains("talking to the gateway"), "{text}");
    assert!(text.contains("still going"), "{text}");
    assert_eq!(
      text.matches("tests/pay.spec.ts:11:1 › charges").count(),
      1,
      "consecutive chunks share one header: {text}"
    );
  }
}
