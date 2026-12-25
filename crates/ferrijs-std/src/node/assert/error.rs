//! `AssertionError`, and how it says what differs, after Node 27's
//! `lib/internal/assert/{assertion_error,myers_diff}.js`.

use std::fmt::Write as _;

use rquickjs::object::Property;
use rquickjs::{Ctx, Object, Result, Value};

use super::kept;
use crate::node::check;
use crate::node::render::{Compact, Getters, Options, Printer, text_of};
use crate::node::util::diff::steps;
use crate::utils::native::{Native, apply};
use crate::utils::raw::Ref;

/// More lines alike than this in a row are not all shown.
const ALIKE: usize = 5;
/// A value printed at more length than this is cut, where it is not compared.
const LONG: usize = 512;

/// What went wrong, for an error to say.
pub(super) struct Failure<'js> {
  pub actual: Value<'js>,
  pub expected: Value<'js>,
  pub message: Option<String>,
  pub operator: String,
  /// Whether everything is to be shown, however long.
  pub full: bool,
}

fn printed<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<String> {
  let options = Options {
    depth: 1000,
    custom: false,
    max_array: usize::MAX,
    max_string: usize::MAX,
    compact: Compact::Levels(0),
    sorted: true,
    getters: Getters::All,
    ..Options::default()
  };
  Printer::new(ctx, options).print(value, 0)
}

fn headline(operator: &str) -> &str {
  match operator {
    "deepStrictEqual" => "Expected values to be strictly deep-equal:",
    "partialDeepStrictEqual" => "Expected values to be partially and strictly deep-equal:",
    "strictEqual" => "Expected values to be strictly equal:",
    "strictEqualObject" => "Expected \"actual\" to be reference-equal to \"expected\":",
    "deepEqual" => "Expected values to be loosely deep-equal:",
    "notDeepStrictEqual" => "Expected \"actual\" not to be strictly deep-equal to:",
    "notStrictEqual" => "Expected \"actual\" to be strictly unequal to:",
    "notStrictEqualObject" => "Expected \"actual\" not to be reference-equal to \"expected\":",
    "notDeepEqual" => "Expected \"actual\" not to be loosely deep-equal to:",
    "notIdentical" => "Values have same structure but are not reference-equal:",
    _ => "",
  }
}

/// Two that take a line each, one beside the other where they are short.
fn of_one_line<'js>(actual: (&Value<'js>, &str), expected: (&Value<'js>, &str)) -> String {
  const SHORT: usize = 12;
  const WIDTH: usize = 80;
  let ((one, shown), (other, wanted)) = (actual, expected);
  let units = |text: &str| text.encode_utf16().count();
  let all = units(shown) + units(wanted);
  let quotes = [one, other].iter().filter(|value| value.is_string()).count() * 2;
  let is_zero = |value: &Value<'js>| value.as_number() == Some(0.0);
  if all - quotes <= SHORT && !(is_zero(one) && is_zero(other)) {
    return format!("\n{shown} !== {wanted}");
  }
  let mut message = format!("+ actual - expected\n\n+ {shown}\n- {wanted}");
  if all <= WIDTH {
    let same = shown
      .chars()
      .zip(wanted.chars())
      .take_while(|(one, other)| one == other);
    let place = same.count();
    // The first few are seen at once.
    if place >= 3 && place < shown.chars().count() {
      message.push('\n');
      message.push_str(&" ".repeat(place + 2));
      message.push('^');
    }
  }
  message
}

/// The lines that differ, each with a sign, and some around them.
fn of_lines(actual: &[&str], expected: &[&str], commas: bool) -> (String, bool) {
  let same = |x: usize, y: usize| {
    let (one, other) = (actual[x], expected[y]);
    one == other || (commas && (one.strip_suffix(',') == Some(other) || other.strip_suffix(',') == Some(one)))
  };
  let Some(steps) = steps(actual.len(), expected.len(), same) else {
    // So different that there is no use in looking for what is alike.
    let all = |sign: &str, lines: &[&str]| {
      let signed: Vec<String> = lines.iter().map(|line| format!("{sign} {line}")).collect();
      signed.join("\n") + "\n"
    };
    return ((all("+", actual) + &all("-", expected)).trim_end().to_owned(), false);
  };
  let mut out = String::new();
  let mut is_cut = false;
  let mut alike: Vec<String> = Vec::new();
  let mut end = |out: &mut String, alike: &mut Vec<String>| {
    // What was left out so far, unless it is hardly more than what says so.
    let hidden = alike.len().saturating_sub(ALIKE);
    let from = match hidden {
      0 => alike.len(),
      1 | 2 => ALIKE,
      _ => {
        out.push_str("...\n");
        is_cut = true;
        alike.len() - 1
      },
    };
    for line in alike.drain(..).skip(from) {
      let _ = writeln!(out, "  {line}");
    }
  };
  let mut line_of_expected = 0;
  for (kind, at) in steps.into_iter().rev() {
    match kind {
      0 => {
        let mut line = actual[at];
        // The one with a comma, as there is more on one side.
        if commas && !line.ends_with(',') {
          line = expected[line_of_expected];
        }
        line_of_expected += 1;
        if alike.len() < ALIKE {
          let _ = writeln!(out, "  {line}");
        }
        alike.push(line.to_owned());
      },
      1 => {
        end(&mut out, &mut alike);
        let _ = writeln!(out, "+ {}", actual[at]);
      },
      _ => {
        end(&mut out, &mut alike);
        let _ = writeln!(out, "- {}", expected[at]);
        line_of_expected += 1;
      },
    }
  }
  (out.trim_end().to_owned(), is_cut)
}

fn is_reference(value: &Value<'_>) -> bool {
  value.is_object()
}

/// What an operator says that shows how the two differ.
fn difference<'js>(ctx: &Ctx<'js>, failure: &Failure<'js>) -> Result<String> {
  let (actual, expected) = (&failure.actual, &failure.expected);
  let mut operator = failure.operator.as_str();
  if operator == "strictEqual" && is_reference(actual) && is_reference(expected) {
    let both = actual.is_function() == expected.is_function();
    operator = if both { "strictEqualObject" } else { operator };
  }
  let (one, other) = (printed(ctx, actual)?, printed(ctx, expected)?);
  let (lines, wanted): (Vec<&str>, Vec<&str>) = (one.split('\n').collect(), other.split('\n').collect());
  let is_plain = |value: &Value<'js>| !value.is_object() || value.is_function();
  let mut header = "+ actual - expected";
  let mut is_cut = false;
  let body = if lines.len() == 1 && wanted.len() == 1 && (is_plain(actual) || is_plain(expected)) {
    let said = of_one_line((actual, &one), (expected, &other));
    if let Some(said) = said.strip_prefix("+ actual - expected\n") {
      said.to_owned()
    } else {
      header = "";
      said.trim_start_matches('\n').to_owned()
    }
  } else if one == other {
    operator = "notIdentical";
    header = "";
    if lines.len() > 50 && !failure.full {
      is_cut = true;
      format!("{}\n...}}", lines[..50].join("\n"))
    } else {
      one.clone()
    }
  } else {
    let (said, cut) = of_lines(&lines, &wanted, actual.is_object() && !actual.is_function());
    is_cut = cut;
    format!("\n{said}")
  };
  let said = failure.message.as_deref().filter(|message| !message.is_empty());
  let said = said.unwrap_or(headline(operator));
  let cut = if is_cut { "\n... Skipped lines" } else { "" };
  Ok(format!("{said}\n{header}{cut}\n{body}\n"))
}

fn cut(text: String, most: usize, full: bool) -> String {
  if full || text.chars().count() <= most {
    return text;
  }
  text.chars().take(most - 3).collect::<String>() + "..."
}

/// An error among what is compared, without the stack that is not.
fn without_stack<'js>(ctx: &Ctx<'js>, error: &Object<'js>) -> Result<Value<'js>> {
  let copy = Object::new_proto(ctx.clone(), error.get_prototype().as_ref())?;
  for pair in error.props::<Value<'js>, Value<'js>>() {
    let (name, value) = pair?;
    copy.set(name, value)?;
  }
  copy.prop("message", error.get::<_, Value<'js>>("message")?)?;
  let own = crate::utils::raw::Name::new(ctx, "cause")?;
  if Ref::of(error.as_value()).own(own.id())?.is_some() {
    let cause: Value<'js> = error.get("cause")?;
    let cause = match cause.as_object().filter(|_| cause.is_error()) {
      Some(cause) => without_stack(ctx, cause)?,
      None => cause,
    };
    copy.prop("cause", cause)?;
  }
  Ok(copy.into_value())
}

fn message<'js>(ctx: &Ctx<'js>, failure: &Failure<'js>) -> Result<String> {
  let operator = failure.operator.as_str();
  if matches!(operator, "deepStrictEqual" | "strictEqual" | "partialDeepStrictEqual") {
    return difference(ctx, failure);
  }
  if let Some(message) = &failure.message {
    return Ok(message.clone());
  }
  let shown = printed(ctx, &failure.actual)?;
  if matches!(operator, "notDeepStrictEqual" | "notStrictEqual") {
    let is_same = operator == "notStrictEqual" && is_reference(&failure.actual);
    let base = headline(if is_same { "notStrictEqualObject" } else { operator });
    let mut lines: Vec<&str> = shown.split('\n').collect();
    if lines.len() > 50 && !failure.full {
      lines.truncate(46);
      lines.push("...");
    }
    return Ok(match lines[..] {
      [line] if line.chars().count() > 5 => format!("{base}\n\n{line}"),
      [line] => format!("{base} {line}"),
      _ => format!("{base}\n\n{}\n", lines.join("\n")),
    });
  }
  let other = printed(ctx, &failure.expected)?;
  if operator == "notDeepEqual" && shown == other {
    let said = format!("{}\n\n{shown}", headline(operator));
    return Ok(cut(said, 1024, failure.full));
  }
  let (shown, other) = (cut(shown, LONG, failure.full), cut(other, LONG, failure.full));
  Ok(match operator {
    "deepEqual" => format!(
      "{}\n\n{shown}\n\nshould loosely deep-equal\n\n{other}",
      headline(operator)
    ),
    "notDeepEqual" => {
      format!("Expected values not to be loosely deep-equal:\n\n{shown}\n\nshould not loosely deep-equal\n\n{other}")
    },
    _ => format!("{shown} {operator} {other}"),
  })
}

/// One of the class `target`, which is called with `new`.
pub(super) fn made<'js>(
  ctx: &Ctx<'js>,
  target: &Value<'js>,
  mut failure: Failure<'js>,
  start: Option<&Value<'js>>,
) -> Result<Object<'js>> {
  let kept = kept(ctx)?;
  let both = [&failure.actual, &failure.expected];
  if failure.message.is_none() && both.iter().all(|value| value.is_error()) {
    if let Some(error) = failure.actual.as_object() {
      failure.actual = without_stack(ctx, error)?;
    }
    if let Some(error) = failure.expected.as_object() {
      failure.expected = without_stack(ctx, error)?;
    }
  }
  let said = rquickjs::String::from_str(ctx.clone(), &message(ctx, &failure)?)?.into_value();
  let error = Ref::of(kept.base.as_value()).construct_as(Ref::of(target), &[Ref::of(&said)])?;
  let error: Object<'js> = error.into_value(ctx).get()?;
  let is_generated = failure.message.as_deref().is_none_or(str::is_empty);
  error.set("generatedMessage", is_generated)?;
  let plain = |value: Value<'js>| Property::from(value).writable().configurable();
  let name = rquickjs::String::from_str(ctx.clone(), "AssertionError")?.into_value();
  error.prop("name", plain(name))?;
  error.set("code", "ERR_ASSERTION")?;
  error.set("actual", failure.actual)?;
  error.set("expected", failure.expected)?;
  if failure.operator.is_empty() {
    error.set("operator", rquickjs::Undefined)?;
  } else {
    error.set("operator", failure.operator)?;
  }
  error.set("diff", if failure.full { "full" } else { "simple" })?;
  // From where the script called, and not from in here.
  let capture: Value<'js> = kept.base.get("captureStackTrace")?;
  let start = start.filter(|start| start.is_function()).unwrap_or(target);
  apply(
    &capture,
    kept.base.as_value(),
    &[error.clone().into_value(), start.clone()],
  )?;
  let stack: Value<'js> = error.get("stack")?;
  if stack.is_string() {
    // The engine leaves out the line that says what it is.
    let mut whole = format!(
      "AssertionError [ERR_ASSERTION]: {}\n{}",
      text_of(&said)?,
      text_of(&stack)?
    );
    whole.truncate(whole.trim_end().len());
    error.prop(
      "stack",
      plain(rquickjs::String::from_str(ctx.clone(), &whole)?.into_value()),
    )?;
  }
  Ok(error)
}

/// `new AssertionError(options)`
pub(super) const NEW: Native = |call| {
  let ctx = call.ctx();
  let options = check::object(ctx, &call.arg(0), "options")?;
  let target = call.this();
  if !call.is_new()? {
    let message = "Class constructor AssertionError cannot be invoked without 'new'";
    return Err(rquickjs::Exception::throw_type(ctx, message));
  }
  let get = |name: &str| options.get::<_, Value<'_>>(name);
  let text = |value: Value<'_>| {
    if value.is_undefined() || value.is_null() {
      return Ok(None);
    }
    text_of(&value).map(Some)
  };
  let mut start = get("stackStartFn")?;
  if !start.is_function() {
    start = get("stackStartFunction")?;
  }
  let failure = Failure {
    actual: get("actual")?,
    expected: get("expected")?,
    message: text(get("message")?)?,
    operator: text(get("operator")?)?.unwrap_or_default(),
    full: text(get("diff")?)?.as_deref() == Some("full"),
  };
  let error = made(ctx, &target, failure, Some(&start))?;
  let details = get("details")?;
  if let Some(details) = details.as_array() {
    for name in ["actual", "expected", "operator"] {
      error.set(name, rquickjs::Undefined)?;
    }
    for (at, detail) in details.iter::<Object<'_>>().enumerate() {
      let detail = detail?;
      for (name, of) in [
        ("message", "message"),
        ("actual", "actual"),
        ("expected", "expected"),
        ("operator", "operator"),
        ("stack trace", "stack"),
      ] {
        error.set(format!("{name} {at}"), detail.get::<_, Value<'_>>(of)?)?;
      }
    }
  }
  Ok(error.into_value())
};

/// How it is printed: with what was compared no deeper than its first level, since
/// the message has the whole of it.
pub(super) const SHOW: Native = |call| {
  let ctx = call.ctx();
  let this: Object<'_> = call.this().get()?;
  let (actual, expected): (Value<'_>, Value<'_>) = (this.get("actual")?, this.get("expected")?);
  for (name, value) in [("actual", &actual), ("expected", &expected)] {
    if value.is_string() {
      let text = text_of(value)?;
      let lines: Vec<&str> = text.split('\n').collect();
      if lines.len() > 10 {
        this.set(name, lines[..10].join("\n") + "\n...")?;
      } else if text.encode_utf16().count() > LONG {
        let rest: Vec<u16> = text.encode_utf16().skip(LONG).collect();
        this.set(name, String::from_utf16_lossy(&rest) + "...")?;
      }
    }
  }
  let given = call.arg(1);
  let mut options = match given.as_object() {
    Some(given) => Options::read(given)?,
    None => Options::default(),
  };
  options.custom = false;
  options.depth = 0;
  let shown = Printer::new(ctx, options).print(this.as_value(), 0);
  this.set("actual", actual)?;
  this.set("expected", expected)?;
  call.answer(shown?)
};
