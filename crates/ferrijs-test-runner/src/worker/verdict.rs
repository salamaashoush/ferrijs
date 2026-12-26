//! How a test ended, and whether it was to: its status and errors, the conditions of its
//! annotations, and panics as failures.

use std::future::Future;
use std::time::Duration;

use super::Cut;
use crate::config::{IgnoredTests, TestConfig};
use crate::host::AttemptEnd;
use crate::model::{ExpectedStatus, TestAnnotation, TestCase, TestFailure, TestInfo, TestStatus};

/// What came of a phase: its own result, or what cut it short.
pub(super) type Ended = Result<Result<(), TestFailure>, Cut>;

/// The message prefix a host throws to skip a test from inside its body
/// (`test.skip()` at runtime), which the worker reports as skipped.
pub const RUNTIME_SKIP_MARKER: &str = "__FERRIJS_TEST_SKIP__:";

/// How an attempt stands. What comes after its body can only make it worse.
pub(super) struct Verdict {
  pub status: TestStatus,
  /// What ended the body.
  pub error: Option<TestFailure>,
  /// What failed after it and is not on the test's info.
  late: Vec<TestFailure>,
}

impl Verdict {
  /// How the body ended. `test.fail()` does not change what happened: an attempt keeps the
  /// status it ended with, and what it was expected to end with says whether that is good.
  pub fn of(ended: Ended, timeout: Duration, phase: Option<&str>, said: Option<String>, has_soft_errors: bool) -> Self {
    let (status, error) = match ended {
      Ok(Ok(())) if has_soft_errors => (TestStatus::Failed, None),
      Ok(Ok(())) => (TestStatus::Passed, None),
      Ok(Err(failure)) if failure.message.contains(RUNTIME_SKIP_MARKER) => (TestStatus::Skipped, None),
      Ok(Err(failure)) => (TestStatus::Failed, Some(failure)),
      Err(Cut::Interrupted) => {
        let failure = TestFailure::msg("The run was interrupted.");
        (TestStatus::Interrupted, Some(failure))
      },
      Err(Cut::TimedOut) => {
        let phase = phase.map_or_default(|phase| format!(" while {phase}"));
        let said = said.map_or_default(|said| format!("\n{said}"));
        let failure = TestFailure::msg(format!("test timed out after {timeout:?}{phase}{said}"));
        (TestStatus::TimedOut, Some(failure))
      },
    };
    Self {
      status,
      error,
      late: Vec::new(),
    }
  }

  pub fn end(&self) -> AttemptEnd<'_> {
    AttemptEnd {
      status: self.status,
      error: self.error.as_ref().or(self.late.first()),
    }
  }

  fn worsen(&mut self, status: TestStatus) {
    if matches!(self.status, TestStatus::Passed | TestStatus::Skipped) {
      self.status = status;
    }
  }

  pub fn fail(&mut self, failure: TestFailure) {
    self.worsen(TestStatus::Failed);
    self.late.push(failure);
  }

  pub fn time_out(&mut self, failure: TestFailure) {
    self.worsen(TestStatus::TimedOut);
    self.late.push(failure);
  }

  /// Count what the hooks and fixtures did after the body.
  pub fn add_teardown(
    &mut self,
    info: &TestInfo,
    has_failed_hook: bool,
    errors: &[TestFailure],
    timeouts: &[TestFailure],
  ) {
    if has_failed_hook || info.has_soft_errors() {
      self.worsen(TestStatus::Failed);
    }
    for failure in errors {
      self.fail(failure.clone());
    }
    for failure in timeouts {
      self.time_out(failure.clone());
    }
  }

  /// The error that reports with room for one show, which is the first, and every error in
  /// the order they came.
  pub fn into_errors(self, info: &TestInfo, expected: ExpectedStatus) -> (Option<TestFailure>, Vec<TestFailure>) {
    if self.status == TestStatus::Skipped {
      return (None, Vec::new());
    }
    if self.status == TestStatus::Passed {
      let missing = (expected == ExpectedStatus::Fail).then(|| TestFailure::msg("Expected to fail, but passed."));
      return (missing.clone(), missing.into_iter().collect());
    }
    let mut errors = info.drain_errors();
    if let Some(error) = &self.error
      && !errors.iter().any(|kept| kept.message == error.message)
    {
      errors.push(error.clone());
    }
    errors.extend(self.late);
    (errors.first().cloned(), errors)
  }
}

/// Whether the test is skipped in this run.
pub(super) fn should_skip(test: &TestCase, config: &TestConfig) -> bool {
  config.ignored == IgnoredTests::Skip && is_ignored(test, config)
}

/// Whether a `skip` or `fixme` annotation applies to this run.
pub(crate) fn is_ignored(test: &TestCase, config: &TestConfig) -> bool {
  test.annotations.iter().any(|annotation| match annotation {
    TestAnnotation::Skip { condition, .. } | TestAnnotation::Fixme { condition, .. } => condition
      .as_ref()
      .is_none_or(|condition| evaluate_condition(condition, config)),
    _ => false,
  })
}

/// Whether a `fail` annotation applies to this run.
pub(super) fn expects_failure(test: &TestCase, config: &TestConfig) -> bool {
  test.annotations.iter().any(|annotation| match annotation {
    TestAnnotation::Fail { condition, .. } => condition
      .as_ref()
      .is_none_or(|condition| evaluate_condition(condition, config)),
    _ => false,
  })
}

/// Whether a `skip` / `fixme` / `fail` / `slow` condition holds: an OS
/// (`linux`, `macos`, `windows`), `ci`, `debug`, `env:VAR` (set and
/// non-empty), `use:key` (the `use` option is truthy), `use:key=value`
/// (it is that string), or what the host knows besides. `!` negates and
/// `+` joins conditions that must all hold; an unknown condition never
/// holds.
pub(super) fn evaluate_condition(condition: &str, config: &TestConfig) -> bool {
  let condition = condition.trim();
  if let Some(inner) = condition.strip_prefix('!') {
    return !evaluate_condition(inner, config);
  }
  if condition.contains('+') {
    return condition.split('+').all(|part| evaluate_condition(part, config));
  }
  holds(condition, config).unwrap_or(false)
}

/// The first part of `condition` that neither the runner nor the host of `config` knows, for
/// one that wants to refuse it: a test with such a condition runs as if it had none.
#[must_use]
pub fn unknown_condition<'a>(condition: &'a str, config: &TestConfig) -> Option<&'a str> {
  let parts = condition.trim().trim_start_matches('!').split('+');
  parts
    .map(|part| part.trim().trim_start_matches('!').trim())
    .find(|part| holds(part, config).is_none())
}

fn holds(condition: &str, config: &TestConfig) -> Option<bool> {
  Some(match condition {
    "linux" => cfg!(target_os = "linux"),
    "macos" | "darwin" => cfg!(target_os = "macos"),
    "windows" | "win32" => cfg!(target_os = "windows"),
    "ci" => std::env::var("CI").is_ok(),
    "debug" => cfg!(debug_assertions),
    other if let Some(var_name) = other.strip_prefix("env:") => std::env::var(var_name).is_ok_and(|v| !v.is_empty()),
    other if let Some(option) = other.strip_prefix("use:") => match option.split_once('=') {
      Some((key, value)) => config.use_options.get(key).and_then(serde_json::Value::as_str) == Some(value),
      None => config.use_options.get(option).is_some_and(|value| match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(s) => !s.is_empty(),
        _ => true,
      }),
    },
    other => return config.host.host()?.condition(other, config),
  })
}

std::thread_local! {
  /// Location + backtrace captured by the panic hook, read by
  /// `run_caught` right after `catch_unwind` returns on the same thread
  /// (unwinding resolves within the poll that panicked).
  static LAST_PANIC_STACK: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Chain a capture step onto the process panic hook (once) so test
/// failures carry the panic's location and backtrace, not just its
/// message. The previous hook still runs, keeping default stderr output.
fn install_panic_capture() {
  static HOOK: std::sync::Once = std::sync::Once::new();
  HOOK.call_once(|| {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
      let location = info.location().map_or_else(
        || "<unknown>".to_string(),
        |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
      );
      let backtrace = std::backtrace::Backtrace::force_capture();
      LAST_PANIC_STACK.with(|cell| *cell.borrow_mut() = Some(format!("panicked at {location}\n{backtrace}")));
      previous(info);
    }));
  });
}

/// Await a test or hook future, converting a panic (`assert!`, `unwrap`,
/// ...) into a `TestFailure` so std assertion macros fail the single test
/// instead of unwinding through the worker.
pub(crate) async fn run_caught<F>(fut: F) -> Result<(), TestFailure>
where
  F: Future<Output = Result<(), TestFailure>>,
{
  use futures_util::FutureExt;
  install_panic_capture();
  match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
    Ok(result) => result,
    Err(payload) => {
      let message = payload
        .downcast_ref::<&'static str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("panic with non-string payload");
      let stack = LAST_PANIC_STACK.with(|cell| cell.borrow_mut().take());
      Err(TestFailure {
        stack,
        ..TestFailure::msg(format!("panicked: {message}"))
      })
    },
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn use_conditions_read_the_use_options() {
    let options: TestConfig =
      serde_json::from_value(serde_json::json!({ "use": { "chain": "simulator", "proofs": false, "fund": 10 } }))
        .unwrap();
    assert!(evaluate_condition("use:chain=simulator", &options));
    assert!(!evaluate_condition("use:chain=localdev", &options));
    assert!(evaluate_condition("!use:proofs", &options));
    assert!(evaluate_condition("use:fund+use:chain", &options));
    assert!(!evaluate_condition("use:missing", &options));
    assert!(
      !evaluate_condition("firefox", &options),
      "an unknown condition never holds"
    );
  }

  #[test]
  fn what_fails_after_the_body_fails_a_test_that_passed_and_adds_to_one_that_did_not() {
    let info = TestInfo::new_anonymous();
    let mut passed = Verdict::of(Ok(Ok(())), Duration::ZERO, None, None, false);
    passed.time_out(TestFailure::msg("stuck"));
    passed.fail(TestFailure::msg("late"));
    assert_eq!(passed.status, TestStatus::TimedOut, "the first of them says how");
    let (error, errors) = passed.into_errors(&info, ExpectedStatus::Pass);
    assert_eq!(error.map(|error| error.message).as_deref(), Some("stuck"));
    assert_eq!(errors.len(), 2);

    let mut failed = Verdict::of(Ok(Err(TestFailure::msg("body"))), Duration::ZERO, None, None, false);
    failed.time_out(TestFailure::msg("stuck"));
    assert_eq!(failed.status, TestStatus::Failed);
    let (error, errors) = failed.into_errors(&info, ExpectedStatus::Pass);
    assert_eq!(error.map(|error| error.message).as_deref(), Some("body"));
    assert_eq!(errors.len(), 2);
  }
}
