//! [`TestHostBridge`] implementation over the core `TestInfo` /
//! `TestModifiers` — the seam a running JS test reaches the runner
//! through (`testInfo.*`, `test.step`, runtime modifiers).
//!
//! One implementation for every host, so `testInfo.attach`, `test.step`,
//! soft assertions and the snapshot matcher cannot behave differently
//! depending on which one is running.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{BridgeFuture, DeadlineControl, SourceMap, TestHostBridge, TestInfoData, TestWorldData};
use crate::model::{
  Attachment, AttachmentBody, ExpectedStatus, StepLocation, TestAnnotation, TestFailure, TestInfo, TestModifiers,
  TestStatus,
};

/// A file, and where a position in it came from.
type Located = (String, Option<StepLocation>);

pub struct InfoBridge {
  test_info: Arc<TestInfo>,
  modifiers: Arc<TestModifiers>,
  /// The host's interrupt deadline: `test.slow()` and
  /// `testInfo.setTimeout()` re-arm it so a runaway body is still
  /// force-halted at the budget the test just asked for.
  deadline: Arc<dyn DeadlineControl>,
  /// The host's map back to authored source, for step locations.
  source_map: Arc<dyn SourceMap>,
  cwd: Arc<Path>,
  /// Base per-test timeout — `test.slow()` re-arms the VM deadline to
  /// three times this (the worker applies the same multiplier to its
  /// own budget).
  base_timeout: Duration,
  /// Runtime annotations mirror (sync-readable for the `testInfo`
  /// getter; flushed into `TestInfo` after the body settles).
  annotations: Mutex<Vec<(String, Option<String>)>>,
  /// Registration-time annotations shown by the getter alongside the
  /// runtime ones.
  static_annotations: Vec<(String, Option<String>)>,
  /// Cached `(file, line, col) -> StepLocation` remappings for repeated
  /// assertions/steps at the same call site inside a test.
  location_cache: Mutex<rustc_hash::FxHashMap<(u32, u32), Vec<Located>>>,
}

impl InfoBridge {
  pub fn new(
    test_info: Arc<TestInfo>,
    modifiers: Arc<TestModifiers>,
    deadline: Arc<dyn DeadlineControl>,
    source_map: Arc<dyn SourceMap>,
    cwd: Arc<Path>,
    base_timeout: Duration,
    static_annotations: Vec<(String, Option<String>)>,
  ) -> Self {
    Self {
      test_info,
      modifiers,
      deadline,
      source_map,
      cwd,
      base_timeout,
      annotations: Mutex::new(Vec::new()),
      static_annotations,
      location_cache: Mutex::default(),
    }
  }

  fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
  }

  /// Flush runtime annotations into the core `TestInfo` so reporters
  /// see them. Called by the test closure after the body settles (the
  /// bridge's own methods are sync; `TestInfo.annotations` is async).
  pub async fn flush(&self) {
    let drained: Vec<(String, Option<String>)> = Self::lock(&self.annotations).drain(..).collect();
    for (type_name, description) in drained {
      self.test_info.annotate_runtime(type_name, description).await;
    }
    // Close any step left open by a mid-step failure so reporters and
    // the trace never see a dangling span.
    self.test_info.close_open_steps("step never completed (test aborted)");
  }

  fn remap_location(&self, file: &str, line: u32, col: u32) -> Option<StepLocation> {
    {
      let cache = Self::lock(&self.location_cache);
      let there = cache.get(&(line, col)).into_iter().flatten();
      if let Some((_, known)) = there.into_iter().find(|(name, _)| name == file) {
        return known.clone();
      }
    }
    let resolved = self
      .source_map
      .remap_file(file, line, col)
      .map(|(src, src_line, src_col)| StepLocation {
        file: self.relative(&src),
        line: src_line,
        column: src_col,
      });
    let mut cache = Self::lock(&self.location_cache);
    if cache.len() < 256 {
      let there = cache.entry((line, col)).or_default();
      there.push((file.to_string(), resolved.clone()));
    }
    resolved
  }

  /// Reporters show a path relative to where the run was started, so an
  /// explicit `{ location }` is normalized the same way a captured
  /// frame is — otherwise one step names an absolute path and the next
  /// a relative one.
  fn relative(&self, file: &str) -> String {
    let path = std::path::Path::new(file);
    path
      .strip_prefix(&*self.cwd)
      .map_or_else(|_| path.display().to_string(), |r| r.display().to_string())
  }
}

impl InfoBridge {
  /// Resolve the host's own coordinates back to authored source, and an
  /// explicit location to the path reporters show.
  fn resolve_spec(&self, mut spec: crate::step::StepSpec) -> crate::step::StepSpec {
    spec.frames = spec
      .frames
      .into_iter()
      .filter_map(|frame| match frame {
        crate::step::StepFrame::Host { file, line, column } => self
          .remap_location(&file, line, column)
          .map(crate::step::StepFrame::Source),
        source @ crate::step::StepFrame::Source(_) => Some(source),
      })
      .collect();
    if let Some(location) = spec.options.location.as_mut() {
      location.file = self.relative(&location.file);
    }
    spec
  }
}

/// The host's step driver: resolve the host's own coordinates back to
/// authored source, then let the runner apply every rule.
impl crate::step::StepDriver for InfoBridge {
  fn begin_step(&self, spec: crate::step::StepSpec) -> crate::step::StepFuture<'_, crate::step::StepStarted> {
    crate::step::StepDriver::begin_step(&*self.test_info, self.resolve_spec(spec))
  }

  fn end_step(&self, step_id: String, outcome: crate::step::StepOutcome) -> crate::step::StepFuture<'_, ()> {
    crate::step::StepDriver::end_step(&*self.test_info, step_id, outcome)
  }
}

impl TestHostBridge for InfoBridge {
  fn attach(&self, name: String, content_type: String, body: Vec<u8>, step_id: Option<String>) -> BridgeFuture<()> {
    let body = AttachmentBody::Bytes(body);
    self.test_info.attach_to_step(name, content_type, body, step_id);
    Box::pin(std::future::ready(()))
  }

  fn attachment_count(&self) -> usize {
    Self::lock(&self.test_info.attachments).len()
  }

  fn attachments(&self) -> Vec<Attachment> {
    Self::lock(&self.test_info.attachments).clone()
  }

  fn annotate(&self, kind: String, description: Option<String>) {
    Self::lock(&self.annotations).push((kind, description));
  }

  fn annotations(&self) -> Vec<(String, Option<String>)> {
    let mut out = self.static_annotations.clone();
    out.extend(Self::lock(&self.annotations).iter().cloned());
    out
  }

  fn records_assertions(&self) -> bool {
    self.test_info.records_assertions()
  }

  fn test_info(&self) -> Option<Arc<TestInfo>> {
    Some(Arc::clone(&self.test_info))
  }

  fn record_soft_error(&self, mut failure: TestFailure) {
    failure.stack = failure.stack.map(|stack| self.source_map.resolve_stack(&stack));
    // One store: the test's own collector, which decides the outcome and
    // backs `testInfo.errors`. Recording is synchronous because a value
    // matcher has no `await` to spend.
    self.test_info.add_soft_error(failure);
  }

  fn set_skip(&self, reason: Option<String>) {
    self.modifiers.skipped.store(true, Ordering::Relaxed);
    *Self::lock(&self.modifiers.skip_reason) = reason;
  }

  fn set_expected_failure(&self) {
    self.modifiers.expected_failure.store(true, Ordering::Relaxed);
  }

  fn set_slow(&self) {
    self.modifiers.slow.store(true, Ordering::Relaxed);
    // Playwright triples the budget; keep the VM interrupt deadline in
    // step with the worker's extended timeout.
    self.deadline.arm(self.base_timeout * 3);
    self.test_info.progress.extend_phase(self.base_timeout * 3);
    self.modifiers.timeout_updates.send_replace(self.base_timeout * 3);
  }

  fn set_timeout_override(&self, ms: u64) {
    *Self::lock(&self.modifiers.timeout_override) = Some(ms);
    let timeout = Duration::from_millis(ms);
    if timeout.is_zero() {
      self.deadline.disarm();
    } else {
      self.deadline.arm(timeout);
    }
    self.test_info.progress.extend_phase(timeout);
    self.modifiers.timeout_updates.send_replace(timeout);
  }

  fn output_path(&self, parts: &[String]) -> String {
    let mut p = self.test_info.output_dir.clone();
    for part in parts {
      p.push(part);
    }
    let _ = std::fs::create_dir_all(&self.test_info.output_dir);
    p.display().to_string()
  }

  fn snapshot_path(&self, name: &[String], kind: &str) -> Result<String, String> {
    let kind = crate::snapshot_path::SnapshotKind::parse(kind).ok_or_else(|| {
      format!(r#"testInfo.snapshotPath: unknown kind "{kind}", must be one of "snapshot", "screenshot" or "aria""#)
    })?;
    // The same resolver a matcher uses, and deliberately WITHOUT
    // consuming an index: asking where a snapshot lives must not change
    // where the next one goes.
    let resolved =
      self
        .test_info
        .resolve_snapshot_paths(kind, &crate::snapshot_path::SnapshotName::from_parts(name), false);
    Ok(resolved.absolute_snapshot_path.display().to_string())
  }

  fn errors(&self) -> Vec<TestFailure> {
    self.test_info.all_errors()
  }

  fn count_errors(&self) -> usize {
    self.test_info.count_errors()
  }

  fn last_error(&self) -> Option<TestFailure> {
    self.test_info.last_error()
  }

  fn record_error(&self, error: TestFailure) {
    self.test_info.add_error(error);
  }

  fn status(&self) -> Option<TestStatus> {
    self.test_info.progress.status()
  }

  fn timeout(&self) -> Duration {
    *self.modifiers.timeout_updates.borrow()
  }

  fn test_id(&self) -> String {
    let info = &self.test_info;
    info.test_id.stable_id(&info.project_name().unwrap_or_default())
  }

  fn elapsed(&self) -> Duration {
    self.test_info.elapsed()
  }

  fn call_owner(&self) -> Option<String> {
    Some(self.test_info.call_owner())
  }

  fn open_step_now(&self, spec: crate::step::StepSpec, nests: bool) -> Option<String> {
    Some(self.test_info.open_step_now(self.resolve_spec(spec), nests).step_id)
  }

  fn close_step_now(&self, step_id: &str, outcome: crate::step::StepOutcome) {
    self.test_info.close_step_now(step_id, outcome);
  }

  fn match_value_snapshot(
    &self,
    received: crate::snapshot::SnapshotValue,
    name: crate::snapshot_path::SnapshotName,
    is_not: bool,
  ) -> Result<(), String> {
    let info = &self.test_info;
    let judged = crate::snapshot::match_value_snapshot(info, &received, &name, is_not);
    let soft = info.record_snapshot(judged).map_err(|f| f.message)?;
    record_missing_baseline(info, soft);
    Ok(())
  }
}

/// Overlay one `use` bag onto another, key by key — Playwright's rule
/// for `use` precedence, which is a shallow take-the-inner-value, never
/// a deep merge. A non-object base starts from `{}`.
#[must_use]
pub fn merge_use_options(base: Option<&serde_json::Value>, overlay: Option<&serde_json::Value>) -> serde_json::Value {
  let mut out = match base {
    Some(serde_json::Value::Object(map)) => map.clone(),
    _ => serde_json::Map::new(),
  };
  if let Some(serde_json::Value::Object(inc)) = overlay {
    for (k, v) in inc {
      out.insert(k.clone(), v.clone());
    }
  }
  serde_json::Value::Object(out)
}

/// Everything a host knows about one test. [`world_data`] lowers it into
/// the [`TestWorldData`] the host builds its fixtures object from; the
/// host sets the fixture pool afterwards.
pub struct WorldMeta<'a> {
  pub test_info: &'a TestInfo,
  pub title: &'a str,
  pub title_path: &'a [String],
  pub file: &'a str,
  pub line: u32,
  pub tags: &'a [String],
  pub expected_status: ExpectedStatus,
  /// Effective `use` bag (config, then file, suite and test). Option
  /// fixtures read their overrides from it.
  pub use_options: Arc<serde_json::Value>,
}

/// Lower one test's metadata for a host. The single place `TestInfo`
/// becomes `TestInfoData`, so two hosts cannot disagree about what
/// `testInfo` says.
#[must_use]
pub fn world_data(meta: WorldMeta<'_>) -> TestWorldData {
  let info = meta.test_info;
  TestWorldData {
    pool: None,
    use_options: meta.use_options,
    expect: Arc::clone(&info.expect),
    info: TestInfoData {
      title: meta.title.to_string(),
      title_path: meta.title_path.to_vec(),
      file: meta.file.to_string(),
      line: meta.line,
      column: info.column.unwrap_or(0),
      retry: info.retry,
      worker_index: info.worker_index,
      parallel_index: info.parallel_index,
      repeat_each_index: info.repeat_each_index,
      timeout_ms: u64::try_from(info.timeout.as_millis()).unwrap_or(u64::MAX),
      expected_status: match meta.expected_status {
        ExpectedStatus::Pass => "passed".to_string(),
        ExpectedStatus::Fail => "failed".to_string(),
        ExpectedStatus::Skip => "skipped".to_string(),
      },
      tags: meta.tags.to_vec(),
      output_dir: info.output_dir.display().to_string(),
      snapshot_dir: info.snapshot_dir.display().to_string(),
      // The runner owns the suffix (`TestInfo.snapshot_suffix` is async
      // state the VM never reads through here); the snapshot matchers
      // go through the bridge, which reads the live value.
      snapshot_suffix: String::new(),
      project_name: info.project_name(),
      // The worker's own config, lowered by the SAME function the
      // reporter API uses, so `testInfo.config` and what a reporter is
      // handed cannot describe different runs.
      config: super::ConfigDocument::of(info),
      project: super::ConfigDocument::of_project(info),
    },
  }
}

/// A baseline written under `updateSnapshots: 'default'` fails the test
/// once it ends, and no retry can fix that.
fn record_missing_baseline(info: &TestInfo, soft: Option<String>) {
  if let Some(message) = soft {
    info.add_soft_error(TestFailure {
      name: None,
      message,
      stack: None,
      diff: None,
      snippet: None,
      screenshot: None,
      error_context: None,
    });
    info.forbid_retry();
  }
}

/// Annotations lowered for the `testInfo.annotations` getter from the
/// plan's core annotations.
#[must_use]
pub fn static_annotation_pairs(annotations: &[TestAnnotation]) -> Vec<(String, Option<String>)> {
  annotations
    .iter()
    .filter_map(|a| match a {
      TestAnnotation::Info { type_name, description } => {
        Some((type_name.clone(), Some(description.clone()).filter(|d| !d.is_empty())))
      },
      TestAnnotation::Tag(_) | TestAnnotation::Only | TestAnnotation::Lock(_) => None,
      TestAnnotation::Skip { reason, .. } => Some(("skip".to_string(), reason.clone())),
      TestAnnotation::Fixme { reason, .. } => Some(("fixme".to_string(), reason.clone())),
      TestAnnotation::Fail { reason, .. } => Some(("fail".to_string(), reason.clone())),
      TestAnnotation::Slow { reason, .. } => Some(("slow".to_string(), reason.clone())),
    })
    .collect()
}
