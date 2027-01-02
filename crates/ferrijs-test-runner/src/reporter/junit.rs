//! `JUnit` XML reporter for CI integration.
//!
//! Mirrors `packages/playwright/src/reporters/junit.ts`:
//! one `<testsuite>` per file per project, `<properties>` carrying the
//! test's annotations (the Xray convention), errors classified into
//! `<failure>` (an assertion) vs `<error>` (a thrown exception), and
//! attachments announced as `[[ATTACHMENT|path]]` inside `<system-out>`
//! — the marker Jenkins, Xray and Bamboo all look for.

use std::fmt::Write as _;
use std::path::PathBuf;

use crate::model::{TestOutcome, TestOutcomeKind, TestStatus};
use crate::reporter::api::Case;
use crate::reporter::base::{self, ResultCollector, Screen, TestRecord};
use crate::reporter::term::Style;
use crate::reporter::tree::ReportTree;
use crate::reporter::{Reporter, ReporterEvent};

#[expect(
  clippy::struct_excessive_bools,
  reason = "Playwright's JUnit reporter options: includeProjectInTestName, includeRetries, stripANSIControlSequences and omitting tags are independent switches, not states of one thing"
)]
pub struct JUnitReporter {
  output_path: PathBuf,
  collector: ResultCollector,
  timestamp: String,
  include_project_in_test_name: bool,
  include_retries: bool,
  strip_ansi: bool,
  omit_tags: bool,
  /// Where `file` attributes are relative to; none are written without it.
  file_root: Option<PathBuf>,
  only_failures: bool,
  suite_id: String,
  suite_name: String,
}

impl JUnitReporter {
  #[must_use]
  pub fn new(output_path: PathBuf) -> Self {
    Self {
      output_path,
      collector: ResultCollector::new(),
      timestamp: crate::identity::now_iso8601(),
      include_project_in_test_name: false,
      include_retries: false,
      strip_ansi: false,
      omit_tags: false,
      file_root: None,
      only_failures: false,
      suite_id: String::new(),
      suite_name: String::new(),
    }
  }

  /// Include only unexpected, flaky, and interrupted tests in the report
  /// (Playwright's `onlyFailures`). It tells each of their attempts apart, as
  /// [`Self::with_include_retries`] does.
  #[must_use]
  pub fn with_only_failures(mut self, only_failures: bool) -> Self {
    self.only_failures = only_failures;
    self.include_retries |= only_failures;
    self
  }

  /// Give every `<testcase>` its test file, relative to `root`
  /// (Playwright's `addFileAttribute` and `fileRoot`).
  #[must_use]
  pub fn with_file_root(mut self, root: Option<PathBuf>) -> Self {
    self.file_root = root;
    self
  }

  /// Prefix every `<testcase name>` with `[project]`. Without it, two
  /// projects running the same file produce indistinguishable cases.
  #[must_use]
  pub fn with_include_project_in_test_name(mut self, include: bool) -> Self {
    self.include_project_in_test_name = include;
    self
  }

  /// Report each retry as its own `<flakyFailure>` / `<rerunFailure>`
  /// child instead of collapsing a test to its final attempt.
  #[must_use]
  pub fn with_include_retries(mut self, include: bool) -> Self {
    self.include_retries |= include;
    self
  }

  /// Drop ANSI escapes from every attribute and text node. Some XML
  /// consumers render them literally.
  #[must_use]
  pub fn with_strip_ansi(mut self, strip: bool) -> Self {
    self.strip_ansi = strip;
    self
  }

  /// Leave tag annotations out of the `<properties>` block.
  #[must_use]
  pub fn with_omit_tags(mut self, omit: bool) -> Self {
    self.omit_tags = omit;
    self
  }

  #[must_use]
  pub fn with_suite_id(mut self, id: String) -> Self {
    self.suite_id = id;
    self
  }

  #[must_use]
  pub fn with_suite_name(mut self, name: String) -> Self {
    self.suite_name = name;
    self
  }

  fn render(&self) -> String {
    let mut totals = Totals::default();
    let mut body = String::new();
    let tree = ReportTree::of(&self.collector);
    for (project, file) in tree.files() {
      let mut cases = file.all_cases();
      cases.retain(|case| !self.only_failures || tree.is_failure(case));
      // As they are written, where the tree lists describes before tests.
      cases.sort_by_key(|case| (case.location.line, case.location.column));
      if !cases.is_empty() {
        let title = file.location.as_ref().map_or(&file.title, |location| &location.file);
        body.push_str(&self.render_suite(&tree, &project.title, title, &cases, &mut totals));
      }
    }

    let mut xml = String::with_capacity(body.len() + 512);
    let _ = writeln!(xml, r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    let _ = writeln!(
      xml,
      r#"<testsuites id="{}" name="{}" tests="{}" failures="{}" skipped="{}" errors="{}" time="{:.3}">"#,
      self.attr(&self.suite_id),
      self.attr(&self.suite_name),
      totals.tests,
      totals.failures,
      totals.skipped,
      totals.errors,
      self.collector.run.duration.as_secs_f64(),
    );
    xml.push_str(&body);
    let _ = writeln!(xml, "</testsuites>");
    xml
  }

  fn render_suite(
    &self,
    tree: &ReportTree<'_>,
    project: &str,
    file: &str,
    tests: &[&Case],
    totals: &mut Totals,
  ) -> String {
    let mut cases = String::new();
    let mut suite = Totals::default();
    for case in tests {
      suite.tests += 1;
      if tree.outcome(case) == TestOutcomeKind::Skipped {
        suite.skipped += 1;
      }
      cases.push_str(&self.render_case(project, file, case, tree.record(case), &mut suite));
    }
    let duration: f64 = tests
      .iter()
      .filter_map(|case| tree.record(case))
      .flat_map(|r| r.attempts.iter())
      .map(|a| a.duration.as_secs_f64())
      .sum();

    totals.tests += suite.tests;
    totals.skipped += suite.skipped;
    totals.failures += suite.failures;
    totals.errors += suite.errors;

    let mut xml = String::new();
    let _ = writeln!(
      xml,
      r#"  <testsuite name="{}" timestamp="{}" hostname="{}" tests="{}" failures="{}" skipped="{}" time="{duration:.3}" errors="{}">"#,
      self.attr(file),
      self.attr(&self.timestamp),
      self.attr(project),
      suite.tests,
      suite.failures,
      suite.skipped,
      suite.errors,
    );
    xml.push_str(&cases);
    let _ = writeln!(xml, "  </testsuite>");
    xml
  }

  /// `record` is what became of `case`, `None` if the run never got to it.
  fn render_case(
    &self,
    project: &str,
    file: &str,
    case: &Case,
    record: Option<&TestRecord>,
    suite: &mut Totals,
  ) -> String {
    let prefix = if self.include_project_in_test_name && !project.is_empty() {
      format!("[{project}] ")
    } else {
      String::new()
    };
    // All but the root, the project and the file.
    let name = format!("{prefix}{}", case.title_path[3..].join(" \u{203a} "));
    let Some(record) = record.filter(|record| record.outcome_kind() != TestOutcomeKind::Skipped) else {
      let time = record.map_or(0.0, |record| record.total_duration().as_secs_f64());
      let properties = match record {
        Some(record) => self.render_properties(&record.last().annotations),
        None => properties(case.annotations.iter().map(|noted| {
          let description = noted.description.as_deref().unwrap_or_default();
          (self.attr(&noted.kind), self.attr(description))
        })),
      };
      return self.testcase(&name, file, case, time, &format!("{properties}      <skipped/>\n"));
    };

    // With each attempt told apart, the case itself is about the one that
    // passed, or else about the first.
    let told = match (self.include_retries, record.ok()) {
      (true, true) => record.attempts.len().saturating_sub(1),
      _ => 0,
    };
    let own = record.attempts.get(told);
    let time = if self.include_retries {
      own.map_or(0.0, |attempt| attempt.duration.as_secs_f64())
    } else {
      record.total_duration().as_secs_f64()
    };

    let mut children = String::new();
    children.push_str(&self.render_properties(&record.last().annotations));

    if self.include_retries {
      children.push_str(&self.render_stdio(&own.into_iter().collect::<Vec<_>>()));
      let retry_kind = if record.ok() { "flaky" } else { "rerun" };
      for (at, attempt) in record.attempts.iter().enumerate() {
        if at != told && !matches!(attempt.status, TestStatus::Passed | TestStatus::Skipped) {
          children.push_str(&self.render_retry_entry(attempt, retry_kind));
        }
      }
      // A test that recovered on retry counts as passing: no <failure>.
      if !record.ok() {
        children.push_str(&self.render_failure(record, suite));
      }
    } else {
      let all: Vec<&std::sync::Arc<TestOutcome>> = record.attempts.iter().collect();
      children.push_str(&self.render_stdio(&all));
      if !record.ok() {
        children.push_str(&self.render_failure(record, suite));
      }
    }

    self.testcase(&name, file, case, time, &children)
  }

  fn testcase(&self, name: &str, file: &str, case: &Case, time: f64, children: &str) -> String {
    format!(
      "    <testcase name=\"{}\" classname=\"{}\" time=\"{time:.3}\"{}>\n{children}    </testcase>\n",
      self.attr(name),
      self.attr(file),
      self.file_attribute(&case.location.file),
    )
  }

  fn file_attribute(&self, file: &str) -> String {
    let Some(root) = &self.file_root else {
      return String::new();
    };
    let path = PathBuf::from(file);
    let relative = pathdiff(&path, root).unwrap_or(path);
    let posix = relative.to_string_lossy().replace('\\', "/");
    format!(r#" file="{}""#, self.attr(&posix))
  }

  /// Annotations as `<properties>` — the Xray `JUnit` extension, and the
  /// only standard slot a `JUnit` consumer has for test metadata.
  fn render_properties(&self, annotations: &[crate::model::TestAnnotation]) -> String {
    let told = annotations.iter().filter_map(annotation_pair);
    let told = told.filter(|(kind, _)| !self.omit_tags || kind != "tag");
    properties(told.map(|(kind, description)| (self.attr(&kind), self.attr(&description))))
  }

  fn render_failure(&self, record: &TestRecord, suite: &mut Totals) -> String {
    let about = if self.include_retries { 1 } else { record.attempts.len() };
    let info = record
      .attempts
      .iter()
      .take(about)
      .find_map(|attempt| classify_error(attempt))
      .unwrap_or_else(|| {
        let id = record.id();
        ErrorInfo {
          element: "failure",
          kind: "FAILURE".to_string(),
          message: format!(
            "{}:{}:{} {}",
            std::path::Path::new(id.source_file())
              .file_name()
              .map_or_else(|| id.source_file().to_owned(), |n| n.to_string_lossy().into_owned()),
            id.line.unwrap_or(0),
            id.column.unwrap_or(0),
            id.name
          ),
        }
      });
    if info.element == "error" {
      suite.errors += 1;
    } else {
      suite.failures += 1;
    }
    let mut style = Style::new(Screen::plain());
    style.omit_tags = self.omit_tags;
    let body = style.failure(record, None, false);
    format!(
      "      <{element} message=\"{message}\" type=\"{kind}\">{body}</{element}>\n",
      element = info.element,
      message = self.attr(&info.message),
      kind = self.attr(&info.kind),
      body = self.cdata(&body),
    )
  }

  fn render_retry_entry(&self, attempt: &std::sync::Arc<TestOutcome>, prefix: &str) -> String {
    let info = classify_error(attempt);
    let element = format!(
      "{prefix}{}",
      match info.as_ref().map(|i| i.element) {
        Some("error") => "Error",
        _ => "Failure",
      }
    );
    let stack = attempt
      .error
      .as_ref()
      .map_or_default(|e| e.stack.clone().unwrap_or_else(|| e.message.clone()));
    let mut xml = String::new();
    let _ = writeln!(
      xml,
      r#"      <{element} message="{}" type="{}" time="{:.3}">"#,
      self.attr(&info.as_ref().map_or_default(|i| i.message.clone())),
      self.attr(info.as_ref().map_or("FAILURE", |i| i.kind.as_str())),
      attempt.duration.as_secs_f64(),
    );
    let _ = writeln!(
      xml,
      "        <stackTrace>{}</stackTrace>",
      self.cdata(&base::strip_ansi(&stack))
    );
    xml.push_str(&self.render_stdio(&[attempt]));
    let _ = writeln!(xml, "      </{element}>");
    xml
  }

  /// A single `<system-out>` / `<system-err>` per case — parsers in the
  /// wild only read the first of each.
  fn render_stdio(&self, attempts: &[&std::sync::Arc<TestOutcome>]) -> String {
    let mut out = String::new();
    let mut err = String::new();
    for attempt in attempts {
      out.push_str(&attempt.stdout);
      err.push_str(&attempt.stderr);
      for attachment in &attempt.attachments {
        let crate::model::AttachmentBody::Path(path) = &attachment.body else {
          continue;
        };
        // Relative to the report, so a CI server that resolves the
        // marker finds the file next to the XML it just parsed.
        let relative = self
          .output_path
          .parent()
          .and_then(|dir| pathdiff(path, dir))
          .unwrap_or_else(|| path.clone());
        if path.exists() {
          let _ = write!(out, "\n[[ATTACHMENT|{}]]\n", relative.display());
        } else {
          let _ = write!(err, "\nWarning: attachment {} is missing", relative.display());
        }
      }
    }
    let mut xml = String::new();
    if !out.is_empty() {
      let _ = writeln!(xml, "      <system-out>{}</system-out>", self.cdata(&out));
    }
    if !err.is_empty() {
      let _ = writeln!(xml, "      <system-err>{}</system-err>", self.cdata(&err));
    }
    xml
  }

  fn attr(&self, text: &str) -> String {
    let text = if self.strip_ansi {
      base::strip_ansi(text).into_owned()
    } else {
      text.to_string()
    };
    drop_discouraged(
      &text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;"),
    )
  }

  fn cdata(&self, text: &str) -> String {
    let text = if self.strip_ansi {
      base::strip_ansi(text).into_owned()
    } else {
      text.to_string()
    };
    // `]]>` would end the section early; XML has no escape inside CDATA,
    // so the sequence is broken with an entity the way Playwright does.
    format!("<![CDATA[{}]]>", drop_discouraged(&text.replace("]]>", "]]&gt;")))
  }
}

/// The `<properties>` of a case, by name and value.
fn properties(told: impl Iterator<Item = (String, String)>) -> String {
  let mut rows = String::new();
  for (name, value) in told {
    let _ = writeln!(rows, r#"        <property name="{name}" value="{value}"/>"#);
  }
  if rows.is_empty() {
    return rows;
  }
  format!("      <properties>\n{rows}      </properties>\n")
}

#[derive(Default)]
struct Totals {
  tests: usize,
  failures: usize,
  errors: usize,
  skipped: usize,
}

struct ErrorInfo {
  element: &'static str,
  kind: String,
  message: String,
}

/// Split an error into `JUnit`'s two buckets: a failed assertion is a
/// `<failure>` typed by the matcher, anything else is an `<error>`
/// typed by the exception class.
fn classify_error(outcome: &TestOutcome) -> Option<ErrorInfo> {
  let failure = base::attempt_errors(outcome).into_iter().next()?;
  let raw = base::strip_ansi(&failure.headline()).into_owned();
  let (error_name, body) = match raw.split_once(": ") {
    Some((name, rest)) if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') => (name, rest),
    _ => ("", raw.as_str()),
  };
  let first_line = body.lines().next().unwrap_or_default().trim().to_string();

  if let Some(matcher) = matcher_name(&raw) {
    return Some(ErrorInfo {
      element: "failure",
      kind: matcher,
      message: first_line,
    });
  }
  Some(ErrorInfo {
    element: "error",
    kind: if error_name.is_empty() {
      "Error".to_string()
    } else {
      error_name.to_string()
    },
    message: first_line,
  })
}

/// `expect(...).toHaveText` → `expect.toHaveText`, `expect(...).not.toBe`
/// → `expect.not.toBe`. Names the assertion that failed as the `JUnit`
/// `type`, which is how test-management tools group failures.
fn matcher_name(message: &str) -> Option<String> {
  let (_, rest) = message.split_once("expect(")?;
  let (_, after) = rest.split_once(").")?;
  let (negated, after) = match after.strip_prefix("not.") {
    Some(tail) => ("not.", tail),
    None => ("", after),
  };
  let name: String = after.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
  if name.is_empty() {
    return None;
  }
  Some(format!("expect.{negated}{name}"))
}

/// The property a test annotation becomes; a lock schedules the test and
/// is not reported.
fn annotation_pair(annotation: &crate::model::TestAnnotation) -> Option<(String, String)> {
  use crate::model::TestAnnotation as A;
  Some(match annotation {
    A::Lock(_) => return None,
    A::Skip { reason, .. } => ("skip".into(), reason.clone().unwrap_or_default()),
    A::Slow { reason, .. } => ("slow".into(), reason.clone().unwrap_or_default()),
    A::Fixme { reason, .. } => ("fixme".into(), reason.clone().unwrap_or_default()),
    A::Fail { reason, .. } => ("fail".into(), reason.clone().unwrap_or_default()),
    A::Only => ("only".into(), String::new()),
    A::Tag(tag) => ("tag".into(), tag.clone()),
    A::Info { type_name, description } => (type_name.clone(), description.clone()),
  })
}

/// Characters XML 1.0 discourages; some parsers reject the document
/// outright when a control byte from a test's stdout survives into it.
fn drop_discouraged(text: &str) -> String {
  text
    .chars()
    .filter(|c| {
      let n = *c as u32;
      !matches!(n, 0x0..=0x8 | 0xb..=0xc | 0xe..=0x1f | 0x7f..=0x84 | 0x86..=0x9f | 0xfffe..=0xffff)
    })
    .collect()
}

/// `path` expressed relative to `base`, when both are absolute and share
/// a prefix. Falls back to `None` so the caller keeps the original.
fn pathdiff(path: &std::path::Path, base: &std::path::Path) -> Option<PathBuf> {
  let path = path.canonicalize().ok()?;
  let base = base.canonicalize().ok()?;
  let mut path_parts = path.components().peekable();
  let mut base_parts = base.components().peekable();
  while path_parts.peek().is_some() && path_parts.peek() == base_parts.peek() {
    path_parts.next();
    base_parts.next();
  }
  let mut out = PathBuf::new();
  for _ in base_parts {
    out.push("..");
  }
  out.extend(path_parts);
  Some(out)
}

#[async_trait::async_trait]
impl Reporter for JUnitReporter {
  fn reads_assertions(&self) -> bool {
    false
  }

  fn follows_steps(&self) -> bool {
    false
  }

  async fn on_event(&mut self, event: &ReporterEvent) {
    if let ReporterEvent::RunStarted { .. } = event {
      self.timestamp = crate::identity::now_iso8601();
    }
    self.collector.observe(event);
  }

  async fn finalize(&mut self) -> Result<(), crate::reporter::ReportError> {
    let xml = self.render();
    if let Some(parent) = self.output_path.parent() {
      std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&self.output_path, xml)?;
    tracing::info!("JUnit report written to {}", self.output_path.display());
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::*;
  use crate::model::TestId;

  fn outcome(file: &str, name: &str, status: TestStatus, attempt: u32) -> Arc<TestOutcome> {
    Arc::new(TestOutcome {
      test_id: TestId {
        file: file.into(),
        name: name.into(),
        ..Default::default()
      },
      status,
      attempt,
      ..Default::default()
    })
  }

  #[tokio::test]
  async fn only_failures_omits_passing_and_skipped_cases() {
    let mut reporter = JUnitReporter::new(PathBuf::from("junit.xml")).with_only_failures(true);
    for o in [
      outcome("clean.spec.ts", "passes", TestStatus::Passed, 1),
      outcome("clean.spec.ts", "skipped", TestStatus::Skipped, 1),
      outcome("mixed.spec.ts", "fails", TestStatus::Failed, 1),
      outcome("mixed.spec.ts", "times out", TestStatus::TimedOut, 1),
      outcome("mixed.spec.ts", "flaky", TestStatus::Failed, 1),
      outcome("mixed.spec.ts", "flaky", TestStatus::Passed, 2),
      outcome("mixed.spec.ts", "interrupted", TestStatus::Interrupted, 1),
    ] {
      reporter.on_event(&ReporterEvent::TestFinished { outcome: o }).await;
    }

    let xml = reporter.render();
    assert!(!xml.contains("clean.spec.ts"), "{xml}");
    assert!(!xml.contains(r#"name="passes""#), "{xml}");
    assert!(!xml.contains(r#"name="skipped""#), "{xml}");
    assert!(xml.contains(r#"name="fails""#), "{xml}");
    assert!(xml.contains(r#"name="times out""#), "{xml}");
    assert!(xml.contains(r#"name="flaky""#), "{xml}");
    assert!(xml.contains(r#"name="interrupted""#), "{xml}");
  }
  #[tokio::test]
  async fn every_attempt_is_told_with_retries_included() {
    let attempt = |name: &str, status, attempt, ms, stdout: &str| {
      let mut outcome = (*outcome("a.spec.ts", name, status, attempt)).clone();
      outcome.duration = std::time::Duration::from_millis(ms);
      outcome.stdout = stdout.into();
      if status == TestStatus::Failed {
        outcome.error = Some(crate::model::TestFailure::msg(format!("Error: {stdout}")));
      }
      ReporterEvent::TestFinished {
        outcome: Arc::new(outcome),
      }
    };
    let mut reporter = JUnitReporter::new(PathBuf::from("junit.xml")).with_include_retries(true);
    for event in [
      attempt("flaky", TestStatus::Failed, 1, 1_000, "first"),
      attempt("flaky", TestStatus::Passed, 2, 2_000, "second"),
      attempt("broken", TestStatus::Failed, 1, 3_000, "one"),
      attempt("broken", TestStatus::Failed, 2, 4_000, "two"),
    ] {
      reporter.on_event(&event).await;
    }
    let xml = reporter.render();
    let case = |name: &str| {
      let (_, case) = xml
        .split_once(&format!(r#"<testcase name="{name}""#))
        .expect("the case");
      case.split_once("</testcase>").expect("its end").0
    };

    let flaky = case("flaky");
    assert!(flaky.contains(r#"time="2.000""#), "{flaky}");
    assert!(
      flaky.contains(r#"<flakyError message="first" type="Error" time="1.000">"#),
      "{flaky}"
    );
    assert!(!flaky.contains("<error"), "{flaky}");
    let broken = case("broken");
    assert!(broken.contains(r#"time="3.000""#), "{broken}");
    assert!(
      broken.contains(r#"<rerunError message="two" type="Error" time="4.000">"#),
      "{broken}"
    );
    assert!(broken.contains(r#"<error message="one" type="Error">"#), "{broken}");
  }
}
