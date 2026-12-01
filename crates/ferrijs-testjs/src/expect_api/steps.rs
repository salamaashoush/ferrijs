use super::{
  Class, Ctx, ExpectJs, ExpectPollJs, Function, JsonValue, Object, Opt, Value, capture_stack, define_hidden, type_error,
};

// ── Matchers as steps ────────────────────────────────────────────────
//
// Playwright's `createMatchers` wraps every matcher, built-in and custom,
// in `callMatcherAsStep` (`matchers/expect.ts`): an `expect` step opens
// when the matcher is called and closes when it settles. The wrapper here
// is that, installed once over each matcher class's prototype; what the
// step is called and where it belongs are `ferrijs_test`'s rules.

/// Where the wrapper is kept, so a custom matcher installed per assertion
/// is wrapped the same way. Hidden, and not starting with `to`.
const MATCHER_STEP: &str = "_matcherStep";

/// `step(name, raw, nests)` returns `raw` run as a step. The raw matcher
/// stays reachable as `_rawMatcher`, for a caller whose matcher call is
/// part of a step already (`expect.poll` re-running it on each value).
const MATCHER_STEPS: &str = r"(begin, end) => {
  const message = error => (error !== null && typeof error === 'object' && 'message' in error)
    ? String(error.message) : String(error);
  return (name, raw, nests) => {
    const stepped = function (...args) {
      const step = begin(this, name, nests, args[0]);
      if (step === undefined) return raw.apply(this, args);
      let result;
      try {
        result = raw.apply(this, args);
      } catch (error) {
        end(step, message(error));
        throw error;
      }
      if (result !== null && typeof result === 'object' && typeof result.then === 'function') {
        return result.then(
          value => { end(step); return value; },
          error => { end(step, message(error)); throw error; });
      }
      end(step);
      return result;
    };
    Object.defineProperty(stepped, 'name', { value: name });
    Object.defineProperty(stepped, '_rawMatcher', { value: raw });
    return stepped;
  };
}";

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
  let begin = Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, this: Value<'js>, name: String, nests: bool, expected: Opt<Value<'js>>| {
      begin_matcher_step(&ctx, &this, name, nests, expected.0)
    },
  )?;
  let end = Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, step_id: String, error: Opt<Option<String>>| {
      end_matcher_step(&ctx, &step_id, error.0.flatten());
    },
  )?;
  let factory: Function<'js> = ctx.eval(MATCHER_STEPS)?;
  let step: Function<'js> = factory.call((begin, end))?;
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
      let stepped: Value<'js> = step.call((name.as_str(), raw, nests))?;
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
  let step = matcher_step_wrapper(ctx)?;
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
    let stepped: Value<'js> = step.call((name.as_str(), raw, nests))?;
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
  matcher: String,
  nests: bool,
  expected: Option<Value<'js>>,
) -> Option<String> {
  let host = super::optional_expect_host(ctx)?;
  // Playwright reports `JSON.parse(JSON.stringify(args[0]))`: a RegExp
  // reads as `{}`, a value JSON cannot hold as nothing at all.
  let expected = expected.and_then(|value| step_expected_json(ctx, value));
  let mut step = ferrijs_test::expect::ExpectStep {
    matcher,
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
      .push(ferrijs_test::step::StepFrame::Host { file, line, column });
  }
  let step_id = host.open_step_now(spec, nests)?;
  if step.is_soft
    && let Some(baselines) = ctx.userdata::<SoftBaselines>()
  {
    baselines.0.borrow_mut().insert(step_id.clone(), host.errors().len());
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
    let errors = host.errors();
    baseline.filter(|before| errors.len() > *before)?;
    errors.last().cloned()
  });
  let status = if error.is_some() {
    ferrijs_test::model::StepStatus::Failed
  } else {
    ferrijs_test::model::StepStatus::Passed
  };
  host.close_step_now(
    step_id,
    ferrijs_test::step::StepOutcome {
      status,
      error,
      annotations: Vec::new(),
    },
  );
}
