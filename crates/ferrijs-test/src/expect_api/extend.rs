use ferrijs_std::utils::native::native;

use super::context::{equals, matcher_utils};
use super::promise::SettledFuture;
use super::steps::matcher_step_wrapper;
use super::{
  Arc, Array, Class, Ctx, ExpectJs, Function, IntoJs, Object, PromiseMode, Value, capture_stack, create_expect,
  define_hidden, describe, report_with, type_error, with_expect_cache,
};

/// `mergeExpects(...expects)` — fold every argument's matchers into one
/// expect, left to right. A foreign expect (no table of ours) is
/// skipped, as upstream.
///
/// # Errors
///
/// When reading an argument's matcher table or building the merged
/// `expect` fails.
pub fn merge_expects<'js>(ctx: &Ctx<'js>, expects: Vec<Value<'js>>) -> rquickjs::Result<Function<'js>> {
  let merged = Object::new(ctx.clone())?;
  for e in expects {
    let Some(obj) = e.as_object() else { continue };
    let Some(index) = obj.get::<_, Value<'js>>(EXPECT_TABLE).ok().and_then(|v| v.as_number()) else {
      continue;
    };
    let table = matcher_table(ctx, crate::convert::f64_to_u32(index))?;
    for entry in table.props::<String, Value<'js>>() {
      let (name, value) = entry?;
      merged.set(name, value)?;
    }
  }
  let index = push_onto(ctx, &matcher_tables(ctx)?, merged.clone().into_value())?;
  let mut published: Vec<(String, ())> = Vec::new();
  let mut merged_names: Vec<String> = Vec::new();
  for entry in merged.props::<String, Value<'js>>() {
    let key = entry?.0;
    merged_names.push(key.clone());
    published.push((key, ()));
  }
  store_cached_table_names(ctx, index, Arc::from(merged_names));
  let meta = ferrijs_expect::ExpectMeta::default().extended(published);
  create_expect(ctx, &meta, index)
}

// ── expect.extend ────────────────────────────────────────────────────
//
// Every rule here — what `extend` composes, which names it may publish,
// how a matcher's result becomes a verdict, what the failure says — is
// `ferrijs_expect::extend`, so a Rust test registering a matcher and
// a JS suite calling `expect.extend` behave identically. This module
// only marshals JS values across that seam.
//
// The matcher FUNCTIONS live in JS objects hung off the Expect
// prototype, indexed by number. A native closure captures the index and
// the name — plain data — and looks the function up at call time, so no
// closure ever holds a JS value.

/// Where the per-expect matcher tables hang. Non-enumerable, and the
/// name does not start with `to`, so it never reads back as a matcher.
const MATCHER_TABLES: &str = "_matcherTables";
/// Hidden on each expect function, so `mergeExpects` can read another
/// expect's matchers without a registry.
pub(super) const EXPECT_TABLE: &str = "_matcherTable";

pub(super) fn matcher_tables<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Array<'js>> {
  let proto = Class::<ExpectJs>::prototype(ctx)?
    .ok_or_else(|| type_error(ctx, "expect.extend: the Expect class has no prototype in this context"))?;
  let existing: Value<'js> = proto.get(MATCHER_TABLES)?;
  if let Some(arr) = existing.as_array() {
    return Ok(arr.clone());
  }
  let arr = Array::new(ctx.clone())?;
  // Index 0 is the empty table every un-extended expect points at.
  let empty = Object::new(ctx.clone())?;
  push_onto(ctx, &arr, empty.into_value())?;
  define_hidden(ctx, &proto, MATCHER_TABLES, arr.clone().into_value())?;
  Ok(arr)
}

pub(super) fn push_onto<'js>(ctx: &Ctx<'js>, arr: &Array<'js>, value: Value<'js>) -> rquickjs::Result<u32> {
  let push: Function<'js> = arr.as_object().get("push")?;
  let len: f64 = push.call((rquickjs::function::This(arr.clone()), value))?;
  let _ = ctx;
  Ok(crate::convert::f64_to_u32(len).saturating_sub(1))
}

pub(super) fn store_cached_table_names(ctx: &Ctx<'_>, index: u32, names: Arc<[String]>) {
  let _ = with_expect_cache(ctx, |c| {
    let idx = index as usize;
    if c.table_names.len() <= idx {
      c.table_names.resize_with(idx + 1, || Arc::from([]));
    }
    c.table_names[idx] = names;
    // It has another matcher now.
    c.own_prototypes.remove(&index);
  });
}

pub(super) fn refresh_cached_table_names(ctx: &Ctx<'_>, index: u32, table: &Object<'_>) -> rquickjs::Result<()> {
  let mut names = Vec::new();
  for key in table.keys::<String>() {
    names.push(key?);
  }
  store_cached_table_names(ctx, index, Arc::from(names));
  Ok(())
}

/// The matcher names currently in `table` (O(1) cached `Arc` clone).
pub(super) fn table_names(ctx: &Ctx<'_>, index: u32) -> rquickjs::Result<Arc<[String]>> {
  if let Some(Some(cached)) = with_expect_cache(ctx, |c| c.table_names.get(index as usize).cloned()) {
    return Ok(cached);
  }
  let table = matcher_table(ctx, index)?;
  let mut names = Vec::new();
  for key in table.keys::<String>() {
    names.push(key?);
  }
  let arc: Arc<[String]> = Arc::from(names);
  store_cached_table_names(ctx, index, Arc::clone(&arc));
  Ok(arc)
}

pub(super) fn matcher_table<'js>(ctx: &Ctx<'js>, index: u32) -> rquickjs::Result<Object<'js>> {
  let tables = matcher_tables(ctx)?;
  let entry: Value<'js> = tables.get(index as usize)?;
  entry
    .as_object()
    .cloned()
    .ok_or_else(|| type_error(ctx, "expect.extend: this expect's matcher table is missing"))
}

/// The `this` a matcher body reads — Playwright's `MatcherContext`. What is the same for
/// every call is made once for the realm and inherited.
pub(super) fn matcher_context<'js>(
  ctx: &Ctx<'js>,
  name: &str,
  cx: &ferrijs_expect::MatcherContext,
) -> rquickjs::Result<Object<'js>> {
  let obj = Object::new_proto(ctx.clone(), Some(&shared_context(ctx)?))?;
  obj.set("isNot", cx.is_not)?;
  obj.set("isSoft", cx.is_soft)?;
  obj.set("promise", cx.promise.map_or("", PromiseMode::as_str))?;
  obj.set("timeout", crate::convert::duration_ms_to_f64(cx.timeout))?;
  let step = ferrijs_test_runner::expect::ExpectStep {
    matcher: name.to_owned(),
    is_not: cx.is_not,
    is_soft: cx.is_soft,
    message: cx.custom_message.clone(),
    ..Default::default()
  };
  obj.set("title", step.title())?;
  Ok(obj)
}

fn shared_context<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  if let Some(Some(kept)) = with_expect_cache(ctx, |c| c.matcher_context.clone()) {
    return kept.restore(ctx);
  }
  let shared = Object::new(ctx.clone())?;
  shared.set("utils", matcher_utils(ctx)?)?;
  shared.set("customTesters", Array::new(ctx.clone())?)?;
  shared.set("equals", native(ctx, "equals", 4, &[], equals)?)?;
  let kept = rquickjs::Persistent::save(ctx, shared.clone());
  let _ = with_expect_cache(ctx, |c| c.matcher_context = Some(kept));
  Ok(shared)
}

/// Playwright: `toHaveProperty(path, value?)` takes `"a.b.c"` or an
/// array of keys and indexes.
pub(super) fn parse_property_path<'js>(
  ctx: &Ctx<'js>,
  path: &Value<'js>,
) -> rquickjs::Result<Vec<ferrijs_expect::PropSegment>> {
  use ferrijs_expect::PropSegment;
  if let Some(s) = path.as_string() {
    return Ok(ferrijs_expect::property_path(&s.to_string()?));
  }
  if let Some(arr) = path.as_array() {
    if arr.is_empty() {
      let message = "property path must not be an empty array".to_string();
      return Err(crate::convert::throw_named(ctx, "TypeError", message));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr.iter::<Value<'js>>() {
      let item = item?;
      if let Some(s) = item.as_string() {
        out.push(PropSegment::Key(s.to_string()?));
      } else if let Some(n) = item.as_number() {
        if n < 0.0 || n.fract() != 0.0 {
          return Err(crate::convert::throw_named(
            ctx,
            "TypeError",
            "property path index must be a non-negative integer".to_string(),
          ));
        }
        out.push(PropSegment::Index(crate::convert::f64_to_usize(n)));
      } else {
        return Err(crate::convert::throw_named(
          ctx,
          "TypeError",
          "property path segment must be a string or an integer".to_string(),
        ));
      }
    }
    return Ok(out);
  }
  Err(crate::convert::throw_named(
    ctx,
    "TypeError",
    "property path must be a string or an array".to_string(),
  ))
}

/// Read a matcher's return value into core's [`ferrijs_expect::MatcherResult`].
pub(super) fn parse_matcher_result<'js>(
  ctx: &Ctx<'js>,
  matcher: &str,
  raw: &Value<'js>,
) -> rquickjs::Result<ferrijs_expect::MatcherResult> {
  let invalid = || {
    crate::convert::throw_named(
      ctx,
      "Error",
      ferrijs_expect::invalid_result_message(&describe(ctx, raw.clone())),
    )
  };
  let Some(obj) = raw.as_object() else {
    return Err(invalid());
  };
  let Some(pass) = obj.get::<_, Value<'js>>("pass")?.as_bool() else {
    return Err(invalid());
  };
  let message = obj.get::<_, Value<'js>>("message")?;
  let message = if let Some(f) = message.as_function() {
    let produced: Value<'js> = f.call((rquickjs::function::This(raw.clone()),))?;
    produced.as_string().and_then(|s| s.to_string().ok())
  } else if message.is_undefined() || message.is_null() {
    None
  } else if let Some(s) = message.as_string() {
    Some(s.to_string()?)
  } else {
    return Err(invalid());
  };
  let mut out = ferrijs_expect::MatcherResult::new(pass);
  out.message = message;
  let expected = obj.get::<_, Value<'js>>("expected")?;
  let received = obj.get::<_, Value<'js>>("actual")?;
  if !expected.is_undefined() || !received.is_undefined() {
    out.expected = Some(describe(ctx, expected));
    out.received = Some(describe(ctx, received));
  }
  if let Some(log) = obj.get::<_, Value<'js>>("log")?.as_array() {
    out.log = log
      .iter::<Value<'js>>()
      .filter_map(std::result::Result::ok)
      .map(|value| describe(ctx, value))
      .collect();
  }
  let _ = matcher;
  Ok(out)
}

/// Give an assertion the matchers of the script's own. They stand between it and
/// `Expect.prototype`, on an object that all assertions of the same `expect` share.
pub(super) fn install_user_matchers<'js>(ctx: &Ctx<'js>, instance: &Value<'js>) -> rquickjs::Result<()> {
  let (table, names) = {
    let class = Class::<ExpectJs>::from_value(instance)?;
    let borrowed = class.borrow();
    if borrowed.matcher_names.is_empty() {
      return Ok(());
    }
    (borrowed.matcher_table, Arc::clone(&borrowed.matcher_names))
  };
  let Some(obj) = instance.as_object() else {
    return Ok(());
  };
  let known = with_expect_cache(ctx, |c| c.own_prototypes.get(&table).cloned()).flatten();
  let prototype = match known {
    Some(known) => known.restore(ctx)?,
    None => own_prototype(ctx, table, &names)?,
  };
  obj.set_prototype(Some(&prototype))
}

fn own_prototype<'js>(ctx: &Ctx<'js>, table: u32, names: &[String]) -> rquickjs::Result<Object<'js>> {
  let made = Object::new_proto(ctx.clone(), Class::<ExpectJs>::prototype(ctx)?.as_ref())?;
  let step_wrapper = matcher_step_wrapper(ctx)?;
  for name in names {
    let bound = name.clone();
    let f = Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>,
            this: rquickjs::function::This<Value<'js>>,
            args: rquickjs::function::Rest<Value<'js>>|
            -> rquickjs::Result<Value<'js>> { call_user_matcher(&ctx, &this.0, &bound, table, args.0) },
    )?;
    f.set_name(name)?;
    // A custom matcher runs the test's own code, so what it calls nests
    // under its step.
    let stepped: Value<'js> = step_wrapper.call((name.as_str(), f, true))?;
    made.set(name.as_str(), stepped)?;
  }
  let kept = rquickjs::Persistent::save(ctx, made.clone());
  let _ = with_expect_cache(ctx, |c| c.own_prototypes.insert(table, kept));
  Ok(made)
}

/// Settle what a matcher of the script's own answered. Its answer is the error's
/// `matcherResult`, whatever else is in it.
fn own_verdict<'js>(
  ctx: &Ctx<'js>,
  base: &ExpectJs,
  cx: &ferrijs_expect::MatcherContext,
  name: &str,
  result: &ferrijs_expect::MatcherResult,
  answer: &Value<'js>,
) -> rquickjs::Result<()> {
  let Err(failure) = ferrijs_expect::finalize(cx, result) else {
    return Ok(());
  };
  let copy = Object::new(ctx.clone())?;
  if let Some(answer) = answer.as_object() {
    for member in answer.props::<String, Value<'js>>() {
      let (name, value) = member?;
      copy.set(name, value)?;
    }
  }
  let failure = failure.with_details(ferrijs_expect::MatcherDetails {
    name: name.to_owned(),
    pass: result.pass,
    ..ferrijs_expect::MatcherDetails::default()
  });
  let stack = base.stack_for_failure(ctx);
  report_with(ctx, failure, stack.as_deref(), Some(copy))
}

fn call_user_matcher<'js>(
  ctx: &Ctx<'js>,
  this: &Value<'js>,
  name: &str,
  table: u32,
  args: Vec<Value<'js>>,
) -> rquickjs::Result<Value<'js>> {
  let class = Class::<ExpectJs>::from_value(this)?;
  let base = {
    let borrowed = class.borrow();
    borrowed.clone_with(|_| {})
  };
  let cx = ferrijs_expect::MatcherContext {
    is_not: base.is_not,
    is_soft: base.is_soft,
    promise: None,
    timeout: base.timeout,
    custom_message: base.message.clone(),
  };
  let body: Function<'js> = matcher_table(ctx, table)?.get(name)?;
  let receiver = base.subject_value(ctx)?;
  let outcome: Value<'js> = body.call((
    rquickjs::function::This(matcher_context(ctx, name, &cx)?),
    receiver,
    rquickjs::function::Rest(args),
  ))?;

  // A synchronous matcher must fail synchronously: returning a promise
  // for it would let an unawaited assertion pass silently.
  if let Some(promise) = outcome.as_promise().cloned() {
    let mut base = base;
    if base.stack.is_none() {
      base.stack = capture_stack(ctx);
    }
    let name = name.to_string();
    let ctx_owned = ctx.clone();
    let fut: SettledFuture<'js> = Box::pin(async move {
      let settled: Value<'js> = promise.into_future().await?;
      let result = parse_matcher_result(&ctx_owned, &name, &settled)?;
      own_verdict(&ctx_owned, &base, &cx, &name, &result, &settled)
    });
    return rquickjs::promise::Promised::from(fut).into_js(ctx);
  }
  let result = parse_matcher_result(ctx, name, &outcome)?;
  own_verdict(ctx, &base, &cx, name, &result, &outcome)?;
  Ok(Value::new_undefined(ctx.clone()))
}
