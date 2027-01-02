//! `QuickJS` bindings for the `expect` API: Jest-style value matchers,
//! asymmetric matchers, `toThrow`, `toPass`, `toMatchSnapshot` and
//! polling.
//!
//! All matcher logic delegates to [`ferrijs_expect`], so Rust tests and
//! the script layer share one source of truth; the bindings only marshal.

use ferrijs::std::exceptions::frames;
use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use ferrijs_expect::{
  AssertionFailure, ExpectLive, JsType, LiveError, LiveValue, MatcherDetails, MatcherValue, POLL_INTERVALS,
  PromiseMismatch, PromiseMode, StringOrRegex, expect_live,
};
use ferrijs_std::utils::raw::{Id, Name};
use ferrijs_std::utils::userdata::keep;
use rquickjs::UserDataGuard;
use rquickjs::{
  Array, Class, Ctx, Function, IntoJs, JsLifetime, Object, Persistent, Value, class::Trace, function::Opt,
};
use serde_json::Value as JsonValue;

use crate::convert::type_error;
use crate::convert::{json_to_js, serde_from_js};
mod asymmetric;
mod context;
mod extend;
mod live;
mod matchers;
mod poll;
mod promise;
mod steps;

use asymmetric::create_expect;
pub use extend::merge_expects;
use extend::parse_property_path;
use extend::{install_user_matchers, table_names};
use live::JsLive;
pub use poll::ExpectPollJs;
use poll::make_poll_fn;
use promise::build_settled;
use steps::install_matcher_steps;

// ── ExpectHost extension seam ────────────────────────────────────────

/// Host services `expect_api` delegates to while a test is running:
/// recording soft assertion failures, opening/closing expect steps, and
/// comparing value snapshots (`toMatchSnapshot`).
///
/// Hosts running on `ferrijs-test-runner` automatically use the installed
/// [`ferrijs_test_runner::host::TestHostBridge`]. External hosts (such as a
/// browser runner with its own runner/bridge) can register a custom
/// [`ExpectHost`] via [`set_expect_host`] and attach additional matchers
/// via [`install_prototype_matchers`].
pub use ferrijs_expect::config::{ExpectConfig, ToPassConfig};
pub use ferrijs_test_runner::snapshot::SnapshotValue;
pub use ferrijs_test_runner::snapshot_path::SnapshotName;
pub use ferrijs_test_runner::step::{StepOutcome, StepSpec};

pub trait ExpectHost: Send + Sync {
  fn record_soft_error(&self, failure: ferrijs_test_runner::TestFailure);
  fn errors(&self) -> Vec<String>;
  fn open_step_now(&self, spec: StepSpec, nests: bool) -> Option<String>;
  fn close_step_now(&self, step_id: &str, outcome: StepOutcome);
  /// Whether an assertion that nothing nests in is to be opened as a step.
  fn records_assertions(&self) -> bool {
    true
  }
  /// Compare a `string` or byte snapshot against its baseline.
  ///
  /// # Errors
  ///
  /// Returns a formatted failure message on mismatch or missing baseline.
  fn match_value_snapshot(&self, received: SnapshotValue, name: SnapshotName, is_not: bool) -> Result<(), String>;
}

/// Zero-allocation handle to whichever host is active on this VM (either an
/// external [`ExpectHost`] or `ferrijs-test-runner`'s own [`TestHostBridge`]).
pub(super) enum ActiveExpectHost {
  Custom(Arc<dyn ExpectHost>),
  Bridge(Arc<dyn ferrijs_test_runner::host::TestHostBridge>),
}

impl ActiveExpectHost {
  pub(super) fn record_soft_error(&self, failure: ferrijs_test_runner::TestFailure) {
    match self {
      Self::Custom(h) => h.record_soft_error(failure),
      Self::Bridge(b) => b.record_soft_error(failure),
    }
  }

  pub(super) fn records_assertions(&self) -> bool {
    match self {
      Self::Custom(h) => h.records_assertions(),
      Self::Bridge(b) => b.records_assertions(),
    }
  }

  pub(super) fn count_errors(&self) -> usize {
    match self {
      Self::Custom(h) => h.errors().len(),
      Self::Bridge(b) => b.count_errors(),
    }
  }

  pub(super) fn last_error(&self) -> Option<String> {
    match self {
      Self::Custom(h) => h.errors().pop(),
      Self::Bridge(b) => b.last_error().map(|error| error.message),
    }
  }

  pub(super) fn open_step_now(&self, spec: StepSpec, nests: bool) -> Option<String> {
    match self {
      Self::Custom(h) => h.open_step_now(spec, nests),
      Self::Bridge(b) => b.open_step_now(spec, nests),
    }
  }

  pub(super) fn close_step_now(&self, step_id: &str, outcome: StepOutcome) {
    match self {
      Self::Custom(h) => h.close_step_now(step_id, outcome),
      Self::Bridge(b) => b.close_step_now(step_id, outcome),
    }
  }

  pub(super) fn match_value_snapshot(
    &self,
    received: SnapshotValue,
    name: SnapshotName,
    is_not: bool,
  ) -> Result<(), String> {
    match self {
      Self::Custom(h) => h.match_value_snapshot(received, name, is_not),
      Self::Bridge(b) => b.match_value_snapshot(received, name, is_not),
    }
  }
}

#[derive(Default, JsLifetime)]
struct ExpectHostUd(RefCell<Option<Arc<dyn ExpectHost>>>);

/// Callback that extracts a step subtitle (e.g. a locator selector) from a
/// live JS subject when opening an `expect` step.
pub type SubjectSubtitleFn = fn(&Ctx<'_>, &Value<'_>) -> Option<String>;

#[derive(JsLifetime)]
struct SubjectSubtitleUd(SubjectSubtitleFn);

/// Register a realm-level callback that produces the step subtitle for
/// host-specific `expect(subject)` values (e.g. a locator's selector).
pub fn set_subject_subtitle(ctx: &Ctx<'_>, f: SubjectSubtitleFn) {
  let _ = ctx.store_userdata(SubjectSubtitleUd(f));
}

/// Install or clear an external [`ExpectHost`] on this VM.
///
/// When set to `Some(host)`, soft assertions, expect step recording, and
/// `toMatchSnapshot` delegate to `host` instead of `ferrijs-test-runner`'s own
/// bridge.
pub fn set_expect_host(ctx: &Ctx<'_>, host: Option<Arc<dyn ExpectHost>>) {
  if let Some(ud) = ctx.userdata::<ExpectHostUd>() {
    *ud.0.borrow_mut() = host;
    return;
  }
  let _ = ctx.store_userdata(ExpectHostUd(RefCell::new(host)));
}

pub(super) fn optional_expect_host(ctx: &Ctx<'_>) -> Option<ActiveExpectHost> {
  if let Some(ud) = ctx.userdata::<ExpectHostUd>()
    && let Some(host) = ud.0.borrow().as_ref()
  {
    return Some(ActiveExpectHost::Custom(Arc::clone(host)));
  }
  crate::test_api::optional_bridge(ctx).map(ActiveExpectHost::Bridge)
}

pub(super) fn current_expect_host(ctx: &Ctx<'_>, op: &str) -> rquickjs::Result<ActiveExpectHost> {
  optional_expect_host(ctx)
    .ok_or_else(|| crate::convert::throw_named(ctx, "Error", format!("{op} can only be called inside a test")))
}

// ── ExpectJs ─────────────────────────────────────────────────────────

#[derive(JsLifetime, Trace)]
#[rquickjs::class(rename = "Expect")]
pub struct ExpectJs {
  #[qjs(skip_trace)]
  subject: ExpectSubject,
  is_not: bool,
  is_soft: bool,
  #[qjs(skip_trace)]
  timeout: Duration,
  message: Option<String>,
  /// Index of this assertion's custom-matcher table, and the names in
  /// it. Both are plain data: the matcher FUNCTIONS live in a JS object
  /// the engine traces, never in a native closure.
  #[qjs(skip_trace)]
  matcher_table: u32,
  #[qjs(skip_trace)]
  matcher_names: Arc<[String]>,
  /// The JS stack where `expect(...)` was called. Populated lazily on sync
  /// assertion failure (and eagerly when entering async matchers like
  /// `.resolves`/`.rejects`/`.toPass`/`expect.poll`).
  stack: Option<String>,
}

/// Per-realm cached JS handles and matcher-table name slices for `expect`.
/// Eliminates repeated `globalThis.Object` / `Symbol` / `Error` lookups and
/// per-assertion `Vec<String>` clones on the hot path.
struct ExpectCache {
  error_ctor: Persistent<rquickjs::function::Constructor<'static>>,
  table_names: Vec<Arc<[String]>>,
  builtin_matcher_names: Option<Arc<[String]>>,
  /// What `this` inherits in every matcher of a script's own.
  matcher_context: Option<Persistent<Object<'static>>>,
  /// What the assertions of an `expect` with matchers of its own inherit, by its table.
  own_prototypes: rustc_hash::FxHashMap<u32, Persistent<Object<'static>>>,
}

#[derive(JsLifetime)]
struct ExpectCacheUd(RefCell<ExpectCache>);

fn ensure_expect_cache<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
  if ctx.userdata::<ExpectCacheUd>().is_some() {
    return Ok(());
  }
  let globals = ctx.globals();
  let error_ctor: rquickjs::function::Constructor<'js> = globals.get("Error")?;
  let symbol: Object<'js> = globals.get("Symbol")?;
  let name = |name: &str| Name::of(&symbol.get(name)?);
  keep(
    ctx,
    Primordials {
      iterator: name("iterator")?,
      has_instance: name("hasInstance")?,
      to_string_tag: name("toStringTag")?,
      error: error_ctor.get("prototype")?,
    },
  );
  let cache = ExpectCache {
    error_ctor: Persistent::save(ctx, error_ctor),
    table_names: vec![Arc::from([])],
    builtin_matcher_names: None,
    matcher_context: None,
    own_prototypes: rustc_hash::FxHashMap::default(),
  };
  let _ = ctx.store_userdata(ExpectCacheUd(RefCell::new(cache)));
  Ok(())
}

fn with_expect_cache<R>(ctx: &Ctx<'_>, f: impl FnOnce(&mut ExpectCache) -> R) -> Option<R> {
  let ud = ctx.userdata::<ExpectCacheUd>()?;
  let mut cache = ud.0.borrow_mut();
  Some(f(&mut cache))
}

/// What a script may have put something else in the place of by the time it is looked at.
struct Primordials<'js> {
  iterator: Name<'js>,
  has_instance: Name<'js>,
  to_string_tag: Name<'js>,
  error: Value<'js>,
}

// SAFETY: every value in it is of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[expect(unsafe_code, reason = "the derive leaves a lifetime unsaid that the lints want said")]
unsafe impl<'js> JsLifetime<'js> for Primordials<'js> {
  type Changed<'to> = Primordials<'to>;
}

/// `Symbol[name]`, which the realm keeps.
fn cached_symbol(ctx: &Ctx<'_>, name: &str) -> rquickjs::Result<Id> {
  let kept = primordials(ctx)?;
  let symbol = match name {
    "iterator" => &kept.iterator,
    "hasInstance" => &kept.has_instance,
    _ => &kept.to_string_tag,
  };
  Ok(symbol.id())
}

/// `Error.prototype`
fn cached_error<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
  Ok(primordials(ctx)?.error.clone())
}

fn primordials<'a, 'js>(ctx: &'a Ctx<'js>) -> rquickjs::Result<UserDataGuard<'a, Primordials<'js>>> {
  ctx
    .userdata()
    .ok_or_else(|| type_error(ctx, "expect is not installed in this context"))
}

/// A value as failure text shows it.
fn describe<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> String {
  JsLive::new(ctx, value).describe()
}

/// What `expect(...)` was handed.
///
/// The value itself is kept alive next to the typed handle it resolved
/// to. Playwright's value matchers are defined over the live value —
/// `Object.is`, `instanceof`, `[...received]`, `typeof` — and a JSON
/// snapshot can answer none of them: it has no identity, collapses
/// `undefined` onto `null`, and cannot hold a function. The snapshot is
/// still taken, lazily, for the structural matchers (`toEqual`,
/// `toMatchObject`, ...) whose semantics really are structural.
#[derive(Clone)]
struct ExpectSubject {
  live: Persistent<Value<'static>>,
  /// Cached `value.is_object()` so hot-path step subtitle extraction skips
  /// restoring `Persistent<Value>` for primitive subjects.
  is_object: bool,
}

/// The `expect` block the test currently running in this VM resolved to.
/// The runner mirrors it in through `set_current_test`, so a bare
/// `expect(x)` in a spec starts from `[test.expect]` — or from the
/// project's own `expect` block, which REPLACES the config's whole
/// object rather than merging into it.
#[derive(rquickjs::JsLifetime)]
pub(crate) struct ExpectDefaultsUd(pub std::cell::RefCell<Arc<ferrijs_test_runner::config::ExpectConfig>>);

/// Publish the running test's resolved `expect` block to this VM.
pub fn set_expect_defaults(ctx: &Ctx<'_>, expect: Arc<ferrijs_test_runner::config::ExpectConfig>) {
  if let Some(ud) = ctx.userdata::<ExpectDefaultsUd>() {
    *ud.0.borrow_mut() = expect;
    return;
  }
  let _ = ctx.store_userdata(ExpectDefaultsUd(std::cell::RefCell::new(expect)));
}

/// The running test's `expect` block, or the defaults when there is no
/// test (a `run_script` session).
fn expect_defaults(ctx: &Ctx<'_>) -> Arc<ferrijs_test_runner::config::ExpectConfig> {
  ctx
    .userdata::<ExpectDefaultsUd>()
    .map_or_else(Arc::default, |ud| Arc::clone(&ud.0.borrow()))
}

/// What an assertion built right now starts from: the running test's
/// resolved `expect.timeout`, else the process-wide default the runner
/// set from the config.
fn default_timeout(ctx: &Ctx<'_>) -> Duration {
  ctx
    .userdata::<ExpectDefaultsUd>()
    .map_or_else(ferrijs_expect::default_expect_timeout, |ud| {
      Duration::from_millis(ud.0.borrow().timeout_ms())
    })
}

impl ExpectJs {
  /// The live JS subject wrapped by `expect(subject)`.
  ///
  /// # Errors
  ///
  /// When restoring the saved `QuickJS` value fails.
  pub fn subject_value<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    self.subject.live.clone().restore(ctx)
  }

  /// Whether `.not` is active on this assertion.
  #[must_use]
  pub fn is_not(&self) -> bool {
    self.is_not
  }

  /// Whether `.soft` is active on this assertion.
  #[must_use]
  pub fn is_soft(&self) -> bool {
    self.is_soft
  }

  /// Default timeout for auto-retrying matchers on this assertion.
  #[must_use]
  pub fn timeout(&self) -> Duration {
    self.timeout
  }

  /// Per-call timeout taking an optional `{ timeout }` override from `obj`.
  #[must_use]
  pub fn timeout_for_call(&self, obj: Option<&Object<'_>>) -> Duration {
    u64_field(obj, "timeout").map_or(self.timeout, Duration::from_millis)
  }

  /// Optional custom failure message prefix (`expect(x, "msg")`).
  #[must_use]
  pub fn message(&self) -> Option<&str> {
    self.message.as_deref()
  }

  /// Human-readable description of the live subject for error messages.
  #[must_use]
  pub fn describe_subject(&self, ctx: &Ctx<'_>) -> String {
    self
      .subject_value(ctx)
      .map_or_else(|_| "unknown".to_string(), |value| describe(ctx, value))
  }

  /// Pre-captured call-site stack, if any.
  #[must_use]
  pub fn stack(&self) -> Option<&str> {
    self.stack.as_deref()
  }

  fn new(subject: ExpectSubject, timeout: Duration) -> Self {
    Self {
      subject,
      is_not: false,
      is_soft: false,
      timeout,
      message: None,
      matcher_table: 0,
      matcher_names: Arc::from([]),
      stack: None,
    }
  }

  fn clone_with<F: FnOnce(&mut Self)>(&self, mutate: F) -> Self {
    let mut out = Self {
      subject: self.subject.clone(),
      is_not: self.is_not,
      is_soft: self.is_soft,
      timeout: self.timeout,
      message: self.message.clone(),
      matcher_table: self.matcher_table,
      matcher_names: Arc::clone(&self.matcher_names),
      stack: self.stack.clone(),
    };
    mutate(&mut out);
    out
  }

  /// The same assertion over a different subject — what a settled
  /// `.resolves` / `.rejects` chain runs its matcher against. The new
  /// subject is dispatched afresh, so a promise resolving to a Locator
  /// gets the Locator matchers.
  fn with_subject<'js>(&self, ctx: &Ctx<'js>, value: Value<'js>) -> Self {
    let mut out = build_expect(ctx, value);
    out.is_not = self.is_not;
    out.is_soft = self.is_soft;
    out.timeout = self.timeout;
    out.message.clone_from(&self.message);
    out.matcher_table = self.matcher_table;
    out.matcher_names = Arc::clone(&self.matcher_names);
    out.stack.clone_from(&self.stack);
    out
  }

  /// A live-value assertion carrying this assertion's `.not` / `.soft` /
  /// message state.
  fn live_expect<'a, 'c, 'js>(&self, actual: &'a JsLive<'c, 'js>) -> ExpectLive<'a, JsLive<'c, 'js>> {
    let mut e = expect_live(actual);
    if self.is_not {
      e = e.not();
    }
    if self.is_soft {
      e = e.soft();
    }
    if let Some(m) = &self.message {
      e = e.with_message(m.clone());
    }
    e
  }

  /// The function a function-only matcher (`toThrow`, `toPass`) needs.
  fn function_target<'js>(&self, ctx: &Ctx<'js>, matcher: &'static str) -> rquickjs::Result<Function<'js>> {
    let subject = self.subject_value(ctx)?;
    subject.as_function().cloned().ok_or_else(|| {
      let shown = describe(ctx, subject);
      let message =
        format!("expect(received).{matcher}(expected)\n\nreceived value must be a function\n\nReceived: {shown}");
      crate::convert::throw_named(ctx, "TypeError", message)
    })
  }

  /// Run a matcher of the subject alone.
  fn judge_alone(
    &self,
    ctx: &Ctx<'_>,
    matcher: impl FnOnce(&ExpectLive<'_, JsLive<'_, '_>>) -> Outcome,
  ) -> rquickjs::Result<()> {
    let actual = JsLive::new(ctx, self.subject_value(ctx)?);
    let outcome = matcher(&self.live_expect(&actual));
    outcome.or_else(|error| self.live_fail(ctx, error, None))
  }

  /// Run a matcher of the subject and what it is compared with.
  fn judge<'js>(
    &self,
    ctx: &Ctx<'js>,
    expected: Value<'js>,
    matcher: impl for<'c> FnOnce(
      &ExpectLive<'_, JsLive<'c, 'js>>,
      &JsLive<'c, 'js>,
      ferrijs_expect::Evaluator<'_, JsLive<'c, 'js>>,
    ) -> Outcome,
  ) -> rquickjs::Result<()> {
    let actual = JsLive::new(ctx, self.subject_value(ctx)?);
    let expected = JsLive::new(ctx, expected);
    let evaluator = self.evaluator(ctx);
    let evaluator = evaluator
      .as_ref()
      .map(|own| own as &dyn ferrijs_expect::CustomAsymmetric<_>);
    let outcome = matcher(&self.live_expect(&actual), &expected, evaluator);
    outcome.or_else(|error| self.live_fail(ctx, error, Some((&actual, &expected))))
  }

  /// The decision half of `toThrow`, shared with the `.rejects` path —
  /// there the rejection reason IS the thrown error, so nothing is
  /// called (Playwright's `createThrowMatcher(name, fromPromise)`).
  fn check_thrown<'js>(
    &self,
    ctx: &Ctx<'js>,
    thrown: Option<Value<'js>>,
    expected: Option<Value<'js>>,
  ) -> rquickjs::Result<()> {
    let actual = JsLive::new(ctx, self.subject_value(ctx)?);
    let live = |value: Option<Value<'js>>| value.map(|value| JsLive::new(ctx, value));
    let (thrown, expected) = (live(thrown), live(expected.filter(|expected| !expected.is_undefined())));
    let evaluator = self.evaluator(ctx);
    let evaluator = evaluator
      .as_ref()
      .map(|own| own as &dyn ferrijs_expect::CustomAsymmetric<_>);
    let outcome = self
      .live_expect(&actual)
      .to_throw(thrown.as_ref(), expected.as_ref(), evaluator);
    outcome.or_else(|error| self.live_fail(ctx, error, None))
  }

  /// Return the pre-captured call-site stack (for async paths) or capture it
  /// lazily right now on failure (zero cost on passing sync assertions).
  #[must_use]
  pub fn stack_for_failure(&self, ctx: &Ctx<'_>) -> Option<Cow<'_, str>> {
    self
      .stack
      .as_deref()
      .map(Cow::Borrowed)
      .or_else(|| capture_stack(ctx).map(Cow::Owned))
  }

  /// [`report`] under this assertion's call-site stack.
  ///
  /// # Errors
  ///
  /// Throws an `Error` unless the assertion is soft and a host is active.
  pub fn fail(&self, ctx: &Ctx<'_>, err: AssertionFailure) -> rquickjs::Result<()> {
    let stack = self.stack_for_failure(ctx);
    report(ctx, err, stack.as_deref())
  }

  /// [`report`] using an explicit pre-captured async call stack (falling back
  /// to the assertion's own stack).
  ///
  /// # Errors
  ///
  /// Throws an `Error` unless the assertion is soft and a host is active.
  pub fn fail_with_stack(
    &self,
    ctx: &Ctx<'_>,
    err: AssertionFailure,
    call_stack: Option<&str>,
  ) -> rquickjs::Result<()> {
    let stack = self.stack.as_deref().or(call_stack);
    report(ctx, err, stack)
  }

  /// Map a live-matcher outcome onto the JS error it throws: an assertion
  /// failure becomes a thrown `Error`, a misuse becomes a real
  /// `TypeError` (Playwright throws those and `.not` does not flip them),
  /// and a JS exception raised while reading the value propagates as-is.
  fn live_fail<'js>(
    &self,
    ctx: &Ctx<'js>,
    error: LiveError<rquickjs::Error>,
    compared: Option<(&JsLive<'_, 'js>, &JsLive<'_, 'js>)>,
  ) -> rquickjs::Result<()> {
    let failure = match error {
      LiveError::Failed(failure) => failure,
      LiveError::BadInput(wrong) => return Err(crate::convert::throw_named(ctx, "TypeError", wrong.to_string())),
      LiveError::Host(error) => return Err(error),
    };
    // Those that Playwright's `matcherResult` has the values of.
    let compared = compared.filter(|_| {
      let name = failure.details.as_ref().map(|details| details.name.as_str());
      matches!(name, Some("toBe" | "toEqual" | "toStrictEqual"))
    });
    let stack = self.stack_for_failure(ctx);
    let result = match compared {
      Some((actual, expected)) if !failure.soft => {
        let result = Object::new(ctx.clone())?;
        result.set("actual", actual.value())?;
        result.set("expected", expected.value())?;
        Some(result)
      },
      _ => None,
    };
    report_with(ctx, failure, stack.as_deref(), result)
  }
}

/// How a live matcher ends.
type Outcome = Result<(), LiveError<rquickjs::Error>>;

/// A snapshot-matcher failure (message produced runner-side, already
/// fully formatted), resolved by the same soft rule as every other
/// assertion.
/// The snapshot's name from Playwright's `nameOrOptions, optOptions` pair:
/// a name (`string` or path segments), or a bag carrying `name`. The
/// image-comparison options the bag may carry do not apply to a text or
/// byte snapshot.
fn snapshot_name<'js>(
  name_or_options: Option<Value<'js>>,
  options: Option<Value<'js>>,
) -> rquickjs::Result<ferrijs_test_runner::snapshot_path::SnapshotName> {
  use ferrijs_test_runner::snapshot_path::SnapshotName;
  let as_name = |value: &Value<'js>| -> rquickjs::Result<Option<SnapshotName>> {
    if let Some(s) = value.as_string() {
      return Ok(Some(SnapshotName::One(s.to_string()?)));
    }
    if let Some(array) = value.as_array() {
      let parts = array.iter::<String>().collect::<rquickjs::Result<Vec<_>>>()?;
      return Ok(Some(SnapshotName::Segments(parts)));
    }
    Ok(None)
  };
  let bag = |value: Option<Value<'js>>| -> rquickjs::Result<Option<SnapshotName>> {
    match value.as_ref().and_then(Value::as_object) {
      Some(object) => match object.get::<_, Value<'js>>("name")? {
        n if n.is_undefined() => Ok(None),
        n => as_name(&n),
      },
      None => Ok(None),
    }
  };
  let name = match name_or_options {
    Some(value) if value.as_string().is_some() || value.as_array().is_some() => as_name(&value)?,
    Some(value) if value.as_object().is_some() => bag(Some(value))?,
    _ => bag(options)?,
  };
  Ok(name.unwrap_or(SnapshotName::Anonymous))
}

fn snapshot_failure(ctx: &Ctx<'_>, is_soft: bool, message: String, stack: Option<&str>) -> rquickjs::Result<()> {
  report(ctx, AssertionFailure::new(message, None).with_soft(is_soft), stack)
}

/// A failed assertion, resolved the way its softness says: a soft
/// failure is recorded against the running test and the caller carries
/// on; anything else is thrown.
///
/// Outside a test there is nothing to record into, so a soft failure
/// throws — the same rule `ferrijs_expect::soft` applies on the Rust
/// side, where an absent sink means the failure surfaces.
///
/// # Errors
///
/// Throws an `Error` unless `err.soft` and a running test host absorbs it.
pub fn report(ctx: &Ctx<'_>, err: AssertionFailure, stack: Option<&str>) -> rquickjs::Result<()> {
  report_with(ctx, err, stack, None)
}

/// [`report`], where `result` is what there is of the error's `matcherResult` already.
fn report_with<'js>(
  ctx: &Ctx<'js>,
  err: AssertionFailure,
  stack: Option<&str>,
  result: Option<Object<'js>>,
) -> rquickjs::Result<()> {
  if err.soft
    && let Some(host) = optional_expect_host(ctx)
  {
    host.record_soft_error(ferrijs_test_runner::TestFailure {
      name: Some("Error".to_owned()),
      stack: stack.map(|stack| ferrijs::source_map::remap_stack(ctx, of_caller(stack))),
      error_context: err.error_context.clone(),
      ..ferrijs_test_runner::TestFailure::msg(assertion_text(&err))
    });
    return Ok(());
  }
  Err(assertion_error(ctx, err, stack, result))
}

/// `stack` from the line that calls `expect` on, without what that does inside.
fn of_caller(stack: &str) -> &str {
  let is_native = |line: &&str| line.trim_end().ends_with("(native)");
  let inside: usize = stack.split_inclusive('\n').take_while(is_native).map(str::len).sum();
  if inside < stack.len() { &stack[inside..] } else { stack }
}

/// The same one-string rendering the thrown error carries.
fn assertion_text(err: &AssertionFailure) -> String {
  match err.diff.as_deref() {
    Some(body) if !body.is_empty() => format!("{}\n\n{body}", err.message),
    _ => err.message.clone(),
  }
}

/// Convert an [`AssertionFailure`] into a thrown JS `Error`.
#[must_use]
pub fn assertion_to_rq(ctx: &Ctx<'_>, err: AssertionFailure, stack: Option<&str>) -> rquickjs::Error {
  assertion_error(ctx, err, stack, None)
}

/// A value a matcher in Rust compared, as a script sees it.
fn matcher_value<'js>(ctx: &Ctx<'js>, value: MatcherValue) -> rquickjs::Result<Value<'js>> {
  match value {
    MatcherValue::Json(value) => json_to_js(ctx, &value),
    MatcherValue::RegExp { source, flags } => {
      let class: rquickjs::function::Constructor<'js> = ferrijs::std::utils::primordials::original(ctx, "RegExp")?;
      class.construct((source, flags))
    },
  }
}

/// Upstream's `ExpectError.matcherResult`. What a matcher does not say is not there, so
/// that a test may compare it whole.
fn matcher_result<'js>(
  ctx: &Ctx<'js>,
  known: Option<Object<'js>>,
  details: Option<Box<MatcherDetails>>,
  message: &str,
  aria_snapshot: Option<String>,
) -> rquickjs::Result<Object<'js>> {
  let result = match known {
    Some(known) => known,
    None => Object::new(ctx.clone())?,
  };
  let details = details.map(|details| *details);
  if let Some(details) = details {
    for (name, value) in [("actual", details.actual), ("expected", details.expected)] {
      if let Some(value) = value {
        result.set(name, matcher_value(ctx, value)?)?;
      }
    }
    result.set("name", details.name)?;
    result.set("pass", details.pass)?;
    if let Some(log) = details.log {
      result.set("log", log)?;
    }
    if let Some(timeout) = details.timeout {
      result.set("timeout", crate::convert::u64_to_f64(timeout))?;
    }
  }
  result.set("message", message)?;
  // The runner reads the snapshot back off whatever error fails the test, so it
  // survives a `toPass` retry or a `test.step` rethrow.
  if let Some(aria_snapshot) = aria_snapshot {
    result.set("ariaSnapshot", aria_snapshot)?;
  }
  Ok(result)
}

fn assertion_error<'js>(
  ctx: &Ctx<'js>,
  err: AssertionFailure,
  stack: Option<&str>,
  result: Option<Object<'js>>,
) -> rquickjs::Error {
  // Concatenate title + body for the JS-thrown message so the JS stack
  // shows the full failure on one Error.
  let full = assertion_text(&err);
  let built: rquickjs::Result<Value<'js>> = (|| {
    let ctor: rquickjs::function::Constructor<'js> = ferrijs::std::utils::primordials::original(ctx, "Error")?;
    let error: Object<'js> = ctor.construct((full.as_str(),))?;
    let own_stack: Option<String> = error.get("stack")?;
    let own_stack = own_stack.unwrap_or_default();
    let within = frames(&own_stack, &full);
    let said = &own_stack[..own_stack.len() - within.len()];
    let whole = if within.trim().is_empty() {
      stack.unwrap_or_default()
    } else {
      within
    };
    let of_caller = of_caller(whole);
    if of_caller.len() != within.len() {
      let stack = format!("{}\n{of_caller}", said.trim_end());
      let stack = rquickjs::object::Property::from(stack).writable().configurable();
      error.prop("stack", stack)?;
    }
    if result.is_some() || err.details.is_some() || err.error_context.is_some() {
      let result = matcher_result(ctx, result, err.details, &full, err.error_context)?;
      error.set("matcherResult", result)?;
    }
    Ok(error.into_value())
  })();
  match built {
    Ok(error) => ctx.throw(error),
    Err(_) => crate::convert::throw_named(ctx, "Error", full),
  }
}

/// The options bag of a matcher call, if one was passed.
#[must_use]
pub fn opts_obj<'js>(options: &Opt<Value<'js>>) -> Option<Object<'js>> {
  options.0.as_ref().and_then(Value::as_object).cloned()
}

/// Extract a non-negative integer field from an options object.
#[must_use]
pub fn u64_field(obj: Option<&Object<'_>>, key: &str) -> Option<u64> {
  let v = obj?.get::<_, rquickjs::Value<'_>>(key).ok()?;
  v.as_int()
    .and_then(|i| u64::try_from(i).ok())
    .or_else(|| v.as_number().filter(|n| *n >= 0.0).map(crate::convert::f64_to_u64))
}

/// Parse a `number[]` option field (e.g. `intervals`), dropping
/// non-numeric entries; `None` when absent or empty.
#[must_use]
pub fn u64_array_field(obj: Option<&Object<'_>>, key: &str) -> Option<Vec<u64>> {
  let arr = obj?.get::<_, rquickjs::Value<'_>>(key).ok()?.into_array()?;
  let out: Vec<u64> = arr
    .iter::<rquickjs::Value<'_>>()
    .filter_map(std::result::Result::ok)
    .filter_map(|v| {
      v.as_int()
        .and_then(|i| u64::try_from(i).ok())
        .or_else(|| v.as_number().filter(|n| *n >= 0.0).map(crate::convert::f64_to_u64))
    })
    .collect();
  (!out.is_empty()).then_some(out)
}

/// Parse a JS `string | RegExp` value into [`StringOrRegex`].
///
/// # Errors
///
/// Throws a JS `TypeError` when `value` is neither a string nor a `RegExp`.
pub fn parse_string_or_regex<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> rquickjs::Result<StringOrRegex> {
  if let Some(s) = value.as_string() {
    return Ok(StringOrRegex::String(s.to_string()?));
  }
  // RegExp instance: read `.source` and `.flags`.
  if let Some(obj) = value.as_object() {
    let source: rquickjs::Result<rquickjs::Value<'js>> = obj.get("source");
    let flags: rquickjs::Result<rquickjs::Value<'js>> = obj.get("flags");
    if let (Ok(s), Ok(f)) = (source, flags)
      && let (Some(s), Some(f)) = (s.as_string(), f.as_string())
    {
      return Ok(StringOrRegex::regex(s.to_string()?, f.to_string()?));
    }
  }
  Err(type_error(ctx, "expected a string or RegExp"))
}

// ── factory + asymmetric helpers ─────────────────────────────────────

/// Synchronous stack capture parameter for async matchers (`toPass`,
/// web-first matchers) so the call-site stack is recorded on entry without
/// paying for stack capture on every synchronous `expect(x)` call.
pub struct CallStack(Option<String>);

impl CallStack {
  /// The captured JS stack trace, if available.
  #[must_use]
  pub fn as_deref(&self) -> Option<&str> {
    self.0.as_deref()
  }
}

impl<'js> rquickjs::function::FromParam<'js> for CallStack {
  fn param_requirement() -> rquickjs::function::ParamRequirement {
    rquickjs::function::ParamRequirement::none()
  }

  fn from_param<'a>(params: &mut rquickjs::function::ParamsAccessor<'a, 'js>) -> rquickjs::Result<Self> {
    Ok(Self(capture_stack(params.ctx())))
  }
}

/// Construct an [`ExpectJs`] from any JS value.
///
/// The value is kept as-is. No snapshot and no stack capture happen here:
/// `expect(x)` itself never fails and passing sync assertions never walk the
/// JS stack.
fn build_expect<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> ExpectJs {
  let is_object = value.is_object();
  ExpectJs::new(
    ExpectSubject {
      live: Persistent::save(ctx, value),
      is_object,
    },
    default_timeout(ctx),
  )
}

/// Capture the current JS stack trace using the realm's cached `Error` constructor.
#[must_use]
pub fn capture_stack(ctx: &Ctx<'_>) -> Option<String> {
  let ctor: rquickjs::function::Constructor<'_> = match with_expect_cache(ctx, |c| c.error_ctor.clone()) {
    Some(saved) => saved.restore(ctx).ok()?,
    None => ferrijs::std::utils::primordials::original(ctx, "Error").ok()?,
  };
  let error: Object<'_> = ctor.construct(("",)).ok()?;
  let stack = error.get::<_, Option<String>>("stack").ok().flatten()?;
  Some(frames(&stack, "").to_owned())
}

/// Playwright: `expect(actual, messageOrOptions?: string | { message?: string })`
/// (`types/test.d.ts:8934`) — the same trailing argument `expect.soft`
/// and `expect.poll` take.
fn custom_message<'js>(value: Option<&Value<'js>>) -> rquickjs::Result<Option<String>> {
  let Some(v) = value else { return Ok(None) };
  if let Some(s) = v.as_string() {
    return Ok(Some(s.to_string()?));
  }
  let Some(obj) = v.as_object() else { return Ok(None) };
  let message: Value<'js> = obj.get("message")?;
  Ok(message.as_string().and_then(|s| s.to_string().ok()))
}

fn make_asymmetric<'js>(ctx: &Ctx<'js>, tag: &str, payload: Object<'js>) -> rquickjs::Result<Object<'js>> {
  payload.set(ferrijs_expect::ASYM_TAG_KEY, tag)?;
  let _ = ctx;
  Ok(payload)
}

/// Install `Expect`, `ExpectPoll`, `globalThis.expect`, and
/// `globalThis.mergeExpects` without touching `ferrijs-test-runner`'s own namespace.
///
/// External hosts (like a browser test runner) call this, mirror the globals
/// into their own module namespace, and register additional matchers via
/// [`install_prototype_matchers`].
///
/// # Errors
///
/// When defining the classes, building `expect`, or setting the globals fails.
pub fn install_expect_core<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
  ensure_expect_cache(ctx)?;
  // Define the class prototype once so `expect(x)` can return
  // `ExpectJs` instances JS can call methods on.
  Class::<ExpectJs>::define(&ctx.globals())?;
  Class::<ExpectPollJs>::define(&ctx.globals())?;
  install_expect_prototype_getters(ctx)?;
  install_matcher_steps(ctx)?;

  let root = create_expect(ctx, &ferrijs_expect::ExpectMeta::default(), 0)?;
  ctx.globals().set("expect", root)?;

  // Playwright exports `mergeExpects` from `@playwright/test`; the
  // module surface reads it off the globals like `expect` itself.
  let merge = Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, expects: rquickjs::function::Rest<Value<'js>>| -> rquickjs::Result<Function<'js>> {
      merge_expects(&ctx, expects.0)
    },
  )?;
  merge.set_name("mergeExpects")?;
  ctx.globals().set("mergeExpects", merge)?;
  Ok(())
}

/// Register host-specific matchers (such as web-first browser matchers) onto
/// `Expect.prototype`, automatically wrapping every newly added or replaced
/// `to*` matcher in the expect-step wrapper and refreshing the realm's
/// `.resolves`/`.rejects` matcher list.
///
/// # Errors
///
/// When `Expect.prototype` is missing, `install` fails, or wrapping fails.
pub fn install_prototype_matchers<'js>(
  ctx: &Ctx<'js>,
  install: impl FnOnce(&Object<'js>) -> rquickjs::Result<()>,
) -> rquickjs::Result<()> {
  let proto = Class::<ExpectJs>::prototype(ctx)?
    .ok_or_else(|| type_error(ctx, "expect: the Expect class has no prototype in this context"))?;
  install(&proto)?;
  steps::wrap_unstepped_prototype_matchers(ctx, &proto)?;
  let _ = with_expect_cache(ctx, |c| {
    c.builtin_matcher_names = None;
  });
  Ok(())
}

/// Install the `expect` global and mirror it onto `ferrijs-test-runner`'s namespace.
/// Exposes:
/// - `expect(value | fn) -> Expect`
/// - `expect.poll(fn, opts?) -> ExpectPoll`
/// - `expect.soft(target) -> Expect` (with `.is_soft` set)
/// - Asymmetric matchers: `any`, `anything`, `arrayContaining`,
///   `objectContaining`, `stringContaining`, `stringMatching`,
///   `closeTo`, plus the `expect.not.*` shorthand.
///
/// # Errors
///
/// When defining the classes, building `expect` or setting the globals
/// fails.
pub fn install_expect<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
  install_expect_core(ctx)?;
  crate::test_api::namespace(ctx)?.set("expect", ctx.globals().get::<_, Value<'js>>("expect")?)?;
  crate::test_api::namespace(ctx)?.set("mergeExpects", ctx.globals().get::<_, Value<'js>>("mergeExpects")?)?;
  Ok(())
}

/// Build one `expect` — Playwright's `createExpect(info)`.
///
/// `meta` is the assertion state this expect applies (message, soft,
/// timeout, and the NAMES of its custom matchers); `table` indexes the
/// JS object holding those matchers' functions. Both are plain data, so
/// the closures below capture no JS value.
/// Install `.not`, `.resolves`, and `.rejects` accessors ONCE on
/// `Expect.prototype` instead of redefining three properties on every
/// `expect(x)` instance.
fn install_expect_prototype_getters<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
  let Some(proto) = Class::<ExpectJs>::prototype(ctx)? else {
    return Ok(());
  };
  let proto_val = proto.into_value();
  let not_getter = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, this: rquickjs::function::This<Value<'js>>| -> rquickjs::Result<Value<'js>> {
      let class = Class::<ExpectJs>::from_value(&this.0)?;
      let inverted = class.borrow().not_inner();
      let has_custom = !inverted.matcher_names.is_empty();
      let new_val = Class::instance(ctx.clone(), inverted)?.into_value();
      if has_custom {
        install_user_matchers(&ctx, &new_val)?;
      }
      Ok(new_val)
    },
  )?;
  define_accessor(ctx, &proto_val, "not", not_getter)?;

  for mode in [PromiseMode::Resolves, PromiseMode::Rejects] {
    let getter = Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, this: rquickjs::function::This<Value<'js>>| -> rquickjs::Result<Value<'js>> {
        if let Ok(class) = Class::<ExpectJs>::from_value(&this.0)
          && class.borrow().is_not
        {
          return Ok(Value::new_undefined(ctx));
        }
        Ok(build_settled(&ctx, &this.0, mode, true)?.into_value())
      },
    )?;
    define_accessor(ctx, &proto_val, mode.as_str(), getter)?;
  }
  Ok(())
}

/// `Object.defineProperty(target, key, { value, configurable: true })` —
/// an own property JS can read but not enumerate.
fn define_hidden<'js>(ctx: &Ctx<'js>, target: &Object<'js>, key: &str, value: Value<'js>) -> rquickjs::Result<()> {
  let object_global: Object<'js> = ferrijs::std::utils::primordials::original(ctx, "Object")?;
  let define_property: Function<'js> = object_global.get("defineProperty")?;
  let descriptor = Object::new(ctx.clone())?;
  descriptor.set("value", value)?;
  descriptor.set("configurable", true)?;
  let _: Value<'js> = define_property.call((target.clone(), key, descriptor))?;
  Ok(())
}

/// `Object.defineProperty(target, key, { get, configurable: true })`.
fn define_accessor<'js>(ctx: &Ctx<'js>, target: &Value<'js>, key: &str, getter: Function<'js>) -> rquickjs::Result<()> {
  let object_global: Object<'js> = ferrijs::std::utils::primordials::original(ctx, "Object")?;
  let define_property: Function<'js> = object_global.get("defineProperty")?;
  let descriptor = Object::new(ctx.clone())?;
  descriptor.set("get", getter)?;
  descriptor.set("configurable", true)?;
  let _: Value<'js> = define_property.call((target.clone(), key, descriptor))?;
  Ok(())
}
