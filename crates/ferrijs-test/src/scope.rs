//! What a test is declared in: a file and the `describe` blocks within it, with their hooks,
//! and which tests one worker therefore runs together.

use std::sync::Arc;

use crate::model::{HookFn, SuiteHookFn, SuiteMode};

/// A `beforeEach` or `afterEach` hook.
#[derive(Clone)]
pub struct EachHook {
  pub call: HookFn,
  /// Whether it is a step of the test. A host's own preparation may not be one.
  pub reported: bool,
}

impl From<HookFn> for EachHook {
  fn from(call: HookFn) -> Self {
    Self { call, reported: true }
  }
}

/// The hooks declared directly in a scope.
#[derive(Clone, Default)]
pub struct Hooks {
  /// Once for each worker that runs tests of the scope, before the first.
  pub before_all: Vec<SuiteHookFn>,
  /// Once the worker has no more tests of the scope.
  pub after_all: Vec<SuiteHookFn>,
  pub before_each: Vec<EachHook>,
  /// After each test, however it ended.
  pub after_each: Vec<EachHook>,
}

impl Hooks {
  pub(crate) fn has_all(&self) -> bool {
    !self.before_all.is_empty() || !self.after_all.is_empty()
  }
}

/// How long a worker stays in a scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScopeLifetime {
  /// While its next test is of it.
  #[default]
  Tests,
  /// Until it ends. Hooks of a whole run are declared in such a one.
  Worker,
}

/// A file, or a `describe` in one.
#[derive(Clone, Default)]
pub struct SuiteScope {
  /// Tells it from every other scope of the plan.
  pub key: String,
  /// The titles of the `describe` blocks down to it, empty for a file.
  pub label: String,
  /// As it is declared. A scope that says nothing goes by the one around it.
  pub mode: Option<SuiteMode>,
  pub hooks: Hooks,
  pub lifetime: ScopeLifetime,
  pub parent: Option<Arc<SuiteScope>>,
}

/// Which tests one worker runs in order, and together.
#[derive(Clone, Copy)]
pub enum Grouping<'a> {
  /// All of a file's.
  File,
  /// All of this scope's.
  Scope(&'a SuiteScope),
  /// They may run at once, but share a `beforeAll`, which each worker has to run.
  SharedHooks,
  /// Any worker may run it at any time.
  Alone,
}

impl SuiteScope {
  /// This scope and those around it, from the inside out.
  pub fn outwards(&self) -> impl Iterator<Item = &Self> {
    std::iter::successors(Some(self), |scope| scope.parent.as_deref())
  }

  /// The same from the outermost in.
  #[must_use]
  pub fn inwards(scope: &Arc<Self>) -> Vec<Arc<Self>> {
    let mut chain: Vec<_> = std::iter::successors(Some(scope), |scope| scope.parent.as_ref())
      .cloned()
      .collect();
    chain.reverse();
    chain
  }

  #[must_use]
  pub fn is_within(&self, key: &str) -> bool {
    self.outwards().any(|scope| scope.key == key)
  }

  /// How the tests declared directly in it run.
  #[must_use]
  pub fn mode(&self, fully_parallel: bool) -> SuiteMode {
    let undeclared = if fully_parallel {
      SuiteMode::Parallel
    } else {
      SuiteMode::Ordered
    };
    self.outwards().find_map(|scope| scope.mode).unwrap_or(undeclared)
  }

  /// The outermost serial scope it is in. A test that fails there ends all of it, and all
  /// of it is tried again.
  #[must_use]
  pub fn serial(&self) -> Option<&Self> {
    self
      .outwards()
      .filter(|scope| scope.mode == Some(SuiteMode::Serial))
      .last()
  }

  /// As Playwright's `createTestGroups` has it (`runner/testGroups.ts`).
  #[must_use]
  pub fn grouping(&self, fully_parallel: bool) -> Grouping<'_> {
    let declares = |mode: SuiteMode| self.outwards().any(|scope| scope.mode == Some(mode));
    if !fully_parallel && !declares(SuiteMode::Parallel) {
      return Grouping::File;
    }
    let ordered = self
      .outwards()
      .filter(|scope| matches!(scope.mode, Some(SuiteMode::Serial | SuiteMode::Ordered)))
      .last();
    if let Some(scope) = ordered {
      return Grouping::Scope(scope);
    }
    let shares = |scope: &Self| scope.lifetime == ScopeLifetime::Tests && scope.hooks.has_all();
    if self.outwards().any(shares) {
      Grouping::SharedHooks
    } else {
      Grouping::Alone
    }
  }

  /// The `beforeEach` hooks around a test, outer scopes first.
  #[must_use]
  pub fn before_each(&self) -> Vec<&EachHook> {
    let mut scopes: Vec<&Self> = self
      .outwards()
      .filter(|scope| !scope.hooks.before_each.is_empty())
      .collect();
    scopes.reverse();
    scopes.into_iter().flat_map(|scope| &scope.hooks.before_each).collect()
  }

  /// The `afterEach` hooks around a test, inner scopes first.
  #[must_use]
  pub fn after_each(&self) -> Vec<&EachHook> {
    self.outwards().flat_map(|scope| &scope.hooks.after_each).collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn scope(key: &str, mode: Option<SuiteMode>, parent: Option<&Arc<SuiteScope>>) -> Arc<SuiteScope> {
    Arc::new(SuiteScope {
      key: key.into(),
      label: key.into(),
      mode,
      parent: parent.cloned(),
      ..SuiteScope::default()
    })
  }

  fn group(scope: &SuiteScope, fully_parallel: bool) -> String {
    match scope.grouping(fully_parallel) {
      Grouping::File => "file".into(),
      Grouping::Scope(scope) => scope.key.clone(),
      Grouping::SharedHooks => "hooks".into(),
      Grouping::Alone => "alone".into(),
    }
  }

  #[test]
  fn a_file_stays_together_unless_its_tests_may_run_at_once() {
    let file = scope("file", None, None);
    let plain = scope("plain", None, Some(&file));
    let parallel = scope("parallel", Some(SuiteMode::Parallel), Some(&file));
    let serial = scope("serial", Some(SuiteMode::Serial), Some(&parallel));
    let nested = scope("nested", Some(SuiteMode::Serial), Some(&serial));
    assert_eq!(group(&plain, false), "file");
    assert_eq!(group(&plain, true), "alone");
    assert_eq!(group(&parallel, false), "alone");
    assert_eq!(
      group(&nested, false),
      "serial",
      "the outermost keeps its tests together"
    );
    assert_eq!(nested.serial().map(|scope| scope.key.as_str()), Some("serial"));
    assert_eq!(plain.mode(false), SuiteMode::Ordered);
    assert_eq!(nested.mode(true), SuiteMode::Serial);
  }

  #[test]
  fn tests_that_share_a_before_all_are_divided_and_not_dealt_out() {
    let mut hooked = SuiteScope {
      key: "hooked".into(),
      ..SuiteScope::default()
    };
    hooked.hooks.before_all.push(Arc::new(|_| Box::pin(async { Ok(()) })));
    assert_eq!(group(&hooked, true), "hooks");
    hooked.lifetime = ScopeLifetime::Worker;
    assert_eq!(group(&hooked, true), "alone", "every worker runs those anyway");
  }
}
