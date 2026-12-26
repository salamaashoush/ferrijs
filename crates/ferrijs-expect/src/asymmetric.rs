//! Asymmetric matchers (`expect.any`, `expect.objectContaining`, ...).
//! Wire-encoded as a tagged JSON object so the script layer can produce
//! them in JS and have them round-trip through `serde_json::Value`.

use serde_json::Value;

use crate::equality::{Mode, equals};
use crate::subject::{JsType, LiveValue, Shape};
use crate::value::StringOrRegex;

/// Wire-protocol marker key shared with the `QuickJS` binding.
pub const ASYM_TAG_KEY: &str = "@@asym";

/// A value that says itself whether another matches. `V` is what it was given: JSON
/// here, a script's own values in a host.
#[derive(Debug, Clone)]
pub enum Asymmetric<V = Value> {
  Anything,
  Any(TypeTag),
  /// `expect.any(SomeClass)`.
  InstanceOf {
    name: String,
    class: V,
  },
  ArrayContaining(Vec<V>),
  ObjectContaining(Vec<(String, V)>),
  StringContaining(String),
  StringMatching(StringOrRegex),
  CloseTo {
    value: f64,
    digits: i32,
  },
  /// `expect.arrayOf(sample)` — an array whose EVERY item matches.
  ArrayOf(Box<V>),
  /// A matcher registered through `expect.extend`, used as an expected
  /// value. Core cannot run it: the body belongs to the host, which
  /// installs an evaluator for the duration of the comparison.
  Custom {
    name: String,
    args: Vec<V>,
  },
  Not(Box<Asymmetric<V>>),
}

/// Runs a host-registered matcher during a structural comparison.
pub trait CustomAsymmetric<V = Value> {
  /// `expect.<name>(...args)` as an expected value: does `actual` match?
  fn matches(&self, name: &str, args: &[V], actual: &V) -> bool;
}

/// The evaluator a comparison carries, if the caller has one. Passed
/// explicitly rather than kept ambient: it borrows the host's context,
/// and a comparison must never outlive it.
pub type Evaluator<'a, V = Value> = Option<&'a dyn CustomAsymmetric<V>>;

#[derive(Debug, Clone)]
pub enum TypeTag {
  String,
  Number,
  Boolean,
  BigInt,
  Symbol,
  Object,
  Array,
  Function,
  Null,
  Custom(String),
}

impl TypeTag {
  #[must_use]
  pub fn from_name(name: &str) -> Self {
    match name {
      "String" => Self::String,
      "Number" => Self::Number,
      "Boolean" => Self::Boolean,
      "BigInt" => Self::BigInt,
      "Symbol" => Self::Symbol,
      "Object" => Self::Object,
      "Array" => Self::Array,
      "Function" => Self::Function,
      _ => Self::Custom(name.to_string()),
    }
  }

  /// `typeof value` is this type's, which for `Object` is so of `null` and lists too.
  #[must_use]
  pub fn matches_type(&self, found: JsType) -> bool {
    match self {
      Self::String => found == JsType::String,
      Self::Number => found == JsType::Number,
      Self::Boolean => found == JsType::Boolean,
      Self::BigInt => found == JsType::BigInt,
      Self::Symbol => found == JsType::Symbol,
      Self::Object => matches!(found, JsType::Object | JsType::Array | JsType::Null),
      // The class is known by its name alone: that it is an object is all there is to see.
      Self::Custom(_) => found == JsType::Object,
      Self::Array => found == JsType::Array,
      Self::Function => found == JsType::Function,
      Self::Null => found == JsType::Null,
    }
  }

  #[must_use]
  pub fn matches_value(&self, v: &Value) -> bool {
    self.matches_type(v.js_type())
  }

  #[must_use]
  pub fn name(&self) -> &str {
    match self {
      Self::String => "String",
      Self::Number => "Number",
      Self::Boolean => "Boolean",
      Self::BigInt => "BigInt",
      Self::Symbol => "Symbol",
      Self::Object => "Object",
      Self::Array => "Array",
      Self::Function => "Function",
      Self::Null => "Null",
      Self::Custom(name) => name,
    }
  }

  #[must_use]
  pub fn description(&self) -> String {
    format!("Any<{}>", self.name())
  }
}

impl Asymmetric {
  /// Decode from a tagged JSON object. Returns `None` for any value
  /// that is not a properly tagged asymmetric.
  pub fn from_value(v: &Value) -> Option<Self> {
    let obj = v.as_object()?;
    let tag = obj.get(ASYM_TAG_KEY)?.as_str()?;
    match tag {
      "anything" => Some(Self::Anything),
      "any" => {
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("Object");
        Some(Self::Any(TypeTag::from_name(name)))
      },
      "arrayContaining" => {
        let arr = obj.get("items")?.as_array()?.clone();
        Some(Self::ArrayContaining(arr))
      },
      "objectContaining" => {
        let map = obj.get("subset")?.as_object()?.clone();
        Some(Self::ObjectContaining(map.into_iter().collect()))
      },
      "stringContaining" => {
        let s = obj.get("substring")?.as_str()?.to_string();
        Some(Self::StringContaining(s))
      },
      "stringMatching" => {
        // A string is the source of an expression too: `new RegExp(sample)`.
        let source = obj.get("regex").or_else(|| obj.get("substring"))?.as_str()?;
        let flags = obj.get("flags").and_then(Value::as_str).unwrap_or("");
        Some(Self::StringMatching(StringOrRegex::regex(source, flags)))
      },
      "closeTo" => {
        let value = obj.get("value")?.as_f64()?;
        let digits = obj.get("digits").and_then(Value::as_i64).unwrap_or(2);
        Some(Self::CloseTo {
          value,
          digits: i32::try_from(digits).unwrap_or(i32::MAX),
        })
      },
      "arrayOf" => Some(Self::ArrayOf(Box::new(obj.get("sample")?.clone()))),
      "custom" => Some(Self::Custom {
        name: obj.get("name")?.as_str()?.to_string(),
        args: obj.get("args").and_then(Value::as_array).cloned().unwrap_or_default(),
      }),
      "not" => {
        let inner = obj.get("inner")?;
        let inner = Self::from_value(inner)?;
        Some(Self::Not(Box::new(inner)))
      },
      _ => None,
    }
  }

  /// Match without a host: a custom matcher cannot run, so it never
  /// matches (the host that registered it is not the one comparing).
  #[must_use]
  pub fn matches(&self, actual: &Value) -> bool {
    self.matches_with(actual, None)
  }

  #[must_use]
  pub fn matches_with(&self, actual: &Value, ev: Evaluator<'_>) -> bool {
    let Ok(is_match) = self.matches_live(actual, ev);
    is_match
  }
}

impl<V: LiveValue> Asymmetric<V> {
  /// Whether `actual` matches.
  ///
  /// # Errors
  ///
  /// Propagates the host's error when reading `actual` throws (a getter or an iterator).
  pub fn matches_live(&self, actual: &V, ev: Evaluator<'_, V>) -> Result<bool, V::Error> {
    let same = |found: &V, wanted: &V| equals(found, wanted, Mode::Loose, ev);
    Ok(match self {
      Self::Anything => !actual.js_type().is_nullish(),
      Self::Any(tag) => match actual.js_type() {
        kind if tag.matches_type(kind) => true,
        // `new String('a')` is any `String` as well.
        JsType::Object => matches!(actual.shape()?, Shape::Boxed(value) if tag.matches_type(value.js_type())),
        _ => false,
      },
      Self::InstanceOf { class, .. } => actual.instance_of(class)?,
      Self::ArrayContaining(items) => {
        let Shape::Array(found, _) = actual.shape()? else {
          return Ok(false);
        };
        for wanted in items {
          if !any(found.iter().flatten(), |found| same(found, wanted))? {
            return Ok(false);
          }
        }
        true
      },
      Self::ObjectContaining(subset) => {
        if !matches!(actual.js_type(), JsType::Object | JsType::Array | JsType::Function) {
          return Ok(subset.is_empty());
        }
        for (name, wanted) in subset {
          // One that is there and `undefined` is not one that is missing.
          let Some(found) = actual.get_prop(name)? else {
            return Ok(false);
          };
          if !same(&found, wanted)? {
            return Ok(false);
          }
        }
        true
      },
      Self::StringContaining(needle) => actual.text().is_some_and(|s| s.contains(needle.as_str())),
      Self::StringMatching(pat) => actual.text().is_some_and(|s| pat.matches(&s)),
      Self::CloseTo { value, digits } => actual.number().is_some_and(|a| close_enough(a, *value, *digits)),
      Self::ArrayOf(sample) => {
        let Shape::Array(found, _) = actual.shape()? else {
          return Ok(false);
        };
        !any(found.iter().flatten(), |found| Ok(!same(found, sample)?))?
      },
      Self::Custom { name, args } => ev.is_some_and(|e| e.matches(name, args, actual)),
      Self::Not(inner) => !inner.matches_live(actual, ev)?,
    })
  }

  #[must_use]
  pub fn description(&self) -> String {
    let list = |items: &[V]| items.iter().map(V::describe).collect::<Vec<_>>().join(",");
    match self {
      Self::Anything => "Anything".into(),
      Self::Any(tag) => tag.description(),
      Self::InstanceOf { name, .. } => format!("Any<{name}>"),
      Self::ArrayContaining(items) => format!("ArrayContaining([{}])", list(items)),
      Self::ObjectContaining(subset) => {
        let entries: Vec<_> = subset
          .iter()
          .map(|(name, value)| format!("{name:?}:{}", value.describe()))
          .collect();
        format!("ObjectContaining({{{}}})", entries.join(","))
      },
      Self::StringContaining(s) => format!("StringContaining({s:?})"),
      Self::StringMatching(p) => format!("StringMatching({})", p.description()),
      Self::CloseTo { value, digits } => format!("CloseTo({value}, {digits})"),
      Self::ArrayOf(sample) => format!("ArrayOf({})", sample.describe()),
      Self::Custom { name, args } => format!("{name}([{}])", list(args)),
      Self::Not(inner) => format!("Not({})", inner.description()),
    }
  }
}

fn any<'a, V: 'a, E>(
  mut items: impl Iterator<Item = &'a V>,
  mut is_it: impl FnMut(&V) -> Result<bool, E>,
) -> Result<bool, E> {
  items.try_fold(false, |found, item| Ok(found || is_it(item)?))
}

/// Whether `a` is within half of `10^-digits` of `b`. Negative `digits` count left of the
/// decimal point.
#[must_use]
pub fn close_enough(a: f64, b: f64, digits: i32) -> bool {
  if !a.is_finite() || !b.is_finite() {
    return float_bit_eq(a, b);
  }
  let tol = 10f64.powi(digits.saturating_neg()) / 2.0;
  (a - b).abs() < tol
}

/// `Object.is`-style equality: NaN equals itself, `+0 != -0`. Used to
/// sidestep `clippy::float_cmp` without losing the Jest semantic.
#[must_use]
pub fn float_bit_eq(a: f64, b: f64) -> bool {
  a.to_bits() == b.to_bits()
}

#[must_use]
pub fn json_short(v: &Value) -> String {
  let s = v.to_string();
  if s.len() > 80 {
    let (head, _) = s.split_at(s.floor_char_boundary(80));
    format!("{head}…")
  } else {
    s
  }
}

/// Deep equality treating any [`Asymmetric`] embedded in `expected` as
/// a matcher rather than a literal.
#[must_use]
pub fn deep_equal(actual: &Value, expected: &Value) -> bool {
  deep_equal_with(actual, expected, None)
}

/// [`deep_equal`] with a host that can run custom asymmetric matchers.
#[must_use]
pub fn deep_equal_with(actual: &Value, expected: &Value, ev: Evaluator<'_>) -> bool {
  if let Some(asym) = Asymmetric::from_value(expected) {
    return asym.matches_with(actual, ev);
  }
  match (actual, expected) {
    (Value::Null, Value::Null) => true,
    (Value::Bool(a), Value::Bool(b)) => a == b,
    (Value::Number(a), Value::Number(b)) => match (a.as_f64(), b.as_f64()) {
      (Some(x), Some(y)) => float_bit_eq(x, y) || (x.is_nan() && y.is_nan()),
      _ => false,
    },
    (Value::String(a), Value::String(b)) => a == b,
    (Value::Array(a), Value::Array(b)) => {
      a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| deep_equal_with(x, y, ev))
    },
    (Value::Object(a), Value::Object(b)) => {
      a.len() == b.len()
        && a
          .iter()
          .all(|(k, v)| b.get(k).is_some_and(|other| deep_equal_with(v, other, ev)))
    },
    _ => false,
  }
}

/// Subset equality (Jest's `toMatchObject`).
#[must_use]
pub fn match_object(actual: &Value, subset: &Value) -> bool {
  match_object_with(actual, subset, None)
}

/// [`match_object`] with a host that can run custom asymmetric matchers.
#[must_use]
pub fn match_object_with(actual: &Value, subset: &Value, ev: Evaluator<'_>) -> bool {
  if let Some(asym) = Asymmetric::from_value(subset) {
    return asym.matches_with(actual, ev);
  }
  match (actual, subset) {
    (Value::Object(a), Value::Object(b)) => b.iter().all(|(k, expected)| match a.get(k) {
      Some(act) => match_object_with(act, expected, ev),
      None => false,
    }),
    (Value::Array(a), Value::Array(b)) => {
      b.len() == a.len() && a.iter().zip(b.iter()).all(|(x, y)| match_object_with(x, y, ev))
    },
    _ => deep_equal_with(actual, subset, ev),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn deep_equal_primitives() {
    assert!(deep_equal(&json!(1), &json!(1)));
    assert!(deep_equal(&json!("x"), &json!("x")));
    assert!(deep_equal(&Value::Null, &Value::Null));
    assert!(!deep_equal(&json!(1), &json!("1")));
  }

  #[test]
  fn deep_equal_nested() {
    assert!(deep_equal(&json!({"a": [1, 2]}), &json!({"a": [1, 2]})));
    assert!(!deep_equal(&json!({"a": [1, 2]}), &json!({"a": [1, 3]})));
  }

  #[test]
  fn deep_equal_object_key_order_irrelevant() {
    assert!(deep_equal(&json!({"a": 1, "b": 2}), &json!({"b": 2, "a": 1})));
  }

  #[test]
  fn deep_equal_nan_self_equality() {
    let nan = json!(f64::NAN);
    assert!(deep_equal(&nan, &nan));
  }

  #[test]
  fn asymmetric_any_string() {
    let exp = json!({ASYM_TAG_KEY: "any", "name": "String"});
    let asym = Asymmetric::from_value(&exp).unwrap();
    assert!(asym.matches(&json!("hi")));
    assert!(!asym.matches(&json!(42)));
  }

  #[test]
  fn asymmetric_object_containing_inside_array() {
    let exp = json!([{ASYM_TAG_KEY: "objectContaining", "subset": {"id": 1}}]);
    assert!(deep_equal(&json!([{"id": 1, "name": "n"}]), &exp));
    assert!(!deep_equal(&json!([{"id": 2}]), &exp));
  }

  #[test]
  fn asymmetric_array_of() {
    let exp = json!({ASYM_TAG_KEY: "arrayOf", "sample": {ASYM_TAG_KEY: "any", "name": "Number"}});
    let asym = Asymmetric::from_value(&exp).unwrap();
    assert!(asym.matches(&json!([1, 2, 3])));
    assert!(!asym.matches(&json!([1, "two"])));
    assert!(!asym.matches(&json!("not an array")));
    // An empty array vacuously satisfies it, as upstream.
    assert!(asym.matches(&json!([])));
  }

  #[test]
  fn a_custom_asymmetric_needs_its_host() {
    struct EvenOnly;
    impl CustomAsymmetric for EvenOnly {
      fn matches(&self, name: &str, args: &[Value], actual: &Value) -> bool {
        assert_eq!(name, "toBeEven");
        assert_eq!(args, [] as [Value; 0]);
        actual.as_i64().is_some_and(|n| n % 2 == 0)
      }
    }
    let exp = json!({ASYM_TAG_KEY: "custom", "name": "toBeEven", "args": []});
    // With no evaluator the matcher cannot run — and must not panic.
    assert!(!deep_equal(&json!(2), &exp));
    let ev = EvenOnly;
    let ev: Evaluator<'_> = Some(&ev);
    assert!(deep_equal_with(&json!(2), &exp, ev));
    assert!(!deep_equal_with(&json!(3), &exp, ev));
    // And it composes inside a structure, and under `not`.
    assert!(deep_equal_with(&json!({"n": 2}), &json!({"n": exp}), ev));
    let inverted = json!({ASYM_TAG_KEY: "not", "inner": exp});
    assert!(deep_equal_with(&json!(3), &inverted, ev));
  }

  #[test]
  fn json_short_cuts_on_a_char_boundary() {
    let long = format!("{}é tail", "a".repeat(78));
    let short = json_short(&json!(long));
    assert_eq!(short, format!("\"{}…", "a".repeat(78)));
    assert_eq!(json_short(&json!("a".repeat(100))), format!("\"{}…", "a".repeat(79)));
  }

  #[test]
  fn asymmetric_array_containing() {
    let exp = json!({ASYM_TAG_KEY: "arrayContaining", "items": [2, 3]});
    let asym = Asymmetric::from_value(&exp).unwrap();
    assert!(asym.matches(&json!([1, 2, 3])));
    assert!(!asym.matches(&json!([1, 2])));
  }

  #[test]
  fn asymmetric_not_wraps_inner() {
    let inner = json!({ASYM_TAG_KEY: "any", "name": "String"});
    let exp = json!({ASYM_TAG_KEY: "not", "inner": inner});
    let asym = Asymmetric::from_value(&exp).unwrap();
    assert!(!asym.matches(&json!("x")));
    assert!(asym.matches(&json!(1)));
  }

  #[test]
  fn asymmetric_string_matching_regex() {
    let exp = json!({ASYM_TAG_KEY: "stringMatching", "regex": "hello\\s+world", "flags": "i"});
    let asym = Asymmetric::from_value(&exp).unwrap();
    assert!(asym.matches(&json!("Hello World")));
    assert!(!asym.matches(&json!("bye")));
  }

  #[test]
  fn asymmetric_close_to() {
    let exp = json!({ASYM_TAG_KEY: "closeTo", "value": 0.3, "digits": 2});
    let asym = Asymmetric::from_value(&exp).unwrap();
    assert!(asym.matches(&json!(0.1 + 0.2)));
    assert!(!asym.matches(&json!(0.5)));
  }

  #[test]
  fn match_object_subset() {
    assert!(match_object(&json!({"a": 1, "b": 2}), &json!({"a": 1})));
    assert!(!match_object(&json!({"a": 1, "b": 2}), &json!({"a": 2})));
  }

  #[test]
  fn match_object_with_nested_asym() {
    let subset = json!({"id": {ASYM_TAG_KEY: "any", "name": "Number"}});
    assert!(match_object(&json!({"id": 7, "name": "n"}), &subset));
    assert!(!match_object(&json!({"id": "x"}), &subset));
  }
}
