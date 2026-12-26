//! The one deep-equality engine, over live values.
//!
//! Ports jest's `equals` (the function Playwright's `toEqual` /
//! `toStrictEqual` / `toMatchObject` / `toContainEqual` /
//! `toHaveProperty` all call) onto [`LiveValue`], so a host that can
//! describe its values gets Playwright's equality rather than an
//! approximation of them:
//!
//! - `toEqual` is `equals(a, b, [iterableEquality])` — non-strict, so a
//!   key whose value is `undefined` counts as absent on BOTH sides.
//! - `toStrictEqual` adds `typeEquality` and `sparseArrayEquality` and
//!   sets strict, so `{a: undefined}` is not `{}`, an array hole is not
//!   an `undefined` element, and a class instance is not a literal with
//!   the same fields.
//! - `toMatchObject` adds `subsetEquality`: the expected side only has
//!   to be a subset, recursively.
//!
//! `serde_json::Value` implements [`LiveValue`] too, so a Rust caller
//! gets the same engine — degrading exactly where JSON has nothing to
//! say (no `undefined`, no `Map`, no identity).

use serde_json::Value as JsonValue;

use crate::asymmetric::Evaluator;
use crate::subject::{JsType, LiveValue, Shape};

/// Which of jest's tester sets to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
  /// `toEqual`: undefined-valued keys are absent, holes equal
  /// `undefined`, and the constructor is not compared.
  Loose,
  /// `toStrictEqual`.
  Strict,
  /// `toMatchObject`: the expected side is a subset.
  Subset,
}

impl Mode {
  fn strict(self) -> bool {
    self == Self::Strict
  }

  fn subset(self) -> bool {
    self == Self::Subset
  }
}

/// Deep equality of two live values.
///
/// # Errors
///
/// Propagates the host's error when reading either value throws (a getter or an iterator).
pub fn equals<V: LiveValue>(actual: &V, expected: &V, mode: Mode, ev: Evaluator<'_, V>) -> Result<bool, V::Error> {
  Comparison {
    mode,
    ev,
    within: Vec::new(),
  }
  .compare(actual, expected)
}

struct Comparison<'a, V: LiveValue> {
  mode: Mode,
  ev: Evaluator<'a, V>,
  /// The pairs of objects that are being compared, the innermost last.
  within: Vec<(u64, u64)>,
}

/// An object, that is: something with an identity and parts.
const fn has_parts(kind: JsType) -> bool {
  matches!(kind, JsType::Object | JsType::Array | JsType::Function)
}

impl<V: LiveValue> Comparison<'_, V> {
  fn compare(&mut self, actual: &V, expected: &V) -> Result<bool, V::Error> {
    let (found, wanted) = (actual.js_type(), expected.js_type());
    // An asymmetric matcher on either side decides on its own, before any
    // structural rule — that is what makes `expect.any(Number)` usable
    // anywhere a value can appear.
    if wanted == JsType::Object
      && let Some(asymmetric) = expected.asymmetric()
    {
      return asymmetric.matches_live(actual, self.ev);
    }
    if found == JsType::Object
      && let Some(asymmetric) = actual.asymmetric()
    {
      return asymmetric.matches_live(expected, self.ev);
    }
    if found != wanted {
      return Ok(false);
    }
    if !has_parts(found) {
      // `Object.is`, which is what jest's `equals` bottoms out in (so `NaN`
      // equals itself and `0` does not equal `-0`).
      return actual.same_value(expected);
    }
    let (Some(a), Some(b)) = (actual.ref_id(), expected.ref_id()) else {
      return self.structures(actual, expected);
    };
    if a == b {
      return Ok(true);
    }
    // Two circles are equal if they close at the same place.
    if let Some((x, y)) = self.within.iter().rev().find(|(x, y)| *x == a || *y == b) {
      return Ok(*x == a && *y == b);
    }
    actual.enter(self.within.len())?;
    self.within.push((a, b));
    let is_equal = self.structures(actual, expected);
    self.within.pop();
    is_equal
  }

  fn structures(&mut self, actual: &V, expected: &V) -> Result<bool, V::Error> {
    // `toStrictEqual`'s typeEquality: a class instance is not a literal
    // with the same fields.
    if self.mode.strict() && actual.class_name() != expected.class_name() {
      return Ok(false);
    }
    let wanted = expected.shape()?;
    // jest's `subsetEquality`, which `toMatchObject` tries before any
    // shape or class rule: an expected object with keys (not an Error, an
    // array or a Date) matches any object that has each of those keys,
    // read as JS reads them, through the prototype chain. That is how
    // `expect(error).toMatchObject({ code: 'FORBIDDEN' })` matches an
    // Error subclass carrying a `code`.
    if self.mode.subset()
      && let Shape::Object(wanted) = &wanted
    {
      for (key, wanted) in wanted {
        let Some(found) = actual.get_key(key)? else {
          return Ok(false);
        };
        if !self.compare(&found, wanted)? {
          return Ok(false);
        }
      }
      return Ok(true);
    }
    match (actual.shape()?, wanted) {
      (Shape::Function, Shape::Function) => actual.same_value(expected),
      // By their instant, which an invalid one has none of.
      (Shape::Date(a), Shape::Date(b)) => Ok(a.partial_cmp(&b) == Some(std::cmp::Ordering::Equal)),
      (Shape::RegExp { source: a, flags: x }, Shape::RegExp { source: b, flags: y }) => Ok(a == b && x == y),
      // By what they say alone. The class counts where the mode is strict.
      (Shape::Error { message: a, .. }, Shape::Error { message: b, .. }) | (Shape::Url(a), Shape::Url(b)) => Ok(a == b),
      (Shape::Bytes { class: x, bytes: a }, Shape::Bytes { class: y, bytes: b }) => Ok(x == y && a == b),
      (Shape::Boxed(a), Shape::Boxed(b)) => Ok(a.js_type() == b.js_type() && a.same_value(&b)?),
      (Shape::Array(a, more), Shape::Array(b, wanted)) => Ok(self.arrays(&a, &b)? && self.members(&more, &wanted)?),
      (Shape::Iterable(a, more), Shape::Iterable(b, wanted)) => {
        Ok(self.sequences(&a, &b)? && self.members(&more, &wanted)?)
      },
      (Shape::Object(a), Shape::Object(b)) => self.members(&a, &b),
      (Shape::Map(a), Shape::Map(b)) => self.unordered(&a, &b, |own, found, wanted| {
        Ok(own.compare(&found.0, &wanted.0)? && own.compare(&found.1, &wanted.1)?)
      }),
      (Shape::Set(a), Shape::Set(b)) => self.unordered(&a, &b, Self::compare),
      // Different shapes of the same `typeof` — a Map is not a plain
      // object, a Date is not an Error.
      _ => Ok(false),
    }
  }

  fn arrays(&mut self, a: &[Option<V>], b: &[Option<V>]) -> Result<bool, V::Error> {
    if a.len() != b.len() {
      return Ok(false);
    }
    for pair in a.iter().zip(b) {
      let is_same = match pair {
        (Some(x), Some(y)) => self.compare(x, y)?,
        (None, None) => true,
        // A hole. Strict mode (sparseArrayEquality) says a hole is not an
        // `undefined` element; loose mode treats them alike.
        (None, Some(value)) | (Some(value), None) => !self.mode.strict() && value.js_type() == JsType::Undefined,
      };
      if !is_same {
        return Ok(false);
      }
    }
    Ok(true)
  }

  fn sequences(&mut self, a: &[V], b: &[V]) -> Result<bool, V::Error> {
    if a.len() != b.len() {
      return Ok(false);
    }
    for (x, y) in a.iter().zip(b) {
      if !self.compare(x, y)? {
        return Ok(false);
      }
    }
    Ok(true)
  }

  /// The members of two objects, whichever order they are in.
  fn members(&mut self, a: &[(V::Key, V)], b: &[(V::Key, V)]) -> Result<bool, V::Error> {
    // jest's `hasKey` vs `hasDefinedKey`: outside strict mode a key whose
    // value is `undefined` counts as absent, on both sides.
    let is_strict = self.mode.strict();
    let counts = |value: &V| is_strict || value.js_type() != JsType::Undefined;
    let count = |members: &[(V::Key, V)]| members.iter().filter(|(_, value)| counts(value)).count();
    if !self.mode.subset() && count(a) != count(b) {
      return Ok(false);
    }
    for (at, (key, wanted)) in b.iter().enumerate() {
      // Objects made alike have their members in the same order.
      let same_place = a.get(at).filter(|(found, _)| found == key);
      let found = same_place.or_else(|| a.iter().find(|(found, _)| found == key));
      let is_same = match found {
        Some((_, found)) => self.compare(found, wanted)?,
        None => !counts(wanted),
      };
      if !is_same {
        return Ok(false);
      }
    }
    Ok(true)
  }

  /// Each of `b` has a partner in `a`, of which there are as many. A member of a set or
  /// a key of a map may be a structure itself, so there is no looking it up.
  fn unordered<T>(
    &mut self,
    a: &[T],
    b: &[T],
    mut is_same: impl FnMut(&mut Self, &T, &T) -> Result<bool, V::Error>,
  ) -> Result<bool, V::Error> {
    if a.len() != b.len() {
      return Ok(false);
    }
    let mut taken = vec![false; a.len()];
    'wanted: for (at, wanted) in b.iter().enumerate() {
      // What was put in in the same order is found at once.
      for index in (at..a.len()).chain(0..at) {
        if !taken[index] && is_same(self, &a[index], wanted)? {
          taken[index] = true;
          continue 'wanted;
        }
      }
      return Ok(false);
    }
    Ok(true)
  }
}

// ── serde_json, so a Rust caller runs the same engine ────────────────

/// A length as the JS number it stands for. A JS array's length is a `u32` and `QuickJS` caps a
/// string below that, so nothing a page hands over saturates.
fn js_length(len: usize) -> f64 {
  f64::from(u32::try_from(len).unwrap_or(u32::MAX))
}

impl LiveValue for JsonValue {
  /// JSON cannot fail to describe itself.
  type Error = std::convert::Infallible;
  type Key = String;

  fn js_type(&self) -> JsType {
    match self {
      Self::Null => JsType::Null,
      Self::Bool(_) => JsType::Boolean,
      Self::Number(_) => JsType::Number,
      Self::String(_) => JsType::String,
      Self::Array(_) => JsType::Array,
      Self::Object(_) => JsType::Object,
    }
  }

  fn same_value(&self, other: &Self) -> Result<bool, Self::Error> {
    Ok(match (self, other) {
      (Self::Number(a), Self::Number(b)) => match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => crate::asymmetric::float_bit_eq(x, y) || (x.is_nan() && y.is_nan()),
        _ => false,
      },
      // Structures have no identity in JSON; `equals` never reaches here
      // for them, and `toBe` on a Rust value is documented as structural.
      (a, b) => a == b,
    })
  }

  fn structurally_equal(&self, other: &Self) -> bool {
    crate::asymmetric::deep_equal(self, other)
  }

  fn truthy(&self) -> bool {
    match self {
      Self::Null => false,
      Self::Bool(b) => *b,
      Self::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
      Self::String(s) => !s.is_empty(),
      _ => true,
    }
  }

  fn number(&self) -> Option<f64> {
    self.as_f64()
  }

  fn text(&self) -> Option<String> {
    self.as_str().map(ToString::to_string)
  }

  fn length(&self) -> Result<Option<f64>, Self::Error> {
    Ok(match self {
      Self::Array(a) => Some(js_length(a.len())),
      Self::String(s) => Some(js_length(s.encode_utf16().count())),
      _ => None,
    })
  }

  fn spread(&self) -> Result<Option<Vec<Self>>, Self::Error> {
    Ok(match self {
      Self::Array(a) => Some(a.clone()),
      _ => None,
    })
  }

  fn instance_of(&self, _ctor: &Self) -> Result<bool, Self::Error> {
    // JSON has no constructors to test against.
    Ok(false)
  }

  fn describe(&self) -> String {
    crate::asymmetric::json_short(self)
  }

  fn shape(&self) -> Result<Shape<Self>, Self::Error> {
    Ok(match self {
      Self::Array(items) => Shape::Array(items.iter().cloned().map(Some).collect(), Vec::new()),
      Self::Object(map) => Shape::Object(map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
      _ => Shape::Primitive,
    })
  }

  fn class_name(&self) -> Option<String> {
    match self {
      Self::Array(_) => Some("Array".into()),
      Self::Object(_) => Some("Object".into()),
      _ => None,
    }
  }

  fn ref_id(&self) -> Option<u64> {
    None
  }

  fn get_prop(&self, key: &str) -> Result<Option<Self>, Self::Error> {
    Ok(match self {
      Self::Object(map) => map.get(key).cloned(),
      Self::Array(items) => key.parse::<usize>().ok().and_then(|at| items.get(at)).cloned(),
      _ => None,
    })
  }

  fn get_key(&self, key: &String) -> Result<Option<Self>, Self::Error> {
    self.get_prop(key)
  }

  fn asymmetric(&self) -> Option<crate::Asymmetric> {
    crate::Asymmetric::from_value(self)
  }

  fn as_json(&self) -> Option<JsonValue> {
    Some(self.clone())
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::asymmetric::ASYM_TAG_KEY;

  fn eq(a: &JsonValue, b: &JsonValue, mode: Mode) -> bool {
    equals(a, b, mode, None).expect("json cannot fail")
  }

  #[test]
  fn json_values_compare_as_they_always_did() {
    assert!(eq(&json!({"a": [1, 2]}), &json!({"a": [1, 2]}), Mode::Loose));
    assert!(!eq(&json!({"a": 1}), &json!({"a": 2}), Mode::Loose));
    assert!(!eq(&json!({"a": 1}), &json!({"a": 1, "b": 2}), Mode::Loose));
    assert!(!eq(&json!([1, 2]), &json!([1, 2, 3]), Mode::Loose));
    assert!(!eq(&json!(null), &json!(0), Mode::Loose));
    // serde_json has no NaN — it serializes to null, and both sides
    // agree on that, which is the JSON view's honest answer.
    assert!(eq(&json!(f64::NAN), &json!(null), Mode::Loose));
    // Key order is irrelevant.
    assert!(eq(&json!({"a": 1, "b": 2}), &json!({"b": 2, "a": 1}), Mode::Loose));
  }

  #[test]
  fn subset_mode_is_to_match_object() {
    assert!(eq(&json!({"a": 1, "b": 2}), &json!({"a": 1}), Mode::Subset));
    assert!(!eq(&json!({"a": 1}), &json!({"a": 1, "b": 2}), Mode::Subset));
    assert!(eq(
      &json!({"a": {"b": {"c": 1, "d": 2}}}),
      &json!({"a": {"b": {"c": 1}}}),
      Mode::Subset
    ));
  }

  #[test]
  fn an_asymmetric_matcher_decides_wherever_it_appears() {
    let any_number = json!({ASYM_TAG_KEY: "any", "name": "Number"});
    assert!(eq(&json!({"id": 7}), &json!({"id": any_number}), Mode::Loose));
    assert!(!eq(&json!({"id": "7"}), &json!({"id": any_number}), Mode::Loose));
  }

  #[test]
  fn strict_mode_compares_the_class() {
    // JSON has only Array and Object, but the rule still holds between
    // them, and loose mode already refuses a type mismatch.
    assert!(!eq(&json!([]), &json!({}), Mode::Strict));
    assert!(eq(&json!({"a": 1}), &json!({"a": 1}), Mode::Strict));
  }

  #[test]
  fn deep_equal_still_agrees_with_the_engine() {
    for (a, b) in [
      (json!(1), json!(1)),
      (json!("x"), json!("x")),
      (json!([1, {"a": 2}]), json!([1, {"a": 2}])),
      (json!({"a": null}), json!({"a": null})),
      (json!(1), json!(2)),
      (json!([1]), json!([1, 2])),
    ] {
      assert_eq!(
        crate::asymmetric::deep_equal(&a, &b),
        eq(&a, &b, Mode::Loose),
        "deep_equal and the engine disagree on {a} vs {b}"
      );
    }
  }
}
