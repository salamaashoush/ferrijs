//! `list`: a line for each test, which a terminal shows from its start and
//! keeps up to date with the step it is at. Mirrors
//! `packages/playwright/src/reporters/list.ts`.

use rustc_hash::FxHashMap;

use super::base::{TestKey, bool_option, ms_to_string};
use super::term::{Term, as_expected, fit, running_key};
use super::{Reporter, ReporterEvent, StepFinishedEvent, StepStartedEvent};
use crate::config::{ReporterConfig, TestConfig};
use crate::model::{StepCategory, TestId, TestOutcome, TestStatus};

/// The marks of a console that cannot show the others.
const ASCII_MARKS: (&str, &str) = ("ok", "x");
const MARKS: (&str, &str) = ("\u{2713}", "\u{2718}");

pub struct ListReporter {
  term: Term,
  marks: (&'static str, &'static str),
  /// Playwright's `printSteps`: a line for each step as well.
  print_steps: bool,
  /// Playwright's `printFailuresInline`: a failure is told where it happened
  /// and not again at the end.
  print_failures_inline: bool,
  failures: FxHashMap<TestKey, usize>,
  /// The attempts so far, which number the lines.
  attempts: usize,
  running: FxHashMap<String, Running>,
  /// The lines written so far, for finding the way back to one.
  lines: usize,
}

/// An attempt that has a line and no result.
struct Running {
  index: usize,
  title: String,
  retry: u32,
  line: Option<usize>,
  /// By id, those that are open.
  steps: FxHashMap<String, Step>,
  steps_so_far: usize,
}

struct Step {
  index: String,
  parent: Option<String>,
  /// The titles down to it, as they follow that of the test.
  path: String,
  line: Option<usize>,
}

impl ListReporter {
  #[must_use]
  pub fn new(term: Term) -> Self {
    let ascii = cfg!(windows)
      && !std::env::var("TERM_PROGRAM").is_ok_and(|program| program == "vscode")
      && std::env::var_os("WT_SESSION").is_none();
    Self {
      term,
      marks: if ascii { ASCII_MARKS } else { MARKS },
      print_steps: false,
      print_failures_inline: false,
      failures: FxHashMap::default(),
      attempts: 0,
      running: FxHashMap::default(),
      lines: 0,
    }
  }

  /// As `entry` of `config` wants it.
  #[must_use]
  pub fn configured(entry: &ReporterConfig, config: &TestConfig) -> Self {
    Self {
      print_steps: bool_option(&entry.options, "list", "printSteps"),
      print_failures_inline: bool_option(&entry.options, "list", "printFailuresInline"),
      ..Self::new(Term::new(entry, config))
    }
  }

  #[must_use]
  pub const fn with_print_steps(mut self, print: bool) -> Self {
    self.print_steps = print;
    self
  }

  #[must_use]
  pub const fn with_print_failures_inline(mut self, print: bool) -> Self {
    self.print_failures_inline = print;
    self
  }

  /// `  ✓  12 `, the mark and the number before a title.
  fn prefix(&self, mark: &str, index: &str) -> String {
    let screen = self.term.screen();
    let wide = self.term.collector.run.total_tests.to_string().len();
    let space = 3_usize.saturating_sub(console::measure_text_width(mark));
    format!("  {mark}{:space$}{} ", "", screen.dim(&format!("{index:>wide$}")))
  }

  fn retry(&self, retry: u32) -> String {
    if retry == 0 {
      return String::new();
    }
    self.term.screen().yellow(&format!(" (retry #{retry})"))
  }

  /// Write `text` over what stands at `line`, or, where the terminal cannot
  /// or it has scrolled away, as a new line. Returns where it is.
  fn write(&mut self, line: Option<usize>, prefix: &str, text: &str) -> usize {
    let screen = self.term.screen();
    let mut text = std::borrow::Cow::Borrowed(text);
    if screen.tty {
      let room = screen.width.saturating_sub(console::measure_text_width(prefix));
      text = std::borrow::Cow::Owned(fit(&text, room).into_owned());
    }
    let up = line.map(|line| self.lines - line).filter(|up| *up < screen.height);
    if let Some(up) = up.filter(|_| screen.tty) {
      let over = format!("\u{1b}[{up}A\u{1b}[2K\u{1b}[0G{prefix}{text}\u{1b}[{up}E");
      self.term.out.write_raw(&over);
      return self.lines - up;
    }
    self.term.out.write_raw(&format!("{prefix}{text}\n"));
    self.lines += 1;
    self.lines - 1
  }

  /// Write `text` between the lines of the tests.
  fn write_block(&mut self, text: &str) {
    self.term.out.write(text);
    self.count_lines(text);
  }

  fn count_lines(&mut self, text: &str) {
    let width = self.term.screen().width.max(1);
    let rows = text
      .lines()
      .map(|line| console::measure_text_width(line).div_ceil(width).max(1));
    self.lines += rows.sum::<usize>();
  }

  fn test_started(&mut self, id: &TestId, project: &str, attempt: u32) {
    self.attempts += 1;
    // Without the terminal's updates only a step's line has a use for it before the end.
    let title = if self.follows_steps() {
      let tags = self.term.tags_of(id, project);
      self.term.style.title_of(id, project, tags)
    } else {
      String::new()
    };
    let mut running = Running {
      index: self.attempts,
      title,
      retry: attempt.saturating_sub(1),
      line: None,
      steps: FxHashMap::default(),
      steps_so_far: 0,
    };
    if self.term.screen().tty {
      running.line = Some(self.show(&running, ""));
    }
    self.running.insert(running_key(id, project), running);
  }

  /// The line of a test that is at the step `path` leads to.
  fn show(&mut self, running: &Running, path: &str) -> usize {
    let title = self.term.screen().dim(&format!("{}{path}", running.title));
    let text = title + &self.retry(running.retry);
    let prefix = self.prefix("", &running.index.to_string());
    self.write(running.line, &prefix, &text)
  }

  fn step_started(&mut self, step: &StepStartedEvent) {
    let screen = self.term.screen();
    let key = running_key(&step.test_id, &step.project);
    let Some(mut running) = self.running.remove(&key) else {
      return;
    };
    running.steps_so_far += 1;
    let parent = step.parent_step_id.clone();
    let before = parent.as_ref().and_then(|parent| running.steps.get(parent));
    let mut path = before.map_or_default(|parent| parent.path.clone());
    path += " › ";
    path += step.title.lines().next().unwrap_or_default();
    if let Some(subtitle) = &step.subtitle {
      path.push(' ');
      path += subtitle;
    }
    let mut open = Step {
      index: format!("{}.{}", running.index, running.steps_so_far),
      parent,
      path,
      line: None,
    };
    if screen.tty && self.print_steps {
      let text = format!("{}{}", step.test_id.name, screen.dim(&open.path));
      let prefix = self.prefix("", &open.index);
      open.line = Some(self.write(None, &prefix, &text));
    } else if screen.tty {
      running.line = Some(self.show(&running, &open.path));
    }
    running.steps.insert(step.step_id.clone(), open);
    self.running.insert(key, running);
  }

  fn step_finished(&mut self, step: &StepFinishedEvent) {
    let screen = self.term.screen();
    let key = running_key(&step.test_id, &step.project);
    let Some(mut running) = self.running.remove(&key) else {
      return;
    };
    if let Some(done) = running.steps.remove(&step.step_id) {
      if self.print_steps {
        let mut text = if screen.tty {
          format!("{}{}", step.test_id.name, screen.dim(&done.path))
        } else {
          format!("{}{}", running.title, done.path)
        };
        if step.error.is_some() {
          text = screen.red(&text);
        }
        text += &screen.dim(&format!(" ({})", ms_to_string(step.duration)));
        let prefix = self.prefix("", &done.index);
        self.write(done.line, &prefix, &text);
      } else {
        let parent = done.parent.and_then(|parent| running.steps.get(&parent));
        let path = parent.map_or_default(|parent| parent.path.clone());
        running.line = Some(self.show(&running, &path));
      }
    }
    self.running.insert(key, running);
  }

  fn test_finished(&mut self, outcome: &TestOutcome) {
    let screen = self.term.screen();
    let running = self
      .running
      .remove(&running_key(&outcome.test_id, &outcome.project_name));
    let index = running.as_ref().map_or_else(
      || {
        self.attempts += 1;
        self.attempts
      },
      |running| running.index,
    );
    let title = self.term.style.title(outcome);
    let retry = self.retry(outcome.attempt.saturating_sub(1));
    let (mark, text) = if outcome.status == TestStatus::Skipped {
      (screen.green("-"), screen.cyan(&title) + &retry)
    } else {
      let (passed, failed) = self.marks;
      let mark = if outcome.status == TestStatus::Passed {
        passed
      } else {
        failed
      };
      let took = screen.dim(&format!(" ({})", ms_to_string(outcome.duration)));
      if as_expected(outcome) {
        (screen.green(mark), title + &retry + &took)
      } else {
        (screen.red(mark), screen.red(&title) + &retry + &took)
      }
    };
    let prefix = self.prefix(&mark, &index.to_string());
    self.write(running.and_then(|running| running.line), &prefix, &text);

    let failed = outcome.status != TestStatus::Skipped && !as_expected(outcome);
    if self.print_failures_inline
      && failed
      && let Some(record) = self.term.collector.record_of(outcome)
    {
      // The attempts at one test share a number.
      let next = self.failures.len() + 1;
      let index = *self.failures.entry(record.key.clone()).or_insert(next);
      let failure = self.term.style.failure(record, Some(index), true);
      self.write_block(&format!("\n{failure}\n"));
    }
  }
}

#[async_trait::async_trait]
impl Reporter for ListReporter {
  fn reads_assertions(&self) -> bool {
    false
  }

  fn follows_steps(&self) -> bool {
    self.print_steps || self.term.screen().tty
  }

  fn reads_preamble(&self) -> bool {
    false
  }

  fn prints_to_stdio(&self) -> bool {
    true
  }

  async fn on_event(&mut self, event: &ReporterEvent) {
    self.term.observe(event);
    // Only a terminal that is kept up to date, or a list of steps, has a use
    // for each of them.
    let steps = self.follows_steps();
    match event {
      ReporterEvent::RunStarted { .. } => {
        let message = self.term.starting_message();
        if !message.is_empty() {
          self.write_block(&format!("{message}\n\n"));
        }
      },
      ReporterEvent::TestStarted {
        test_id,
        project,
        attempt,
        ..
      } => self.test_started(test_id, project, *attempt),
      ReporterEvent::StepStarted(step) if steps && step.category == StepCategory::TestStep => self.step_started(step),
      ReporterEvent::StepFinished(step) if steps && step.category == StepCategory::TestStep => {
        self.step_finished(step);
      },
      ReporterEvent::TestOutput(output) => {
        if self.term.test_output(output) {
          self.count_lines(&output.text);
        }
      },
      ReporterEvent::TestFinished { outcome } => self.test_finished(outcome),
      ReporterEvent::RunError { error, .. } => {
        let error = self.term.style.error(error);
        self.write_block(&format!("{}\n", self.term.screen().red(&error)));
      },
      ReporterEvent::RunFinished { .. } => {
        let epilogue = self.term.epilogue(!self.print_failures_inline);
        self.term.out.write(&format!("\n{epilogue}"));
      },
      _ => {},
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::time::{Duration, SystemTime};

  use super::*;

  /// Whatever this console can show.
  fn with_marks(term: Term) -> ListReporter {
    ListReporter {
      marks: MARKS,
      ..ListReporter::new(term)
    }
  }
  use crate::model::{ExpectedStatus, StepStatus, TestFailure, TestStep};
  use crate::reporter::api::RunPreamble;
  use crate::reporter::base::{Out, Screen};
  use crate::reporter::{RunStatus, TestOutputEvent};

  fn id(name: &str) -> TestId {
    TestId {
      file: "tests/cart.spec.ts".into(),
      name: name.into(),
      line: Some(7),
      column: Some(2),
      ..TestId::default()
    }
  }

  fn outcome(name: &str, status: TestStatus) -> TestOutcome {
    let failure = (status == TestStatus::Failed).then(|| TestFailure::msg(format!("{name} broke")));
    TestOutcome {
      test_id: id(name),
      status,
      expected_status: if status == TestStatus::Skipped {
        ExpectedStatus::Skip
      } else {
        ExpectedStatus::Pass
      },
      duration: Duration::from_millis(120),
      errors: failure.iter().cloned().collect(),
      error: failure,
      ..TestOutcome::default()
    }
  }

  fn finished(outcome: TestOutcome) -> ReporterEvent {
    ReporterEvent::TestFinished {
      outcome: Arc::new(outcome),
    }
  }

  fn begun(name: &str) -> ReporterEvent {
    ReporterEvent::TestStarted {
      test_id: id(name),
      project: String::new(),
      attempt: 1,
      tags: Vec::new(),
      worker_id: 0,
    }
  }

  fn step_begun(name: &str, step: &str, parent: Option<&str>) -> ReporterEvent {
    ReporterEvent::StepStarted(Arc::new(StepStartedEvent {
      test_id: id(name),
      project: String::new(),
      step_id: step.into(),
      parent_step_id: parent.map(str::to_string),
      title: step.into(),
      category: StepCategory::TestStep,
      location: None,
      subtitle: None,
      params: None,
    }))
  }

  fn step_done(name: &str, step: &str) -> ReporterEvent {
    ReporterEvent::StepFinished(Arc::new(StepFinishedEvent {
      test_id: id(name),
      project: String::new(),
      step_id: step.into(),
      title: step.into(),
      category: StepCategory::TestStep,
      duration: Duration::from_millis(5),
      error: None,
      metadata: None,
      annotations: Vec::new(),
    }))
  }

  /// Drive a whole run and return everything the reporter printed.
  async fn run(configure: impl FnOnce(ListReporter) -> ListReporter, events: Vec<ReporterEvent>) -> String {
    let (out, held) = Out::buffer();
    let mut reporter = configure(with_marks(Term::plain(out)));
    let started = ReporterEvent::RunStarted {
      total_tests: 3,
      num_workers: 2,
      metadata: serde_json::Value::Null,
      start_time: SystemTime::UNIX_EPOCH,
      preamble: Arc::new(RunPreamble::empty()),
    };
    let ended = ReporterEvent::RunFinished {
      total: 3,
      passed: 0,
      failed: 0,
      skipped: 0,
      flaky: 0,
      duration: Duration::from_millis(900),
      status: RunStatus::Failed,
    };
    for event in std::iter::once(started).chain(events).chain([ended]) {
      reporter.on_event(&event).await;
    }
    held.lock().expect("buffer").clone()
  }

  /// What a terminal shows after `text`: only the escapes `list` writes.
  fn shown(text: &str) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut at = 0;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
      let end = if c == '\u{1b}' {
        rest.find(|c: char| c.is_ascii_alphabetic()).expect("an escape ends") + 1
      } else {
        c.len_utf8()
      };
      let (token, after) = rest.split_at(end);
      rest = after;
      let count = || {
        token
          .trim_matches(|c: char| !c.is_ascii_digit())
          .parse::<usize>()
          .unwrap_or(1)
      };
      match token.chars().last() {
        _ if c == '\n' => {
          at += 1;
          lines.resize(lines.len().max(at + 1), String::new());
        },
        Some('A') if c == '\u{1b}' => at -= count(),
        Some('E') if c == '\u{1b}' => at += count(),
        Some('K') if c == '\u{1b}' => lines[at].clear(),
        _ if c == '\u{1b}' => {},
        _ => lines[at].push(c),
      }
    }
    lines
  }

  #[tokio::test]
  async fn a_run_prints_a_line_for_each_test_then_the_failures() {
    let text = run(
      |list| list,
      vec![
        begun("adds an item"),
        finished(outcome("adds an item", TestStatus::Passed)),
        begun("removes an item"),
        finished(outcome("removes an item", TestStatus::Failed)),
        finished(outcome("skipped one", TestStatus::Skipped)),
      ],
    )
    .await;
    for line in [
      "Running 3 tests using 2 workers\n",
      "  \u{2713}  1 tests/cart.spec.ts:7:2 › adds an item (120ms)\n",
      "  \u{2718}  2 tests/cart.spec.ts:7:2 › removes an item (120ms)\n",
      "  -  3 tests/cart.spec.ts:7:2 › skipped one\n",
      "\n  1) tests/cart.spec.ts:7:2 › removes an item \u{2500}",
      "\n    removes an item broke\n",
      "  1 failed\n",
      "  1 skipped\n",
      "  1 passed (900ms)",
    ] {
      assert!(text.contains(line), "{line:?} is not in {text}");
    }
  }

  #[tokio::test]
  async fn a_terminal_keeps_each_line_up_to_date() {
    let live = |mut list: ListReporter| {
      list.term.style.screen = Screen {
        tty: true,
        width: 60,
        ..Screen::plain()
      };
      list
    };
    let events = vec![
      begun("one"),
      begun("two"),
      step_begun("one", "pay", None),
      step_begun("one", "by card", Some("pay")),
      ReporterEvent::TestOutput(Arc::new(TestOutputEvent {
        test_id: id("two"),
        project: String::new(),
        stderr: false,
        text: "chatter".into(),
      })),
    ];
    let lines = shown(&run(live, events.clone()).await);
    let at = |text: &str| lines.iter().position(|line| line.contains(text)).expect(text);
    assert!(
      lines[at("cart.spec.ts:7:2 › one")].ends_with(" › one › pay › by card"),
      "{lines:?}"
    );
    assert_eq!(at("› two"), at("› one") + 1, "{lines:?}");
    assert_eq!(at("chatter"), at("› two") + 1, "{lines:?}");

    let mut all = events;
    all.extend([
      step_done("one", "by card"),
      step_done("one", "pay"),
      finished(outcome("two", TestStatus::Failed)),
      finished(outcome("one", TestStatus::Passed)),
    ]);
    let lines = shown(&run(live, all).await);
    let first = lines.iter().position(|line| line.contains("› one")).expect("its line");
    assert_eq!(lines[first], "  \u{2713}  1 tests/cart.spec.ts:7:2 › one (120ms)");
    assert_eq!(lines[first + 1], "  \u{2718}  2 tests/cart.spec.ts:7:2 › two (120ms)");
    assert_eq!(lines[first + 2], "chatter");
  }

  #[tokio::test]
  async fn steps_have_lines_of_their_own_when_asked_for() {
    let text = run(
      |list| list.with_print_steps(true),
      vec![
        begun("one"),
        step_begun("one", "pay", None),
        step_begun("one", "by card", Some("pay")),
        step_done("one", "by card"),
        step_done("one", "pay"),
      ],
    )
    .await;
    assert!(
      text.contains("     1.2 tests/cart.spec.ts:7:2 › one › pay › by card (5ms)\n"),
      "{text}"
    );
    assert!(
      text.contains("     1.1 tests/cart.spec.ts:7:2 › one › pay (5ms)\n"),
      "{text}"
    );
  }

  #[tokio::test]
  async fn failures_are_told_where_they_happen_when_asked_for() {
    let mut first = outcome("wobbles", TestStatus::Failed);
    first.max_attempts = 2;
    let mut second = first.clone();
    second.attempt = 2;
    let text = run(
      |list| list.with_print_failures_inline(true),
      vec![
        finished(first),
        finished(second),
        finished(outcome("other", TestStatus::Failed)),
      ],
    )
    .await;
    assert_eq!(
      text.matches("  1) tests/cart.spec.ts:7:2 › wobbles").count(),
      2,
      "{text}"
    );
    assert_eq!(text.matches("  2) tests/cart.spec.ts:7:2 › other").count(), 1, "{text}");
    assert_eq!(text.matches("Retry #1").count(), 1, "{text}");
    assert_eq!(text.matches("wobbles (retry #1)").count(), 1, "{text}");
  }

  #[tokio::test]
  async fn a_declared_failure_reads_as_a_pass() {
    let mut known = outcome("known bug", TestStatus::Failed);
    known.expected_status = ExpectedStatus::Fail;
    let text = run(|list| list, vec![finished(known)]).await;
    assert!(!text.contains("1 failed"), "{text}");
    assert!(text.contains("1 passed"), "{text}");
  }

  #[tokio::test]
  async fn a_scenario_that_failed_shows_how_far_it_got() {
    let step = |title: &str, status: StepStatus| TestStep {
      step_id: title.into(),
      title: title.into(),
      category: StepCategory::TestStep,
      duration: Duration::from_millis(4),
      subtitle: None,
      params: None,
      start_time: SystemTime::UNIX_EPOCH,
      status,
      error: None,
      location: None,
      annotations: Vec::new(),
      parent_step_id: None,
      metadata: Some(serde_json::json!({ "bdd_keyword": "Given" })),
      steps: Vec::new(),
    };
    let mut scenario = outcome("signs in", TestStatus::Failed);
    scenario.steps = vec![
      step("Given a user", StepStatus::Passed),
      step("When they sign in", StepStatus::Failed),
      step("Then they are welcome", StepStatus::Skipped),
    ];
    let text = run(|list| list, vec![finished(scenario)]).await;
    assert!(
      text.contains(
        "    \u{2713} Given a user\n    \u{2717} When they sign in\n    \u{2212} Then they are welcome\n\n    signs in \
         broke\n"
      ),
      "{text}"
    );
  }

  #[tokio::test]
  async fn an_error_of_the_run_is_printed_and_counted() {
    let error = ReporterEvent::RunError {
      error: Box::new(TestFailure::msg("global setup failed: boom")),
      worker_info: None,
    };
    let text = run(|list| list, vec![error, finished(outcome("one", TestStatus::Passed))]).await;
    assert!(text.contains("global setup failed: boom"), "{text}");
    assert!(text.contains("1 error was not a part of any test"), "{text}");
  }
}
