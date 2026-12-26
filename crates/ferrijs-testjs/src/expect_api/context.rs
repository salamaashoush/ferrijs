//! What `this` has in a matcher of a script's own, as jest's `matcher-utils` and Playwright's
//! `MatcherContext` have it.

#![expect(
  clippy::needless_pass_by_value,
  reason = "a native function is handed its call by value"
)]

use ferrijs_std::utils::native::{Call, Native, native};

use super::{Ctx, IntoJs, JsLive, LiveValue, Object, Value, describe};

/// `this.equals(a, b, customTesters?, strictCheck?)`: how `toEqual` compares, or
/// `toStrictEqual`. Playwright's refuses to run. Testers of the caller's own are not
/// asked: sets, maps and what can be gone over are compared as they are anyway.
pub(super) fn equals<'js>(call: Call<'_, 'js>) -> rquickjs::Result<Value<'js>> {
  let ctx = call.ctx();
  let is_strict = call.count() > 3 && call.arg_ref(3).is_true();
  let mode = if is_strict {
    ferrijs_expect::EqualityMode::Strict
  } else {
    ferrijs_expect::EqualityMode::Loose
  };
  let (a, b) = (JsLive::new(ctx, call.arg(0)), JsLive::new(ctx, call.arg(1)));
  call.answer(ferrijs_expect::equals(&a, &b, mode, None)?)
}

fn shown<'js>(call: Call<'_, 'js>) -> rquickjs::Result<Value<'js>> {
  describe(call.ctx(), call.arg(0)).into_js(call.ctx())
}

/// `matcherHint(name, received?, expected?, { comment, isNot, promise, secondArgument })`
fn matcher_hint<'js>(call: Call<'_, 'js>) -> rquickjs::Result<Value<'js>> {
  let part = |at: usize, or: &str| -> rquickjs::Result<String> {
    if call.count() > at && !call.arg_ref(at).is_undefined() {
      Ok(call.arg(at).get::<rquickjs::Coerced<String>>()?.0)
    } else {
      Ok(or.to_owned())
    }
  };
  let options = call.arg(3).into_object();
  let option = |name: &str| -> rquickjs::Result<Option<String>> {
    let Some(value) = options
      .as_ref()
      .map(|options| options.get::<_, Value<'js>>(name))
      .transpose()?
    else {
      return Ok(None);
    };
    Ok(
      value
        .as_string()
        .map(rquickjs::String::to_string)
        .transpose()?
        .filter(|text| !text.is_empty()),
    )
  };
  let mut hint = match part(1, "received")? {
    received if received.is_empty() => String::new(),
    received => format!("expect({received})"),
  };
  if let Some(promise) = option("promise")? {
    hint = format!("{hint}.{promise}");
  }
  let is_not = options
    .as_ref()
    .map(|options| options.get::<_, Value<'js>>("isNot"))
    .transpose()?;
  if is_not.and_then(|is_not| is_not.as_bool()) == Some(true) {
    hint.push_str(".not");
  }
  let name = part(0, "")?;
  let expected = part(2, "expected")?;
  let second = option("secondArgument")?.map_or_default(|second| format!(", {second}"));
  let comment = option("comment")?.map_or_default(|comment| format!(" // {comment}"));
  let name = name.trim_start_matches('.');
  format!("{hint}.{name}({expected}{second}){comment}").into_js(call.ctx())
}

/// `diff(expected, received)`, line by line.
fn diff<'js>(call: Call<'_, 'js>) -> rquickjs::Result<Value<'js>> {
  let ctx = call.ctx();
  let (expected, received) = (JsLive::new(ctx, call.arg(0)), JsLive::new(ctx, call.arg(1)));
  let lines = |value: &JsLive<'_, 'js>| {
    let as_json = || value.as_json().filter(|json| json.is_object() || json.is_array());
    let text = value
      .text()
      .or_else(|| as_json().map(|json| ferrijs_expect::pretty_json(&json)));
    text.unwrap_or_else(|| value.describe())
  };
  let (expected, received) = (lines(&expected), lines(&received));
  if expected == received {
    return "Compared values have no visual difference.".into_js(ctx);
  }
  let diff = ferrijs_expect::unified_diff(&expected, &received);
  format!("- Expected\n+ Received\n\n{diff}").into_js(ctx)
}

/// `printWithType(name, value, print)`
fn print_with_type<'js>(call: Call<'_, 'js>) -> rquickjs::Result<Value<'js>> {
  let ctx = call.ctx();
  let name = call.arg(0).get::<rquickjs::Coerced<String>>()?.0;
  let value = call.arg(1);
  let kind = JsLive::new(ctx, value.clone()).js_type();
  let shown = describe(ctx, value);
  let has_type = if kind.is_nullish() {
    String::new()
  } else {
    format!("{name} has type:  {}\n", kind.name())
  };
  format!("{has_type}{name} has value: {shown}").into_js(ctx)
}

fn pluralize<'js>(call: Call<'_, 'js>) -> rquickjs::Result<Value<'js>> {
  const WORDS: [&str; 14] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve",
    "thirteen",
  ];
  let word = call.arg(0).get::<rquickjs::Coerced<String>>()?.0;
  let count = call.arg(1).get::<rquickjs::Coerced<f64>>()?.0;
  let named = WORDS
    .iter()
    .zip(0u8..)
    .find(|(_, at)| f64::from(*at).total_cmp(&count).is_eq());
  let count = named.map_or_else(|| count.to_string(), |(name, _)| (*name).to_owned());
  let more = if count == "one" { "" } else { "s" };
  format!("{count} {word}{more}").into_js(call.ctx())
}

/// `matcherErrorMessage(hint, generic, specific?)`
fn error_message<'js>(call: Call<'_, 'js>) -> rquickjs::Result<Value<'js>> {
  let part = |at: usize| call.arg(at).get::<rquickjs::Coerced<String>>().map(|text| text.0);
  let mut message = format!("{}\n\nMatcher error: {}", part(0)?, part(1)?);
  if call.count() > 2 && call.arg_ref(2).is_string() {
    message = format!("{message}\n\n{}", part(2)?);
  }
  message.into_js(call.ctx())
}

/// What a matcher writes its message with, as in jest's `matcher-utils`. There is no
/// color in what it answers: a reporter puts that in.
pub(super) fn matcher_utils<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  const UTILS: [(&str, i32, Native); 13] = [
    ("printReceived", 1, shown),
    ("printExpected", 1, shown),
    ("stringify", 1, shown),
    ("printWithType", 3, print_with_type),
    ("matcherHint", 4, matcher_hint),
    ("matcherErrorMessage", 3, error_message),
    ("diff", 2, diff),
    ("pluralize", 2, pluralize),
    ("EXPECTED_COLOR", 1, |call| Ok(call.arg(0))),
    ("RECEIVED_COLOR", 1, |call| Ok(call.arg(0))),
    ("INVERTED_COLOR", 1, |call| Ok(call.arg(0))),
    ("DIM_COLOR", 1, |call| Ok(call.arg(0))),
    ("BOLD_WEIGHT", 1, |call| Ok(call.arg(0))),
  ];
  let utils = Object::new(ctx.clone())?;
  for (name, length, run) in UTILS {
    utils.set(name, native(ctx, name, length, &[], run)?)?;
  }
  Ok(utils)
}
