//! What every reporter that writes to a terminal shares: the numbered
//! failures, the `───` headers, the slow files and the counts at the end.
//! Mirrors `packages/playwright/src/reporters/base.ts`, so `list`, `line`,
//! `dot`, `failures` and `github` tell the same run the same way.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use rustc_hash::{FxHashMap, FxHashSet};

use super::ReporterEvent;
use super::api;
use super::base::{
  Out, ResultCollector, Screen, TestRecord, attempt_errors, bool_option, indent, ms_to_string, strip_ansi,
  truncate_chars,
};
use crate::config::{ReportSlowTestsConfig, ReporterConfig, TestConfig};
use crate::model::{
  Attachment, AttachmentBody, ExpectedStatus, StepCategory, StepStatus, TestFailure, TestId, TestOutcome,
  TestOutcomeKind, TestStatus, TestStep,
};

/// How tests and their failures are written.
#[derive(Debug, Clone)]
pub struct Style {
  pub screen: Screen,
  /// Playwright's `omitTags`: leave a test's tags off its title.
  pub omit_tags: bool,
  /// The tags of the whole run, which say nothing about one test.
  pub run_tags: Vec<String>,
}

impl Style {
  #[must_use]
  pub const fn new(screen: Screen) -> Self {
    Self {
      screen,
      omit_tags: false,
      run_tags: Vec::new(),
    }
  }

  /// `[project] › file:line:column › suite › name @tag`, Playwright's
  /// `formatTestTitle`. A test from another module has the place in that after its file.
  #[must_use]
  pub fn title(&self, outcome: &TestOutcome) -> String {
    let tags = api::tags(&outcome.annotations);
    self.title_of(&outcome.test_id, &outcome.project_name, &tags)
  }

  /// [`Self::title`] of a test that has not finished.
  #[must_use]
  pub fn title_of(&self, id: &TestId, project: &str, tags: &[String]) -> String {
    let mut title = String::with_capacity(id.file.len() + id.name.len() + 32);
    if !project.is_empty() {
      let _ = write!(title, "[{project}] › ");
    }
    title += &id.file;
    if let Some(origin) = &id.origin {
      title += " › ";
      title += &origin.file;
    }
    if let Some(line) = id.line {
      let _ = write!(title, ":{line}");
      // Gherkin names no columns.
      if let Some(column) = id.column {
        let _ = write!(title, ":{column}");
      }
    }
    // The titles lead with the file.
    for part in id.titles().skip(1) {
      title += " › ";
      title += part;
    }
    if !self.omit_tags {
      let untold = tags.iter().filter(|tag| !self.run_tags.contains(tag));
      let untold: Vec<&str> = untold.map(String::as_str).filter(|tag| !title.contains(tag)).collect();
      for tag in untold {
        title.push(' ');
        title += tag;
      }
    }
    title
  }

  /// The `1) [project] › file:12:3 › suite › name ─────` line. For an `error`
  /// it goes on to the deepest step that failed.
  #[must_use]
  pub fn header(&self, record: &TestRecord, pad: &str, index: Option<usize>, error: bool) -> String {
    let title = self.title(record.last());
    let mut header = match index {
      Some(index) => format!("{pad}{index}) {title}"),
      None => format!("{pad}{title}"),
    };
    if error {
      let failed = record
        .attempts
        .iter()
        .filter(|attempt| !attempt_errors(attempt).is_empty());
      let mut paths = failed.map(|attempt| failing_step_path(&attempt.steps));
      // Attempts that failed at different steps name none.
      if let Some(path) = paths.next()
        && paths.all(|other| other == path)
      {
        for step in path {
          header += " › ";
          header += step;
        }
      }
    }
    self.screen.separator(&header)
  }

  /// One error as a terminal shows it: the message, what differed, and where.
  #[must_use]
  pub fn error(&self, failure: &TestFailure) -> String {
    let mut out = failure.headline().trim_end().to_string();
    if let Some(diff) = failure.diff.as_ref().filter(|diff| !diff.trim().is_empty()) {
      for line in diff.trim_end().lines() {
        out.push('\n');
        out += &style_diff_line(self.screen, line);
      }
    }
    if let Some(snippet) = &failure.snippet {
      out += "\n\n";
      out += snippet;
    }
    if let Some(stack) = failure.stack.as_ref().filter(|stack| !stack.trim().is_empty()) {
      out.push('\n');
      out += &self.screen.dim(stack.trim_end());
    }
    out
  }

  /// All about a test that failed: each attempt's errors, and what it left.
  /// `last` keeps to the latest attempt.
  #[must_use]
  pub fn failure(&self, record: &TestRecord, index: Option<usize>, last: bool) -> String {
    let screen = self.screen;
    let mut lines = vec![screen.red(&self.header(record, "  ", index, true))];
    let skipped = if last { record.attempts.len() - 1 } else { 0 };
    for attempt in record.attempts.iter().skip(skipped) {
      let errors = attempt_errors(attempt);
      if errors.is_empty() {
        continue;
      }
      if attempt.attempt > 1 {
        lines.push(String::new());
        lines.push(screen.dim(&screen.separator(&format!("    Retry #{}", attempt.attempt - 1))));
      }
      if is_scenario(&attempt.steps) {
        lines.push(String::new());
        self.steps(&attempt.steps, 4, &mut lines);
      }
      for error in errors {
        lines.push(String::new());
        lines.push(indent(&self.error(error), "    "));
      }
      self.attachments(&attempt.attachments, &mut lines);
    }
    lines.push(String::new());
    lines.join("\n")
  }

  /// The hooks and steps of a scenario and how each went. The errors follow
  /// them in full.
  fn steps(&self, steps: &[TestStep], pad: usize, lines: &mut Vec<String>) {
    let screen = self.screen;
    for step in steps.iter().filter(|step| step.category.is_visible()) {
      let (mark, title) = match step.status {
        StepStatus::Passed => (screen.green("\u{2713}"), step.title.clone()),
        StepStatus::Failed => (screen.red("\u{2717}"), screen.red(&step.title)),
        StepStatus::Skipped => (screen.dim("\u{2212}"), screen.dim(&step.title)),
        StepStatus::Pending => (screen.yellow("\u{25cb}"), screen.yellow(&step.title)),
      };
      lines.push(format!("{:pad$}{mark} {title}", ""));
      self.steps(&step.steps, pad + 2, lines);
    }
  }

  /// `attachment #N: name (type)` blocks: the path of a file, the head of a
  /// text, and the command that opens a trace.
  fn attachments(&self, attachments: &[Attachment], lines: &mut Vec<String>) {
    let screen = self.screen;
    for (at, group) in grouped(attachments).into_iter().enumerate() {
      let Attachment {
        name,
        content_type,
        body,
        ..
      } = group.first;
      if name == "error-context"
        && let AttachmentBody::Path(path) = body
      {
        lines.push(String::new());
        lines.push(screen.dim(&format!("    Error Context: {}", shown(path))));
        continue;
      }
      let told = matches!(body, AttachmentBody::Path(_)) || content_type.starts_with("text/");
      if name.starts_with('_') || !told {
        continue;
      }
      lines.push(String::new());
      let title = screen.bold(&group.name);
      let header = format!("    attachment #{}: {title} ({content_type})", at + 1);
      lines.push(screen.dim(&screen.separator(&header)));
      match body {
        _ if !group.images.is_empty() => {
          let images = group.images.iter();
          lines.extend(images.map(|(label, path)| screen.dim(&format!("    {label:<9} {}", shown(path)))));
        },
        AttachmentBody::Path(path) => {
          let path = shown(path);
          lines.push(screen.dim(&format!("    {path}")));
          if name == "trace"
            && let Some(command) = super::product().show_trace
          {
            let quoted = if path.contains(char::is_whitespace) {
              format!("\"{path}\"")
            } else {
              path.to_string()
            };
            lines.push(screen.dim("    Usage:"));
            lines.push(String::new());
            lines.push(screen.dim(&format!("        {command} {quoted}")));
            lines.push(String::new());
          }
        },
        AttachmentBody::Bytes(bytes) => {
          let text = truncate_chars(&String::from_utf8_lossy(bytes), 300);
          lines.push(screen.dim(&indent(&text, "    ")));
        },
      }
      lines.push(screen.dim(&screen.separator("   ")));
    }
  }
}

/// Whether these are the steps of a Gherkin scenario.
fn is_scenario(steps: &[TestStep]) -> bool {
  let gherkin = |step: &TestStep| {
    let metadata = step.metadata.as_ref();
    metadata.is_some_and(|metadata| metadata.get("bdd_keyword").is_some())
  };
  steps.iter().any(gherkin)
}

/// Titles down to the deepest step that failed. It ends where more than one
/// did, as no single path leads on.
fn failing_step_path(steps: &[TestStep]) -> Vec<&str> {
  let mut failed = steps.iter().filter(|step| step.error.is_some());
  let (Some(step), None) = (failed.next(), failed.next()) else {
    return Vec::new();
  };
  if step.category != StepCategory::TestStep {
    return Vec::new();
  }
  let mut path = vec![step.title.as_str()];
  path.extend(failing_step_path(&step.steps));
  path
}

/// An attachment, or the images of one snapshot comparison.
struct Group<'a> {
  name: String,
  first: &'a Attachment,
  images: Vec<(&'static str, &'a Path)>,
}

/// Playwright's `groupAttachments`: `x-expected`, `x-actual`, `x-diff` and
/// `x-previous` are one.
fn grouped(attachments: &[Attachment]) -> Vec<Group<'_>> {
  const PARTS: [(&str, &str); 4] = [
    ("-expected", "Expected:"),
    ("-actual", "Received:"),
    ("-previous", "Previous:"),
    ("-diff", "Diff:"),
  ];
  let mut groups: Vec<Group<'_>> = Vec::new();
  for attachment in attachments {
    let stem = match attachment.name.rsplit_once('.') {
      Some((stem, extension)) if !extension.contains('-') => stem,
      _ => &attachment.name,
    };
    let part = PARTS
      .iter()
      .find_map(|(suffix, label)| Some((stem.strip_suffix(suffix)?, *label)));
    let (AttachmentBody::Path(path), Some((name, label))) = (&attachment.body, part) else {
      groups.push(Group {
        name: attachment.name.clone(),
        first: attachment,
        images: Vec::new(),
      });
      continue;
    };
    let image = (label, path.as_path());
    let known = groups
      .iter_mut()
      .find(|group| group.name == name && !group.images.is_empty());
    match known {
      Some(group) => group.images.push(image),
      None => groups.push(Group {
        name: name.to_string(),
        first: attachment,
        images: vec![image],
      }),
    }
  }
  let order = |label: &str| PARTS.iter().position(|(_, known)| *known == label);
  for group in &mut groups {
    group.images.sort_by_key(|(label, _)| order(label));
  }
  groups
}

/// `path` from the directory the run was started in, when it is in there.
fn shown(path: &Path) -> Cow<'_, str> {
  let cwd = std::env::current_dir().ok();
  let relative = cwd.and_then(|cwd| path.strip_prefix(cwd).ok());
  relative.unwrap_or(path).to_string_lossy()
}

/// Colour one line of an assertion's body: its labels, and the `-` and `+` of
/// a diff, which stand at the start of the line where the bullets of a call
/// log do not.
#[must_use]
pub fn style_diff_line(screen: Screen, line: &str) -> String {
  const LABELS: [&str; 8] = [
    "Expected:",
    "Expected substring:",
    "Expected pattern:",
    "Received:",
    "Received string:",
    "Diff:",
    "Locator:",
    "Page URL:",
  ];
  let trimmed = line.trim_start();
  if LABELS.iter().any(|label| trimmed.starts_with(label)) {
    screen.label(line)
  } else if line.starts_with('-') && !line.starts_with("--") {
    screen.red(line)
  } else if line.starts_with('+') && !line.starts_with("++") {
    screen.green(line)
  } else {
    line.to_string()
  }
}

/// `line` in at most `width` columns, its escapes left whole. The end is what
/// tells two tests apart, so the start is what goes.
#[must_use]
pub fn fit(line: &str, width: usize) -> Cow<'_, str> {
  let plain = strip_ansi(line);
  let mut over = console::measure_text_width(&plain).saturating_sub(width);
  if over == 0 {
    return Cow::Borrowed(line);
  }
  over += 1;
  let mut out = String::with_capacity(line.len());
  let mut escape = false;
  let mut cut = false;
  for c in line.chars() {
    if escape || c == '\u{1b}' {
      out.push(c);
      escape = c == '\u{1b}' || !c.is_ascii_alphabetic();
      continue;
    }
    if over > 0 {
      over = over.saturating_sub(console::measure_text_width(c.encode_utf8(&mut [0; 4])));
      continue;
    }
    if !cut {
      out.push('…');
      cut = true;
    }
    out.push(c);
  }
  Cow::Owned(out)
}

/// Whether the attempt ended the way the test says it should.
#[must_use]
pub fn as_expected(outcome: &TestOutcome) -> bool {
  match outcome.expected_status {
    ExpectedStatus::Pass => outcome.status == TestStatus::Passed,
    ExpectedStatus::Fail => outcome.status == TestStatus::Failed,
    ExpectedStatus::Skip => outcome.status == TestStatus::Skipped,
  }
}

/// A test that failed and will be tried again.
#[must_use]
pub fn will_retry(outcome: &TestOutcome) -> bool {
  outcome.status.is_failure() && !as_expected(outcome) && outcome.attempt < outcome.max_attempts
}

/// Tells the tests that run at the same time apart.
#[must_use]
pub fn running_key(id: &TestId, project: &str) -> String {
  let mut key = id.execution_key();
  key.push('\0');
  key.push_str(project);
  key
}

/// A terminal and what the run has told it.
#[derive(Clone)]
pub struct Term {
  /// Where it writes. A test reads back what a run would have printed.
  pub out: Out,
  pub style: Style,
  pub collector: ResultCollector,
  /// Playwright's `quiet`: what tests print is left out.
  quiet: bool,
  slow: Option<ReportSlowTestsConfig>,
  shard: Option<(u64, u64)>,
  /// Those of the tests that have some, by [`running_key`].
  tags: FxHashMap<String, Vec<String>>,
}

impl Term {
  /// The terminal of the process, as `entry` of `config` wants it.
  #[must_use]
  pub fn new(entry: &ReporterConfig, config: &TestConfig) -> Self {
    let mut style = Style::new(Screen::detect());
    style.omit_tags = bool_option(&entry.options, &entry.name, "omitTags");
    Self {
      out: Out::default(),
      style,
      collector: ResultCollector::new(),
      quiet: config.quiet,
      slow: config.report_slow_tests.clone(),
      shard: None,
      tags: FxHashMap::default(),
    }
  }

  /// One without colours or a cursor, that writes to `out`.
  #[must_use]
  pub fn plain(out: Out) -> Self {
    Self {
      out,
      style: Style::new(Screen::plain()),
      collector: ResultCollector::new(),
      quiet: false,
      slow: Some(ReportSlowTestsConfig::default()),
      shard: None,
      tags: FxHashMap::default(),
    }
  }

  #[must_use]
  pub const fn screen(&self) -> Screen {
    self.style.screen
  }

  /// Take note of `event`, before anything is written about it.
  pub fn observe(&mut self, event: &ReporterEvent) {
    if let ReporterEvent::RunStarted { preamble, .. } = event {
      let config = &preamble.config;
      let tags = config["tags"].as_array().into_iter().flatten();
      self.style.run_tags = tags.filter_map(|tag| tag.as_str().map(str::to_string)).collect();
      let shard = &config["shard"];
      self.shard = shard["current"].as_u64().zip(shard["total"].as_u64());
    }
    if let ReporterEvent::TestStarted {
      test_id, project, tags, ..
    } = event
      && !tags.is_empty()
    {
      self.tags.insert(running_key(test_id, project), tags.clone());
    }
    self.collector.observe(event);
  }

  /// The tags of a test that has started.
  #[must_use]
  pub fn tags_of(&self, id: &TestId, project: &str) -> &[String] {
    if self.tags.is_empty() {
      return &[];
    }
    self.tags.get(&running_key(id, project)).map_or(&[], Vec::as_slice)
  }

  /// Pass on what a test printed. `false` when it is not wanted.
  #[expect(clippy::must_use_candidate, reason = "what matters is that it was printed")]
  pub fn test_output(&self, output: &super::TestOutputEvent) -> bool {
    if !self.quiet {
      self.out.write_test_output(output);
    }
    !self.quiet
  }

  /// `Running N tests using M workers`, with the shard and the seed that would
  /// repeat this very run.
  #[must_use]
  pub fn starting_message(&self) -> String {
    let screen = self.screen();
    let run = &self.collector.run;
    let (total, workers) = (run.total_tests, run.num_workers);
    if total == 0 {
      return String::new();
    }
    let mut details = String::new();
    if let Some((current, of)) = self.shard {
      let _ = write!(details, ", shard {current} of {of}");
    }
    if let Some(seed) = run.metadata.get("shuffleSeed").and_then(serde_json::Value::as_str) {
      let _ = write!(details, ", shuffle seed {seed}");
    }
    let plural = |count: bool| if count { "s" } else { "" };
    format!(
      "\n{}{total}{}{workers}{}",
      screen.dim("Running "),
      screen.dim(&format!(" test{} using ", plural(total != 1))),
      screen.dim(&format!(" worker{}{details}", plural(workers != 1))),
    )
  }

  /// The files that took longest, slowest first. Only those a single worker
  /// ran: one split between workers took that long by being run at once.
  #[must_use]
  pub fn slow_files(&self) -> Vec<(String, Duration)> {
    let Some(config) = &self.slow else {
      return Vec::new();
    };
    let threshold = Duration::from_millis(config.threshold);
    let mut files: FxHashMap<(&str, &str), (Duration, FxHashSet<u32>)> = FxHashMap::default();
    for record in self.collector.records() {
      let (took, workers) = files.entry((&record.key.project, &record.key.file)).or_default();
      for attempt in &record.attempts {
        *took += attempt.duration;
        workers.insert(attempt.worker_index);
      }
    }
    let alone = files
      .into_iter()
      .filter(|(_, (took, workers))| workers.len() == 1 && *took > threshold);
    let name = |(project, file): (&str, &str)| match project {
      "" => file.to_string(),
      project => format!("[{project}] › {file}"),
    };
    let mut slow: Vec<(String, Duration)> = alone.map(|(key, (took, _))| (name(key), took)).collect();
    slow.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    if config.max > 0 {
      slow.truncate(config.max);
    }
    slow
  }

  /// How the run ends: the failures when `full`, the slow files, the counts.
  #[must_use]
  pub fn epilogue(&self, full: bool) -> String {
    let screen = self.screen();
    let mut lines: Vec<String> = Vec::new();
    if full {
      let failures = self.collector.failures_to_print();
      if !failures.is_empty() {
        lines.push(String::new());
      }
      for (at, record) in failures.into_iter().enumerate() {
        lines.push(self.style.failure(record, Some(at + 1), false));
      }
    }
    let slow = self.slow_files();
    for (file, took) in &slow {
      let took = screen.yellow(&format!(" ({})", ms_to_string(*took)));
      lines.push(format!("{}{file}{took}", screen.yellow("  Slow test file: ")));
    }
    if !slow.is_empty() {
      lines.push(screen.yellow("  Consider splitting slow test files to speed up parallel execution."));
    }
    lines.push(self.summary());
    lines.join("\n")
  }

  /// The counts, with the tests that failed, were interrupted or are flaky.
  #[must_use]
  pub fn summary(&self) -> String {
    let screen = self.screen();
    let mut lines: Vec<String> = Vec::new();
    let records = self.collector.records();
    let mut list_of = |what: &str, paint: fn(Screen, &str) -> String, tests: &[&TestRecord]| {
      if !tests.is_empty() {
        lines.push(paint(screen, &format!("  {} {what}", tests.len())));
      }
      for record in tests {
        lines.push(paint(screen, &self.style.header(record, "    ", None, false)));
      }
    };
    let interrupted = |record: &&TestRecord| record.last().status == TestStatus::Interrupted;
    let of = |kind: TestOutcomeKind| -> Vec<&TestRecord> {
      let tests = records.iter().filter(|record| record.outcome_kind() == kind);
      tests.filter(|record| !interrupted(record)).collect()
    };
    let failed = of(TestOutcomeKind::Unexpected);
    let flaky = of(TestOutcomeKind::Flaky);
    let stopped: Vec<&TestRecord> = records.iter().filter(interrupted).collect();
    list_of("failed", Screen::red, &failed);
    list_of("interrupted", Screen::yellow, &stopped);
    list_of("flaky", Screen::yellow, &flaky);

    // One that nobody said to skip was going to run, as was one that says why it did not.
    let (skipped, held): (Vec<_>, Vec<_>) = of(TestOutcomeKind::Skipped).into_iter().partition(|record| {
      let last = record.last();
      last.expected_status == ExpectedStatus::Skip && last.error.is_none()
    });
    let did_not_run = held.len() + self.collector.run.planned.saturating_sub(records.len());
    if !skipped.is_empty() {
      lines.push(screen.yellow(&format!("  {} skipped", skipped.len())));
    }
    if did_not_run > 0 {
      lines.push(screen.yellow(&format!("  {did_not_run} did not run")));
    }
    let passed = of(TestOutcomeKind::Expected).len();
    if passed > 0 {
      let took = screen.dim(&format!(" ({})", ms_to_string(self.collector.run.duration)));
      lines.push(format!("{}{took}", screen.green(&format!("  {passed} passed"))));
    }
    let errors = self.collector.errors.len();
    if errors > 0 && passed + failed.len() + flaky.len() + stopped.len() > 0 {
      lines.push(screen.red(&if errors == 1 {
        "  1 error was not a part of any test, see above for details".to_string()
      } else {
        format!("  {errors} errors were not a part of any test, see above for details")
      }));
    }
    lines.join("\n")
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::*;
  use crate::model::TestAnnotation;

  fn outcome() -> TestOutcome {
    TestOutcome {
      project_name: "chromium".into(),
      test_id: TestId {
        file: "a.spec.ts".into(),
        suite: Some("a.spec.ts::group".into()),
        name: "works @fast".into(),
        line: Some(4),
        column: Some(2),
        ..TestId::default()
      },
      annotations: vec![TestAnnotation::Tag("@fast".into()), TestAnnotation::Tag("@slow".into())],
      ..TestOutcome::default()
    }
  }

  fn record(outcomes: Vec<TestOutcome>) -> TestRecord {
    let mut collector = ResultCollector::new();
    for outcome in outcomes {
      collector.observe(&ReporterEvent::TestFinished {
        outcome: Arc::new(outcome),
      });
    }
    collector.records()[0].clone()
  }

  #[test]
  fn a_title_names_the_project_the_location_and_the_tags_it_lacks() {
    let mut style = Style::new(Screen::plain());
    let title = "[chromium] › a.spec.ts:4:2 › group › works @fast";
    assert_eq!(style.title(&outcome()), format!("{title} @slow"));
    style.run_tags = vec!["@slow".into()];
    assert_eq!(style.title(&outcome()), title);
    style.run_tags.clear();
    style.omit_tags = true;
    assert_eq!(style.title(&outcome()), title);
  }

  #[test]
  fn the_images_of_a_comparison_are_one_attachment() {
    let image = |name: &str| Attachment {
      name: name.into(),
      content_type: "image/png".into(),
      body: AttachmentBody::Path(format!("/out/{name}").into()),
      step_id: None,
    };
    let mut failed = outcome();
    failed.status = TestStatus::Failed;
    failed.error = Some(TestFailure::msg("differs"));
    failed.attachments = vec![
      image("home-diff.png"),
      image("home-expected.png"),
      image("home-actual.png"),
      image("other.png"),
    ];
    let text = Style::new(Screen::plain()).failure(&record(vec![failed]), Some(1), false);
    let expected = "    Expected: /out/home-expected.png\n    Received: /out/home-actual.png\n    Diff:     \
                    /out/home-diff.png\n";
    assert!(text.contains("attachment #1: home (image/png)"), "{text}");
    assert!(text.contains(expected), "{text}");
    assert!(text.contains("attachment #2: other.png (image/png)"), "{text}");
  }

  #[test]
  fn the_tags_of_a_running_test_and_what_never_ran_are_known_without_the_tree() {
    let mut term = Term::plain(Out::default());
    term.observe(&ReporterEvent::RunStarted {
      total_tests: 3,
      num_workers: 1,
      metadata: serde_json::Value::Null,
      start_time: std::time::SystemTime::UNIX_EPOCH,
      preamble: Arc::new(api::RunPreamble::empty()),
    });
    let one = outcome();
    term.observe(&ReporterEvent::TestStarted {
      test_id: one.test_id.clone(),
      project: "chromium".into(),
      attempt: 1,
      tags: vec!["@slow".into()],
      worker_id: 0,
    });
    assert_eq!(term.tags_of(&one.test_id, "chromium"), ["@slow"]);
    assert_eq!(term.tags_of(&one.test_id, "firefox"), [""; 0]);
    term.observe(&ReporterEvent::TestFinished { outcome: Arc::new(one) });
    let summary = term.summary();
    assert!(
      summary.contains("2 did not run") && summary.contains("1 passed"),
      "{summary}"
    );
  }

  #[test]
  fn a_line_is_cut_at_its_start_and_keeps_its_colours() {
    assert_eq!(fit("short", 10), "short");
    assert_eq!(fit("a long title", 6), "…title");
    assert_eq!(fit("\u{1b}[31ma long title\u{1b}[0m", 6), "\u{1b}[31m…title\u{1b}[0m");
  }

  #[test]
  fn a_diff_is_coloured_and_a_call_log_is_not() {
    let screen = Screen {
      colors: true,
      ..Screen::plain()
    };
    for plain in [
      "  - Expect \"toHaveText\" with timeout 5000ms",
      "    - waiting for locator('h1')",
    ] {
      assert_eq!(style_diff_line(screen, plain), plain);
    }
    for styled in [
      "- Expected  - 1",
      "+ Received  + 1",
      "Expected substring: \"foo\"",
      "Locator: locator('h1')",
    ] {
      assert_ne!(style_diff_line(screen, styled), styled);
    }
  }
}
