//! `QuickJS` bindings for the `expect` API: Jest-style value matchers,
//! asymmetric matchers, `toThrow`, `toPass`, `toMatchSnapshot` and
//! polling.
//!
//! All matcher logic delegates to [`ferrijs_expect`], so Rust tests and
//! the script layer share one source of truth; the bindings only marshal.

use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use ferrijs_expect::{
  AssertionFailure, ExpectLive, ExpectValue, JsType, LiveError, LiveValue, POLL_INTERVALS, PromiseMismatch,
  PromiseMode, StringOrRegex, ThrowMatcher, ThrownError, deep_equal, expect_fn, expect_live, expect_value,
};
use rquickjs::{
  Array, Atom, Class, Ctx, Function, IntoJs, JsLifetime, Object, Persistent, Value, class::Trace, function::Opt,
};
use serde_json::Value as JsonValue;

use crate::convert::type_error;
use crate::convert::{json_to_js, serde_from_js};
mod asymmetric;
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
use matchers::{extract_error, parse_throw_matcher};
pub use poll::ExpectPollJs;
use poll::make_poll_fn;
use promise::build_settled;
use steps::install_matcher_steps;

// ── ExpectHost extension seam ────────────────────────────────────────

/// Host services `expect_api` delegates to while a test is running:
/// recording soft assertion failures, opening/closing expect steps, and
/// comparing value snapshots (`toMatchSnapshot`).
///
/// Hosts running on `ferrijs-test` automatically use the installed
/// [`ferrijs_test::host::TestHostBridge`]. External hosts (such as a
/// browser runner with its own runner/bridge) can register a custom
/// [`ExpectHost`] via [`set_expect_host`] and attach additional matchers
/// via [`install_prototype_matchers`].
pub use ferrijs_expect::config::{ExpectConfig, ToPassConfig};
pub use ferrijs_test::snapshot::SnapshotValue;
pub use ferrijs_test::snapshot_path::SnapshotName;
pub use ferrijs_test::step::{StepOutcome, StepSpec};

pub trait ExpectHost: Send + Sync {
  fn record_soft_error(&self, message: String, diff: Option<String>, error_context: Option<String>);
  fn errors(&self) -> Vec<String>;
  fn open_step_now(&self, spec: StepSpec, nests: bool) -> Option<String>;
  fn close_step_now(&self, step_id: &str, outcome: StepOutcome);
  /// Compare a `string` or byte snapshot against its baseline.
  ///
  /// # Errors
  ///
  /// Returns a formatted failure message on mismatch or missing baseline.
  fn match_value_snapshot(&self, received: SnapshotValue, name: SnapshotName, is_not: bool) -> Result<(), String>;
}

/// Zero-allocation handle to whichever host is active on this VM (either an
/// external [`ExpectHost`] or `ferrijs-test`'s own [`TestHostBridge`]).
pub(super) enum ActiveExpectHost {
  Custom(Arc<dyn ExpectHost>),
  Bridge(Arc<dyn ferrijs_test::host::TestHostBridge>),
}

impl ActiveExpectHost {
  pub(super) fn record_soft_error(&self, message: String, diff: Option<String>, error_context: Option<String>) {
    match self {
      Self::Custom(h) => h.record_soft_error(message, diff, error_context),
      Self::Bridge(b) => b.record_soft_error(message, diff, error_context),
    }
  }

  pub(super) fn errors(&self) -> Vec<String> {
    match self {
      Self::Custom(h) => h.errors(),
      Self::Bridge(b) => b.errors(),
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
/// `toMatchSnapshot` delegate to `host` instead of `ferrijs-test`'s own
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
  object_is: Persistent<Function<'static>>,
  object_has_own: Persistent<Function<'static>>,
  object_to_string: Persistent<Function<'static>>,
  error_ctor: Persistent<rquickjs::function::Constructor<'static>>,
  symbol_iterator: Persistent<Value<'static>>,
  symbol_has_instance: Persistent<Value<'static>>,
  table_names: Vec<Arc<[String]>>,
  builtin_matcher_names: Option<Arc<[String]>>,
}

#[derive(JsLifetime)]
struct ExpectCacheUd(RefCell<ExpectCache>);

fn ensure_expect_cache<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
  if ctx.userdata::<ExpectCacheUd>().is_some() {
    return Ok(());
  }
  let globals = ctx.globals();
  let object: Object<'js> = globals.get("Object")?;
  let object_is: Function<'js> = object.get("is")?;
  let object_has_own: Function<'js> = object.get("hasOwn")?;
  let proto: Object<'js> = object.get("prototype")?;
  let object_to_string: Function<'js> = proto.get("toString")?;
  let error_ctor: rquickjs::function::Constructor<'js> = globals.get("Error")?;
  let symbol: Object<'js> = globals.get("Symbol")?;
  let symbol_iterator: Value<'js> = symbol.get("iterator")?;
  let symbol_has_instance: Value<'js> = symbol.get("hasInstance")?;
  let cache = ExpectCache {
    object_is: Persistent::save(ctx, object_is),
    object_has_own: Persistent::save(ctx, object_has_own),
    object_to_string: Persistent::save(ctx, object_to_string),
    error_ctor: Persistent::save(ctx, error_ctor),
    symbol_iterator: Persistent::save(ctx, symbol_iterator),
    symbol_has_instance: Persistent::save(ctx, symbol_has_instance),
    table_names: vec![Arc::from([])],
    builtin_matcher_names: None,
  };
  let _ = ctx.store_userdata(ExpectCacheUd(RefCell::new(cache)));
  Ok(())
}

fn with_expect_cache<R>(ctx: &Ctx<'_>, f: impl FnOnce(&mut ExpectCache) -> R) -> Option<R> {
  let ud = ctx.userdata::<ExpectCacheUd>()?;
  let mut cache = ud.0.borrow_mut();
  Some(f(&mut cache))
}

fn cached_object_is<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  if let Some(saved) = with_expect_cache(ctx, |c| c.object_is.clone()) {
    return saved.restore(ctx);
  }
  let object: Object<'js> = ctx.globals().get("Object")?;
  object.get("is")
}

fn cached_object_has_own<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  if let Some(saved) = with_expect_cache(ctx, |c| c.object_has_own.clone()) {
    return saved.restore(ctx);
  }
  let object: Object<'js> = ctx.globals().get("Object")?;
  object.get("hasOwn")
}

fn cached_object_to_string<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  if let Some(saved) = with_expect_cache(ctx, |c| c.object_to_string.clone()) {
    return saved.restore(ctx);
  }
  let object: Object<'js> = ctx.globals().get("Object")?;
  let proto: Object<'js> = object.get("prototype")?;
  proto.get("toString")
}

fn cached_symbol_atom<'js>(ctx: &Ctx<'js>, name: &str) -> rquickjs::Result<Atom<'js>> {
  let cached = match name {
    "iterator" => with_expect_cache(ctx, |c| c.symbol_iterator.clone()),
    "hasInstance" => with_expect_cache(ctx, |c| c.symbol_has_instance.clone()),
    _ => None,
  };
  let key = if let Some(saved) = cached {
    saved.restore(ctx)?
  } else {
    let symbol: Object<'js> = ctx.globals().get("Symbol")?;
    symbol.get(name)?
  };
  Atom::from_value(ctx.clone(), &key)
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
pub(crate) struct ExpectDefaultsUd(pub std::cell::RefCell<Arc<ferrijs_test::config::ExpectConfig>>);

/// Publish the running test's resolved `expect` block to this VM.
pub fn set_expect_defaults(ctx: &Ctx<'_>, expect: Arc<ferrijs_test::config::ExpectConfig>) {
  if let Some(ud) = ctx.userdata::<ExpectDefaultsUd>() {
    *ud.0.borrow_mut() = expect;
    return;
  }
  let _ = ctx.store_userdata(ExpectDefaultsUd(std::cell::RefCell::new(expect)));
}

/// The running test's `expect` block, or the defaults when there is no
/// test (a `run_script` session).
fn expect_defaults(ctx: &Ctx<'_>) -> Arc<ferrijs_test::config::ExpectConfig> {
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
    self.live(ctx).map_or_else(|_| "unknown".to_string(), |v| v.describe())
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

  /// The subject as the live JS value it still is.
  fn live<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<JsLive<'js>> {
    Ok(JsLive(self.subject.live.clone().restore(ctx)?))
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

  /// The subject's structural snapshot, taken now rather than at
  /// `expect(...)` time — a subject that cannot be serialized only
  /// fails the matchers that actually need a snapshot.
  fn snapshot(&self, ctx: &Ctx<'_>) -> Result<JsonValue, rquickjs::Error> {
    serde_from_js(ctx, self.subject.live.clone().restore(ctx)?)
  }

  /// A live-value assertion carrying this assertion's `.not` / `.soft` /
  /// message state.
  fn live_expect<'a, 'js>(&self, actual: &'a JsLive<'js>) -> ExpectLive<'a, JsLive<'js>> {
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
    let live = self.live(ctx)?;
    live.0.as_function().cloned().ok_or_else(|| {
      crate::convert::throw_named(
        ctx,
        "TypeError",
        format!(
          "expect(received).{matcher}(expected)\n\nreceived value must be a function\n\nReceived: {}",
          live.describe()
        ),
      )
    })
  }

  /// The decision half of `toThrow`, shared with the `.rejects` path —
  /// there the rejection reason IS the thrown error, so nothing is
  /// called (Playwright's `createThrowMatcher(name, fromPromise)`).
  fn check_thrown<'js>(
    &self,
    ctx: &Ctx<'js>,
    caught: Option<ThrownError>,
    matcher: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    let matcher = match matcher.0 {
      Some(v) if !v.is_undefined() => Some(parse_throw_matcher(ctx, v)?),
      _ => None,
    };
    let mut ef = expect_fn(caught);
    if self.is_not {
      ef = ef.not();
    }
    if let Some(m) = &self.message {
      ef = ef.with_message(m.clone());
    }
    ef.to_throw(matcher.as_ref()).map_err(|e| {
      let stack = self.stack_for_failure(ctx);
      assertion_to_rq(ctx, e, stack.as_deref())
    })
  }

  fn build_value_expect(&self, ctx: &Ctx<'_>) -> Result<ExpectValue, rquickjs::Error> {
    let mut ev = expect_value(self.snapshot(ctx)?);
    if self.is_not {
      ev = ev.not();
    }
    if self.is_soft {
      ev = ev.soft();
    }
    if let Some(m) = &self.message {
      ev = ev.with_message(m.clone());
    }
    Ok(ev)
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
  /// Throws an `AssertionError` unless the assertion is soft and a host is active.
  pub fn fail(&self, ctx: &Ctx<'_>, err: AssertionFailure) -> rquickjs::Result<()> {
    let stack = self.stack_for_failure(ctx);
    report(ctx, err, stack.as_deref())
  }

  /// [`report`] using an explicit pre-captured async call stack (falling back
  /// to the assertion's own stack).
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` unless the assertion is soft and a host is active.
  pub fn fail_with_stack(
    &self,
    ctx: &Ctx<'_>,
    err: AssertionFailure,
    call_stack: Option<&str>,
  ) -> rquickjs::Result<()> {
    let stack = self.stack.as_deref().or(call_stack);
    report(ctx, err, stack)
  }

  /// [`live_report`] under this assertion's call-site stack.
  fn live_fail(&self, ctx: &Ctx<'_>, err: LiveError<rquickjs::Error>) -> rquickjs::Result<()> {
    let stack = self.stack_for_failure(ctx);
    live_report(ctx, err, stack.as_deref())
  }
}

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
) -> rquickjs::Result<ferrijs_test::snapshot_path::SnapshotName> {
  use ferrijs_test::snapshot_path::SnapshotName;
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
/// Throws an `AssertionError` unless `err.soft` and a running test host absorbs it.
pub fn report(ctx: &Ctx<'_>, err: AssertionFailure, stack: Option<&str>) -> rquickjs::Result<()> {
  if err.soft
    && let Some(host) = optional_expect_host(ctx)
  {
    host.record_soft_error(assertion_text(&err), err.diff, err.error_context);
    return Ok(());
  }
  Err(assertion_to_rq(ctx, err, stack))
}

/// The same one-string rendering the thrown error carries.
fn assertion_text(err: &AssertionFailure) -> String {
  match err.diff.as_deref() {
    Some(body) if !body.is_empty() => format!("{}\n\n{body}", err.message),
    _ => err.message.clone(),
  }
}

/// Convert an [`AssertionFailure`] into a thrown JS `AssertionError`.
#[must_use]
pub fn assertion_to_rq(ctx: &Ctx<'_>, err: AssertionFailure, stack: Option<&str>) -> rquickjs::Error {
  // Concatenate title + body for the JS-thrown message so the JS stack
  // shows the full failure on one Error. Thrown as a real `Error` with
  // `name = "AssertionError"` so `e.name` checks match.
  let full = assertion_text(&err);
  let built: rquickjs::Result<Value<'_>> = (|| {
    let ctor: rquickjs::function::Constructor<'_> = ctx.globals().get("Error")?;
    let error: Object<'_> = ctor.construct((full.as_str(),))?;
    error.set("name", "AssertionError")?;
    let own_stack: Option<String> = error.get("stack")?;
    if let Some(stack) = stack
      && own_stack.is_none_or(|s| s.trim().is_empty())
    {
      error.set("stack", stack)?;
    }
    // Upstream's `ExpectError.matcherResult`: the runner reads the
    // snapshot back off whatever error fails the test, so it survives a
    // `toPass` retry or a `test.step` rethrow.
    if let Some(aria_snapshot) = err.error_context {
      let matcher_result = Object::new(ctx.clone())?;
      matcher_result.set("message", full.as_str())?;
      matcher_result.set("ariaSnapshot", aria_snapshot)?;
      error.set("matcherResult", matcher_result)?;
    }
    Ok(error.into_value())
  })();
  match built {
    Ok(error) => ctx.throw(error),
    Err(_) => crate::convert::throw_named(ctx, "AssertionError", full),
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
    None => ctx.globals().get("Error").ok()?,
  };
  let error: Object<'_> = ctor.construct(("",)).ok()?;
  error.get::<_, Option<String>>("stack").ok().flatten()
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

/// Map a live-matcher outcome onto the JS error it throws: an assertion
/// failure becomes an `AssertionError`, a misuse becomes a real
/// `TypeError` (Playwright throws those and `.not` does not flip them),
/// and a JS exception raised while reading the value propagates as-is.
fn live_report(ctx: &Ctx<'_>, err: LiveError<rquickjs::Error>, stack: Option<&str>) -> rquickjs::Result<()> {
  match err {
    LiveError::Failed(f) => report(ctx, f, stack),
    LiveError::BadInput(b) => Err(crate::convert::throw_named(ctx, "TypeError", b.to_string())),
    LiveError::Host(e) => Err(e),
  }
}

fn make_asymmetric<'js>(ctx: &Ctx<'js>, tag: &str, payload: Object<'js>) -> rquickjs::Result<Object<'js>> {
  payload.set(ferrijs_expect::ASYM_TAG_KEY, tag)?;
  let _ = ctx;
  Ok(payload)
}

/// Install `Expect`, `ExpectPoll`, `globalThis.expect`, and
/// `globalThis.mergeExpects` without touching `ferrijs-test`'s own namespace.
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

/// Install the `expect` global and mirror it onto `ferrijs-test`'s namespace.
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
  let object_global: Object<'js> = ctx.globals().get("Object")?;
  let define_property: Function<'js> = object_global.get("defineProperty")?;
  let descriptor = Object::new(ctx.clone())?;
  descriptor.set("value", value)?;
  descriptor.set("configurable", true)?;
  let _: Value<'js> = define_property.call((target.clone(), key, descriptor))?;
  Ok(())
}

/// `Object.defineProperty(target, key, { get, configurable: true })`.
fn define_accessor<'js>(ctx: &Ctx<'js>, target: &Value<'js>, key: &str, getter: Function<'js>) -> rquickjs::Result<()> {
  let object_global: Object<'js> = ctx.globals().get("Object")?;
  let define_property: Function<'js> = object_global.get("defineProperty")?;
  let descriptor = Object::new(ctx.clone())?;
  descriptor.set("get", getter)?;
  descriptor.set("configurable", true)?;
  let _: Value<'js> = define_property.call((target.clone(), key, descriptor))?;
  Ok(())
}
