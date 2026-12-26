//! The seam a scripting host drives a core test through.
//!
//! The runner owns what a test IS — its fixtures, its `testInfo`, its
//! steps, its snapshot rules. A host (the `QuickJS` binding today, a NAPI
//! one tomorrow) owns only the language it is written in. This module is
//! the boundary between them: the data a host is handed to build one
//! test invocation, and the trait through which a running test reaches
//! back into the runner.
//!
//! Everything here is language-neutral on purpose — no `rquickjs`, no
//! `napi`, no JS values. A binding lowers its own values into these
//! types and calls core; it never re-decides what any of them mean.

mod attempt;
pub mod bridge;

pub use attempt::{
  AttemptEnd, AttemptHost, AttemptStart, FixtureDefs, HostFuture, RunStart, TestHost, WorkerHost, WorkerStart,
};
pub(crate) use attempt::{NoHost, config_with_options, settle};
pub use bridge::{InfoBridge, WorldMeta, merge_use_options, static_annotation_pairs, world_data};

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Future type of the async [`TestHostBridge`] methods.
pub type BridgeFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// Runner-side services a running test reaches from a host
/// (`testInfo`, `test.step`, runtime modifiers, snapshot matchers).
///
/// [`bridge::InfoBridge`] is the implementation every host
/// uses; the trait exists so a host can be driven in a test with a
/// recorder in its place.
///
/// Steps come through [`crate::step::StepDriver`], which the runner
/// implements too: `test.step`'s options, its location rule and its
/// timeout are core rules, and a host only hands over a body to run.
pub trait TestHostBridge: crate::step::StepDriver {
  /// The test itself, for what a host does of its own to it, such as a matcher that keeps
  /// evidence. A stand-in has none.
  fn test_info(&self) -> Option<Arc<crate::model::TestInfo>> {
    None
  }

  /// Whether an assertion that nothing nests in is to be opened as a step.
  fn records_assertions(&self) -> bool {
    true
  }

  /// `testInfo.attach` / `stepInfo.attach` — `step_id` names the step
  /// the attachment belongs to, when a step made it.
  fn attach(&self, name: String, content_type: String, body: Vec<u8>, step_id: Option<String>) -> BridgeFuture<()>;
  fn attachment_count(&self) -> usize;
  /// `testInfo.attachments`, with their bodies.
  fn attachments(&self) -> Vec<crate::model::Attachment>;
  fn annotate(&self, kind: String, description: Option<String>);
  fn annotations(&self) -> Vec<(String, Option<String>)>;
  /// Record a soft assertion failure. Synchronous: the value matchers
  /// have no `await` to spend, and the rule that a soft failure is
  /// recorded rather than thrown lives in `ferrijs_expect::soft`.
  fn record_soft_error(&self, failure: crate::model::TestFailure);
  fn set_skip(&self, reason: Option<String>);
  fn set_expected_failure(&self);
  fn set_slow(&self);
  fn set_timeout_override(&self, ms: u64);
  fn output_path(&self, parts: &[String]) -> String;
  /// `testInfo.snapshotPath(...name, { kind })`. `kind` is Playwright's
  /// `'snapshot' | 'screenshot' | 'aria'`; an unknown one is an error
  /// the host throws.
  ///
  /// # Errors
  ///
  /// Returns the message the host throws when `kind` is not one of those.
  fn snapshot_path(&self, name: &[String], kind: &str) -> Result<String, String>;
  /// `testInfo.errors`: what hooks and the body have thrown so far and the failures of soft
  /// assertions, in the order they came.
  fn errors(&self) -> Vec<crate::model::TestFailure>;
  /// How many [`Self::errors`] there are, without a copy of them.
  fn count_errors(&self) -> usize;
  /// The last of [`Self::errors`].
  fn last_error(&self) -> Option<crate::model::TestFailure>;
  /// Keep an error that the test's own code threw, for the hooks that run after it.
  fn record_error(&self, error: crate::model::TestFailure);
  /// `testInfo.status`: how the test stands, or `None` while its body runs.
  fn status(&self) -> Option<crate::model::TestStatus>;
  /// `testInfo.timeout`, as the test has it now.
  fn timeout(&self) -> Duration;
  /// `testInfo.testId`, the same on every machine and for every attempt.
  fn test_id(&self) -> String;
  /// `testInfo.duration`.
  fn elapsed(&self) -> Duration;
  /// The identity the test's calls are filed under, so a timeout can name
  /// the call it interrupted ([`crate::model::TestInfo::call_owner`]).
  fn call_owner(&self) -> Option<String> {
    None
  }
  /// Open a step now, from a host call that cannot await — an `expect`
  /// matcher, which may be synchronous. `nests` when what runs inside it
  /// is the test's own code (`toPass`, `expect.poll`, a custom matcher),
  /// so the steps it opens belong under it. `None` when the host has no
  /// test to report into.
  fn open_step_now(&self, _spec: crate::step::StepSpec, _nests: bool) -> Option<String> {
    None
  }
  /// Close a step [`Self::open_step_now`] opened.
  fn close_step_now(&self, _step_id: &str, _outcome: crate::step::StepOutcome) {}
  /// `expect(value).toMatchSnapshot(name?)`: a `string` or a `Buffer`
  /// against its baseline, under the run's update mode. Synchronous, as
  /// upstream.
  ///
  /// # Errors
  ///
  /// Returns the assertion's failure message.
  fn match_value_snapshot(
    &self,
    received: crate::snapshot::SnapshotValue,
    name: crate::snapshot_path::SnapshotName,
    is_not: bool,
  ) -> Result<(), String>;
}

/// A host's map from the code it actually executes back to the file the
/// author wrote. A bundling host implements it over its source map; a
/// host that runs sources as-is can implement it as the identity.
pub trait SourceMap: Send + Sync {
  /// `(file, line, column)` in the original source for a position in
  /// the executed code, or `None` when the position cannot be mapped.
  fn remap(&self, line: u32, column: u32) -> Option<(String, u32, u32)>;

  /// `(file, line, column)` in the original source for a position in a named
  /// executed module (`file` as reported by the JS engine's stack frame).
  ///
  /// Multi-file module graphs override this to look up `file` in their staged
  /// modules before falling back to the entry map.
  fn remap_file(&self, _file: &str, line: u32, column: u32) -> Option<(String, u32, u32)> {
    self.remap(line, column)
  }

  /// A stack with the original positions in place of those in the executed code.
  fn resolve_stack(&self, stack: &str) -> String {
    stack.to_owned()
  }
}

/// A host's watchdog for a runaway body — the interpreter-level
/// interrupt the runner re-arms when a test asks for more time
/// (`test.slow()`, `testInfo.setTimeout()`).
pub trait DeadlineControl: Send + Sync {
  fn arm(&self, timeout: Duration);
  fn disarm(&self);
}

/// Static test metadata for one invocation — what a host mirrors onto
/// its `testInfo`.
#[derive(Debug, Clone, Default)]
pub struct TestInfoData {
  pub title: String,
  pub title_path: Vec<String>,
  pub file: String,
  pub line: u32,
  pub column: u32,
  pub retry: u32,
  pub worker_index: u32,
  pub parallel_index: u32,
  pub repeat_each_index: u32,
  pub timeout_ms: u64,
  /// `passed` | `failed` | `timedOut` | `skipped`
  pub expected_status: String,
  pub tags: Vec<String>,
  pub output_dir: String,
  pub snapshot_dir: String,
  pub snapshot_suffix: String,
  pub project_name: Option<String>,
  /// Playwright's `testInfo.config` — the resolved `FullConfig`, the
  /// same document the reporter API hands a reporter, so the two cannot
  /// describe different runs.
  pub config: ConfigDocument,
  /// `testInfo.project`, Playwright's `FullProject`. Without one it has the name alone.
  pub project: ConfigDocument,
}

/// `testInfo.config`, made when it is looked at: it is large, and few tests do.
#[derive(Clone, Default)]
pub struct ConfigDocument {
  source: Option<ConfigSource>,
  made: Arc<std::sync::OnceLock<Arc<serde_json::Value>>>,
}

#[derive(Clone)]
enum ConfigSource {
  Config(Arc<crate::config::TestConfig>),
  Project(Arc<crate::config::TestConfig>),
  Host(Arc<dyn Fn() -> serde_json::Value + Send + Sync>),
}

impl std::fmt::Debug for ConfigDocument {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ConfigDocument")
      .field("made", &self.made)
      .finish_non_exhaustive()
  }
}

impl ConfigDocument {
  #[must_use]
  pub fn of(info: &crate::model::TestInfo) -> Self {
    Self {
      source: info.config_snapshot.clone().map(ConfigSource::Config),
      made: Arc::clone(&info.config_document),
    }
  }

  /// Of the project that the test is in, which is the config itself where that has none.
  #[must_use]
  pub fn of_project(info: &crate::model::TestInfo) -> Self {
    Self {
      source: info.config_snapshot.clone().map(ConfigSource::Project),
      made: Arc::clone(&info.project_document),
    }
  }

  /// The document of a host that has a config of its own. `make` runs once for this and all
  /// of its clones, when the first of them is looked at.
  #[must_use]
  pub fn made_by(make: impl Fn() -> serde_json::Value + Send + Sync + 'static) -> Self {
    Self {
      source: Some(ConfigSource::Host(Arc::new(make))),
      made: Arc::default(),
    }
  }

  /// Whether there is anything it is made of.
  #[must_use]
  pub fn is_there(&self) -> bool {
    self.source.is_some()
  }

  /// The document, or `null` without a config.
  #[must_use]
  pub fn get(&self) -> Arc<serde_json::Value> {
    let make = || {
      Arc::new(match &self.source {
        Some(ConfigSource::Config(config)) => crate::reporter::api::full_config(config),
        Some(ConfigSource::Project(config)) => crate::reporter::api::full_project(config, config.project.as_deref()),
        Some(ConfigSource::Host(make)) => make(),
        None => serde_json::Value::Null,
      })
    };
    Arc::clone(self.made.get_or_init(make))
  }
}

/// What the runner resolved for one test before dispatching into a host.
#[derive(Clone, Default)]
pub struct TestWorldData {
  /// The test's fixture pool, through which a host binding reaches the
  /// Rust fixtures it exposes by name.
  pub pool: Option<crate::fixture::FixturePool>,
  /// Effective merged `use` options (config ⊕ suite/file bags ⊕
  /// project) — option fixtures read their overrides from here.
  pub use_options: Arc<serde_json::Value>,
  /// The `expect` block this test's project resolved to
  /// (`TestConfig::resolved_expect`). A host mirrors it into its VM so a
  /// bare `expect(...)` there starts from the same defaults the Rust
  /// matchers use.
  pub expect: Arc<crate::config::ExpectConfig>,
  pub info: TestInfoData,
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::sync::atomic::{AtomicU32, Ordering};

  use super::ConfigDocument;

  #[test]
  fn a_host_makes_its_config_document_once_and_only_when_asked() {
    let made = Arc::new(AtomicU32::new(0));
    let count = Arc::clone(&made);
    let document = ConfigDocument::made_by(move || serde_json::json!({ "made": count.fetch_add(1, Ordering::SeqCst) }));
    let clone = document.clone();
    assert_eq!(made.load(Ordering::SeqCst), 0);
    assert_eq!(clone.get(), document.get());
    assert_eq!(made.load(Ordering::SeqCst), 1);
  }
}
