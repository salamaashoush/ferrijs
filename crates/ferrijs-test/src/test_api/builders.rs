use super::registry::{
  CollectedAnnotation, CollectedSuiteMode, FileAnnotationReg, FileConfigureReg, FileUseReg, FixtureBox, FixtureReg,
  ModifierReg, SuiteReg, TestHookReg, TestReg, TestRegistry, TestRegistryUserData, capture_location, destructured_keys,
  requests, with_test_registry,
};
use super::step::make_step_fn;
use super::{
  Arc, Ctx, FixtureScope, Function, Object, Persistent, RefCell, Rest, ScriptError, TEST_SKIP_SENTINEL, TestHostBridge,
  Value, as_function, serde_from_js, throw_named, throw_script_error,
};
use ferrijs_test_runner::config::{RegExpPattern, Retries, RetryRule};
use rquickjs::JsLifetime;
use rquickjs::function::Opt;

use crate::RealmFactory;

// ── Registration parsing ─────────────────────────────────────────────

struct ParsedDetails {
  annotations: Vec<CollectedAnnotation>,
  timeout_ms: Option<u64>,
  retries: Option<Retries>,
}

/// Parse a Playwright `TestDetails` bag: `{ tag?, annotation?, timeout?,
/// retries? }` where `tag` is `string | string[]` and `annotation` is
/// `{type, description?} | Array<...>`, and the details of the host.
fn parse_details<'js>(ctx: &Ctx<'js>, v: &Value<'js>) -> Result<ParsedDetails, rquickjs::Error> {
  let mut out = ParsedDetails {
    annotations: Vec::new(),
    timeout_ms: None,
    retries: None,
  };
  let Some(o) = v.as_object() else {
    return Ok(out);
  };
  if let Ok(t) = o.get::<_, Value<'_>>("tag")
    && !t.is_undefined()
    && !t.is_null()
  {
    let tags: Vec<String> = if let Some(s) = t.as_string() {
      vec![s.to_string()?]
    } else {
      serde_from_js(ctx, t)
        .map_err(|e| throw_script_error(ctx, &ScriptError::internal(format!("test details `tag`: {e}"))))?
    };
    for tag in tags {
      out.annotations.push(CollectedAnnotation {
        kind: "tag".to_string(),
        value: Some(tag),
        description: None,
      });
    }
  }
  if let Ok(a) = o.get::<_, Value<'_>>("annotation")
    && !a.is_undefined()
    && !a.is_null()
  {
    let list: Vec<serde_json::Value> = if a.is_array() {
      serde_from_js(ctx, a)
        .map_err(|e| throw_script_error(ctx, &ScriptError::internal(format!("test details `annotation`: {e}"))))?
    } else {
      vec![
        serde_from_js(ctx, a)
          .map_err(|e| throw_script_error(ctx, &ScriptError::internal(format!("test details `annotation`: {e}"))))?,
      ]
    };
    for ann in list {
      out.annotations.push(CollectedAnnotation {
        kind: "info".to_string(),
        value: ann.get("type").and_then(|v| v.as_str()).map(str::to_string),
        description: ann.get("description").and_then(|v| v.as_str()).map(str::to_string),
      });
    }
  }
  out.annotations.extend(lock_annotations(ctx, o)?);
  out.annotations.extend(host_annotations(ctx, o)?);
  if let Ok(t) = o.get::<_, f64>("timeout") {
    out.timeout_ms = Some(crate::convert::f64_to_u64(t));
  }
  out.retries = parse_retries(ctx, o)?;
  Ok(out)
}

/// `retries: number | { count, condition? }[]`, whose conditions are regular expressions.
fn parse_retries<'js>(ctx: &Ctx<'js>, bag: &Object<'js>) -> rquickjs::Result<Option<Retries>> {
  let value: Value<'js> = bag.get("retries")?;
  if let Some(count) = value.as_number() {
    return Ok(Some(Retries::Count(crate::convert::f64_to_u32(count))));
  }
  if value.is_undefined() || value.is_null() {
    return Ok(None);
  }
  let refused = |message: String| throw_script_error(ctx, &ScriptError::internal(message));
  let rules = value
    .as_array()
    .ok_or_else(|| refused("retries must be a number or a list of { count, condition } rules".to_owned()))?;
  let rules = rules.iter::<Object<'js>>().map(|rule| {
    let rule = rule?;
    let condition = match rule.get::<_, Option<Object<'js>>>("condition")? {
      Some(condition) => Some(RegExpPattern {
        source: condition.get("source")?,
        flags: condition.get("flags")?,
      }),
      None => None,
    };
    Ok(RetryRule {
      count: crate::convert::f64_to_u32(rule.get("count")?),
      condition,
    })
  });
  let retries = Retries::Rules(rules.collect::<rquickjs::Result<_>>()?);
  retries.check().map_err(refused)?;
  Ok(Some(retries))
}

/// The `lock: string | string[]` of a details or `describe.configure`
/// bag, one annotation per name.
fn lock_annotations<'js>(ctx: &Ctx<'js>, bag: &Object<'js>) -> Result<Vec<CollectedAnnotation>, rquickjs::Error> {
  let Ok(lock) = bag.get::<_, Value<'_>>("lock") else {
    return Ok(Vec::new());
  };
  if lock.is_undefined() || lock.is_null() {
    return Ok(Vec::new());
  }
  let names: Vec<String> = if let Some(name) = lock.as_string() {
    vec![name.to_string()?]
  } else {
    serde_from_js(ctx, lock)
      .map_err(|e| throw_script_error(ctx, &ScriptError::internal(format!("test details `lock`: {e}"))))?
  };
  Ok(
    names
      .into_iter()
      .map(|name| CollectedAnnotation {
        kind: "lock".to_string(),
        value: Some(name),
        description: None,
      })
      .collect(),
  )
}

/// Who reads the details that are the host's own.
#[derive(JsLifetime)]
pub(crate) struct DetailsHost(pub(crate) Arc<dyn RealmFactory>);

/// What the host makes of its own details among those of `bag`.
fn host_annotations<'js>(ctx: &Ctx<'js>, bag: &Object<'js>) -> rquickjs::Result<Vec<CollectedAnnotation>> {
  let Some(host) = ctx.userdata::<DetailsHost>().map(|host| Arc::clone(&host.0)) else {
    return Ok(Vec::new());
  };
  let mut annotations = Vec::new();
  for name in host.details() {
    let given: Value<'js> = bag.get(*name)?;
    if given.is_undefined() || given.is_null() {
      continue;
    }
    let refused = |message: String| throw_script_error(ctx, &ScriptError::internal(format!("`{name}`: {message}")));
    let given = serde_from_js(ctx, given).map_err(|error| refused(error.to_string()))?;
    let read = host.read_detail(name, given).map_err(refused)?;
    annotations.extend(read.into_iter().map(|description| CollectedAnnotation {
      kind: "info".to_owned(),
      value: Some((*name).to_owned()),
      description: Some(description),
    }));
  }
  Ok(annotations)
}

struct Registration<'js> {
  title: String,
  details: ParsedDetails,
  body: Function<'js>,
}

/// Parse `(title, body)` / `(title, details, body)` — the shared shape
/// of `test(...)` and every registration-form modifier.
fn parse_registration<'js>(ctx: &Ctx<'js>, args: &[Value<'js>]) -> Result<Registration<'js>, rquickjs::Error> {
  let title = args
    .first()
    .and_then(Value::as_string)
    .ok_or_else(|| throw_script_error(ctx, &ScriptError::internal("test title must be a string".to_string())))?
    .to_string()?;
  let body = args.iter().skip(1).rev().find_map(as_function).ok_or_else(|| {
    throw_script_error(
      ctx,
      &ScriptError::internal(format!("test `{title}` has no function body")),
    )
  })?;
  let details = match args.get(1) {
    Some(v) if v.as_function().is_none() && v.as_object().is_some() => parse_details(ctx, v)?,
    _ => ParsedDetails {
      annotations: Vec::new(),
      timeout_ms: None,
      retries: None,
    },
  };
  Ok(Registration { title, details, body })
}

/// Refuse `what` in a realm that runs no tests, as Playwright does outside of a test file:
/// it would be declared, and never heard of again.
fn may_declare(ctx: &Ctx<'_>, what: impl FnOnce() -> String) -> rquickjs::Result<()> {
  if !with_test_registry(ctx, |r| r.runs_no_tests).map_err(|e| throw_script_error(ctx, &e))? {
    return Ok(());
  }
  let message = format!(
    "{} was called where no tests are run; it belongs in a test file",
    what()
  );
  Err(throw_script_error(ctx, &ScriptError::internal(message)))
}

fn push_test<'js>(
  ctx: &Ctx<'js>,
  fixture_set: usize,
  extra: &[CollectedAnnotation],
  reg: Registration<'js>,
  each_arg: Option<serde_json::Value>,
  title_override: Option<String>,
) -> rquickjs::Result<()> {
  if with_test_registry(ctx, |r| r.current.is_some()).map_err(|e| throw_script_error(ctx, &e))? {
    return Err(throw_script_error(
      ctx,
      &ScriptError::internal(format!(
        "test(\"{}\") was called while a test is running; tests are declared at the top level of a test file. \
         A plain script is one test already: name its parts with test.step()",
        reg.title
      )),
    ));
  }
  may_declare(ctx, || format!("test(\"{}\")", reg.title))?;
  let (file, line, col) = capture_location(ctx);
  let requested = requests(ctx, &reg.body);
  let saved = Persistent::save(ctx, reg.body);
  let mut annotations = extra.to_vec();
  annotations.extend(reg.details.annotations);
  if annotations.iter().any(|a| a.kind == "only") {
    with_test_registry(ctx, |r| r.has_only = true).map_err(|e| throw_script_error(ctx, &e))?;
  }
  with_test_registry(ctx, |r| {
    r.tests.push(TestReg {
      title: title_override.unwrap_or(reg.title),
      suite: r.describe_stack.last().copied(),
      func: saved,
      annotations,
      timeout_ms: reg.details.timeout_ms,
      retries: reg.details.retries,
      requested,
      fixture_set,
      each_arg,
      file,
      line,
      col,
    });
  })
  .map_err(|e| throw_script_error(ctx, &e))
}

/// One registration-form modifier annotation (`test.skip('t', fn)`).
fn modifier_annotation(kind: &str, reason: Option<String>) -> CollectedAnnotation {
  CollectedAnnotation {
    kind: kind.to_string(),
    value: reason,
    description: None,
  }
}

/// `test.skip`/`test.fixme`/`test.fail`/`test.slow`, in every form
/// Playwright accepts (`common/testType.ts:217-248`). Which one applies
/// is decided the way upstream decides it — by whether a file is still
/// being collected, not by the argument shape alone:
///
/// - `(title, [details,] body)` — registers an annotated test.
/// - collecting, `(callback[, description])` — a SUITE MODIFIER: the
///   callback is kept and evaluated per test with that test's fixtures.
/// - collecting, `([condition[, reason]])` — a static annotation on the
///   enclosing describe, or on the file when there is none. A falsy
///   condition registers nothing at all.
/// - running, `([condition[, reason]])` — the runtime form.
/// - running, `(callback, …)` — refused, with Playwright's message: the
///   fixtures a callback would read are already resolved by then, so
///   accepting it would silently do nothing.
fn modifier_call<'js>(
  kind: &'static str,
  fixture_set: usize,
  ctx: &Ctx<'js>,
  args: &[Value<'js>],
) -> rquickjs::Result<()> {
  let is_registration =
    args.first().is_some_and(|v| v.as_string().is_some()) && args.iter().any(|v| v.as_function().is_some());
  if is_registration {
    let reg = parse_registration(ctx, args)?;
    return push_test(ctx, fixture_set, &[modifier_annotation(kind, None)], reg, None, None);
  }

  let collecting = with_test_registry(ctx, |r| r.current.is_none()).map_err(|e| throw_script_error(ctx, &e))?;
  let callback = args.first().and_then(as_function);

  if !collecting {
    if callback.is_some() {
      return Err(throw_script_error(
        ctx,
        &ScriptError::internal(format!(
          "test.{kind}() with a function can only be called inside describe block"
        )),
      ));
    }
    let bridge = current_bridge(ctx, &format!("test.{kind}()"))?;
    return runtime_modifier(ctx, bridge.as_ref(), kind, args);
  }

  may_declare(ctx, || format!("test.{kind}()"))?;
  let reason = modifier_description(args);

  if let Some(func) = callback {
    let (file, line, col) = capture_location(ctx);
    let requested = requests(ctx, &func);
    let saved = Persistent::save(ctx, func);
    return with_test_registry(ctx, |r| {
      r.modifiers.push(ModifierReg {
        kind: kind.to_string(),
        suite: r.describe_stack.last().copied(),
        func: saved,
        description: reason,
        requested,
        file,
        line,
        col,
      });
    })
    .map_err(|e| throw_script_error(ctx, &e));
  }

  // Static form. Playwright returns early on an explicitly falsy
  // condition (`testType.ts:234-235`), so `test.skip(false)` leaves no
  // annotation rather than an inert one a reporter would render.
  if args.first().is_some_and(|v| !truthy(v)) {
    return Ok(());
  }
  let annotation = modifier_annotation(kind, reason);
  let (file, line, col) = capture_location(ctx);
  with_test_registry(ctx, |r| match r.describe_stack.last().copied() {
    Some(idx) => r.suites[idx].annotations.push(annotation),
    None => r.file_annotations.push(FileAnnotationReg {
      annotation,
      file,
      line,
      col,
    }),
  })
  .map_err(|e| throw_script_error(ctx, &e))
}

/// A modifier's description: the lone string in
/// `test.{skip,fixme,fail,slow}(description)`, otherwise the argument
/// after the condition or callback (`common/testType.ts::_modifier`).
fn modifier_description(args: &[Value<'_>]) -> Option<String> {
  let at = usize::from(!(args.len() == 1 && args[0].as_string().is_some()));
  args
    .get(at)
    .and_then(|v| v.as_string())
    .and_then(|s| s.to_string().ok())
}

/// JS truthiness for a modifier condition. `test.skip(0)` and
/// `test.skip('')` are falsy upstream, so a bare `as_bool` (which
/// answers `None` for anything but a boolean) would turn them into
/// unconditional skips.
pub(super) fn truthy(v: &Value<'_>) -> bool {
  if let Some(b) = v.as_bool() {
    return b;
  }
  if let Some(n) = v.as_number() {
    return n != 0.0 && !n.is_nan();
  }
  if let Some(s) = v.as_string() {
    return s.to_string().map_or(true, |s| !s.is_empty());
  }
  !(v.is_null() || v.is_undefined())
}

/// The running test's bridge, or the Playwright-parity hard error when
/// no test is executing in this VM.
/// The current test's bridge, or `None` outside a test — for callers
/// that have a fallback rather than a requirement.
pub(crate) fn optional_bridge(ctx: &Ctx<'_>) -> Option<Arc<dyn TestHostBridge>> {
  with_test_registry(ctx, |r| r.current.as_ref().map(|c| Arc::clone(&c.bridge)))
    .ok()
    .flatten()
}

/// The test that a realm is in, for a matcher or a binding of a host that keeps something
/// with it.
#[must_use]
pub fn current_test(ctx: &Ctx<'_>) -> Option<Arc<ferrijs_test_runner::model::TestInfo>> {
  optional_bridge(ctx)?.test_info()
}

pub(crate) fn current_bridge(ctx: &Ctx<'_>, what: &str) -> rquickjs::Result<Arc<dyn TestHostBridge>> {
  with_test_registry(ctx, |r| r.current.as_ref().map(|c| Arc::clone(&c.bridge)))
    .map_err(|e| throw_script_error(ctx, &e))?
    .ok_or_else(|| {
      throw_script_error(
        ctx,
        &ScriptError::internal(format!("{what} can only be called while a test is running")),
      )
    })
}

/// Runtime form of `test.skip`/`fixme`/`fail`/`slow`:
/// `()` unconditional, `(condition[, reason])` conditional. `skip` and
/// `fixme` abort the body by throwing the worker-recognized sentinel;
/// `fail` flips the expected outcome; `slow` triples the timeout.
pub(super) fn runtime_modifier(
  ctx: &Ctx<'_>,
  bridge: &dyn TestHostBridge,
  kind: &str,
  args: &[Value<'_>],
) -> rquickjs::Result<()> {
  // No argument at all is unconditional; otherwise JS falsiness decides,
  // so `test.skip(0)` is a no-op rather than an unconditional skip.
  let condition = args.first().is_none_or(truthy);
  let reason = modifier_description(args);
  if !condition {
    return Ok(());
  }
  bridge.annotate(kind.to_string(), reason.clone());
  match kind {
    "skip" | "fixme" => {
      bridge.set_skip(reason.clone());
      super::test_info::expect_status(ctx, "skipped")?;
      Err(throw_named(
        ctx,
        "Error",
        format!("{TEST_SKIP_SENTINEL}{}", reason.unwrap_or_default()),
      ))
    },
    "fail" => {
      bridge.set_expected_failure();
      super::test_info::expect_status(ctx, "failed")
    },
    "slow" => {
      bridge.set_slow();
      super::test_info::show_timeout(ctx, bridge)
    },
    other => Err(throw_script_error(
      ctx,
      &ScriptError::internal(format!("unknown runtime modifier `{other}`")),
    )),
  }
}

/// `$key` title interpolation for `test.each` / `describe.each` rows.
pub(super) fn interpolate_title(template: &str, row: &serde_json::Value) -> String {
  use std::sync::OnceLock;

  use regex::Regex;
  static RE: OnceLock<Option<Regex>> = OnceLock::new();
  let Some(re) = RE
    .get_or_init(|| Regex::new(r"\$([A-Za-z_][A-Za-z0-9_.]*)").ok())
    .as_ref()
  else {
    return template.to_string();
  };
  re.replace_all(template, |caps: &regex::Captures<'_>| {
    let mut cur = row;
    for part in caps[1].split('.') {
      match cur.get(part) {
        Some(v) => cur = v,
        None => return caps[0].to_string(),
      }
    }
    match cur {
      serde_json::Value::String(s) => s.clone(),
      other => other.to_string(),
    }
  })
  .into_owned()
}

// ── test.extend fixture parsing ──────────────────────────────────────

/// A `test.extend` entry as written. `explicit_options` distinguishes
/// the `[value, {…}]` tuple form from the bare-value form: Playwright
/// INHERITS scope/auto/option from the registration being overridden
/// when no options bag is given, and rejects a bag that contradicts it
/// (`common/fixtures.ts::_appendFixtureList`).
pub(super) struct ParsedFixture {
  pub(super) reg: FixtureReg,
  pub(super) explicit_options: bool,
  pub(super) option_specified: bool,
}

fn parse_fixture_entry<'js>(ctx: &Ctx<'js>, name: &str, v: Value<'js>) -> Result<ParsedFixture, rquickjs::Error> {
  let mut scope = FixtureScope::Test;
  let mut auto = false;
  let mut option = false;
  let mut timeout_ms: Option<u64> = None;
  let mut title: Option<String> = None;
  let mut boxed: Option<FixtureBox> = None;
  let mut option_specified = false;
  let (factory_val, opts): (Value<'js>, Option<Object<'js>>) = if let Some(arr) = v.as_array() {
    let val: Value<'js> = arr.get(0)?;
    let o: Option<Object<'js>> = arr.get::<Value<'js>>(1).ok().and_then(Value::into_object);
    (val, o)
  } else {
    (v, None)
  };
  if let Some(o) = &opts {
    if let Ok(s) = o.get::<_, String>("scope") {
      // `global` is a runner scope with no `test.extend` spelling in
      // Playwright, so a host may only ask for the two it has.
      scope = match FixtureScope::from_label(&s) {
        Some(s @ (FixtureScope::Worker | FixtureScope::Test)) => s,
        _ => {
          return Err(throw_script_error(
            ctx,
            &ScriptError::internal(format!(
              "fixture `{name}`: unknown scope `{s}` (expected \"test\" or \"worker\")"
            )),
          ));
        },
      };
    }
    auto = o.get::<_, bool>("auto").unwrap_or(false);
    option_specified = o
      .get::<_, Value<'js>>("option")
      .is_ok_and(|v| !v.is_undefined() && !v.is_null());
    option = o.get::<_, bool>("option").unwrap_or(false);
    timeout_ms = o
      .get::<_, Option<f64>>("timeout")
      .ok()
      .flatten()
      .map(crate::convert::f64_to_u64);
    title = o.get::<_, Option<String>>("title").ok().flatten();
    boxed = match o.get::<_, Value<'js>>("box") {
      Ok(v) if v.is_string() => match v.as_string().and_then(|s| s.to_string().ok()).as_deref() {
        Some("self") => Some(FixtureBox::SelfOnly),
        Some(other) => {
          return Err(throw_script_error(
            ctx,
            &ScriptError::internal(format!(
              "fixture `{name}`: unknown box `{other}` (expected true, false or \"self\")"
            )),
          ));
        },
        None => None,
      },
      Ok(v) if v.as_bool() == Some(true) => Some(FixtureBox::Group),
      _ => None,
    };
  }
  let (factory, static_value, deps) = match factory_val.as_function() {
    Some(f) => {
      let deps = destructured_keys(ctx, f).unwrap_or_default();
      (Some(Persistent::save(ctx, f.clone())), None, deps)
    },
    None => (None, Some(Persistent::save(ctx, factory_val)), Vec::new()),
  };
  Ok(ParsedFixture {
    reg: FixtureReg {
      name: name.to_string(),
      scope,
      auto,
      option,
      timeout_ms,
      title,
      boxed,
      factory,
      static_value,
      host: None,
      deps,
    },
    explicit_options: opts.is_some(),
    option_specified,
  })
}

/// Append one `test.extend` entry to a fixture set, applying
/// Playwright's override rules against the registration it shadows.
pub(super) fn append_fixture(
  r: &mut TestRegistry,
  visible: &mut Vec<usize>,
  parsed: ParsedFixture,
) -> Result<(), ScriptError> {
  let ParsedFixture {
    mut reg,
    explicit_options,
    option_specified,
  } = parsed;
  if let Some(&prev) = visible.iter().rev().find(|&&i| r.fixtures[i].name == reg.name) {
    let prev = &r.fixtures[prev];
    if explicit_options {
      if prev.scope != reg.scope {
        return Err(ScriptError::internal(format!(
          "Fixture \"{}\" has already been registered as a {{ scope: '{}' }} fixture.",
          reg.name,
          prev.scope.label()
        )));
      }
      if prev.auto != reg.auto {
        return Err(ScriptError::internal(format!(
          "Fixture \"{}\" has already been registered as a {{ auto: {} }} fixture.",
          reg.name, prev.auto
        )));
      }
      if option_specified && prev.option != reg.option {
        return Err(ScriptError::internal(format!(
          "Fixture \"{}\" has already been registered as a {{ option: {} }} fixture.",
          reg.name, prev.option
        )));
      }
    } else {
      // An override that supplies NO options bag inherits the whole bag
      // from what it shadows -- except `box`, which upstream is explicit
      // about withholding (`common/fixtures.ts:151-153`) so an override
      // is visible by default even when the registration it shadows was
      // boxed away. An override that DOES supply a bag inherits nothing:
      // upstream takes that object as written.
      reg.scope = prev.scope;
      reg.auto = prev.auto;
      reg.option = prev.option;
      reg.timeout_ms = prev.timeout_ms;
      reg.title.clone_from(&prev.title);
    }
  }
  r.fixtures.push(reg);
  visible.push(r.fixtures.len() - 1);
  Ok(())
}

// ── The fixture-set marker ───────────────────────────────────────────

/// Global-symbol key under which every `test` object records the fixture
/// set it is bound to. Playwright marks its test objects the same way
/// (`testTypeSymbol`, `common/testType.ts`), and for the same reasons:
/// `mergeTests` needs the chains behind its arguments, `test.extend`
/// needs to recognise a test object passed where fixtures belong, and a
/// symbol cannot collide with a suite's own properties.
const TEST_TYPE_SYMBOL: &str = "ferrijs.testType";

fn test_type_key<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<rquickjs::Atom<'js>> {
  Ok(rquickjs::Symbol::new_global(ctx.clone(), TEST_TYPE_SYMBOL)?.as_atom())
}

/// The fixture set `value`'s `test` object is bound to, or `None` when
/// the value is not one of ours.
#[must_use]
pub fn fixture_set_of<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Option<usize> {
  let obj = value.as_object()?;
  let marked: Value<'js> = obj.get(test_type_key(ctx).ok()?).ok()?;
  let index = marked.as_number()?;
  (index >= 0.0).then(|| crate::convert::f64_to_usize(index))
}

/// `mergeTests(...tests)` — one `test` whose fixtures are the union of
/// every argument's chain, with the fixtures they share registered once.
///
/// Playwright filters by the identity of the fixtures object each
/// `extend` was called with (`common/testType.ts:338`); a fixture set
/// here is a list of registration indices, so the same filter is index
/// identity. Dedup by NAME would be wrong in the same way it is
/// upstream: a base fixture appearing in both chains would become an
/// override of itself and resolve its own `super`.
fn merge_tests<'js>(
  #[expect(
    clippy::needless_pass_by_value,
    reason = "rquickjs hands a native function its `Ctx` by value"
  )]
  ctx: Ctx<'js>,
  #[expect(
    clippy::needless_pass_by_value,
    reason = "rquickjs extracts a native function's JS arguments by value"
  )]
  tests: Rest<Value<'js>>,
) -> rquickjs::Result<Function<'js>> {
  let mut merged: Vec<usize> = Vec::new();
  for test in &tests.0 {
    let Some(set) = fixture_set_of(&ctx, test) else {
      return Err(throw_script_error(&ctx, &ScriptError::internal(
        "mergeTests() accepts \"test\" functions as parameters.\nDid you mean to call test.extend() with fixtures instead?"
          .to_string(),
      )));
    };
    let visible = with_test_registry(&ctx, |r| r.fixture_sets.get(set).cloned().unwrap_or_default())
      .map_err(|e| throw_script_error(&ctx, &e))?;
    for index in visible {
      if !merged.contains(&index) {
        merged.push(index);
      }
    }
  }
  let new_set = with_test_registry(&ctx, |r| {
    r.fixture_sets.push(merged);
    r.fixture_sets.len() - 1
  })
  .map_err(|e| throw_script_error(&ctx, &e))?;
  make_test_object(&ctx, new_set)
}

/// The base fixture chain: the set `test` and `_baseTest` resolve from.
pub(crate) const BASE_FIXTURE_SET: usize = 0;

/// `defineFixtures(fixtures)` — an extension package contributing onto
/// the BASE chain, so a suite that never imports the package still
/// receives the fixtures through its own `test`.
///
/// It appends to set 0 IN PLACE instead of building a new chain and
/// rebinding `test`. Rebinding cannot work: `ferrijs/test` is one module
/// instance per realm and its export slots hold the
/// values copied when it evaluated, so an importer keeps the object it
/// linked against however the source property is reassigned afterwards
/// (pinned by `tests/extraction_context.rs`).
///
/// Packages compose in load order under `test.extend`'s own override
/// rules: a later same-name entry shadows the earlier one and resolves
/// it as its `super`. A chain a package already derived with
/// `test.extend` keeps the base it copied — which is why the base seals
/// once the last extension has been installed.
fn define_fixtures<'js>(
  #[expect(
    clippy::needless_pass_by_value,
    reason = "rquickjs hands a native function its `Ctx` by value"
  )]
  ctx: Ctx<'js>,
  #[expect(
    clippy::needless_pass_by_value,
    reason = "rquickjs extracts a native function's JS arguments by value"
  )]
  fixtures: Object<'js>,
) -> rquickjs::Result<Value<'js>> {
  may_extend_base(&ctx)?;
  if fixture_set_of(&ctx, fixtures.as_value()).is_some() {
    return Err(throw_script_error(
      &ctx,
      &ScriptError::internal(
        "defineFixtures() accepts a fixtures object, not a test object.\nDid you mean to call \
         test.extend() with fixtures instead?",
      ),
    ));
  }

  add_base_fixtures(&ctx, &fixtures)?;
  namespace(&ctx)?.get::<_, Value<'js>>("test")
}

/// Refuse to add to the base chain once a test file may have made a chain from it.
pub(crate) fn may_extend_base(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  if !with_test_registry(ctx, |r| r.base_sealed).map_err(|e| throw_script_error(ctx, &e))? {
    return Ok(());
  }
  Err(throw_script_error(
    ctx,
    &ScriptError::internal(
      "defineFixtures() can only be called while an extension is loading. The base `test` chain \
       is sealed once every extension has been installed, because a `test.extend()` chain copies \
       the base chain at the moment it is built — a contribution made now would reach some \
       suites and not others. Use `test.extend()` to build a chain of your own instead.",
    ),
  ))
}

/// Add `fixtures` to the base chain in place, as `test.extend` would to a chain of its own.
pub(crate) fn add_base_fixtures<'js>(ctx: &Ctx<'js>, fixtures: &Object<'js>) -> rquickjs::Result<()> {
  let mut parsed = Vec::new();
  for key in fixtures.keys::<String>() {
    let key = key?;
    let v: Value<'js> = fixtures.get(key.as_str())?;
    parsed.push(parse_fixture_entry(ctx, &key, v)?);
  }
  append_to_base(ctx, parsed)
}

pub(crate) fn add_host_fixture(ctx: &Ctx<'_>, fixture: crate::host::HostFixture) -> rquickjs::Result<()> {
  let parsed = ParsedFixture {
    reg: FixtureReg {
      name: fixture.name.to_owned(),
      scope: fixture.scope,
      auto: false,
      option: false,
      timeout_ms: None,
      title: None,
      boxed: (!fixture.is_step).then_some(FixtureBox::SelfOnly),
      factory: None,
      static_value: None,
      host: Some(fixture),
      deps: fixture.takes.iter().map(|name| (*name).to_owned()).collect(),
    },
    explicit_options: true,
    option_specified: false,
  };
  append_to_base(ctx, vec![parsed])
}

fn append_to_base(ctx: &Ctx<'_>, fixtures: Vec<ParsedFixture>) -> rquickjs::Result<()> {
  may_extend_base(ctx)?;
  with_test_registry(ctx, |r| {
    let mut visible = r.fixture_sets.get(BASE_FIXTURE_SET).cloned().unwrap_or_default();
    for fixture in fixtures {
      append_fixture(r, &mut visible, fixture)?;
    }
    if let Some(base) = r.fixture_sets.get_mut(BASE_FIXTURE_SET) {
      *base = visible;
    }
    Ok(())
  })
  .map_err(|e| throw_script_error(ctx, &e))?
  .map_err(|e: ScriptError| throw_script_error(ctx, &e))
}

/// Seal the base fixture chain — every extension has been installed, so
/// nothing may append to set 0 again.
///
/// # Errors
///
/// When the test surface is not installed in this context.
pub fn seal_base_fixtures(ctx: &Ctx<'_>) -> Result<(), ScriptError> {
  with_test_registry(ctx, |r| r.base_sealed = true)
}

/// Whether the extension-loading window has closed. `false` when the
/// test surface is not installed at all, which is the state the
/// extraction pass runs a non-Test host in.
///
/// The absent-surface case answers `false`.
#[must_use]
pub fn base_is_sealed(ctx: &Ctx<'_>) -> bool {
  with_test_registry(ctx, |r| r.base_sealed).unwrap_or(false)
}

// ── The test / describe object builders ──────────────────────────────

/// Build a `test` function object bound to one fixture set. `test.extend`
/// builds a fresh object over the extended set, so the full surface
/// (including further `.extend`) chains naturally.
fn make_test_object<'js>(ctx: &Ctx<'js>, fixture_set: usize) -> rquickjs::Result<Function<'js>> {
  let set = fixture_set;
  let test_fn = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<()> {
      let reg = parse_registration(&ctx, &args.0)?;
      push_test(&ctx, set, &[], reg, None, None)
    },
  )?;
  test_fn.set_name("test")?;
  let obj = test_fn.as_object().ok_or_else(|| {
    throw_script_error(
      ctx,
      &ScriptError::internal("test function has no object form".to_string()),
    )
  })?;

  for kind in ["skip", "fixme", "fail", "slow"] {
    let f = Function::new(ctx.clone(), move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
      modifier_call(kind, set, &ctx, &args.0)
    })?;
    obj.set(kind, f)?;
  }

  let only = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<()> {
      let reg = parse_registration(&ctx, &args.0)?;
      push_test(&ctx, set, &[modifier_annotation("only", None)], reg, None, None)
    },
  )?;
  obj.set("only", only)?;

  obj.set("each", make_each_fn(ctx, set)?)?;

  for kind in ["beforeAll", "afterAll", "beforeEach", "afterEach"] {
    obj.set(kind, make_hook_fn(ctx, kind, set)?)?;
  }

  obj.set("use", make_use_fn(ctx)?)?;

  let set_timeout = Function::new(ctx.clone(), |ctx: Ctx<'js>, ms: f64| -> rquickjs::Result<()> {
    let bridge = current_bridge(&ctx, "test.setTimeout()")?;
    bridge.set_timeout_override(crate::convert::f64_to_u64(ms));
    super::test_info::show_timeout(&ctx, bridge.as_ref())
  })?;
  obj.set("setTimeout", set_timeout)?;

  obj.set("info", make_info_fn(ctx)?)?;
  obj.set("abort", make_abort_fn(ctx)?)?;

  obj.set("step", make_step_fn(ctx)?)?;

  obj.set("extend", make_extend_fn(ctx, set)?)?;

  let describe = make_describe_object(ctx)?;
  obj.set("describe", describe)?;

  // Non-enumerable, non-writable: a spread of `test` must not copy it,
  // and a suite must not be able to forge a chain by assigning it.
  obj.prop(
    test_type_key(ctx)?,
    rquickjs::object::Property::from(crate::convert::usize_to_f64(set)),
  )?;

  Ok(test_fn)
}

/// `test.each(rows)`: a registrar that adds one test per row.
fn make_each_fn<'js>(ctx: &Ctx<'js>, set: usize) -> rquickjs::Result<Function<'js>> {
  Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, rows: Value<'js>| -> rquickjs::Result<Function<'js>> {
      let rows: Vec<serde_json::Value> = serde_from_js(&ctx, rows).map_err(|e| {
        throw_script_error(
          &ctx,
          &ScriptError::internal(format!("test.each rows must be an array: {e}")),
        )
      })?;
      Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<()> {
          for row in &rows {
            let reg = parse_registration(&ctx, &args.0)?;
            let title = interpolate_title(&reg.title, row);
            push_test(&ctx, set, &[], reg, Some(row.clone()), Some(title))?;
          }
          Ok(())
        },
      )
    },
  )
}

/// `test.beforeAll` and its siblings, by `kind`.
fn make_hook_fn<'js>(ctx: &Ctx<'js>, kind: &'static str, fixture_set: usize) -> rquickjs::Result<Function<'js>> {
  Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<()> {
      may_declare(&ctx, || format!("test.{kind}()"))?;
      // `(fn)` or `(title, fn)` — the optional title is display-only.
      let func = args.0.iter().find_map(as_function).ok_or_else(|| {
        throw_script_error(
          &ctx,
          &ScriptError::internal(format!("test.{kind} has no function body")),
        )
      })?;
      let (file, line, col) = capture_location(&ctx);
      let requested = requests(&ctx, &func);
      let saved = Persistent::save(&ctx, func);
      with_test_registry(&ctx, |r| {
        r.hooks.push(TestHookReg {
          kind: kind.to_string(),
          suite: r.describe_stack.last().copied(),
          fixture_set,
          func: saved,
          requested,
          file,
          line,
          col,
        });
      })
      .map_err(|e| throw_script_error(&ctx, &e))
    },
  )
}

/// `test.use(options)`.
fn make_use_fn<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  Function::new(ctx.clone(), |ctx: Ctx<'js>, bag: Value<'js>| -> rquickjs::Result<()> {
    may_declare(&ctx, || "test.use()".to_owned())?;
    let options: serde_json::Value = serde_from_js(&ctx, bag).map_err(|e| {
      throw_script_error(
        &ctx,
        &ScriptError::internal(format!("test.use options must be a plain object: {e}")),
      )
    })?;
    if !options.is_object() {
      return Err(throw_script_error(
        &ctx,
        &ScriptError::internal("test.use options must be a plain object".to_string()),
      ));
    }
    let (file, line, col) = capture_location(&ctx);
    with_test_registry(&ctx, |r| match r.describe_stack.last().copied() {
      Some(idx) => merge_use(&mut r.suites[idx].use_options, &options),
      None => r.file_use.push(FileUseReg {
        options,
        file,
        line,
        col,
      }),
    })
    .map_err(|e| throw_script_error(&ctx, &e))
  })
}

/// `test.abort(message?)`: end the running test with an error, from wherever it is called:
/// a listener or a timer, too.
fn make_abort_fn<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, message: Opt<Value<'js>>| -> rquickjs::Result<()> {
      let message = match message
        .0
        .filter(|message| !message.is_undefined() && !message.is_null())
      {
        Some(message) => message.get::<rquickjs::Coerced<String>>()?.0,
        None => String::new(),
      };
      let description = (!message.is_empty()).then(|| message.clone());
      let message = match &description {
        Some(description) => format!("Test aborted: {description}"),
        None => "Test aborted".to_owned(),
      };
      let error = ScriptError {
        name: Some("Error".to_owned()),
        ..ScriptError::internal(message.clone())
      };
      let raised = with_test_registry(&ctx, |r| r.interrupt.clone())
        .map_err(|e| throw_script_error(&ctx, &e))?
        .raise(error);
      Err(match raised {
        Ok(()) => {
          current_bridge(&ctx, "test.abort()")?.annotate("abort".to_owned(), description);
          throw_named(&ctx, "Error", message)
        },
        Err(_) => throw_script_error(
          &ctx,
          &ScriptError::internal("test.abort() can only be called while a test is running"),
        ),
      })
    },
  )
}

/// `test.info()`.
fn make_info_fn<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Object<'js>> {
    let saved = with_test_registry(&ctx, |r| r.current.as_ref().map(|c| c.test_info.clone()))
      .map_err(|e| throw_script_error(&ctx, &e))?;
    let saved = saved.ok_or_else(|| {
      throw_script_error(
        &ctx,
        &ScriptError::internal("test.info() can only be called while a test is running".to_string()),
      )
    })?;
    saved
      .restore(&ctx)
      .map_err(|e| throw_script_error(&ctx, &ScriptError::internal(e.to_string())))
  })
}

/// `test.extend(fixtures)`: a new test object over a widened fixture set.
fn make_extend_fn<'js>(ctx: &Ctx<'js>, set: usize) -> rquickjs::Result<Function<'js>> {
  Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, fixtures: Object<'js>| -> rquickjs::Result<Function<'js>> {
      if fixture_set_of(&ctx, fixtures.as_value()).is_some() {
        return Err(throw_script_error(
          &ctx,
          &ScriptError::internal(
            "test.extend() accepts fixtures object, not a test object.\nDid you mean to call mergeTests()?".to_string(),
          ),
        ));
      }
      let mut new_regs = Vec::new();
      for key in fixtures.keys::<String>() {
        let key = key?;
        let v: Value<'js> = fixtures.get(key.as_str())?;
        new_regs.push(parse_fixture_entry(&ctx, &key, v)?);
      }
      let new_set = with_test_registry(&ctx, |r| {
        let mut visible = r.fixture_sets.get(set).cloned().unwrap_or_default();
        for parsed in new_regs {
          append_fixture(r, &mut visible, parsed)?;
        }
        r.fixture_sets.push(visible);
        Ok(r.fixture_sets.len() - 1)
      })
      .map_err(|e| throw_script_error(&ctx, &e))?
      .map_err(|e: ScriptError| throw_script_error(&ctx, &e))?;
      make_test_object(&ctx, new_set)
    },
  )
}

/// Shallow `Object.assign` merge of a `use` bag into a target slot.
fn merge_use(target: &mut Option<serde_json::Value>, incoming: &serde_json::Value) {
  match target {
    Some(serde_json::Value::Object(t)) => {
      if let serde_json::Value::Object(inc) = incoming {
        for (k, v) in inc {
          t.insert(k.clone(), v.clone());
        }
      }
    },
    _ => *target = Some(incoming.clone()),
  }
}

fn register_suite(
  ctx: &Ctx<'_>,
  name: &str,
  mode: Option<CollectedSuiteMode>,
  annotations: Vec<CollectedAnnotation>,
) -> rquickjs::Result<usize> {
  may_declare(ctx, || "test.describe()".to_owned())?;
  let (file, line, col) = capture_location(ctx);
  if annotations.iter().any(|a| a.kind == "only") {
    with_test_registry(ctx, |r| r.has_only = true).map_err(|e| throw_script_error(ctx, &e))?;
  }
  with_test_registry(ctx, |r| {
    let parent = r.describe_stack.last().copied();
    r.suites.push(SuiteReg {
      name: name.to_string(),
      parent,
      mode,
      annotations,
      use_options: None,
      retries: None,
      timeout_ms: None,
      file,
      line,
      col,
    });
    let idx = r.suites.len() - 1;
    r.describe_stack.push(idx);
    idx
  })
  .map_err(|e| throw_script_error(ctx, &e))
}

fn pop_suite(ctx: &Ctx<'_>) {
  let _ = with_test_registry(ctx, |r| {
    r.describe_stack.pop();
  });
}

/// `describe(name, fn)` with a mode / annotation preset — the body runs
/// synchronously with the new suite on the registration stack.
fn describe_call<'js>(
  ctx: &Ctx<'js>,
  args: &[Value<'js>],
  mode: Option<CollectedSuiteMode>,
  annotations: Vec<CollectedAnnotation>,
) -> rquickjs::Result<()> {
  // `describe(callback)` groups without a title.
  let name = match args.first().and_then(Value::as_string) {
    Some(name) => name.to_string()?,
    None => String::new(),
  };
  let body = args.iter().find_map(as_function).ok_or_else(|| {
    throw_script_error(
      ctx,
      &ScriptError::internal(format!("describe `{name}` has no function body")),
    )
  })?;
  // Playwright: `describe(title, details, callback)`; the group's tags,
  // annotations and locks reach every test in it.
  let mut annotations = annotations;
  if let Some(details) = args
    .get(1)
    .filter(|v| v.as_function().is_none() && v.as_object().is_some())
  {
    annotations.extend(parse_details(ctx, details)?.annotations);
  }
  register_suite(ctx, &name, mode, annotations)?;
  let result = body.call::<_, ()>(());
  pop_suite(ctx);
  result
}

fn make_describe_object<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  let describe_fn = Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<()> { describe_call(&ctx, &args.0, None, Vec::new()) },
  )?;
  describe_fn.set_name("describe")?;
  let obj = describe_fn.as_object().ok_or_else(|| {
    throw_script_error(
      ctx,
      &ScriptError::internal("describe function has no object form".to_string()),
    )
  })?;

  for (name, mode) in [
    ("serial", CollectedSuiteMode::Serial),
    ("parallel", CollectedSuiteMode::Parallel),
  ] {
    let f = Function::new(ctx.clone(), move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
      describe_call(&ctx, &args.0, Some(mode), Vec::new())
    })?;
    obj.set(name, f)?;
  }

  for kind in ["skip", "fixme", "only"] {
    let f = Function::new(ctx.clone(), move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
      describe_call(&ctx, &args.0, None, vec![modifier_annotation(kind, None)])
    })?;
    obj.set(kind, f)?;
  }

  obj.set("each", make_describe_each_fn(ctx)?)?;

  obj.set("configure", make_describe_configure_fn(ctx)?)?;

  Ok(describe_fn)
}

/// `describe.each(rows)`: a registrar that adds one suite per row.
fn make_describe_each_fn<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, rows: Value<'js>| -> rquickjs::Result<Function<'js>> {
      let rows: Vec<serde_json::Value> = serde_from_js(&ctx, rows).map_err(|e| {
        throw_script_error(
          &ctx,
          &ScriptError::internal(format!("describe.each rows must be an array: {e}")),
        )
      })?;
      Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<()> {
          let template = args
            .0
            .first()
            .and_then(Value::as_string)
            .ok_or_else(|| {
              throw_script_error(
                &ctx,
                &ScriptError::internal("describe.each title must be a string".to_string()),
              )
            })?
            .to_string()?;
          let body = args.0.iter().skip(1).find_map(as_function).ok_or_else(|| {
            throw_script_error(
              &ctx,
              &ScriptError::internal(format!("describe.each `{template}` has no function body")),
            )
          })?;
          for row in &rows {
            let title = interpolate_title(&template, row);
            register_suite(&ctx, &title, None, Vec::new())?;
            let row_js = crate::convert::json_to_js(&ctx, row)?;
            let result = body.call::<_, ()>((row_js,));
            pop_suite(&ctx);
            result?;
          }
          Ok(())
        },
      )
    },
  )
}

/// `describe.configure({ mode, retries, timeout })`.
fn make_describe_configure_fn<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, opts: Object<'js>| -> rquickjs::Result<()> {
      let mode = match opts.get::<_, String>("mode") {
        Ok(m) => Some(match m.as_str() {
          "serial" => CollectedSuiteMode::Serial,
          "parallel" => CollectedSuiteMode::Parallel,
          "default" => CollectedSuiteMode::Default,
          other => {
            return Err(throw_script_error(
              &ctx,
              &ScriptError::internal(format!("describe.configure: unknown mode `{other}`")),
            ));
          },
        }),
        Err(_) => None,
      };
      let retries = parse_retries(&ctx, &opts)?;
      let timeout_ms = opts.get::<_, f64>("timeout").ok().map(crate::convert::f64_to_u64);
      let mut annotations = lock_annotations(&ctx, &opts)?;
      annotations.extend(host_annotations(&ctx, &opts)?);
      let (file, line, col) = capture_location(&ctx);
      with_test_registry(&ctx, |r| {
        if let Some(idx) = r.describe_stack.last().copied() {
          let s = &mut r.suites[idx];
          s.annotations.extend(annotations);
          if mode.is_some() {
            s.mode = mode;
          }
          if retries.is_some() {
            s.retries = retries;
          }
          if timeout_ms.is_some() {
            s.timeout_ms = timeout_ms;
          }
        } else {
          r.file_configure.push(FileConfigureReg {
            mode,
            retries,
            timeout_ms,
            file: file.clone(),
            line,
            col,
          });
          r.file_annotations
            .extend(annotations.into_iter().map(|annotation| FileAnnotationReg {
              annotation,
              file: file.clone(),
              line,
              col,
            }));
        }
      })
      .map_err(|e| throw_script_error(&ctx, &e))
    },
  )
}

/// The object the test surface hangs off, `globalThis.__ferrijsTest`, which
/// the `ferrijs/test` module re-exports.
///
/// # Errors
///
/// When the engine fails to create the object or set the global.
pub fn namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  let globals = ctx.globals();
  if let Ok(ns) = globals.get::<_, Object<'js>>(NAMESPACE) {
    return Ok(ns);
  }
  let ns = Object::new(ctx.clone())?;
  globals.prop(NAMESPACE, rquickjs::object::Property::from(ns.clone()))?;
  Ok(ns)
}

const NAMESPACE: &str = "__ferrijsTest";

/// Install the Playwright-shaped test surface: the `TestRegistry`
/// userdata plus the base `test` / `describe` objects and `mergeTests`
/// on the [`namespace`] object (consumed by the `ferrijs/test` native
/// module; they are not bare globals). Idempotent.
///
/// # Errors
///
/// When building the `test`/`describe` objects, or setting a property on
/// the namespace or the globals fails.
pub fn install_test(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  if ctx.userdata::<TestRegistryUserData>().is_some() {
    return Ok(());
  }
  let _ = ctx.store_userdata(TestRegistryUserData(RefCell::new(TestRegistry::new())));

  let documents = super::test_info::Documents::new(ctx)?;
  let _ = with_test_registry(ctx, |r| r.documents = Some(documents));
  let test = make_test_object(ctx, BASE_FIXTURE_SET)?;
  let describe = make_describe_object(ctx)?;
  let fd = namespace(ctx)?;
  // Playwright exports the unextended root as `_baseTest`; it is this
  // very object, not a copy, so `mergeTests(_baseTest, x)` sees the
  // shared ancestor it has to dedup against.
  //
  // Both are read-only: they ARE the base chain's identity, and an
  // importer links to the object it found here. Letting a package
  // reassign either would give it a way to look like it had replaced
  // the base chain while every module that already imported kept the
  // original — the failure `defineFixtures` exists to avoid.
  fd.prop("baseTest", rquickjs::object::Property::from(test.clone()).enumerable())?;
  fd.prop("test", rquickjs::object::Property::from(test).enumerable())?;
  fd.set("describe", describe)?;
  fd.set("mergeTests", Function::new(ctx.clone(), merge_tests)?)?;
  let define_fixtures_fn = Function::new(ctx.clone(), define_fixtures)?;
  define_fixtures_fn.set_name("defineFixtures")?;
  ctx.globals().set("defineFixtures", define_fixtures_fn.clone())?;
  fd.set("defineFixtures", define_fixtures_fn)?;
  Ok(())
}
