//! How often a failed test runs again, and after which failures.

use serde::{Deserialize, Serialize};

use crate::model::TestFailure;

/// `retries`: a number, as Playwright has it, or `{ count: number, condition?: RegExp }[]`,
/// which it does not have.
///
/// Where there are no regular expressions, a list reads
/// `[{ count = 1 }, { count = 3, condition = { regExp = "Target crashed" } }]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
  untagged,
  expecting = "expected a number of retries or a list of { count, condition } rules"
)]
pub enum Retries {
  Count(u32),
  Rules(Vec<RetryRule>),
}

/// Retries for an attempt with an error that `condition` matches, or for any that failed
/// where there is none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryRule {
  pub count: u32,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub condition: Option<RegExpPattern>,
}

/// A JavaScript regular expression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegExpPattern {
  #[serde(rename = "regExp")]
  pub source: String,
  #[serde(default, skip_serializing_if = "String::is_empty")]
  pub flags: String,
}

impl RegExpPattern {
  /// The expression with its flags inline. `g` and `y` say where a search goes on and `u`
  /// how the source is read, none of which changes whether there is a match.
  fn compile(&self) -> Result<regex::Regex, regex::Error> {
    let flags: String = self.flags.chars().filter(|flag| "ims".contains(*flag)).collect();
    if flags.is_empty() {
      regex::Regex::new(&self.source)
    } else {
      regex::Regex::new(&format!("(?{flags}:{})", self.source))
    }
  }
}

impl Default for Retries {
  fn default() -> Self {
    Self::Count(0)
  }
}

impl From<u32> for Retries {
  fn from(count: u32) -> Self {
    Self::Count(count)
  }
}

impl Retries {
  /// The most retries any failure can get.
  #[must_use]
  pub fn most(&self) -> u32 {
    match self {
      Self::Count(count) => *count,
      Self::Rules(rules) => rules.iter().map(|rule| rule.count).max().unwrap_or(0),
    }
  }

  /// The retries after an attempt that failed with `errors`: those of the most generous rule
  /// that covers one.
  #[must_use]
  pub fn granted(&self, errors: &[TestFailure]) -> u32 {
    let rules = match self {
      Self::Count(count) => return *count,
      Self::Rules(rules) => rules,
    };
    let covers = |rule: &&RetryRule| match &rule.condition {
      Some(condition) => condition
        .compile()
        .is_ok_and(|condition| errors.iter().any(|error| condition.is_match(&error.message))),
      None => true,
    };
    rules.iter().filter(covers).map(|rule| rule.count).max().unwrap_or(0)
  }

  /// Refuse a condition that cannot be matched here, such as one with a lookahead.
  ///
  /// # Errors
  ///
  /// Returns a message that names the condition and what is wrong with it.
  pub fn check(&self) -> Result<(), String> {
    let Self::Rules(rules) = self else { return Ok(()) };
    for condition in rules.iter().filter_map(|rule| rule.condition.as_ref()) {
      condition
        .compile()
        .map_err(|error| format!("retries: condition /{}/ cannot be used: {error}", condition.source))?;
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::Retries;
  use crate::model::TestFailure;

  fn rules(rules: serde_json::Value) -> Retries {
    serde_json::from_value(rules).expect("valid retries")
  }

  #[test]
  fn the_largest_count_that_covers_the_failure_applies() {
    let retries = rules(serde_json::json!([
      { "count": 1 },
      { "count": 3, "condition": { "regExp": "target CRASHED", "flags": "i" } },
    ]));
    assert_eq!(retries.most(), 3);
    assert_eq!(retries.granted(&[TestFailure::msg("expected 1")]), 1);
    assert_eq!(
      retries.granted(&[TestFailure::msg("expected 1"), TestFailure::msg("Target crashed")]),
      3
    );
  }

  #[test]
  fn a_failure_no_rule_covers_is_not_retried() {
    let retries = rules(serde_json::json!([{ "count": 2, "condition": { "regExp": "crash" } }]));
    assert_eq!(retries.granted(&[TestFailure::msg("expected 1")]), 0);
  }

  #[test]
  fn a_condition_that_cannot_be_matched_is_refused() {
    let retries = rules(serde_json::json!([{ "count": 2, "condition": { "regExp": "(?=crash)" } }]));
    assert!(retries.check().is_err_and(|error| error.contains("(?=crash)")));
  }
}
