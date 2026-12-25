//! `node:assert`, after Node 27's `lib/assert.js`.

mod error;

use std::fmt::Write as _;
use std::rc::Rc;

use rquickjs::object::Property;
use rquickjs::{Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use super::deep_equal::{Mode, deep_equal, loose_equal, strict_equal};
use super::inspect::Inspector;
use super::render::{Options, Printer, text_of};
use super::util::types::{Class as Kind, class_of};
use super::{check, coded};
use crate::utils::native::{Call, Native, apply, caught, class, methods, native};
use crate::utils::routine;
use error::Failure;

/// What a realm that loaded the module keeps.
struct Kept<'js> {
  /// `Error`, and what extends it here.
  base: Object<'js>,
  error: Object<'js>,
  loose: Object<'js>,
  strict: Object<'js>,
  /// The symbol under which an `Assert` has its options.
  options: Value<'js>,
  /// `RegExp.prototype.exec`.
  exec: Value<'js>,
}

struct Loaded<'js>(Rc<Kept<'js>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

fn kept<'js>(ctx: &Ctx<'js>) -> Result<Rc<Kept<'js>>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(Rc::clone(&loaded.0));
  }
  Err(rquickjs::Exception::throw_internal(ctx, "node:assert is not loaded"))
}

/// The names [`assert_object`] sets, for a module's export list.
pub const ASSERT_MEMBERS: &[&str] = &[
  "Assert",
  "AssertionError",
  "deepEqual",
  "deepStrictEqual",
  "doesNotMatch",
  "doesNotReject",
  "doesNotThrow",
  "equal",
  "fail",
  "ifError",
  "match",
  "notDeepEqual",
  "notDeepStrictEqual",
  "notEqual",
  "notStrictEqual",
  "ok",
  "partialDeepStrictEqual",
  "rejects",
  "strict",
  "strictEqual",
  "throws",
];

fn shown(value: &Value<'_>) -> Result<String> {
  let mut out = String::new();
  Inspector::new(false).quoted().value(&mut out, value, 0)?;
  Ok(out)
}

/// The same with an object by its class alone.
fn named_only(value: &Value<'_>) -> Result<String> {
  let options = Options {
    closed: true,
    ..Options::default()
  };
  Printer::new(value.ctx(), options).print(value, 0)
}

/// An option of the `Assert` a method was called on, if it was on one.
fn option<'js>(call: &Call<'_, 'js>, name: &str) -> Result<Value<'js>> {
  let kept = kept(call.ctx())?;
  match call.this().as_object() {
    Some(this) => match this.get::<_, Value<'js>>(kept.options.clone())?.as_object() {
      Some(options) => options.get(name),
      None => call.undefined(),
    },
    None => call.undefined(),
  }
}

fn is_full(call: &Call<'_, '_>) -> Result<bool> {
  let diff = option(call, "diff")?;
  Ok(diff.is_string() && text_of(&diff)? == "full")
}

/// The function that a method is, which is the first a stack leaves out.
fn method<'js>(ctx: &Ctx<'js>, name: &str) -> Result<Value<'js>> {
  let kept = kept(ctx)?;
  match name {
    "assert" => Ok(kept.loose.clone().into_value()),
    "strict" => Ok(kept.strict.clone().into_value()),
    _ => kept.loose.get(name),
  }
}

/// Throw one that says what `failure` does.
fn throw<'js>(call: &Call<'_, 'js>, name: &str, failure: Failure<'js>, generated: Option<bool>) -> rquickjs::Error {
  let ctx = call.ctx();
  let made = (|| {
    let kept = kept(ctx)?;
    let made = error::made(ctx, kept.error.as_value(), failure, Some(&method(ctx, name)?))?;
    if let Some(generated) = generated {
      made.set("generatedMessage", generated)?;
    }
    rquickjs::Result::Ok(made.into_value())
  })();
  match made {
    Ok(error) => ctx.throw(error),
    Err(error) => error,
  }
}

/// What the message of an assertion comes to: text, with what is to be put into it,
/// an error to be thrown as it is, or a function that makes the text.
fn said<'js>(
  ctx: &Ctx<'js>,
  message: &[Value<'js>],
  actual: &Value<'js>,
  expected: &Value<'js>,
) -> Result<Option<String>> {
  let Some(first) = message.first() else {
    return Ok(None);
  };
  let ambiguous = |what: String| {
    let message =
      format!("The \"message\" argument is ambiguous. {what} has trailing arguments that would be ignored.");
    coded(ctx, "TypeError", "ERR_AMBIGUOUS_ARGUMENT", &message)
  };
  if first.is_string() {
    if message.len() == 1 {
      return text_of(first).map(Some);
    }
    let mut out = String::new();
    Inspector::new(false).args(&mut out, message)?;
    return Ok(Some(out));
  }
  if first.is_error() {
    if message.len() > 1 {
      let what = format!("The error message was passed as error object \"{}\"", text_of(first)?);
      return Err(ambiguous(what));
    }
    return Err(ctx.throw(first.clone()));
  }
  if let Some(function) = first.as_object().filter(|_| first.is_function()) {
    if message.len() > 1 {
      let name: Value<'js> = function.get("name")?;
      let name = if check::truthy(&name)? {
        text_of(&name)?
      } else {
        "anonymous".to_owned()
      };
      return Err(ambiguous(format!("The error message with function \"{name}\"")));
    }
    let nothing = Value::new_undefined(ctx.clone());
    return match apply(first, &nothing, &[actual.clone(), expected.clone()]) {
      Ok(made) if made.is_string() => text_of(&made).map(Some),
      Ok(_) => Ok(None),
      Err(error) => {
        // What goes wrong in there is not what the assertion is about.
        caught(ctx, error)?;
        Ok(None)
      },
    };
  }
  Err(check::invalid_type(
    ctx,
    "message",
    "one of type string or function",
    first,
  ))
}

fn both<'js>(call: &Call<'_, 'js>) -> Result<(Value<'js>, Value<'js>)> {
  if call.count() < 2 {
    return Err(check::missing(call.ctx(), &["actual", "expected"]));
  }
  Ok((call.arg(0), call.arg(1)))
}

/// Fail an assertion about two values, unless it `holds`.
fn compare<'js>(
  call: &Call<'_, 'js>,
  name: &str,
  operator: &str,
  holds: impl FnOnce(&Value<'js>, &Value<'js>) -> Result<bool>,
) -> Result<Value<'js>> {
  let (actual, expected) = both(call)?;
  if holds(&actual, &expected)? {
    return call.undefined();
  }
  let message = said(call.ctx(), &call.args(2), &actual, &expected)?;
  let failure = Failure {
    actual,
    expected,
    message,
    operator: operator.to_owned(),
    full: is_full(call)?,
  };
  Err(throw(call, name, failure, None))
}

fn strict_mode(call: &Call<'_, '_>) -> Result<Mode> {
  Ok(if check::truthy(&option(call, "skipPrototype")?)? {
    Mode::Structure
  } else {
    Mode::Strict
  })
}

/// Fail unless the first argument is something.
fn holds<'js>(call: &Call<'_, 'js>, name: &str) -> Result<Value<'js>> {
  let (ctx, value) = (call.ctx(), call.arg(0));
  if check::truthy(&value)? {
    return call.undefined();
  }
  let second = call.arg(1);
  let is_left_out = call.count() < 2 || second.is_undefined() || second.is_null();
  let expected = Value::new_bool(ctx.clone(), true);
  let message = if call.count() == 0 {
    Some("No value argument passed to `assert.ok()`".to_owned())
  } else if is_left_out {
    let asked = if name == "ok" { "assert.ok" } else { "assert" };
    Some(format!(
      "The expression evaluated to a falsy value:\n\n  {asked}({})\n",
      shown(&value)?
    ))
  } else {
    said(ctx, &call.args(1), &value, &expected)?
  };
  let failure = Failure {
    actual: value,
    expected,
    message,
    operator: "==".to_owned(),
    full: false,
  };
  Err(throw(call, name, failure, Some(is_left_out)))
}

const FAIL: Native = |call| {
  let message = call.arg(0);
  if message.is_error() {
    return Err(call.ctx().throw(message));
  }
  let is_left_out = message.is_undefined();
  let failure = Failure {
    actual: call.undefined()?,
    expected: call.undefined()?,
    message: Some(if is_left_out {
      "Failed".to_owned()
    } else {
      text_of(&message)?
    }),
    operator: "fail".to_owned(),
    full: is_full(&call)?,
  };
  Err(throw(&call, "fail", failure, is_left_out.then_some(true)))
};

// ---- what is thrown

fn is_regexp(ctx: &Ctx<'_>, value: &Value<'_>) -> bool {
  class_of(ctx, value.as_raw()) == Kind::RegExp
}

fn fits<'js>(ctx: &Ctx<'js>, regexp: &Value<'js>, text: &Value<'js>) -> Result<bool> {
  let found = apply(&kept(ctx)?.exec, regexp, std::slice::from_ref(text))?;
  Ok(!found.is_null())
}

/// `value instanceof class`, where the class has a prototype to go by.
fn is_instance<'js>(value: &Value<'js>, class: &Value<'js>) -> Result<bool> {
  let prototype: Value<'js> = class.get::<Object<'js>>()?.get("prototype")?;
  Ok(!prototype.is_undefined() && value.as_object().is_some_and(|value| value.is_instance_of(class)))
}

/// Whether a function is `Error` or extends it.
fn is_error_class<'js>(ctx: &Ctx<'js>, function: &Value<'js>) -> Result<bool> {
  let base = kept(ctx)?.base.clone();
  let mut line = function.as_object().and_then(Object::get_prototype);
  while let Some(one) = line {
    if one == base {
      return Ok(true);
    }
    line = one.get_prototype();
  }
  Ok(false)
}

/// The parts of an error that are compared, for the message to show no others.
fn parts<'js>(ctx: &Ctx<'js>, of: &Object<'js>, names: &[String], actual: Option<&Object<'js>>) -> Result<Value<'js>> {
  let class = native(ctx, "Comparison", 0, &[], |call| call.undefined())?;
  let prototype = Object::new(ctx.clone())?;
  prototype.prop("constructor", Property::from(class.clone()).writable().configurable())?;
  crate::utils::native::constructible(&class);
  class.prop("prototype", prototype.clone())?;
  let parts = Object::new_proto(ctx.clone(), Some(&prototype))?;
  for name in names {
    if !of.contains_key(name.as_str())? {
      continue;
    }
    let mut value: Value<'js> = of.get(name.as_str())?;
    if let Some(actual) = actual {
      let own: Value<'js> = actual.get(name.as_str())?;
      if own.is_string() && is_regexp(ctx, &value) && fits(ctx, &value, &own)? {
        value = own;
      }
    }
    parts.set(name.as_str(), value)?;
  }
  Ok(parts.into_value())
}

/// What an assertion about what is thrown was asked for.
struct Asked<'a, 'c, 'js> {
  call: &'a Call<'c, 'js>,
  /// The method, which is the operator as well.
  name: &'static str,
  error: Value<'js>,
  message: Value<'js>,
  full: bool,
}

impl<'js> Asked<'_, '_, 'js> {
  fn fail(
    &self,
    actual: &Value<'js>,
    expected: &Value<'js>,
    message: Option<String>,
    generated: Option<bool>,
  ) -> rquickjs::Error {
    let failure = Failure {
      actual: actual.clone(),
      expected: expected.clone(),
      message,
      operator: self.name.to_owned(),
      full: self.full,
    };
    throw(self.call, self.name, failure, generated)
  }

  fn has_message(&self) -> Result<bool> {
    check::truthy(&self.message)
  }

  fn own_message(&self) -> Result<Option<String>> {
    if self.has_message()? {
      said(
        self.call.ctx(),
        std::slice::from_ref(&self.message),
        &self.error,
        &self.error,
      )
    } else {
      Ok(None)
    }
  }

  /// Whether `actual` is the error that was expected; it fails if it is not.
  fn judge(&self, actual: &Value<'js>) -> Result<()> {
    let ctx = self.call.ctx();
    let expected = &self.error;
    let made = |message: String| -> Result<rquickjs::Error> {
      let own = self.own_message()?;
      let is_generated = own.is_none();
      Ok(self.fail(actual, expected, own.or(Some(message)), Some(is_generated)))
    };
    if expected.is_function() {
      if is_instance(actual, expected)? {
        return Ok(());
      }
      let name: Value<'js> = expected.get::<Object<'js>>()?.get("name")?;
      let name = if name.is_string() {
        text_of(&name)?
      } else {
        String::new()
      };
      if is_error_class(ctx, expected)? {
        let mut message = format!("The error is expected to be an instance of \"{name}\". Received ");
        if let Some(error) = actual.as_object().filter(|_| actual.is_error()) {
          let class: Value<'js> = error.get("constructor")?;
          let mut own: Value<'js> = match class.as_object() {
            Some(class) => class.get("name")?,
            None => error.get("name")?,
          };
          if !check::truthy(&own)? {
            own = error.get("name")?;
          }
          let own = text_of(&own)?;
          if own == name {
            message.push_str("an error with identical name but a different prototype.");
          } else {
            let _ = write!(message, "\"{own}\"");
          }
          let said: Value<'js> = error.get("message")?;
          if check::truthy(&said)? {
            let _ = write!(message, "\n\nError message:\n\n{}", text_of(&said)?);
          }
        } else {
          let _ = write!(message, "\"{}\"", named_only(actual)?);
        }
        return Err(made(message)?);
      }
      let nothing = Object::new(ctx.clone())?.into_value();
      let answer = apply(expected, &nothing, std::slice::from_ref(actual))?;
      if answer.as_bool() == Some(true) {
        return Ok(());
      }
      let name = if name.is_empty() { name } else { format!("\"{name}\" ") };
      let answer = shown(&answer)?;
      let mut message = format!("The {name}validation function is expected to return \"true\". Received {answer}");
      if actual.is_error() {
        let _ = write!(message, "\n\nCaught error:\n\n{}", text_of(actual)?);
      }
      return Err(made(message)?);
    }
    if is_regexp(ctx, expected) {
      let text = text_of(actual)?.into_js(ctx)?;
      if fits(ctx, expected, &text)? {
        return Ok(());
      }
      let message = format!(
        "The input did not match the regular expression {}. Input:\n\n{}\n",
        shown(expected)?,
        shown(&text)?
      );
      return Err(made(message)?);
    }
    let Some(object) = actual.as_object().filter(|_| !actual.is_function()) else {
      let failure = Failure {
        actual: actual.clone(),
        expected: expected.clone(),
        message: self.own_message()?,
        operator: "deepStrictEqual".to_owned(),
        full: self.full,
      };
      return Err(self.renamed(failure, None));
    };
    self.judge_parts(actual, object, &expected.get()?)
  }

  /// An error that compares as `deepStrictEqual` does and goes by the method.
  fn renamed(&self, failure: Failure<'js>, both: Option<[&Value<'js>; 2]>) -> rquickjs::Error {
    let ctx = self.call.ctx();
    let made = (|| {
      let kept = kept(ctx)?;
      let start = method(ctx, self.name)?;
      let error = error::made(ctx, kept.error.as_value(), failure, Some(&start))?;
      if let Some([actual, expected]) = both {
        error.set("actual", actual.clone())?;
        error.set("expected", expected.clone())?;
      }
      error.set("operator", self.name)?;
      rquickjs::Result::Ok(error.into_value())
    })();
    match made {
      Ok(error) => ctx.throw(error),
      Err(error) => error,
    }
  }

  fn judge_parts(&self, actual: &Value<'js>, object: &Object<'js>, expected: &Object<'js>) -> Result<()> {
    let ctx = self.call.ctx();
    let mut names = expected.keys::<String>().collect::<Result<Vec<_>>>()?;
    if expected.is_instance_of(&kept(ctx)?.base) {
      names.extend(["name".to_owned(), "message".to_owned()]);
    } else if names.is_empty() {
      let reason = "may not be an empty object";
      return Err(check::invalid_value(
        ctx,
        "TypeError",
        "error",
        expected.as_value(),
        reason,
      ));
    }
    for name in &names {
      let (own, wanted): (Value<'js>, Value<'js>) = (object.get(name.as_str())?, expected.get(name.as_str())?);
      if own.is_string() && is_regexp(ctx, &wanted) && fits(ctx, &wanted, &own)? {
        continue;
      }
      if object.contains_key(name.as_str())? && deep_equal(&own, &wanted, Mode::Strict)? {
        continue;
      }
      if let Some(message) = self.own_message()? {
        return Err(self.fail(actual, expected.as_value(), Some(message), None));
      }
      let failure = Failure {
        actual: parts(ctx, object, &names, None)?,
        expected: parts(ctx, expected, &names, Some(object))?,
        message: None,
        operator: "deepStrictEqual".to_owned(),
        full: self.full,
      };
      return Err(self.renamed(failure, Some([actual, expected.as_value()])));
    }
    Ok(())
  }
}

/// `(what, error, message)`, where the message may stand in for the error, about
/// what was `thrown`, if anything was.
fn expects<'js>(call: &Call<'_, 'js>, name: &'static str, thrown: Option<&Value<'js>>) -> Result<()> {
  let ctx = call.ctx();
  let (mut error, mut message) = (call.arg(1), call.arg(2));
  let expected = "of type function or an instance of Error, RegExp, or Object";
  if error.is_string() {
    if call.count() > 2 {
      return Err(check::invalid_type(ctx, "error", expected, &error));
    }
    let same = |value: &Value<'js>| strict_equal(value, &error);
    let ambiguous = match thrown.map(|thrown| (thrown, thrown.as_object())) {
      Some((_, Some(object))) if same(&object.get("message")?) => {
        let said: Value<'js> = object.get("message")?;
        Some(format!(
          "The error message \"{}\" is identical to the message.",
          text_of(&said)?
        ))
      },
      Some((thrown, None)) if same(thrown) => Some(format!(
        "The error \"{}\" is identical to the message.",
        text_of(thrown)?
      )),
      _ => None,
    };
    if let Some(what) = ambiguous {
      let message = format!("The \"error/message\" argument is ambiguous. {what}");
      return Err(coded(ctx, "TypeError", "ERR_AMBIGUOUS_ARGUMENT", &message));
    }
    message = std::mem::replace(&mut error, call.undefined()?);
  } else if !error.is_undefined() && !error.is_null() && !error.is_object() {
    return Err(check::invalid_type(ctx, "error", expected, &error));
  }
  let asked = Asked {
    call,
    name,
    error,
    message,
    full: is_full(call)?,
  };
  let Some(thrown) = thrown else {
    let mut details = String::new();
    if let Some(error) = asked.error.as_object() {
      let name: Value<'js> = error.get("name")?;
      if check::truthy(&name)? {
        details = format!(" ({})", text_of(&name)?);
      }
    }
    if asked.has_message()? {
      let _ = write!(details, ": {}", text_of(&asked.message)?);
    } else {
      details.push('.');
    }
    let kind = if name == "rejects" { "rejection" } else { "exception" };
    let said = format!("Missing expected {kind}{details}");
    return Err(asked.fail(&call.undefined()?, &asked.error, Some(said), None));
  };
  if check::truthy(&asked.error)? {
    asked.judge(thrown)
  } else {
    Ok(())
  }
}

/// `(what, error, message)` for what is not to be thrown.
fn unwanted<'js>(call: &Call<'_, 'js>, name: &'static str, thrown: Option<&Value<'js>>) -> Result<()> {
  let ctx = call.ctx();
  let Some(thrown) = thrown else {
    return Ok(());
  };
  let (mut error, mut message) = (call.arg(1), call.arg(2));
  if error.is_string() {
    message = std::mem::replace(&mut error, call.undefined()?);
  }
  let is_that = if !check::truthy(&error)? {
    true
  } else if is_regexp(ctx, &error) {
    fits(ctx, &error, &text_of(thrown)?.into_js(ctx)?)?
  } else if !error.is_function() {
    let expected = "of type function or an instance of RegExp";
    return Err(check::invalid_type(ctx, "expected", expected, &error));
  } else if is_instance(thrown, &error)? {
    true
  } else if is_error_class(ctx, &error)? {
    false
  } else {
    let nothing = Object::new(ctx.clone())?.into_value();
    apply(&error, &nothing, std::slice::from_ref(thrown))?.as_bool() == Some(true)
  };
  if !is_that {
    return Err(ctx.throw(thrown.clone()));
  }
  let details = if check::truthy(&message)? {
    format!(": {}", text_of(&message)?)
  } else {
    ".".to_owned()
  };
  let kind = if name == "doesNotReject" {
    "rejection"
  } else {
    "exception"
  };
  let own = match thrown.as_object() {
    Some(object) => text_of(&object.get("message")?)?,
    None => "undefined".to_owned(),
  };
  let said = format!("Got unwanted {kind}{details}\nActual message: \"{own}\"");
  let asked = Asked {
    call,
    name,
    error,
    message,
    full: is_full(call)?,
  };
  Err(asked.fail(thrown, &asked.error, Some(said), None))
}

/// What a function throws when it is called, if it does.
fn thrown_by<'js>(ctx: &Ctx<'js>, function: &Value<'js>) -> Result<Option<Value<'js>>> {
  check::function(ctx, function, "fn")?;
  match apply(function, &Value::new_undefined(ctx.clone()), &[]) {
    Ok(_) => Ok(None),
    Err(error) => caught(ctx, error).map(Some),
  }
}

/// A promise, or what has its `then` and `catch`.
fn is_promise(value: &Value<'_>) -> Result<bool> {
  if value.is_promise() {
    return Ok(true);
  }
  let Some(object) = value.as_object().filter(|_| !value.is_function()) else {
    return Ok(false);
  };
  let is_method = |name: &str| object.get::<_, Value<'_>>(name).map(|method| method.is_function());
  Ok(is_method("then")? && is_method("catch")?)
}

/// The promise to wait for: what was given, or what a function that was answers.
fn promise_of<'js>(ctx: &Ctx<'js>, given: Value<'js>) -> Result<Value<'js>> {
  if given.is_function() {
    let answer = apply(&given, &Value::new_undefined(ctx.clone()), &[])?;
    if is_promise(&answer)? {
      return Ok(answer);
    }
    let received = super::path::received(ctx, &answer);
    let message =
      format!("Expected instance of Promise to be returned from the \"promiseFn\" function but got {received}.");
    return Err(coded(ctx, "TypeError", "ERR_INVALID_RETURN_VALUE", &message));
  }
  if is_promise(&given)? {
    return Ok(given);
  }
  let expected = "of type function or an instance of Promise";
  Err(check::invalid_type(ctx, "promiseFn", expected, &given))
}

type Judge = for<'a, 'c, 'js> fn(&'a Call<'c, 'js>, &'static str, Option<&'a Value<'js>>) -> Result<()>;

/// The same about what a promise is rejected with, once it is. The rest is done in
/// a function of its own, which is passed what this was.
fn later<'js>(call: &Call<'_, 'js>, judge: Native) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (promise, resolve, reject) = rquickjs::Promise::new(ctx)?;
  let judge = native(ctx, "", 4, &[], judge)?.into_value();
  let (this, args) = (call.this(), call.args(0));
  let own = ctx.clone();
  routine::start(ctx, async move {
    let done = async {
      let waited = promise_of(
        &own,
        args
          .first()
          .cloned()
          .unwrap_or_else(|| Value::new_undefined(own.clone())),
      )?;
      let thrown = match routine::settle(waited).await {
        Ok(_) => Vec::new(),
        Err(error) => vec![caught(&own, error)?],
      };
      // Whether it was rejected, and with what, and then the arguments as they were.
      let mut all = vec![Value::new_bool(own.clone(), !thrown.is_empty())];
      all.push(
        thrown
          .into_iter()
          .next()
          .unwrap_or_else(|| Value::new_undefined(own.clone())),
      );
      all.extend(args);
      apply(&judge, &this, &all)
    };
    let told = match done.await {
      Ok(value) => resolve.call::<_, ()>((value,)),
      Err(error) => caught(&own, error).and_then(|error| reject.call::<_, ()>((error,))),
    };
    if let Err(error) = told {
      crate::uncaught::report_error(&own, &error);
    }
  });
  promise.into_js(ctx)
}

fn judged<'js>(call: &Call<'_, 'js>, name: &'static str, judge: Judge) -> Result<Value<'js>> {
  let thrown = call.arg(1);
  let was_thrown = call.arg(0).as_bool() == Some(true);
  judge(&call.after(2), name, was_thrown.then_some(&thrown))?;
  call.undefined()
}

const IF_ERROR: Native = |call| {
  let ctx = call.ctx();
  let error = call.arg(0);
  if error.is_undefined() || error.is_null() {
    return call.undefined();
  }
  let mut message = "ifError got unwanted exception: ".to_owned();
  let own = match error.as_object() {
    Some(object) => object.get("message")?,
    None => call.undefined()?,
  };
  if let Some(object) = error.as_object().filter(|_| own.is_string()) {
    let said = text_of(&own)?;
    let class = crate::node::async_context::constructor_of(object)?;
    match class.as_object().filter(|_| said.is_empty()) {
      Some(class) => message.push_str(&text_of(&class.get("name")?)?),
      None => message.push_str(&said),
    }
  } else {
    message.push_str(&shown(&error)?);
  }
  let failure = Failure {
    actual: error.clone(),
    expected: Value::new_null(ctx.clone()),
    message: Some(message),
    operator: "ifError".to_owned(),
    full: is_full(&call)?,
  };
  let kept = kept(ctx)?;
  let made = error::made(ctx, kept.error.as_value(), failure, Some(&method(ctx, "ifError")?))?;
  // Where it came from is of more interest than where it was looked at.
  if let Some(from) = error.as_object() {
    let from: Value<'_> = from.get("stack")?;
    if from.is_string() {
      let (from, own) = (text_of(&from)?, text_of(&made.get("stack")?)?);
      let is_frame = |line: &&str| line.trim_start().starts_with("at ");
      let frames: Vec<&str> = from.lines().filter(is_frame).collect();
      let own: Vec<&str> = own.lines().take_while(|line| !frames.contains(line)).collect();
      if !frames.is_empty() {
        let whole = [own, frames].concat().join("\n");
        made.prop("stack", Property::from(whole).writable().configurable())?;
      }
    }
  }
  Err(ctx.throw(made.into_value()))
};

fn matches<'js>(call: &Call<'_, 'js>, name: &str, wanted: bool) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (text, regexp) = (call.arg(0), call.arg(1));
  if !is_regexp(ctx, &regexp) {
    return Err(check::invalid_type(ctx, "regexp", "an instance of RegExp", &regexp));
  }
  if text.is_string() && fits(ctx, &regexp, &text)? == wanted {
    return call.undefined();
  }
  let given = call.args(2);
  let mut message = said(ctx, &given, &text, &regexp)?;
  if message.as_deref().is_none_or(str::is_empty) {
    message = Some(if text.is_string() {
      let how = if wanted {
        "The input did not match"
      } else {
        "The input was expected to not match"
      };
      format!(
        "{how} the regular expression {}. Input:\n\n{}\n",
        shown(&regexp)?,
        shown(&text)?
      )
    } else {
      let kind = text.type_of();
      let kind = match kind {
        rquickjs::Type::Undefined => "undefined",
        rquickjs::Type::Bool => "boolean",
        rquickjs::Type::Int | rquickjs::Type::Float => "number",
        rquickjs::Type::BigInt => "bigint",
        rquickjs::Type::Symbol => "symbol",
        _ if text.is_function() => "function",
        _ => "object",
      };
      format!(
        "The \"string\" argument must be of type string. Received type {kind} ({})",
        shown(&text)?
      )
    });
  }
  let failure = Failure {
    actual: text,
    expected: regexp,
    message,
    operator: name.to_owned(),
    full: is_full(call)?,
  };
  Err(throw(call, name, failure, Some(given.is_empty())))
}

const METHODS: &[(&str, i32, Native)] = &[
  ("ok", 0, |call| holds(&call, "ok")),
  ("fail", 1, FAIL),
  ("equal", 2, |call| compare(&call, "equal", "==", loose_equal)),
  ("notEqual", 2, |call| {
    compare(&call, "notEqual", "!=", |one, other| Ok(!loose_equal(one, other)?))
  }),
  ("deepEqual", 2, |call| {
    compare(&call, "deepEqual", "deepEqual", |one, other| {
      deep_equal(one, other, Mode::Loose)
    })
  }),
  ("notDeepEqual", 2, |call| {
    compare(&call, "notDeepEqual", "notDeepEqual", |one, other| {
      Ok(!deep_equal(one, other, Mode::Loose)?)
    })
  }),
  ("deepStrictEqual", 2, |call| {
    let mode = strict_mode(&call)?;
    compare(&call, "deepStrictEqual", "deepStrictEqual", |one, other| {
      deep_equal(one, other, mode)
    })
  }),
  ("notDeepStrictEqual", 2, |call| {
    let mode = strict_mode(&call)?;
    compare(&call, "notDeepStrictEqual", "notDeepStrictEqual", |one, other| {
      Ok(!deep_equal(one, other, mode)?)
    })
  }),
  ("strictEqual", 2, |call| {
    compare(&call, "strictEqual", "strictEqual", |one, other| {
      Ok(strict_equal(one, other))
    })
  }),
  ("notStrictEqual", 2, |call| {
    compare(&call, "notStrictEqual", "notStrictEqual", |one, other| {
      Ok(!strict_equal(one, other))
    })
  }),
  ("partialDeepStrictEqual", 2, |call| {
    compare(
      &call,
      "partialDeepStrictEqual",
      "partialDeepStrictEqual",
      |one, other| deep_equal(one, other, Mode::Partial),
    )
  }),
  ("match", 2, |call| matches(&call, "match", true)),
  ("doesNotMatch", 2, |call| matches(&call, "doesNotMatch", false)),
  ("throws", 1, |call| {
    let thrown = thrown_by(call.ctx(), &call.arg(0))?;
    expects(&call, "throws", thrown.as_ref())?;
    call.undefined()
  }),
  ("rejects", 1, |call| {
    later(&call, |call| judged(&call, "rejects", expects))
  }),
  ("doesNotThrow", 1, |call| {
    let thrown = thrown_by(call.ctx(), &call.arg(0))?;
    unwanted(&call, "doesNotThrow", thrown.as_ref())?;
    call.undefined()
  }),
  ("doesNotReject", 1, |call| {
    later(&call, |call| judged(&call, "doesNotReject", unwanted))
  }),
  ("ifError", 1, IF_ERROR),
];

/// What is strict under another name, where everything is.
const STRICT: &[(&str, &str)] = &[
  ("equal", "strictEqual"),
  ("deepEqual", "deepStrictEqual"),
  ("notEqual", "notStrictEqual"),
  ("notDeepEqual", "notDeepStrictEqual"),
];

const ASSERT: Native = |call| {
  let ctx = call.ctx();
  let prototype: Object<'_> = call.held_as(0)?;
  if !call.is_new()? {
    let message = "Class constructor Assert cannot be invoked without `new`";
    return Err(coded(ctx, "TypeError", "ERR_CONSTRUCT_CALL_REQUIRED", message));
  }
  let kept = kept(ctx)?;
  let this = call.made(&prototype)?;
  let this = this.ok_or_else(|| rquickjs::Exception::throw_type(ctx, "Illegal invocation"))?;
  let options = Object::new_proto(ctx.clone(), None)?;
  options.set("strict", true)?;
  options.set("skipPrototype", false)?;
  crate::utils::native::assign(&options, &call.arg(0))?;
  let diff: Value<'_> = options.get("diff")?;
  if !diff.is_undefined() {
    let known = diff.is_string() && matches!(text_of(&diff)?.as_str(), "simple" | "full");
    if !known {
      let reason = "must be one of: 'simple', 'full'";
      return Err(check::invalid_value(ctx, "TypeError", "options.diff", &diff, reason));
    }
  }
  this.set("AssertionError", kept.error.clone())?;
  this.prop(kept.options.clone(), options.clone())?;
  if check::truthy(&options.get("strict")?)? {
    for (name, strict) in STRICT {
      this.set(*name, this.get::<_, Value<'_>>(*strict)?)?;
    }
  }
  Ok(this.into_value())
};

fn load<'js>(ctx: &Ctx<'js>) -> Result<Rc<Kept<'js>>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(Rc::clone(&loaded.0));
  }
  let globals = ctx.globals();
  let base: Object<'js> = globals.get("Error")?;
  let regexp: Object<'js> = globals.get::<_, Object<'js>>("RegExp")?.get("prototype")?;
  let shape = Object::new_proto(ctx.clone(), Some(&base.get("prototype")?))?;
  let error = class(ctx, "AssertionError", 1, &shape, &[], error::NEW)?;
  let plain = |value: Value<'js>| Property::from(value).writable().configurable();
  shape.prop("constructor", plain(error.clone().into_value()))?;
  methods(
    &shape,
    false,
    &[("toString", 0, |call| {
      let this: Object<'_> = call.this().get()?;
      let part = |name: &str| text_of(&this.get(name)?);
      call.answer(format!("{} [{}]: {}", part("name")?, part("code")?, part("message")?))
    })],
  )?;
  let symbols: Object<'js> = globals.get("Symbol")?;
  let shown: Value<'js> = symbols
    .get::<_, rquickjs::Function<'js>>("for")?
    .call(("nodejs.util.inspect.custom",))?;
  shape.prop(
    shown,
    plain(native(ctx, "[nodejs.util.inspect.custom]", 2, &[], error::SHOW)?.into_value()),
  )?;
  let error: Object<'js> = error.into_value().get()?;
  error.set_prototype(Some(&base))?;

  let prototype = Object::new(ctx.clone())?;
  methods(&prototype, true, METHODS)?;
  let assert = class(ctx, "Assert", 1, &prototype, &[], ASSERT)?.into_value();
  prototype.prop("constructor", plain(assert.clone()))?;

  let of_all = |name: &str, body: Native| -> Result<Object<'js>> {
    let object: Object<'js> = native(ctx, name, 0, &[], body)?.into_value().get()?;
    object.set("AssertionError", error.clone())?;
    for (name, ..) in METHODS {
      object.set(*name, prototype.get::<_, Value<'js>>(*name)?)?;
    }
    Ok(object)
  };
  let loose = of_all("assert", |call| holds(&call, "assert"))?;
  let strict = of_all("strict", |call| holds(&call, "strict"))?;
  for (name, own) in STRICT {
    strict.set(*name, prototype.get::<_, Value<'js>>(*own)?)?;
  }
  for object in [&strict, &loose] {
    object.set("strict", strict.clone())?;
    object.set("Assert", assert.clone())?;
  }

  let options: rquickjs::Function<'js> = symbols.into_value().get()?;
  let kept = Rc::new(Kept {
    exec: regexp.get("exec")?,
    options: options.call(("options",))?,
    base,
    error,
    loose,
    strict,
  });
  crate::utils::userdata::keep(ctx, Loaded(Rc::clone(&kept)));
  Ok(kept)
}

/// The `assert` module object: a callable that is `assert.ok`, carrying
/// every assertion as a property, plus `assert.strict`.
///
/// # Errors
///
/// Propagates the property writes it makes.
pub fn assert_object<'js>(ctx: &Ctx<'js>, strict_mode: bool) -> Result<Object<'js>> {
  let kept = load(ctx)?;
  Ok(if strict_mode {
    kept.strict.clone()
  } else {
    kept.loose.clone()
  })
}
