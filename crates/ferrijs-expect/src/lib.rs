//! Jest-compatible value matchers and asymmetric matchers, implemented in
//! Rust so a Rust test and a JavaScript one assert through the same code.
//! The `ferrijs-test-runner` runner binds them to `expect` in its realms; a host
//! with matchers of its own (a browser's, a chain's) registers them
//! through [`extend`].

pub mod abort;
pub mod asymmetric;
pub mod builder;
pub mod config;
pub mod diff;
pub mod equality;
pub mod extend;
pub mod pattern;
pub mod pause;
pub mod poll;
pub mod soft;
pub mod subject;
pub mod throw;
pub mod value;

pub use asymmetric::{
  ASYM_TAG_KEY, Asymmetric, CustomAsymmetric, Evaluator, TypeTag, deep_equal, deep_equal_with, match_object,
  match_object_with,
};
pub use builder::{
  Expect, ExpectPoll, ToPassOptions, expect, expect_configured, expect_poll, to_pass, to_pass_with_options,
};
pub use diff::{json_diff, pretty_json, unified_diff};
pub use equality::{Mode as EqualityMode, equals};
pub use extend::{
  BUILTIN_MATCHER_NAMES, ExpectConfigure, ExpectMeta, MatcherContext, MatcherResult, MatcherSet, NO_MESSAGE, Setting,
  ValueMatcher, default_failure, finalize, invalid_result_message, is_builtin_matcher, matcher, not_a_matcher_message,
  run_value_matcher, shadowed_names,
};
pub use pattern::{PatternError, compile_js_regex, js_regex_source, normalize_white_space};
pub use poll::{
  DEFAULT_EXPECT_TIMEOUT, ExpectContext, MatchError, POLL_INTERVALS, current_expect_config, default_expect_timeout,
  poll_until, poll_until_with, set_default_expect_timeout, with_expect_config,
};
pub use soft::{SoftSink, absorb, absorb_result, with_sink};
pub use subject::{
  ExpectLive, JsType, LiveError, LiveValue, MatcherInputError, Members, PromiseMismatch, PromiseMode, PropSegment,
  Shape, expect_live, promise_failure, property_path,
};
pub use throw::{ExpectFn, ThrowMatcher, ThrownError, expect_fn};
pub use value::{ExpectValue, StringOrRegex, expect_value};

/// Failure produced by a synchronous value matcher.
///
/// `message` is the formatted, JS-ready failure body (already includes
/// the diff inline so the rquickjs error and a Rust panic carry the
/// same text). `diff` is the same diff in isolation — handy for
/// reporters that want to colorize / re-render it. `location` is the
/// `#[track_caller]` site that invoked the matcher; the test-runner
/// adapter splices it into the printed failure.
#[derive(Debug, Clone)]
pub struct AssertionFailure {
  pub message: String,
  pub diff: Option<String>,
  pub location: Option<CallerLocation>,
  /// Raised by a `.soft()` assertion: the current test records it and
  /// carries on instead of stopping here. See [`crate::soft`].
  pub soft: bool,
  /// What the subject looked like when the assertion failed, for a host
  /// that can describe it (Playwright's `errorContext`).
  pub error_context: Option<String>,
  /// What the matcher says of its own outcome, for the error's `matcherResult`.
  pub details: Option<Box<MatcherDetails>>,
}

/// Playwright's `matcherResult`, as far as a matcher written in Rust fills it. What is
/// left out is not there on the JavaScript side either.
#[derive(Debug, Clone, Default)]
pub struct MatcherDetails {
  pub name: String,
  /// What the matcher found, before `.not`.
  pub pass: bool,
  pub expected: Option<MatcherValue>,
  pub actual: Option<MatcherValue>,
  pub log: Option<Vec<String>>,
  /// In milliseconds.
  pub timeout: Option<u64>,
}

/// A value a matcher compared.
#[derive(Debug, Clone)]
pub enum MatcherValue {
  Json(serde_json::Value),
  /// It is a `RegExp` on the JavaScript side.
  RegExp {
    source: String,
    flags: String,
  },
}

impl From<serde_json::Value> for MatcherValue {
  fn from(value: serde_json::Value) -> Self {
    Self::Json(value)
  }
}

impl From<&StringOrRegex> for MatcherValue {
  fn from(value: &StringOrRegex) -> Self {
    match value {
      StringOrRegex::String(text) => Self::Json(text.as_str().into()),
      StringOrRegex::Regex { source, flags } => Self::RegExp {
        source: source.clone(),
        flags: flags.clone(),
      },
    }
  }
}

/// Source location captured at the matcher call site. `'static` strings
/// come straight from `std::panic::Location` — no allocations on the
/// happy path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallerLocation {
  pub file: &'static str,
  pub line: u32,
  pub column: u32,
}

impl CallerLocation {
  #[must_use]
  pub fn from_std(loc: &'static std::panic::Location<'static>) -> Self {
    Self {
      file: loc.file(),
      line: loc.line(),
      column: loc.column(),
    }
  }
}

impl std::fmt::Display for CallerLocation {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "{}:{}:{}", self.file, self.line, self.column)
  }
}

impl AssertionFailure {
  pub fn new(message: impl Into<String>, diff: Option<String>) -> Self {
    Self {
      message: message.into(),
      diff,
      location: None,
      soft: false,
      error_context: None,
      details: None,
    }
  }

  #[must_use]
  pub fn with_details(mut self, details: MatcherDetails) -> Self {
    self.details = Some(Box::new(details));
    self
  }

  /// Mark it soft only when the assertion was.
  #[must_use]
  pub fn with_soft(mut self, soft: bool) -> Self {
    self.soft = soft;
    self
  }

  #[must_use]
  pub fn with_location(mut self, loc: CallerLocation) -> Self {
    self.location = Some(loc);
    self
  }
}

impl std::fmt::Display for AssertionFailure {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.message)
  }
}

impl std::error::Error for AssertionFailure {}
