//! A finished run as the tree a report nests: Playwright's `Suite` with what
//! became of each test in it.

use rustc_hash::FxHashMap;

use super::api::{self, Case, Suite, SuiteKind};
use super::base::{ResultCollector, TestRecord};
use crate::model::TestOutcomeKind;

/// The planned suites, and the attempts at each of their tests.
pub struct ReportTree<'a> {
  pub root: Suite,
  records: FxHashMap<String, &'a TestRecord>,
}

impl<'a> ReportTree<'a> {
  /// The tree `collector` was told of, with any test that is not in it, as in
  /// a run that began before trees were recorded, put where its titles say.
  #[must_use]
  pub fn of(collector: &'a ResultCollector) -> Self {
    let mut root = collector.planned().cloned().unwrap_or_default();
    let mut records: FxHashMap<String, &TestRecord> = collector
      .records()
      .iter()
      .map(|record| (record.stable_id(), record))
      .collect();
    let planned: rustc_hash::FxHashSet<String> = root.all_cases().iter().map(|case| case.id.clone()).collect();
    for record in collector.records() {
      let id = record.stable_id();
      if !planned.contains(&id) {
        place(&mut root, api::case_of(record.last()));
        records.insert(id, record);
      }
    }
    Self { root, records }
  }

  /// The attempts at `case`, `None` if the run never got to it.
  #[must_use]
  pub fn record(&self, case: &Case) -> Option<&'a TestRecord> {
    self.records.get(&case.id).copied()
  }

  /// The tests the run never got to.
  #[must_use]
  pub fn unreached(&self) -> Vec<&Case> {
    let mut cases = self.root.all_cases();
    cases.retain(|case| self.record(case).is_none());
    cases
  }

  /// Playwright's `TestCase.outcome()`: a test that never ran is skipped.
  #[must_use]
  pub fn outcome(&self, case: &Case) -> TestOutcomeKind {
    let record = self.record(case);
    record.map_or(TestOutcomeKind::Skipped, TestRecord::outcome_kind)
  }

  /// Whether a report of failures alone keeps `case`.
  #[must_use]
  pub fn is_failure(&self, case: &Case) -> bool {
    self.record(case).is_some_and(TestRecord::is_failure_or_flaky)
  }

  /// Each project's files, in the order they were planned.
  pub fn files(&self) -> impl Iterator<Item = (&Suite, &Suite)> {
    let projects = self.root.suites.iter();
    projects.flat_map(|project| project.suites.iter().map(move |file| (project, file)))
  }
}

/// Add `case` under the project, file and describes its title path names.
fn place(root: &mut Suite, case: Case) {
  let parents = case.title_path.len().saturating_sub(1);
  let mut suite = root;
  for depth in 1..parents {
    let kind = match depth {
      1 => SuiteKind::Project,
      2 => SuiteKind::File,
      _ => SuiteKind::Describe,
    };
    let title = &case.title_path[depth];
    let known = suite
      .suites
      .iter()
      .position(|child| child.kind == kind && child.title == *title);
    let at = known.unwrap_or_else(|| {
      suite.suites.push(Suite {
        title: title.clone(),
        kind,
        title_path: case.title_path[..=depth].to_vec(),
        location: (depth > 1).then(|| api::Location {
          file: case.location.file.clone(),
          ..api::Location::default()
        }),
        ..Suite::default()
      });
      suite.suites.len() - 1
    });
    suite = &mut suite.suites[at];
  }
  suite.tests.push(case);
}
