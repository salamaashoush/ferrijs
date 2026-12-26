//! Snapshot assertions: `toMatchSnapshot` on a value, with Playwright's
//! update modes (`matchers/toMatchSnapshot.ts`). Text compares line by line
//! with a unified diff; bytes compare exactly.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::config::UpdateSnapshotsMode;
use crate::model::{Attachment, AttachmentBody, TestFailure, TestInfo};
use crate::snapshot_record::{SnapshotComparison, SnapshotComparisonKind, SnapshotStatus};

/// What `expect(value).toMatchSnapshot()` received: Playwright's
/// `Buffer | string`.
#[derive(Debug, Clone)]
pub enum SnapshotValue {
  Text(String),
  Bytes(Vec<u8>),
}

impl SnapshotValue {
  /// `determineFileExtension`: the extension an unnamed snapshot of this
  /// value gets, from its type or its magic bytes.
  #[must_use]
  pub fn anonymous_extension(&self) -> &'static str {
    match self {
      Self::Text(_) => ".txt",
      Self::Bytes(b) if b.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) => ".png",
      Self::Bytes(b) if b.starts_with(&[0xff, 0xd8, 0xff]) => ".jpg",
      Self::Bytes(b) if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" => ".webp",
      Self::Bytes(_) => ".dat",
    }
  }

  fn bytes(&self) -> &[u8] {
    match self {
      Self::Text(text) => text.as_bytes(),
      Self::Bytes(bytes) => bytes,
    }
  }
}

/// What a snapshot matcher decided, the comparison a report shows, and
/// the files that explain it, in the order Playwright attaches them.
#[derive(Debug)]
pub struct Judged {
  /// `Ok(Some(message))` is a pass that must still fail the test softly:
  /// the baseline was missing under `updateSnapshots: 'default'` and has
  /// just been written.
  pub result: Result<Option<String>, TestFailure>,
  /// `None` for `.not` matchers and ignored snapshots, which compare
  /// nothing worth reviewing.
  pub comparison: Option<SnapshotComparison>,
  pub attachments: Vec<Attachment>,
}

impl Judged {
  fn bare(result: Result<Option<String>, TestFailure>) -> Self {
    Self {
      result,
      comparison: None,
      attachments: Vec::new(),
    }
  }
}

/// The files a snapshot comparison touches.
///
/// The baseline stays where the template says; the `-expected` and
/// `-actual` copies go into the test's output directory, so a failing run
/// never leaves artifacts in the committed snapshot tree
/// (`matchers/toMatchSnapshot.ts:104-118`).
#[derive(Debug, Clone)]
pub struct SnapshotFiles {
  pub baseline: PathBuf,
  /// The baseline's bytes as the comparison saw them, copied beside the
  /// output, so the attachment survives an update rewriting the baseline.
  pub expected: PathBuf,
  pub actual: PathBuf,
  /// What the attachments are named after: the snapshot's path relative
  /// to the test's output directory (`ledger.txt`).
  pub name: String,
}

impl SnapshotFiles {
  /// Baseline at `baseline`, with the evidence copies beside
  /// `output_base`.
  #[must_use]
  pub fn new(baseline: PathBuf, output_base: &Path, name: String) -> Self {
    let beside = |suffix: &str| {
      PathBuf::from(crate::snapshot_path::add_suffix_to_file_path(
        &output_base.to_string_lossy(),
        suffix,
      ))
    };
    Self {
      expected: beside("-expected"),
      actual: beside("-actual"),
      baseline,
      name,
    }
  }
}

/// `getMimeTypeForPath` for the extensions a snapshot takes.
fn mime_type(path: &Path) -> &'static str {
  match path
    .extension()
    .and_then(|e| e.to_str())
    .map(str::to_ascii_lowercase)
    .as_deref()
  {
    Some("png") => "image/png",
    Some("jpg" | "jpeg") => "image/jpeg",
    Some("webp") => "image/webp",
    Some("txt") => "text/plain",
    Some("json") => "application/json",
    _ => "application/octet-stream",
  }
}

#[derive(Debug, Clone, Copy)]
enum Evidence {
  Expected,
  Actual,
}

/// The record of one comparison as it is being decided, and the files
/// written beside the test's output to explain it.
struct Report<'a> {
  files: &'a SnapshotFiles,
  record: SnapshotComparison,
  attachments: Vec<Attachment>,
}

impl<'a> Report<'a> {
  fn new(files: &'a SnapshotFiles) -> Self {
    Self {
      files,
      record: SnapshotComparison::new(
        files.name.clone(),
        SnapshotComparisonKind::Snapshot,
        files.baseline.display().to_string(),
        SnapshotStatus::Passed,
      ),
      attachments: Vec::new(),
    }
  }

  fn status(&mut self, status: SnapshotStatus, failed: bool, message: Option<String>) {
    self.record.status = status;
    self.record.failed = failed;
    self.record.message = message;
  }

  /// Writes `bytes` to the evidence file and attaches it under
  /// Playwright's name for it. A file that cannot be written is left out
  /// rather than attached pointing nowhere.
  fn keep(&mut self, evidence: Evidence, bytes: &[u8]) {
    let (path, suffix) = match evidence {
      Evidence::Expected => (&self.files.expected, "-expected"),
      Evidence::Actual => (&self.files.actual, "-actual"),
    };
    if let Some(parent) = path.parent() {
      let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::write(path, bytes) {
      tracing::warn!(target: "ferrijs_test_runner::snapshot", "could not write {}: {e}", path.display());
      return;
    }
    let name = crate::snapshot_path::add_suffix_to_file_path(&self.files.name, suffix);
    let slot = match evidence {
      Evidence::Expected => &mut self.record.expected,
      Evidence::Actual => &mut self.record.actual,
    };
    *slot = Some(name.clone());
    self.attachments.push(Attachment {
      name,
      content_type: mime_type(&self.files.baseline).to_string(),
      body: AttachmentBody::Path(path.clone()),
      step_id: None,
    });
  }

  /// A baseline that did not exist, handled by `handle_missing`: written
  /// (and attached as the expectation) unless the mode refused, the actual
  /// attached either way.
  fn missing(&mut self, actual: &[u8], result: &Result<Option<String>, TestFailure>) {
    match result {
      Ok(soft) => {
        self.status(SnapshotStatus::Written, soft.is_some(), soft.clone());
        self.keep(Evidence::Expected, actual);
      },
      Err(failure) => self.status(SnapshotStatus::Missing, true, Some(failure.message.clone())),
    }
    self.keep(Evidence::Actual, actual);
  }

  fn finish(self, result: Result<Option<String>, TestFailure>) -> Judged {
    Judged {
      result,
      comparison: Some(self.record),
      attachments: self.attachments,
    }
  }
}

/// How a value differs from its baseline, as the failure explains it.
fn difference(received: &SnapshotValue, expected: &[u8], path: &Path) -> Option<String> {
  let is_text = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("txt"));
  match received {
    SnapshotValue::Text(actual) => compare_text(actual, &String::from_utf8_lossy(expected)),
    SnapshotValue::Bytes(_) if is_text => Some("Actual result should be a string".to_string()),
    SnapshotValue::Bytes(actual) => (actual.as_slice() != expected).then(|| "Buffers differ".to_string()),
  }
}

/// `compareText`: a unified diff with five lines of context.
fn compare_text(actual: &str, expected: &str) -> Option<String> {
  if actual == expected {
    return None;
  }
  let with_newline = |s: &str| {
    if s.ends_with('\n') {
      s.to_string()
    } else {
      format!("{s}\n")
    }
  };
  let (expected, actual) = (with_newline(expected), with_newline(actual));
  let diff = similar::TextDiff::from_lines(&expected, &actual);
  Some(diff.unified_diff().context_radius(5).to_string())
}

/// `expect(value).toMatchSnapshot(name?, options?)`.
///
/// The judgement's result is `Ok(Some(message))` for a pass that must
/// still fail the test softly: the baseline was missing under
/// `updateSnapshots: 'default'` and has just been written. A failure
/// carries the comparison, with the actual value written into the test's
/// output directory and attached.
#[must_use]
pub fn match_value_snapshot(
  test_info: &TestInfo,
  received: &SnapshotValue,
  name: &crate::snapshot_path::SnapshotName,
  is_not: bool,
) -> Judged {
  if test_info.ignore_snapshots {
    return Judged::bare(Ok(None));
  }
  let resolved = test_info.resolve_snapshot_paths_with_extension(
    crate::snapshot_path::SnapshotKind::Snapshot,
    name,
    true,
    Some(received.anonymous_extension()),
  );
  let files = SnapshotFiles::new(
    resolved.absolute_snapshot_path.clone(),
    &test_info.output_dir.join(&resolved.relative_output_path),
    resolved.relative_output_path.to_string_lossy().into_owned(),
  );
  if is_not {
    return Judged::bare(match_value_negated(
      &files.baseline,
      received,
      test_info.update_snapshots,
    ));
  }
  let mut report = Report::new(&files);
  match judge_value(&mut report, received, test_info.update_snapshots) {
    Ok(result) => report.finish(result),
    Err(failure) => Judged::bare(Err(failure)),
  }
}

fn match_value_negated(
  path: &Path,
  received: &SnapshotValue,
  mode: UpdateSnapshotsMode,
) -> Result<Option<String>, TestFailure> {
  if !path.exists() {
    let tail = if mode == UpdateSnapshotsMode::None {
      "."
    } else {
      ", matchers using \".not\" won't write them automatically."
    };
    return Err(TestFailure::msg(format!(
      "A snapshot doesn't exist at {}{tail}",
      path.display()
    )));
  }
  let expected = read_baseline(path)?;
  if difference(received, &expected, path).is_some() {
    Ok(None)
  } else {
    Err(TestFailure::msg(
      "Snapshot comparison failed:\n\n  Expected result should be different from the actual one.",
    ))
  }
}

/// The value matcher's decision, recorded on `report` as it goes. The
/// outer error is one that leaves nothing to report (an unreadable
/// baseline); the inner result is the matcher's.
fn judge_value(
  report: &mut Report<'_>,
  received: &SnapshotValue,
  mode: UpdateSnapshotsMode,
) -> Result<Result<Option<String>, TestFailure>, TestFailure> {
  let path = report.files.baseline.clone();
  if !path.exists() {
    let result = handle_missing(&path, received.bytes(), mode);
    report.missing(received.bytes(), &result);
    return Ok(result);
  }
  let expected = read_baseline(&path)?;
  let Some(difference) = difference(received, &expected, &path) else {
    return Ok(Ok(None));
  };
  if matches!(mode, UpdateSnapshotsMode::All | UpdateSnapshotsMode::Changed) {
    write_baseline(&path, received.bytes())?;
    tracing::info!(target: "ferrijs_test_runner::snapshot", "{} does not match, writing actual.", path.display());
    report.status(SnapshotStatus::Updated, false, None);
    report.keep(Evidence::Expected, &expected);
    report.keep(Evidence::Actual, received.bytes());
    return Ok(Ok(None));
  }
  report.status(SnapshotStatus::Changed, true, Some(difference.clone()));
  report.keep(Evidence::Expected, &expected);
  report.keep(Evidence::Actual, received.bytes());
  let mut message = String::from("Snapshot comparison failed:\n\n");
  for line in difference.lines() {
    message.push_str("  ");
    message.push_str(line);
    message.push('\n');
  }
  let _ = write!(
    message,
    "\nExpected: {}\nReceived: {}",
    path.display(),
    report.files.actual.display()
  );
  Ok(Err(TestFailure {
    diff: Some(difference),
    ..TestFailure::msg(message)
  }))
}

fn read_baseline(path: &Path) -> Result<Vec<u8>, TestFailure> {
  std::fs::read(path).map_err(|e| TestFailure::msg(format!("read snapshot {}: {e}", path.display())))
}

/// `toMatchSnapshot.ts::handleMissing`: what a baseline that does not
/// exist means under `mode`. `Ok(Some(message))` asks the caller to fail
/// the test softly after the matcher passed.
fn handle_missing(baseline: &Path, actual: &[u8], mode: UpdateSnapshotsMode) -> Result<Option<String>, TestFailure> {
  if mode == UpdateSnapshotsMode::None {
    return Err(TestFailure::msg(format!(
      "A snapshot doesn't exist at {}.",
      baseline.display()
    )));
  }
  write_baseline(baseline, actual)?;
  let message = format!("A snapshot doesn't exist at {}, writing actual.", baseline.display());
  if mode == UpdateSnapshotsMode::Default {
    return Ok(Some(message));
  }
  tracing::info!(target: "ferrijs_test_runner::snapshot", "{message}");
  Ok(None)
}

fn write_baseline(baseline: &Path, actual: &[u8]) -> Result<(), TestFailure> {
  if let Some(parent) = baseline.parent() {
    std::fs::create_dir_all(parent).map_err(|e| TestFailure::msg(format!("failed to create snapshot dir: {e}")))?;
  }
  std::fs::write(baseline, actual)
    .map_err(|e| TestFailure::msg(format!("failed to write snapshot {}: {e}", baseline.display())))
}

/// Settle a comparison for a caller with no test host: a soft failure
/// goes to the current test's sink, and fails outright when there is no
/// test to record it in.
///
/// # Errors
///
/// The comparison's own failure, or the soft one when nothing takes it.
pub fn settle_outside_host(result: Result<Option<String>, TestFailure>) -> Result<(), TestFailure> {
  match result? {
    None => Ok(()),
    Some(message) => {
      let failure = ferrijs_expect::AssertionFailure::new(message.clone(), None).with_soft(true);
      if ferrijs_expect::soft::record_non_retriable(&failure) {
        Ok(())
      } else {
        Err(TestFailure::msg(message))
      }
    },
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn files(dir: &Path) -> SnapshotFiles {
    SnapshotFiles::new(
      dir.join("base/ledger.txt"),
      &dir.join("out/ledger.txt"),
      "ledger.txt".into(),
    )
  }

  fn judge(files: &SnapshotFiles, mode: UpdateSnapshotsMode, value: &str) -> Judged {
    let mut report = Report::new(files);
    match judge_value(&mut report, &SnapshotValue::Text(value.into()), mode) {
      Ok(result) => report.finish(result),
      Err(failure) => Judged::bare(Err(failure)),
    }
  }

  fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ferrijs-test-snapshot-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
  }

  #[test]
  fn a_missing_baseline_is_written_and_fails_softly_by_default() {
    let dir = scratch("missing");
    let files = files(&dir);
    let judged = judge(&files, UpdateSnapshotsMode::Default, "round: 1\n");
    assert!(matches!(judged.result, Ok(Some(_))));
    assert_eq!(std::fs::read_to_string(&files.baseline).unwrap(), "round: 1\n");
    assert_eq!(judged.comparison.unwrap().status, SnapshotStatus::Written);
  }

  #[test]
  fn a_changed_value_fails_with_a_unified_diff_and_keeps_the_baseline() {
    let dir = scratch("changed");
    let files = files(&dir);
    std::fs::create_dir_all(files.baseline.parent().unwrap()).unwrap();
    std::fs::write(&files.baseline, "round: 1\n").unwrap();
    let judged = judge(&files, UpdateSnapshotsMode::Default, "round: 2\n");
    let failure = judged.result.unwrap_err();
    assert!(failure.message.contains("-round: 1"), "{}", failure.message);
    assert!(failure.message.contains("+round: 2"), "{}", failure.message);
    assert_eq!(std::fs::read_to_string(&files.baseline).unwrap(), "round: 1\n");
    assert_eq!(judged.attachments.len(), 2);
  }

  #[test]
  fn update_all_rewrites_a_changed_baseline_and_passes() {
    let dir = scratch("update");
    let files = files(&dir);
    std::fs::create_dir_all(files.baseline.parent().unwrap()).unwrap();
    std::fs::write(&files.baseline, "round: 1\n").unwrap();
    let judged = judge(&files, UpdateSnapshotsMode::All, "round: 2\n");
    assert!(matches!(judged.result, Ok(None)));
    assert_eq!(std::fs::read_to_string(&files.baseline).unwrap(), "round: 2\n");
    assert_eq!(judged.comparison.unwrap().status, SnapshotStatus::Updated);
  }

  #[test]
  fn update_none_refuses_to_write_a_missing_baseline() {
    let dir = scratch("none");
    let files = files(&dir);
    let judged = judge(&files, UpdateSnapshotsMode::None, "x");
    assert!(judged.result.is_err());
    assert!(!files.baseline.exists());
  }
}
