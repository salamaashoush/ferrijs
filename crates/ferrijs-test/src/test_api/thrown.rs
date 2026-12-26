//! What test code threw, as reports have it.

use ferrijs::ScriptError;
use rquickjs::{Array, CaughtError, Ctx, Object, Value};

use crate::caught_to_script_error;

/// A failure of a test, a hook or a fixture.
#[derive(Debug)]
pub struct Thrown {
  pub error: ScriptError,
  /// The errors in an `AggregateError`, which Playwright reports after the one they are in.
  pub others: Vec<ScriptError>,
  /// `matcherResult.ariaSnapshot`, which an `expect` failure carries.
  pub aria_snapshot: Option<String>,
}

impl From<ScriptError> for Thrown {
  fn from(error: ScriptError) -> Self {
    Self {
      error,
      others: Vec::new(),
      aria_snapshot: None,
    }
  }
}

impl Thrown {
  /// What `caught` is, with `source` as the name of the code for an error that has none.
  #[must_use]
  pub fn caught(ctx: &Ctx<'_>, caught: CaughtError<'_>, source: &str) -> Self {
    let thrown = match &caught {
      CaughtError::Exception(exception) => Some(exception.as_object().clone()),
      CaughtError::Value(value) => value.as_object().cloned(),
      CaughtError::Error(_) => None,
    };
    let matcher_result = thrown
      .as_ref()
      .and_then(|error| error.get::<_, Object<'_>>("matcherResult").ok());
    let is_of_matcher = matcher_result.is_some();
    let aria_snapshot =
      matcher_result.and_then(|result| result.get::<_, Option<String>>("ariaSnapshot").ok().flatten());
    let mut others = Vec::new();
    if let Some(thrown) = &thrown
      && let Some(errors) = errors_in(thrown)
    {
      flatten(&errors, source, &mut vec![thrown.clone()], &mut others);
    }
    let mut error = caught_to_script_error(caught, source);
    if is_of_matcher && let Some(stack) = &mut error.stack {
      drop_native_frames(stack);
    }
    // A getter among what was looked at may have thrown.
    ctx.catch();
    Self {
      error,
      others,
      aria_snapshot,
    }
  }
}

/// A failure is of the line that calls `expect`, and not of what that does inside.
fn drop_native_frames(stack: &mut String) {
  let is_native = |line: &&str| line.trim_end().ends_with("(native)");
  let own: usize = stack.split_inclusive('\n').take_while(is_native).map(str::len).sum();
  if own < stack.len() {
    stack.drain(..own);
  }
}

fn errors_in<'js>(thrown: &Object<'js>) -> Option<Array<'js>> {
  if !thrown.is_error() {
    return None;
  }
  thrown.get::<_, Value<'js>>("errors").ok()?.into_array()
}

fn flatten<'js>(errors: &Array<'js>, source: &str, seen: &mut Vec<Object<'js>>, found: &mut Vec<ScriptError>) {
  for error in errors.iter::<Value<'js>>().flatten() {
    let inner = error.as_object().cloned();
    if inner.as_ref().is_some_and(|inner| seen.contains(inner)) {
      continue;
    }
    let caught = match error.clone().into_exception() {
      Some(exception) => CaughtError::Exception(exception),
      None => CaughtError::Value(error),
    };
    found.push(caught_to_script_error(caught, source));
    if let Some(inner) = inner
      && let Some(errors) = errors_in(&inner)
    {
      seen.push(inner);
      flatten(&errors, source, seen, found);
    }
  }
}
