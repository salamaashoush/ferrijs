//! An assertion as the step it is reported as: Playwright's
//! `callMatcherAsStep` (`matchers/expect.ts`), which opens an `expect` step
//! for every matcher call, value matchers included.

/// One assertion, described for its step.
#[derive(Debug, Clone, Default)]
pub struct ExpectStep {
  pub matcher: String,
  pub is_not: bool,
  pub is_soft: bool,
  pub is_poll: bool,
  /// `expect(subject, message)`: replaces the whole title.
  pub message: Option<String>,
  /// How the host describes the subject, when it can (a locator's
  /// description, a contract's address): the step's subtitle.
  pub subtitle: Option<String>,
  /// The matcher's first argument, as JSON.
  pub expected: Option<serde_json::Value>,
}

impl ExpectStep {
  /// `Expect "not toBe"`, or the custom message.
  #[must_use]
  pub fn title(&self) -> String {
    if let Some(message) = self.message.as_deref().filter(|m| !m.is_empty()) {
      return message.to_string();
    }
    let mut title = String::new();
    for (on, prefix) in [(self.is_poll, "poll "), (self.is_soft, "soft "), (self.is_not, "not ")] {
      if on {
        title.push_str(prefix);
      }
    }
    title.push_str(&self.matcher);
    // `escapeWithQuotes(title, '"')` is exactly a JSON string literal.
    format!("Expect {}", serde_json::Value::String(title))
  }

  /// The step spec a host opens for this assertion.
  #[must_use]
  pub fn spec(&self) -> crate::step::StepSpec {
    let mut params = serde_json::Map::new();
    if let Some(subtitle) = &self.subtitle {
      params.insert("locator".to_string(), serde_json::Value::String(subtitle.clone()));
    }
    if let Some(expected) = self.expected.clone().filter(truthy) {
      params.insert("expected".to_string(), expected);
    }
    let mut spec = crate::step::StepSpec::new(self.title()).with_options(crate::step::StepOptions {
      subtitle: self.subtitle.clone(),
      params: (!params.is_empty()).then_some(serde_json::Value::Object(params)),
      ..crate::step::StepOptions::default()
    });
    spec.category = crate::model::StepCategory::Expect;
    spec
  }
}

/// `if (args[0]) params.expected = args[0]`.
fn truthy(value: &serde_json::Value) -> bool {
  match value {
    serde_json::Value::Null => false,
    serde_json::Value::Bool(b) => *b,
    serde_json::Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
    serde_json::Value::String(s) => !s.is_empty(),
    serde_json::Value::Array(_) | serde_json::Value::Object(_) => true,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_title_names_the_modifiers_before_the_matcher() {
    let step = ExpectStep {
      matcher: "toBe".into(),
      is_not: true,
      is_soft: true,
      ..ExpectStep::default()
    };
    assert_eq!(step.title(), "Expect \"soft not toBe\"");
  }

  #[test]
  fn a_message_replaces_the_title() {
    let step = ExpectStep {
      matcher: "toBe".into(),
      message: Some("round advanced".into()),
      ..ExpectStep::default()
    };
    assert_eq!(step.title(), "round advanced");
  }
}
