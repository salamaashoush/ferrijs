//! Shared reporter machinery.
//!
//! Two things every reporter needs and none of them should own:
//!
//! - **Result collection.** Reporters see one event per *attempt*; a
//!   report talks about *tests*. [`ResultCollector`] folds attempts back
//!   into [`TestRecord`]s in first-seen order and answers the questions
//!   every format asks — did it pass, was it flaky, how long did it take.
//! - **Where it goes.** The screen, stdout, and the files reports are written
//!   to. What a terminal is told is in [`super::term`].

use std::borrow::Cow;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rustc_hash::FxHashMap;

use super::{ReporterEvent, RunStatus};
use crate::model::{ExpectedStatus, TestFailure, TestId, TestOutcome, TestOutcomeKind, TestStatus};

// ── Screen ──

/// Terminal capabilities the rendering depends on. Detected once and
/// carried, so a reporter writing to a file renders the same bytes
/// regardless of who is attached to stdout.
#[derive(Debug, Clone, Copy)]
pub struct Screen {
  pub colors: bool,
  pub width: usize,
  pub height: usize,
  /// What is written can be written over.
  pub tty: bool,
}

impl Screen {
  /// What the process is actually attached to.
  #[must_use]
  pub fn detect() -> Self {
    let term = console::Term::stdout();
    let (height, width) = term.size();
    Self {
      colors: console::colors_enabled(),
      width: usize::from(width).max(1),
      height: usize::from(height).max(1),
      tty: term.is_term(),
    }
  }

  /// A screen for output that is never a terminal (a file, an XML
  /// attribute, a CI annotation): no colors, fixed width.
  #[must_use]
  pub const fn plain() -> Self {
    Self {
      colors: false,
      width: 100,
      height: 24,
      tty: false,
    }
  }

  #[must_use]
  pub fn dim(self, text: &str) -> String {
    self.paint(text, console::Style::new().dim())
  }

  #[must_use]
  pub fn red(self, text: &str) -> String {
    self.paint(text, console::Style::new().red())
  }

  #[must_use]
  pub fn green(self, text: &str) -> String {
    self.paint(text, console::Style::new().green())
  }

  #[must_use]
  pub fn yellow(self, text: &str) -> String {
    self.paint(text, console::Style::new().yellow())
  }

  #[must_use]
  pub fn bold(self, text: &str) -> String {
    self.paint(text, console::Style::new().bold())
  }

  #[must_use]
  pub fn cyan(self, text: &str) -> String {
    self.paint(text, console::Style::new().cyan())
  }

  /// What names a part of an error's body.
  #[must_use]
  pub fn label(self, text: &str) -> String {
    self.paint(text, console::Style::new().bold().cyan())
  }

  fn paint(self, text: &str, style: console::Style) -> String {
    if self.colors {
      style.force_styling(true).apply_to(text).to_string()
    } else {
      text.to_string()
    }
  }

  /// `text ─────────` padded to the screen width, capped at 100 columns
  /// the way Playwright's `separator()` is.
  #[must_use]
  pub fn separator(self, text: &str) -> String {
    let mut head = text.to_string();
    if !head.is_empty() {
      head.push(' ');
    }
    let columns = self.width.min(100);
    let visible = strip_ansi(&head).chars().count();
    let fill = columns.saturating_sub(visible);
    format!("{head}{}", self.dim(&"─".repeat(fill)))
  }
}

/// Drop ANSI SGR/CSI sequences. Reports written to a file, an XML
/// attribute or a CI annotation must not carry terminal escapes.
#[must_use]
pub fn strip_ansi(text: &str) -> Cow<'_, str> {
  if !text.contains('\u{1b}') {
    return Cow::Borrowed(text);
  }
  let mut out = String::with_capacity(text.len());
  let mut chars = text.chars();
  while let Some(c) = chars.next() {
    if c != '\u{1b}' {
      out.push(c);
      continue;
    }
    // CSI (`ESC [ … final`) and OSC (`ESC ] … BEL`) are the two forms a
    // terminal writer emits; anything else is a two-character escape.
    match chars.next() {
      Some('[') => {
        for c in chars.by_ref() {
          if c.is_ascii_alphabetic() {
            break;
          }
        }
      },
      Some(']') => {
        for c in chars.by_ref() {
          if c == '\u{7}' {
            break;
          }
        }
      },
      _ => {},
    }
  }
  Cow::Owned(out)
}

/// Playwright's `msToString`: sub-second in `ms`, above that one decimal
/// of seconds.
#[must_use]
pub fn ms_to_string(duration: Duration) -> String {
  let ms = duration.as_millis();
  if ms < 1000 {
    format!("{ms}ms")
  } else {
    format!("{:.1}s", duration.as_secs_f64())
  }
}

/// First `limit` characters, with an ellipsis when anything was cut.
#[must_use]
pub fn truncate_chars(text: &str, limit: usize) -> String {
  if text.chars().nth(limit).is_some() {
    format!("{}...", text.chars().take(limit).collect::<String>())
  } else {
    text.to_string()
  }
}

/// Indent every non-empty line.
#[must_use]
pub fn indent(text: &str, pad: &str) -> String {
  text
    .lines()
    .map(|line| {
      if line.is_empty() {
        String::new()
      } else {
        format!("{pad}{line}")
      }
    })
    .collect::<Vec<_>>()
    .join("\n")
}

// ── Error locations ──

/// A `file:line:column` triple recovered from an error's stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorLocation {
  pub file: String,
  pub line: usize,
  pub column: usize,
}

/// The first source location named by a stack, in either the JS
/// (`at fn (file:12:5)` / `at file:12:5`) or Rust (`at file:12:5`,
/// `file:12`) spelling both runtimes produce.
#[must_use]
pub fn parse_error_location(stack: &str) -> Option<ErrorLocation> {
  for line in stack.lines() {
    let line = line.trim();
    let line = line.strip_prefix("panicked at ").map_or(line, str::trim);
    let candidate = line
      .strip_prefix("at ")
      .map_or(line, str::trim)
      .trim_end_matches(')')
      .rsplit('(')
      .next()
      .unwrap_or(line);
    if let Some(loc) = split_location(candidate) {
      return Some(loc);
    }
  }
  None
}

/// `path:line[:column]` where `line` parses as a number. Windows drive
/// letters keep their colon because a single leading character is never
/// a valid line number position.
fn split_location(text: &str) -> Option<ErrorLocation> {
  let mut parts = text.rsplitn(3, ':');
  let last = parts.next()?;
  let middle = parts.next()?;
  let head = parts.next();
  if let (Ok(column), Ok(line)) = (last.parse::<usize>(), middle.parse::<usize>()) {
    let file = head?;
    if file.is_empty() {
      return None;
    }
    return Some(ErrorLocation {
      file: file.to_string(),
      line,
      column,
    });
  }
  if let Ok(line) = last.parse::<usize>() {
    let file = match head {
      Some(head) => format!("{head}:{middle}"),
      None => middle.to_string(),
    };
    if file.is_empty() {
      return None;
    }
    return Some(ErrorLocation { file, line, column: 0 });
  }
  None
}

/// Where a failure happened: the stack's first frame, falling back to
/// the test's own declaration site.
#[must_use]
pub fn failure_location(failure: &TestFailure, test_id: &TestId) -> ErrorLocation {
  failure
    .stack
    .as_deref()
    .and_then(parse_error_location)
    .unwrap_or_else(|| ErrorLocation {
      file: test_id.source_file().to_owned(),
      line: test_id.line.unwrap_or(0),
      column: test_id.column.unwrap_or(0),
    })
}

// ── Records ──

/// Identity a reporter groups attempts by: the project that ran it plus
/// the test's own identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TestKey {
  pub repeat_each_index: u32,
  pub project: String,
  pub file: String,
  pub suite: Option<String>,
  pub name: String,
}

impl TestKey {
  #[must_use]
  pub fn of(outcome: &TestOutcome) -> Self {
    Self {
      repeat_each_index: outcome.test_id.repeat_each_index,
      project: outcome.project_name.clone(),
      file: outcome.test_id.file.clone(),
      suite: outcome.test_id.suite.clone(),
      name: outcome.test_id.name.clone(),
    }
  }
}

/// Every attempt of one test, oldest first.
#[derive(Debug, Clone)]
pub struct TestRecord {
  pub key: TestKey,
  pub attempts: Vec<Arc<TestOutcome>>,
  latest: Arc<TestOutcome>,
}

impl TestRecord {
  /// The attempt that decided the result.
  #[must_use]
  pub fn last(&self) -> &Arc<TestOutcome> {
    &self.latest
  }

  #[must_use]
  pub fn id(&self) -> &TestId {
    &self.last().test_id
  }

  /// How this test reads once every attempt is in.
  #[must_use]
  pub fn outcome_kind(&self) -> TestOutcomeKind {
    let statuses: Vec<TestStatus> = self.attempts.iter().map(|a| a.status).collect();
    crate::model::outcome_kind(&statuses, self.last().expected_status)
  }

  /// Playwright's `TestCase.ok()`.
  #[must_use]
  pub fn ok(&self) -> bool {
    !matches!(self.outcome_kind(), TestOutcomeKind::Unexpected)
  }

  /// Whether this record is kept when a reporter's `onlyFailures` option
  /// is enabled: unexpected failures (failed/timedOut), flaky tests, and
  /// interrupted tests (excluding clean passes and skipped tests).
  #[must_use]
  pub fn is_failure_or_flaky(&self) -> bool {
    matches!(
      self.outcome_kind(),
      TestOutcomeKind::Unexpected | TestOutcomeKind::Flaky
    ) || self.attempts.iter().any(|a| a.status == TestStatus::Interrupted)
  }

  /// Wall time across every attempt.
  #[must_use]
  pub fn total_duration(&self) -> Duration {
    self.attempts.iter().map(|a| a.duration).sum()
  }

  /// Stable per-project identity, the one a trace file on disk is named
  /// after and a UI asks to re-run by.
  #[must_use]
  pub fn stable_id(&self) -> String {
    self.id().stable_id(&self.key.project)
  }
}

/// Run-level facts a report header carries.
#[derive(Debug, Clone)]
pub struct RunInfo {
  pub total_tests: usize,
  /// How many it set out to run.
  pub planned: usize,
  pub num_workers: u32,
  pub metadata: serde_json::Value,
  pub start_time: SystemTime,
  pub duration: Duration,
  pub status: RunStatus,
  pub passed: usize,
  pub failed: usize,
  pub skipped: usize,
  pub flaky: usize,
  pub finished: bool,
}

impl Default for RunInfo {
  fn default() -> Self {
    Self {
      total_tests: 0,
      planned: 0,
      num_workers: 0,
      metadata: serde_json::Value::Null,
      start_time: SystemTime::UNIX_EPOCH,
      duration: Duration::ZERO,
      status: RunStatus::Passed,
      passed: 0,
      failed: 0,
      skipped: 0,
      flaky: 0,
      finished: false,
    }
  }
}

impl RunInfo {
  #[must_use]
  pub fn start_iso8601(&self) -> String {
    let ms = self
      .start_time
      .duration_since(SystemTime::UNIX_EPOCH)
      .ok()
      .and_then(|d| i64::try_from(d.as_millis()).ok())
      .unwrap_or_default();
    crate::identity::epoch_ms_to_iso8601(ms)
  }
}

/// Folds the attempt-level event stream back into per-test records.
/// Every reporter that produces a document (JSON, `JUnit`, HTML, CTRF,
/// markdown) and every terminal reporter that prints an epilogue drives
/// one of these instead of re-deriving the grouping.
#[derive(Debug, Clone, Default)]
pub struct ResultCollector {
  records: Vec<TestRecord>,
  index: FxHashMap<TestKey, usize>,
  /// Errors that belong to no test (config, global setup, dead worker).
  pub errors: Vec<TestFailure>,
  pub run: RunInfo,
  planned: Option<Arc<super::api::RunPreamble>>,
}

impl ResultCollector {
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// Feed one event. Returns the record the event landed in, when it
  /// was a finished attempt — a live reporter prints from it directly.
  pub fn observe(&mut self, event: &ReporterEvent) -> Option<&TestRecord> {
    match event {
      ReporterEvent::RunStarted {
        total_tests,
        num_workers,
        metadata,
        start_time,
        preamble,
      } => {
        self.planned = Some(Arc::clone(preamble));
        self.run.total_tests = *total_tests;
        self.run.planned = *total_tests;
        self.run.num_workers = *num_workers;
        self.run.metadata = metadata.clone();
        self.run.start_time = *start_time;
        None
      },
      ReporterEvent::RunError { error, .. } => {
        self.errors.push((**error).clone());
        None
      },
      ReporterEvent::TestFinished { outcome } => {
        let key = TestKey::of(outcome);
        let slot = if let Some(slot) = self.index.get(&key) {
          let record = &mut self.records[*slot];
          record.attempts.push(Arc::clone(outcome));
          record.attempts.sort_by_key(|a| a.attempt);
          if outcome.attempt >= record.latest.attempt {
            record.latest = Arc::clone(outcome);
          }
          *slot
        } else {
          let slot = self.records.len();
          self.index.insert(key.clone(), slot);
          self.records.push(TestRecord {
            key,
            attempts: vec![Arc::clone(outcome)],
            latest: Arc::clone(outcome),
          });
          slot
        };
        Some(&self.records[slot])
      },
      ReporterEvent::RunFinished {
        total,
        passed,
        failed,
        skipped,
        flaky,
        duration,
        status,
      } => {
        self.run.total_tests = *total;
        self.run.passed = *passed;
        self.run.failed = *failed;
        self.run.skipped = *skipped;
        self.run.flaky = *flaky;
        self.run.duration = *duration;
        self.run.status = *status;
        self.run.finished = true;
        None
      },
      _ => None,
    }
  }

  /// The tests the run set out to run, as Playwright's `Suite` tree. It is there for a
  /// reporter that [reads the preamble](super::Reporter::reads_preamble).
  #[must_use]
  pub fn planned(&self) -> Option<&super::api::Suite> {
    self.planned.as_ref().map(|preamble| &preamble.suite)
  }

  #[must_use]
  pub fn records(&self) -> &[TestRecord] {
    &self.records
  }

  /// The record one attempt belongs to. Indexed, not scanned: a live
  /// reporter asks this once per finished test, and a linear scan makes
  /// that quadratic over a run.
  #[must_use]
  pub fn record_of(&self, outcome: &TestOutcome) -> Option<&TestRecord> {
    self.record_by_key(&TestKey::of(outcome))
  }

  /// [`Self::record_of`] for a key already in hand.
  #[must_use]
  pub fn record_by_key(&self, key: &TestKey) -> Option<&TestRecord> {
    self.index.get(key).map(|slot| &self.records[*slot])
  }

  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.records.is_empty()
  }

  /// Projects that produced a result, in first-seen order.
  #[must_use]
  pub fn projects(&self) -> Vec<String> {
    let mut seen = Vec::new();
    for record in &self.records {
      if !seen.contains(&record.key.project) {
        seen.push(record.key.project.clone());
      }
    }
    seen
  }

  /// Records grouped by source file, in first-seen order — the shape a
  /// JSON/JUnit suite tree and a markdown table are both built from.
  #[must_use]
  pub fn by_file(&self) -> Vec<(String, Vec<&TestRecord>)> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: FxHashMap<String, Vec<&TestRecord>> = FxHashMap::default();
    for record in &self.records {
      let file = record.key.file.clone();
      if !groups.contains_key(&file) {
        order.push(file.clone());
      }
      groups.entry(file).or_default().push(record);
    }
    order
      .into_iter()
      .filter_map(|file| groups.remove(&file).map(|tests| (file, tests)))
      .collect()
  }

  /// The tests a terminal epilogue lists and prints bodies for:
  /// unexpected failures first, then flaky ones.
  #[must_use]
  pub fn failures_to_print(&self) -> Vec<&TestRecord> {
    let mut out: Vec<&TestRecord> = self
      .records
      .iter()
      .filter(|r| r.outcome_kind() == TestOutcomeKind::Unexpected)
      .collect();
    out.extend(
      self
        .records
        .iter()
        .filter(|r| r.outcome_kind() == TestOutcomeKind::Flaky),
    );
    out
  }

  /// Counts recomputed from the records, for a reporter that has to
  /// stand on its own (a merge replaying blobs never sees the original
  /// run's tally).
  #[must_use]
  pub fn counts(&self) -> Counts {
    let mut counts = Counts::default();
    for record in &self.records {
      match record.outcome_kind() {
        TestOutcomeKind::Expected => counts.expected += 1,
        TestOutcomeKind::Unexpected => counts.unexpected += 1,
        TestOutcomeKind::Flaky => counts.flaky += 1,
        TestOutcomeKind::Skipped => counts.skipped += 1,
      }
    }
    counts
  }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
  pub expected: usize,
  pub unexpected: usize,
  pub flaky: usize,
  pub skipped: usize,
}

/// Errors of one attempt, hard failure first. Falls back to `error`
/// when a producer only filled the single-error field.
#[must_use]
pub fn attempt_errors(outcome: &TestOutcome) -> Vec<&TestFailure> {
  if !outcome.errors.is_empty() {
    return outcome.errors.iter().collect();
  }
  outcome.error.iter().collect()
}

// ── Buffered output ──

/// A reporter's stdout. Reporters build a whole block and write it in
/// one call: a `println!` per line takes the stdout lock per line, and
/// with parallel workers finishing at once that both costs syscalls and
/// lets two reporters interleave mid-test.
/// Where a terminal reporter's bytes go. Stdout in a real run, a shared
/// buffer under test — without the second arm the only way to check what
/// `list` or `line` actually prints is to spawn a process and scrape it.
#[derive(Clone, Default)]
pub enum Out {
  #[default]
  Stdout,
  Buffer(Arc<std::sync::Mutex<String>>),
}

/// What terminal reporters wrote and is not on stdout yet. A run of short tests has several
/// lines for each time the driver of its reporters wakes, and a call into the system for
/// every one costs as much as a test.
static STDOUT: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

const MOST_HELD: usize = 32 * 1024;

fn held_stdout() -> std::sync::MutexGuard<'static, String> {
  STDOUT.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_out(held: &mut String) {
  if !held.is_empty() {
    let mut stream = std::io::stdout().lock();
    let _ = stream.write_all(held.as_bytes());
    let _ = stream.flush();
    held.clear();
  }
}

/// Put on stdout what [`Out`] has for it. The driver of a run's reporters does so whenever
/// it has no event left, so whoever drives reporters otherwise, or writes to stdout beside
/// them, does it too.
pub fn flush_stdout() {
  write_out(&mut held_stdout());
}

impl Out {
  /// A sink plus the handle to read back what was written.
  #[must_use]
  pub fn buffer() -> (Self, Arc<std::sync::Mutex<String>>) {
    let held = Arc::new(std::sync::Mutex::new(String::new()));
    (Self::Buffer(Arc::clone(&held)), held)
  }

  /// Write a block, appending a newline unless it already ends in one.
  pub fn write(&self, text: &str) {
    if text.is_empty() {
      return;
    }
    if text.ends_with('\n') {
      self.write_raw(text);
    } else {
      self.write_raw(&format!("{text}\n"));
    }
  }

  /// Write without a trailing newline (progress glyphs, status lines).
  pub fn write_raw(&self, text: &str) {
    self.write_to(false, text);
  }

  /// Pass on what a test printed, on the stream it printed it to.
  pub fn write_test_output(&self, output: &super::TestOutputEvent) {
    if output.text.ends_with('\n') {
      self.write_to(output.stderr, &output.text);
    } else {
      self.write_to(output.stderr, &format!("{}\n", output.text));
    }
  }

  fn write_to(&self, stderr: bool, text: &str) {
    match self {
      Self::Stdout if stderr => {
        flush_stdout();
        let mut stream = std::io::stderr().lock();
        let _ = stream.write_all(text.as_bytes());
      },
      Self::Stdout => {
        let mut held = held_stdout();
        held.push_str(text);
        if held.len() >= MOST_HELD {
          write_out(&mut held);
        }
      },
      Self::Buffer(held) => {
        if let Ok(mut held) = held.lock() {
          held.push_str(text);
        }
      },
    }
  }
}

// ── Output file resolution ──

/// Where a file reporter writes.
///
/// Precedence mirrors Playwright's `resolveOutputFile`: the
/// `FERRIJS_<NAME>_OUTPUT_FILE` environment variable wins, then the
/// reporter's own `outputFile` option, then `outputDir` +
/// `FERRIJS_<NAME>_OUTPUT_NAME` / the `fileName` option, and finally
/// the run's output directory with the built-in default name.
#[must_use]
pub fn resolve_output_file(
  reporter: &str,
  options: &std::collections::BTreeMap<String, serde_json::Value>,
  output_dir: &Path,
  default_name: &str,
) -> PathBuf {
  let env = super::product().env;
  let upper = reporter.to_uppercase().replace('-', "_");
  if let Some(path) = env_path(&format!("{env}_{upper}_OUTPUT_FILE")) {
    return path;
  }
  if let Some(path) = str_option(options, "outputFile").or_else(|| str_option(options, "output_file")) {
    return PathBuf::from(path);
  }
  let dir = env_path(&format!("{env}_{upper}_OUTPUT_DIR"))
    .or_else(|| {
      str_option(options, "outputDir")
        .or_else(|| str_option(options, "output_dir"))
        .map(PathBuf::from)
    })
    .unwrap_or_else(|| output_dir.to_path_buf());
  let name = std::env::var(format!("{env}_{upper}_OUTPUT_NAME"))
    .ok()
    .filter(|v| !v.is_empty())
    .or_else(|| str_option(options, "fileName").or_else(|| str_option(options, "file_name")))
    .unwrap_or_else(|| default_name.to_string());
  dir.join(name)
}

fn env_path(name: &str) -> Option<PathBuf> {
  std::env::var(name).ok().filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// A string-valued reporter option under either the camelCase name the
/// config file uses or the `snake_case` one a programmatic caller does.
#[must_use]
pub fn str_option(options: &std::collections::BTreeMap<String, serde_json::Value>, key: &str) -> Option<String> {
  options.get(key).and_then(|v| v.as_str()).map(ToString::to_string)
}

/// A boolean reporter option, also readable from the environment as
/// `FERRIJS_<REPORTER>_<KEY>` so CI can flip it without editing the
/// config — the same escape hatch Playwright's `JUnit` options have.
#[must_use]
pub fn bool_option(options: &std::collections::BTreeMap<String, serde_json::Value>, reporter: &str, key: &str) -> bool {
  let env_name = format!(
    "{}_{}_{}",
    super::product().env,
    reporter.to_uppercase().replace('-', "_"),
    to_screaming_snake(key)
  );
  if let Ok(value) = std::env::var(&env_name) {
    return matches!(value.as_str(), "1" | "true" | "TRUE" | "True" | "yes" | "on");
  }
  options
    .get(key)
    .or_else(|| options.get(&to_snake(key)))
    .and_then(serde_json::Value::as_bool)
    .unwrap_or(false)
}

fn to_snake(camel: &str) -> String {
  let mut out = String::with_capacity(camel.len() + 4);
  for c in camel.chars() {
    if c.is_ascii_uppercase() {
      out.push('_');
      out.push(c.to_ascii_lowercase());
    } else {
      out.push(c);
    }
  }
  out
}

fn to_screaming_snake(camel: &str) -> String {
  to_snake(camel).to_uppercase()
}

/// The expected status of a test, as Playwright's JSON report spells it.
#[must_use]
pub fn expected_status_str(status: ExpectedStatus) -> &'static str {
  match status {
    ExpectedStatus::Pass => "passed",
    ExpectedStatus::Fail => "failed",
    ExpectedStatus::Skip => "skipped",
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn outcome(name: &str, attempt: u32, status: TestStatus) -> Arc<TestOutcome> {
    Arc::new(TestOutcome {
      test_id: TestId {
        root_path: None,
        origin: None,
        repeat_each_index: 0,
        file: "spec.ts".into(),
        suite: None,
        name: name.into(),
        line: Some(12),
        column: Some(3),
      },
      status,
      attempt,
      max_attempts: 3,
      ..Default::default()
    })
  }

  #[test]
  fn strip_ansi_removes_csi_sequences() {
    assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
    assert_eq!(strip_ansi("plain"), "plain");
  }

  #[test]
  fn a_retried_pass_reads_as_flaky() {
    let mut collector = ResultCollector::new();
    collector.observe(&ReporterEvent::TestFinished {
      outcome: outcome("t", 1, TestStatus::Failed),
    });
    collector.observe(&ReporterEvent::TestFinished {
      outcome: outcome("t", 2, TestStatus::Passed),
    });
    assert_eq!(collector.records().len(), 1);
    assert_eq!(collector.records()[0].outcome_kind(), TestOutcomeKind::Flaky);
    assert_eq!(collector.counts().flaky, 1);
  }

  #[test]
  fn an_expected_failure_is_not_a_failure() {
    let mut failing = TestOutcome {
      status: TestStatus::Failed,
      expected_status: ExpectedStatus::Fail,
      ..Default::default()
    };
    failing.test_id.name = "known bug".into();
    let mut collector = ResultCollector::new();
    collector.observe(&ReporterEvent::TestFinished {
      outcome: Arc::new(failing),
    });
    assert_eq!(collector.records()[0].outcome_kind(), TestOutcomeKind::Expected);
    assert!(collector.records()[0].ok());
  }

  #[test]
  fn error_location_comes_from_the_first_stack_frame() {
    let loc = parse_error_location("    at doThing (tests/a.spec.ts:42:9)\n    at other (b.ts:1:1)");
    assert_eq!(
      loc,
      Some(ErrorLocation {
        file: "tests/a.spec.ts".into(),
        line: 42,
        column: 9
      })
    );
  }

  #[test]
  fn error_location_accepts_a_rust_frame_without_a_column() {
    let loc = parse_error_location("at crates/x/src/lib.rs:17");
    assert_eq!(
      loc,
      Some(ErrorLocation {
        file: "crates/x/src/lib.rs".into(),
        line: 17,
        column: 0
      })
    );
  }

  #[test]
  fn output_file_prefers_the_option_over_the_default() {
    let mut options = std::collections::BTreeMap::new();
    options.insert("outputFile".to_string(), serde_json::json!("/tmp/custom.xml"));
    let path = resolve_output_file("junit", &options, Path::new("/out"), "junit.xml");
    assert_eq!(path, PathBuf::from("/tmp/custom.xml"));
    let path = resolve_output_file(
      "junit",
      &std::collections::BTreeMap::default(),
      Path::new("/out"),
      "junit.xml",
    );
    assert_eq!(path, PathBuf::from("/out/junit.xml"));
  }

  #[test]
  fn error_location_strips_panicked_at_prefix() {
    let loc = parse_error_location("panicked at tests/login.rs:42:9\nstack backtrace:");
    assert_eq!(
      loc,
      Some(ErrorLocation {
        file: "tests/login.rs".into(),
        line: 42,
        column: 9
      })
    );
  }
}
