//! JSON reporter — Playwright's `JSONReport` shape, byte-compatible
//! with `packages/playwright/src/reporters/json.ts`.
//!
//! `{ config, suites, errors, stats }`, where a suite is a file, a spec
//! is a test title within it, a test is that spec under one project, and
//! a result is one attempt. Every consumer of Playwright's JSON report
//! (CI dashboards, `playwright-json-summary`, custom parsers) reads this
//! layout, so it is the layout we emit rather than a flatter one of our
//! own.

use std::path::PathBuf;

use base64::Engine;
use serde::Serialize;

use crate::config::TestConfig;
use crate::model::{AttachmentBody, StepCategory, TestOutcome, TestOutcomeKind, TestStep};
use crate::reporter::api::{self, Annotation, Case, ReportedError, Suite, SuiteKind};
use crate::reporter::base::{self, ResultCollector, TestRecord};
use crate::reporter::tree::ReportTree;
use crate::reporter::{Reporter, ReporterEvent};

pub struct JsonReporter {
  output_path: PathBuf,
  collector: ResultCollector,
  config: Option<Box<TestConfig>>,
  only_failures: bool,
}

// ── Report shape ──

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonReport {
  config: serde_json::Value,
  suites: Vec<JsonSuite>,
  errors: Vec<JsonError>,
  stats: JsonStats,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonStats {
  start_time: String,
  duration: f64,
  expected: usize,
  skipped: usize,
  unexpected: usize,
  flaky: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonSuite {
  title: String,
  file: String,
  line: usize,
  column: usize,
  specs: Vec<JsonSpec>,
  #[serde(skip_serializing_if = "Option::is_none")]
  suites: Option<Vec<JsonSuite>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonSpec {
  title: String,
  ok: bool,
  tags: Vec<String>,
  tests: Vec<JsonTest>,
  id: String,
  file: String,
  line: usize,
  column: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonTest {
  timeout: u128,
  annotations: Vec<Annotation>,
  expected_status: String,
  project_id: String,
  project_name: String,
  results: Vec<JsonTestResult>,
  status: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonTestResult {
  worker_index: u32,
  parallel_index: u32,
  status: &'static str,
  duration: u128,
  #[serde(skip_serializing_if = "Option::is_none")]
  error: Option<JsonError>,
  errors: Vec<JsonError>,
  stdout: Vec<JsonStdio>,
  stderr: Vec<JsonStdio>,
  retry: u32,
  #[serde(skip_serializing_if = "Option::is_none")]
  steps: Option<Vec<JsonStep>>,
  start_time: String,
  annotations: Vec<Annotation>,
  attachments: Vec<JsonAttachment>,
  #[serde(skip_serializing_if = "Option::is_none")]
  error_location: Option<JsonLocation>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonError {
  message: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  stack: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  location: Option<JsonLocation>,
  #[serde(skip_serializing_if = "Option::is_none")]
  snippet: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct JsonLocation {
  file: String,
  line: usize,
  column: usize,
}

#[derive(Serialize)]
#[serde(untagged)]
enum JsonStdio {
  Text { text: String },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonAttachment {
  name: String,
  content_type: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  path: Option<String>,
  /// Base64, the way Playwright serializes an inline attachment body.
  #[serde(skip_serializing_if = "Option::is_none")]
  body: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonStep {
  title: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  subtitle: Option<String>,
  duration: u128,
  #[serde(skip_serializing_if = "Option::is_none")]
  error: Option<ReportedError>,
  #[serde(skip_serializing_if = "Option::is_none")]
  steps: Option<Vec<JsonStep>>,
}

impl JsonReporter {
  #[must_use]
  pub fn new(output_path: PathBuf) -> Self {
    Self {
      output_path,
      collector: ResultCollector::new(),
      config: None,
      only_failures: false,
    }
  }

  /// Include only unexpected, flaky, and interrupted tests in the report
  /// (Playwright's `onlyFailures`).
  #[must_use]
  pub fn with_only_failures(mut self, only_failures: bool) -> Self {
    self.only_failures = only_failures;
    self
  }

  /// Carry the run's configuration into the report's `config` block.
  /// Without it the block is `{}` — valid, but a consumer that keys off
  /// `config.projects` sees nothing.
  #[must_use]
  pub fn with_config(mut self, config: &TestConfig) -> Self {
    self.config = Some(Box::new(config.clone()));
    self
  }

  fn serialize(&self) -> JsonReport {
    let tree = ReportTree::of(&self.collector);
    let mut stats = JsonStats {
      start_time: self.collector.run.start_iso8601(),
      duration: self.collector.run.duration.as_secs_f64() * 1000.0,
      expected: 0,
      skipped: 0,
      unexpected: 0,
      flaky: 0,
    };
    for case in tree.root.all_cases() {
      if self.keeps(&tree, case) {
        *match tree.outcome(case) {
          TestOutcomeKind::Expected => &mut stats.expected,
          TestOutcomeKind::Unexpected => &mut stats.unexpected,
          TestOutcomeKind::Flaky => &mut stats.flaky,
          TestOutcomeKind::Skipped => &mut stats.skipped,
        } += 1;
      }
    }

    // A file that several projects run is one suite.
    let mut suites: Vec<JsonSuite> = Vec::new();
    for (_, file) in tree.files() {
      let Some(suite) = self.suite(&tree, file) else { continue };
      match suites.iter_mut().find(|known| known.file == suite.file) {
        Some(known) => known.merge(suite),
        None => suites.push(suite),
      }
    }
    JsonReport {
      config: self
        .config
        .as_deref()
        .map_or_else(|| serde_json::json!({}), crate::reporter::api::full_config),
      suites,
      errors: self.collector.errors.iter().map(|e| json_error(e, None)).collect(),
      stats,
    }
  }

  fn keeps(&self, tree: &ReportTree<'_>, case: &Case) -> bool {
    !self.only_failures || tree.is_failure(case)
  }

  /// `suite` and what is in it, `None` when nothing of it is reported.
  fn suite(&self, tree: &ReportTree<'_>, suite: &Suite) -> Option<JsonSuite> {
    let cases = suite.tests.iter().filter(|case| self.keeps(tree, case));
    let specs: Vec<JsonSpec> = cases.map(|case| json_spec(tree, case)).collect();
    let suites = suite.suites.iter().filter_map(|child| self.suite(tree, child));
    let suites: Vec<JsonSuite> = suites.collect();
    if specs.is_empty() && suites.is_empty() {
      return None;
    }
    let location = suite.location.clone().unwrap_or_default();
    Some(JsonSuite {
      title: if suite.kind == SuiteKind::File {
        location.file.clone()
      } else {
        suite.title.clone()
      },
      file: location.file,
      line: location.line,
      column: location.column,
      specs,
      suites: (!suites.is_empty()).then_some(suites),
    })
  }
}

impl JsonSuite {
  /// Fold in the same suite as another project ran it: Playwright's
  /// `_mergeTestsFromSuite`.
  fn merge(&mut self, other: Self) {
    for suite in other.suites.into_iter().flatten() {
      let known = self.suites.get_or_insert_default();
      match known.iter_mut().find(|known| known.title == suite.title) {
        Some(known) => known.merge(suite),
        None => known.push(suite),
      }
    }
    for (at, spec) in other.specs.into_iter().enumerate() {
      // Projects mostly run the same tests in the same order.
      let same = |known: &JsonSpec| known.is(&spec);
      let known = self.specs.get(at).is_some_and(same).then_some(at);
      match known.or_else(|| self.specs.iter().position(same)) {
        Some(at) => {
          let known = &mut self.specs[at];
          known.ok &= spec.ok;
          known.tests.extend(spec.tests);
        },
        None => self.specs.push(spec),
      }
    }
  }
}

impl JsonSpec {
  fn is(&self, other: &Self) -> bool {
    self.title == other.title && self.line == other.line && self.column == other.column
  }
}

fn json_spec(tree: &ReportTree<'_>, case: &Case) -> JsonSpec {
  let record = tree.record(case);
  JsonSpec {
    title: case.title.clone(),
    ok: record.is_none_or(TestRecord::ok),
    tags: case
      .tags
      .iter()
      .map(|tag| tag.trim_start_matches('@').to_string())
      .collect(),
    tests: vec![JsonTest {
      timeout: record.map_or_else(
        || u128::try_from(case.timeout).unwrap_or_default(),
        |record| record.last().timeout.as_millis(),
      ),
      annotations: record.map_or_else(
        || case.annotations.clone(),
        |record| api::annotations(&record.last().annotations),
      ),
      expected_status: record.map_or_else(
        || case.expected_status.clone(),
        |record| base::expected_status_str(record.last().expected_status).to_string(),
      ),
      project_id: case.project_name.clone(),
      project_name: case.project_name.clone(),
      results: record.map_or_default(|record| record.attempts.iter().map(|attempt| json_result(attempt)).collect()),
      status: tree.outcome(case).as_str(),
    }],
    id: case.id.clone(),
    file: case.location.file.clone(),
    line: case.location.line,
    column: case.location.column,
  }
}

fn json_result(outcome: &TestOutcome) -> JsonTestResult {
  let errors: Vec<JsonError> = base::attempt_errors(outcome)
    .into_iter()
    .map(|e| json_error(e, Some(&outcome.test_id)))
    .collect();
  let steps = visible_steps(&outcome.steps);
  JsonTestResult {
    worker_index: outcome.worker_index,
    parallel_index: outcome.parallel_index,
    status: outcome.status.as_str(),
    duration: outcome.duration.as_millis(),
    error: outcome.error.as_ref().map(|e| json_error(e, Some(&outcome.test_id))),
    error_location: errors.first().and_then(|e| e.location.clone()),
    errors,
    stdout: stdio(&outcome.stdout),
    stderr: stdio(&outcome.stderr),
    retry: outcome.attempt.saturating_sub(1),
    steps: (!steps.is_empty()).then_some(steps),
    start_time: outcome.start_iso8601(),
    annotations: api::annotations(&outcome.annotations),
    attachments: outcome
      .attachments
      .iter()
      .map(|a| JsonAttachment {
        name: a.name.clone(),
        content_type: a.content_type.clone(),
        path: match &a.body {
          AttachmentBody::Path(p) => Some(p.display().to_string()),
          AttachmentBody::Bytes(_) => None,
        },
        body: match &a.body {
          AttachmentBody::Bytes(bytes) => Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
          AttachmentBody::Path(_) => None,
        },
      })
      .collect(),
  }
}

fn json_error(failure: &crate::model::TestFailure, test_id: Option<&crate::model::TestId>) -> JsonError {
  let location = failure
    .stack
    .as_deref()
    .and_then(base::parse_error_location)
    .or_else(|| {
      test_id.map(|id| base::ErrorLocation {
        file: id.source_file().to_owned(),
        line: id.line.unwrap_or(0),
        column: id.column.unwrap_or(0),
      })
    })
    .map(|loc| JsonLocation {
      file: loc.file,
      line: loc.line,
      column: loc.column,
    });
  JsonError {
    message: base::strip_ansi(&failure.headline()).into_owned(),
    stack: failure.stack.clone(),
    location,
    // Without the source, the rendered assertion diff fills the slot in
    // every consumer that prints it verbatim.
    snippet: failure
      .snippet
      .as_ref()
      .or(failure.diff.as_ref())
      .map(|d| base::strip_ansi(d).into_owned())
      .filter(|d| !d.trim().is_empty()),
  }
}

fn stdio(text: &str) -> Vec<JsonStdio> {
  if text.is_empty() {
    return Vec::new();
  }
  vec![JsonStdio::Text { text: text.to_string() }]
}

/// Playwright's JSON report carries `test.step` entries only — API
/// calls, fixtures and expects would bury the user's own structure.
fn visible_steps(steps: &[TestStep]) -> Vec<JsonStep> {
  steps
    .iter()
    .filter(|s| s.category == StepCategory::TestStep)
    .map(|s| {
      let nested = visible_steps(&s.steps);
      JsonStep {
        title: s.title.clone(),
        subtitle: s.subtitle.clone(),
        duration: s.duration.as_millis(),
        error: s.error.as_ref().map(|message| ReportedError {
          message: base::strip_ansi(message).into_owned(),
          ..ReportedError::default()
        }),
        steps: (!nested.is_empty()).then_some(nested),
      }
    })
    .collect()
}

#[async_trait::async_trait]
impl Reporter for JsonReporter {
  fn reads_assertions(&self) -> bool {
    false
  }

  fn follows_steps(&self) -> bool {
    false
  }

  async fn on_event(&mut self, event: &ReporterEvent) {
    self.collector.observe(event);
  }

  async fn finalize(&mut self) -> Result<(), crate::reporter::ReportError> {
    let mut report = serde_json::to_value(self.serialize())?;
    if let Some(config) = self.config.as_deref() {
      crate::redact::Redactor::new(config.secrets.iter().cloned()).redact_json(&mut report);
    }
    let json = serde_json::to_string_pretty(&report)?;
    if let Some(parent) = self.output_path.parent() {
      std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&self.output_path, json)?;
    tracing::info!("JSON report written to {}", self.output_path.display());
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::*;
  use crate::model::{TestId, TestStatus};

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
  async fn only_failures_keeps_failed_timed_out_flaky_and_interrupted() {
    let mut reporter = JsonReporter::new(PathBuf::from("results.json")).with_only_failures(true);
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

    let report = reporter.serialize();
    assert_eq!(report.suites.len(), 1, "file with only clean/skipped tests is omitted");
    assert_eq!(report.suites[0].file, "mixed.spec.ts");
    let titles: Vec<&str> = report.suites[0].specs.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles, ["fails", "times out", "flaky", "interrupted"]);
  }
  #[tokio::test]
  async fn describes_nest_projects_share_a_spec_and_what_never_ran_is_told() {
    let case = |project: &str, title: &str| {
      let mut outcome = (*outcome("a.spec.ts", title, TestStatus::Passed, 1)).clone();
      outcome.project_name = project.into();
      outcome.test_id.suite = Some("a.spec.ts::cart::empty".into());
      outcome.annotations = vec![crate::model::TestAnnotation::Tag("@fast".into())];
      outcome
    };
    let ran = [case("chromium", "one"), case("firefox", "one")];
    let mut planned = ResultCollector::new();
    for outcome in ran.iter().cloned().chain([case("firefox", "two")]) {
      planned.observe(&ReporterEvent::TestFinished {
        outcome: Arc::new(outcome),
      });
    }
    let preamble = api::RunPreamble {
      suite: ReportTree::of(&planned).root,
      ..api::RunPreamble::empty()
    };

    let mut reporter = JsonReporter::new(PathBuf::from("results.json"));
    reporter
      .on_event(&ReporterEvent::RunStarted {
        total_tests: 3,
        num_workers: 1,
        metadata: serde_json::Value::Null,
        start_time: std::time::SystemTime::UNIX_EPOCH,
        preamble: Arc::new(preamble),
      })
      .await;
    for outcome in ran {
      reporter
        .on_event(&ReporterEvent::TestFinished {
          outcome: Arc::new(outcome),
        })
        .await;
    }

    let report = serde_json::to_value(reporter.serialize()).expect("a report");
    assert_eq!(report["stats"]["expected"], 2);
    assert_eq!(report["stats"]["skipped"], 1);
    assert_eq!(report["suites"].as_array().map(Vec::len), Some(1));
    let empty = &report["suites"][0]["suites"][0]["suites"][0];
    assert_eq!(empty["title"], "empty");
    let [one, two] = empty["specs"].as_array().map(Vec::as_slice).expect("specs") else {
      panic!("two specs: {empty}");
    };
    assert_eq!(one["tests"].as_array().map(Vec::len), Some(2));
    assert_eq!(one["tags"], serde_json::json!(["fast"]));
    assert_eq!(one["tests"][0]["annotations"], serde_json::json!([]));
    assert_eq!(two["title"], "two");
    assert_eq!(two["ok"], true);
    assert_eq!(two["tests"][0]["status"], "skipped");
    assert_eq!(two["tests"][0]["results"], serde_json::json!([]));
  }
}
