//! Defaults an assertion reads from the run it is part of.

use serde::{Deserialize, Serialize};

/// The timeout auto-retrying matchers use when nothing sets one, in ms.
pub const DEFAULT_EXPECT_TIMEOUT_MS: u64 = 5_000;

/// `expect` defaults, as a run's configuration sets them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExpectConfig {
  /// Default timeout for auto-retrying matchers, in ms.
  pub timeout: Option<u64>,
  pub to_pass: ToPassConfig,
  /// The defaults of matchers that a host adds, such as `toHaveScreenshot`, as they are.
  #[serde(flatten)]
  pub other: serde_json::Map<String, serde_json::Value>,
}

impl ExpectConfig {
  /// The timeout matchers start from.
  #[must_use]
  pub fn timeout_ms(&self) -> u64 {
    self.timeout.unwrap_or(DEFAULT_EXPECT_TIMEOUT_MS)
  }
}

/// `expect(...).toPass()` defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ToPassConfig {
  pub timeout: Option<u64>,
  pub intervals: Option<Vec<u64>>,
}
