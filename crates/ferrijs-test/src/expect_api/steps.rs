use ferrijs_std::utils::native::{Call, apply, caught, native};
use ferrijs_std::utils::raw::Ref;
use rquickjs::IntoJs as _;

use super::{
  Class, Ctx, ExpectJs, ExpectPollJs, Function, JsonValue, Object, Value, capture_stack, define_hidden, type_error,
};

// ── Matchers as steps ────────────────────────────────────────────────
//
// Playwright's `createMatchers` wraps every matcher, built-in and custom,
// in `callMatcherAsStep` (`matchers/expect.ts`): an `expect` step opens
// when the matcher is called and closes when it settles. The wrapper here
// is that, installed once over each matcher class's prototype; what the
// step is called and where it belongs are `ferrijs_test_runner`'s rules.

/// Where the wrapper is kept, so a custom matcher installed per assertion
/// is wrapped the same way. Hidden, and not starting with `to`.
const MATCHER_STEP: &str = "_matcherStep";

/// What a matcher that failed says.
fn message_of(error: &Value<'_>) -> rquickjs::Result<String> {
  let said = match error.as_object() {
    Some(object) if object.contains_key("message")? => object.get("message")?,
    _ => error.clone(),
  };
  Ok(said.get::<rquickjs::Coerced<String>>()?.0)
}

/// Whether this call of `toBe` passes and nobody has a use for its step. Assertions like it
/// are most of those that suites make, and to call the matcher costs more than to answer.
fn is_the_same(call: &Call<'_, '_>) -> bool {
  let ctx = call.ctx();
  if call.count() > 1 || super::optional_expect_host(ctx).is_some_and(|host| host.records_assertions()) {
    return false;
  }
  let Ok(class) = Class::<ExpectJs>::from_value(&call.this()) else {
    return false;
  };
  let assertion = class.borrow();
  let is_same = |subject: Value<'_>| Ref::of(&subject).is_same_value(call.arg_ref(0));
  !assertion.is_not && assertion.subject_value(ctx).is_ok_and(is_same)
}

fn run_as_step<'js>(call: &Call<'_, 'js>) -> rquickjs::Result<Value<'js>> {
  let ctx = call.ctx();
  let expected = (call.count() > 0).then(|| call.arg(0));
  let step = begin_matcher_step(ctx, &call.this(), &call.held(1), call.held_as(2)?, expected);
  let ran = call
    .pass_on(call.held_ref(0), call.this_ref(), 0)
    .map(|answer| call.give(answer));
  let Some(step) = step else { return ran };
  let answer = match ran {
    Ok(answer) => answer,
    Err(error) => {
      let error = caught(ctx, error)?;
      end_matcher_step(ctx, &step, Some(message_of(&error)?));
      return Err(ctx.throw(error));
    },
  };
  let then = match answer.as_object() {
    Some(object) if !answer.is_function() => object.get("then")?,
    _ => call.undefined()?,
  };
  if !then.is_function() {
    end_matcher_step(ctx, &step, None);
    return Ok(answer);
  }
  let step = [step.into_js(ctx)?];
  let kept = native(ctx, "", 1, &step, |call| {
    end_matcher_step(call.ctx(), &call.held_as::<String>(0)?, None);
    Ok(call.arg(0))
  })?;
  let broken = native(ctx, "", 1, &step, |call| {
    let error = call.arg(0);
    end_matcher_step(call.ctx(), &call.held_as::<String>(0)?, Some(message_of(&error)?));
    Err(call.ctx().throw(error))
  })?;
  apply(&then, &answer, &[kept.into_value(), broken.into_value()])
}

/// `raw` run as a step. It stays reachable as `_rawMatcher`, for a caller whose
/// matcher call is part of a step already (`expect.poll` re-running it on each
/// value).
pub(super) fn step_of<'js>(
  ctx: &Ctx<'js>,
  name: &str,
  raw: Value<'js>,
  nests: bool,
) -> rquickjs::Result<Function<'js>> {
  let held = [raw.clone(), name.into_js(ctx)?, Value::new_bool(ctx.clone(), nests)];
  let stepped = if name == "toBe" {
    native(ctx, name, 0, &held, |call| {
      if is_the_same(&call) {
        call.undefined()
      } else {
        run_as_step(&call)
      }
    })?
  } else {
    native(ctx, name, 0, &held, |call| run_as_step(&call))?
  };
  stepped.prop("_rawMatcher", raw)?;
  Ok(stepped)
}

/// Soft failures recorded before each open soft step, by step id: a soft
/// assertion that fails returns normally, and the step learns it failed
/// from the failure it left behind.
#[derive(Default, rquickjs::JsLifetime)]
struct SoftBaselines(std::cell::RefCell<rustc_hash::FxHashMap<String, usize>>);

pub(super) fn install_matcher_steps<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
  // Once per realm: wrapping a prototype twice would report every
  // assertion twice.
  if let Some(proto) = Class::<ExpectJs>::prototype(ctx)?
    && proto.contains_key(MATCHER_STEP)?
  {
    return Ok(());
  }
  let _ = ctx.store_userdata(SoftBaselines::default());
  // For the matchers that come later: `step(name, raw, nests)`.
  let step = native(ctx, "", 3, &[], |call| {
    let name: String = call.arg(0).get()?;
    let made = step_of(call.ctx(), &name, call.arg(1), call.arg(2).as_bool() == Some(true))?;
    Ok(made.into_value())
  })?;
  let object_global: Object<'js> = ctx.globals().get("Object")?;
  let own_names: Function<'js> = object_global.get("getOwnPropertyNames")?;
  for (proto, polled) in [
    (Class::<ExpectJs>::prototype(ctx)?, false),
    (Class::<ExpectPollJs>::prototype(ctx)?, true),
  ] {
    let Some(proto) = proto else { continue };
    let names: Vec<String> = own_names.call((proto.clone(),))?;
    for name in names.into_iter().filter(|n| n.starts_with("to")) {
      let raw: Value<'js> = proto.get(name.as_str())?;
      if !raw.is_function() {
        continue;
      }
      // What runs inside `toPass` and `expect.poll` is the test's own code.
      let nests = polled || name == "toPass";
      let stepped = step_of(ctx, &name, raw, nests)?;
      proto.set(name.as_str(), stepped)?;
    }
    if !polled {
      define_hidden(ctx, &proto, MATCHER_STEP, step.clone().into_value())?;
    }
  }
  Ok(())
}

/// Wrap any `to*` functions on `proto` that are not yet wrapped with
/// `_matcherStep` (used when an external host registers extra matchers on
/// `Expect.prototype`).
pub(super) fn wrap_unstepped_prototype_matchers<'js>(ctx: &Ctx<'js>, proto: &Object<'js>) -> rquickjs::Result<()> {
  let object_global: Object<'js> = ctx.globals().get("Object")?;
  let own_names: Function<'js> = object_global.get("getOwnPropertyNames")?;
  let names: Vec<String> = own_names.call((proto.clone(),))?;
  for name in names.into_iter().filter(|n| n.starts_with("to")) {
    let raw: Value<'js> = proto.get(name.as_str())?;
    let Some(obj) = raw.as_object() else { continue };
    if !raw.is_function() || obj.contains_key("_rawMatcher")? {
      continue;
    }
    let nests = name == "toPass";
    let stepped = step_of(ctx, &name, raw, nests)?;
    proto.set(name.as_str(), stepped)?;
  }
  Ok(())
}

/// The `step(name, raw, nests)` wrapper [`install_matcher_steps`] built.
pub(super) fn matcher_step_wrapper<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  let proto = Class::<ExpectJs>::prototype(ctx)?
    .ok_or_else(|| type_error(ctx, "expect: the Expect class has no prototype in this context"))?;
  proto.get(MATCHER_STEP)
}

fn step_expected_json<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Option<JsonValue> {
  use rquickjs::Type;
  match value.type_of() {
    Type::Undefined | Type::Uninitialized | Type::Unknown | Type::Function | Type::Constructor | Type::Symbol => None,
    Type::Null => Some(JsonValue::Null),
    Type::Bool => value.as_bool().map(JsonValue::Bool),
    Type::Int => value.as_int().map(|n| JsonValue::Number(serde_json::Number::from(n))),
    Type::Float => value
      .as_float()
      .and_then(serde_json::Number::from_f64)
      .map(JsonValue::Number),
    Type::String => value
      .as_string()
      .and_then(|s| s.to_string().ok())
      .map(JsonValue::String),
    _ => ctx
      .json_stringify(value)
      .unwrap_or_else(|_| {
        // A cyclic value throws; the assertion itself is not affected.
        let _ = ctx.catch();
        None
      })
      .and_then(|json| json.to_string().ok())
      .and_then(|json| serde_json::from_str(&json).ok()),
  }
}

/// Open the step for a matcher call on `this`. `None` outside a test, so
/// a script's assertions cost one call and report nothing.
fn begin_matcher_step<'js>(
  ctx: &Ctx<'js>,
  this: &Value<'js>,
  matcher: &Value<'js>,
  nests: bool,
  expected: Option<Value<'js>>,
) -> Option<String> {
  let host = super::optional_expect_host(ctx)?;
  if !nests && !host.records_assertions() {
    return None;
  }
  // Playwright reports `JSON.parse(JSON.stringify(args[0]))`: a RegExp
  // reads as `{}`, a value JSON cannot hold as nothing at all.
  let expected = expected.and_then(|value| step_expected_json(ctx, value));
  let mut step = ferrijs_test_runner::expect::ExpectStep {
    matcher: matcher.get().ok()?,
    expected,
    ..Default::default()
  };
  if let Ok(class) = Class::<ExpectJs>::from_value(this) {
    let assertion = class.borrow();
    step.is_not = assertion.is_not;
    step.is_soft = assertion.is_soft;
    step.message.clone_from(&assertion.message);
    if assertion.subject.is_object
      && let Some(subtitle_fn) = ctx.userdata::<super::SubjectSubtitleUd>()
      && let Ok(val) = assertion.subject_value(ctx)
    {
      step.subtitle = (subtitle_fn.0)(ctx, &val);
    }
  } else if let Ok(class) = Class::<ExpectPollJs>::from_value(this) {
    let assertion = class.borrow();
    step.is_poll = true;
    step.is_not = assertion.is_not;
    step.message.clone_from(&assertion.message);
  } else {
    return None;
  }
  let mut spec = step.spec();
  if let Some(stack) = capture_stack(ctx)
    && let Some((file, line, column)) = ferrijs::source_map::first_js_frame(&stack)
  {
    spec
      .frames
      .push(ferrijs_test_runner::step::StepFrame::Host { file, line, column });
  }
  let step_id = host.open_step_now(spec, nests)?;
  if step.is_soft
    && let Some(baselines) = ctx.userdata::<SoftBaselines>()
  {
    baselines.0.borrow_mut().insert(step_id.clone(), host.count_errors());
  }
  Some(step_id)
}

fn end_matcher_step(ctx: &Ctx<'_>, step_id: &str, error: Option<String>) {
  let Some(host) = super::optional_expect_host(ctx) else {
    return;
  };
  let baseline = ctx
    .userdata::<SoftBaselines>()
    .and_then(|baselines| baselines.0.borrow_mut().remove(step_id));
  let error = error.or_else(|| {
    baseline.filter(|before| host.count_errors() > *before)?;
    host.last_error()
  });
  let status = if error.is_some() {
    ferrijs_test_runner::model::StepStatus::Failed
  } else {
    ferrijs_test_runner::model::StepStatus::Passed
  };
  host.close_step_now(
    step_id,
    ferrijs_test_runner::step::StepOutcome {
      status,
      error,
      annotations: Vec::new(),
    },
  );
}
