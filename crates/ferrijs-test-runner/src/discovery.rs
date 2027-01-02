//! Finding test files and narrowing a plan: by file, grep, tag, `.only`,
//! location, test id and the last run's failures.

use std::fmt;
use std::path::Path;

use crate::config::FilePattern;
use crate::model::{TestAnnotation, TestCase, TestPlan};

// ── Discovery ──

/// Discover test files on disk using glob patterns.
///
/// # Errors
///
/// Returns an error if glob pattern is invalid.
pub fn find_test_files(root: &str, patterns: &[String], ignore: &[String]) -> Result<Vec<String>, String> {
  let mut files = Vec::new();

  for pattern in patterns {
    let full_pattern = if pattern.starts_with('/') || pattern.starts_with('.') {
      pattern.clone()
    } else {
      format!("{root}/{pattern}")
    };

    let entries = glob::glob(&full_pattern).map_err(|e| format!("invalid glob pattern '{full_pattern}': {e}"))?;

    for entry in entries {
      let path = entry.map_err(|e| format!("glob error: {e}"))?;
      let path_str = path.display().to_string();

      // Check ignore patterns.
      let ignored = ignore
        .iter()
        .any(|ig| glob::Pattern::new(ig).is_ok_and(|p| p.matches(&path_str)));

      if !ignored {
        files.push(path_str);
      }
    }
  }

  files.sort();
  files.dedup();
  Ok(files)
}

/// Keep the tests that `pattern` matches, or with `invert` the others.
///
/// A test goes by its full name, with its tags after it or without, and by its titles and tags
/// joined with spaces, which is what Playwright matches. It also goes by the names that the
/// terse listing gives it, since nextest asks for a test by that: `suite::name`, or
/// `suite (serial)` for every test of a serial suite. The bare name does as well.
pub fn filter_by_grep(plan: &mut TestPlan, pattern: &str, invert: bool) {
  let is_match = grep_matcher(pattern);
  for suite in &mut plan.suites {
    let group = suite.tests.first();
    let group = group.and_then(|test| crate::listing::serial_group_name(suite, &test.id));
    let in_group = group.is_some_and(|name| is_match(&name));
    suite
      .tests
      .retain(|test| (in_group || is_named(test, &is_match)) != invert);
  }
  plan.suites.retain(|s| !s.tests.is_empty());
  plan.total_tests = plan.suites.iter().map(|s| s.tests.len()).sum();
}

fn is_named(test: &TestCase, is_match: impl Fn(&str) -> bool) -> bool {
  let with_tags = |mut name: String| {
    for annotation in &test.annotations {
      if let TestAnnotation::Tag(tag) = annotation {
        name.push(' ');
        name.push_str(tag);
      }
    }
    name
  };
  let full = test.id.full_name();
  is_match(&full)
    || is_match(&test.id.name)
    || is_match(&crate::listing::terse_name(&test.id))
    || is_match(&with_tags(full))
    || is_match(&with_tags(test.id.title_path().join(" ")))
}

/// Keep only the tests that a run under `config` would skip.
pub fn filter_by_ignored(plan: &mut TestPlan, config: &crate::config::TestConfig) {
  for suite in &mut plan.suites {
    suite.tests.retain(|test| crate::worker::is_ignored(test, config));
  }
  plan.suites.retain(|s| !s.tests.is_empty());
  plan.total_tests = plan.suites.iter().map(|s| s.tests.len()).sum();
}

/// The grep predicate [`filter_by_grep`] applies to each name of a test:
/// case-insensitive regex, falling back to case-insensitive literal
/// substring match when the pattern has invalid regex syntax. Exposed
/// so out-of-process planners (the `test --ui` bridge counting how many
/// tests a cycle will select) share the exact semantics instead of
/// mirroring them.
pub fn grep_matcher(pattern: &str) -> impl Fn(&str) -> bool + use<> {
  let re = regex::RegexBuilder::new(pattern).case_insensitive(true).build().ok();
  let pattern_lower = pattern.to_lowercase();
  move |full_name: &str| match &re {
    Some(re) => re.is_match(full_name),
    None => full_name.to_lowercase().contains(&pattern_lower),
  }
}

/// Error returned when `--forbid-only` is set and `.only()` markers are found.
pub struct ForbidOnlyError {
  pub tests: Vec<String>,
}

impl fmt::Display for ForbidOnlyError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    writeln!(f, "Error: test.only() found in {} test(s):", self.tests.len())?;
    for name in &self.tests {
      writeln!(f, "  {name}")?;
    }
    Ok(())
  }
}

/// Check that no tests or suites have `Only` annotations.
/// Returns `Err` listing all offending tests if any are found.
///
/// # Errors
///
/// Returns a [`ForbidOnlyError`] naming every test that is, or sits in a
/// suite that is, marked `only`.
pub fn check_forbid_only(plan: &TestPlan) -> Result<(), ForbidOnlyError> {
  let mut only_tests: Vec<String> = Vec::new();

  for suite in &plan.suites {
    let suite_is_only = suite.annotations.iter().any(|a| matches!(a, TestAnnotation::Only));
    for test in &suite.tests {
      let test_is_only = test.annotations.iter().any(|a| matches!(a, TestAnnotation::Only));
      if suite_is_only || test_is_only {
        only_tests.push(test.id.full_name());
      }
    }
  }

  if only_tests.is_empty() {
    Ok(())
  } else {
    Err(ForbidOnlyError { tests: only_tests })
  }
}

/// Filter a test plan to only `Only`-marked tests/suites.
/// If no `Only` annotations exist, the plan is unchanged.
pub fn filter_by_only(plan: &mut TestPlan) {
  let has_only = plan.suites.iter().any(|suite| {
    suite.annotations.iter().any(|a| matches!(a, TestAnnotation::Only))
      || suite
        .tests
        .iter()
        .any(|t| t.annotations.iter().any(|a| matches!(a, TestAnnotation::Only)))
  });

  if !has_only {
    return;
  }

  for suite in &mut plan.suites {
    let suite_is_only = suite.annotations.iter().any(|a| matches!(a, TestAnnotation::Only));
    if !suite_is_only {
      suite
        .tests
        .retain(|t| t.annotations.iter().any(|a| matches!(a, TestAnnotation::Only)));
    }
  }
  plan.suites.retain(|s| !s.tests.is_empty());
  plan.total_tests = plan.suites.iter().map(|s| s.tests.len()).sum();
}

/// Filter a test plan to only tests listed in a rerun file.
/// The rerun file contains one `file:line` or `file > suite > name` entry per line.
/// If the file doesn't exist or is empty, logs a warning and runs all tests.
pub fn filter_by_rerun(plan: &mut TestPlan, rerun_path: &Path) {
  let content = match std::fs::read_to_string(rerun_path) {
    Ok(c) if !c.trim().is_empty() => c,
    Ok(_) => {
      tracing::warn!("rerun file {} is empty, running all tests", rerun_path.display());
      return;
    },
    Err(_) => {
      tracing::warn!("rerun file {} not found, running all tests", rerun_path.display());
      return;
    },
  };

  let rerun_set: rustc_hash::FxHashSet<String> = content
    .lines()
    .map(|l| l.trim().to_string())
    .filter(|l| !l.is_empty())
    .collect();

  for suite in &mut plan.suites {
    suite
      .tests
      .retain(|test| rerun_set.contains(&test.id.file_location()) || rerun_set.contains(&test.id.full_name()));
  }
  plan.suites.retain(|s| !s.tests.is_empty());
  plan.total_tests = plan.suites.iter().map(|s| s.tests.len()).sum();
}

/// Keep only the tests whose stable id under `project` is in `ids`
/// (`--test-id`, `--test-list`).
pub fn filter_by_test_ids(plan: &mut TestPlan, project: &str, ids: &[String]) {
  let wanted: rustc_hash::FxHashSet<&str> = ids.iter().map(String::as_str).collect();
  for suite in &mut plan.suites {
    suite
      .tests
      .retain(|test| wanted.contains(test.id.stable_id(project).as_str()));
  }
  plan.suites.retain(|s| !s.tests.is_empty());
  plan.total_tests = plan.suites.iter().map(|s| s.tests.len()).sum();
}

/// Keep only the tests declared at one of `locations` (`file:line`
/// arguments), or by a function of another module that is called there. The file is compared as a resolved path, so `./a.spec.ts`
/// and `a.spec.ts` name the same file; a column, when both sides have one,
/// must match too.
pub fn filter_by_locations(plan: &mut TestPlan, locations: &[crate::config::TestLocation]) {
  let wanted: Vec<(std::path::PathBuf, usize, Option<usize>)> = locations
    .iter()
    .map(|location| {
      (
        crate::identity::comparable_path(Path::new(&location.file)),
        location.line as usize,
        location.column.map(|c| c as usize),
      )
    })
    .collect();
  let mut paths = crate::identity::ComparablePaths::default();
  let mut is_wanted = |file: &str, at: (Option<usize>, Option<usize>)| {
    let file = paths.of(Path::new(file));
    wanted.iter().any(|(path, line, column)| {
      *path == file
        && at.0 == Some(*line)
        && match (column, at.1) {
          (Some(want), Some(have)) => *want == have,
          _ => true,
        }
    })
  };
  for suite in &mut plan.suites {
    suite.tests.retain(|test| {
      let id = &test.id;
      let called_at = id.origin.as_ref().and_then(|origin| origin.called_at);
      is_wanted(id.source_file(), (id.line, id.column))
        || called_at.is_some_and(|(line, column)| is_wanted(&id.file, (Some(line), Some(column))))
    });
  }
  plan.suites.retain(|s| !s.tests.is_empty());
  plan.total_tests = plan.suites.iter().map(|s| s.tests.len()).sum();
}

/// Give every test the tags its run has, ahead of its own.
pub fn tag_all(plan: &mut TestPlan, tags: &[String]) {
  for test in plan.suites.iter_mut().flat_map(|suite| &mut suite.tests) {
    for tag in tags.iter().rev() {
      let has = |a: &TestAnnotation| matches!(a, TestAnnotation::Tag(t) if t == tag);
      if !test.annotations.iter().any(has) {
        test.annotations.insert(0, TestAnnotation::Tag(tag.clone()));
      }
    }
  }
}

/// Filter a test plan by tag.
pub fn filter_by_tag(plan: &mut TestPlan, tag: &str) {
  for suite in &mut plan.suites {
    suite.tests.retain(|test| {
      test
        .annotations
        .iter()
        .any(|a| matches!(a, TestAnnotation::Tag(t) if t == tag))
    });
  }
  plan.suites.retain(|s| !s.tests.is_empty());
  plan.total_tests = plan.suites.iter().map(|s| s.tests.len()).sum();
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::model::{TestId, TestSuite};
  use std::sync::Arc;

  fn dummy_test(name: &str, annotations: Vec<TestAnnotation>) -> TestCase {
    let id = TestId {
      file: "test.rs".into(),
      suite: Some("suite".into()),
      name: name.into(),
      ..TestId::default()
    };
    TestCase {
      annotations,
      ..TestCase::new(id, |_| async { Ok(()) })
    }
  }

  fn make_plan(tests: Vec<TestCase>, suite_annotations: Vec<TestAnnotation>) -> TestPlan {
    let total = tests.len();
    TestPlan {
      suites: vec![TestSuite {
        name: "suite".into(),
        file: "test.rs".into(),
        tests,
        annotations: suite_annotations,
        scope: Arc::default(),
        remote: None,
      }],
      total_tests: total,
      ..TestPlan::default()
    }
  }

  #[test]
  fn grep_finds_a_test_by_any_of_its_names() {
    let tag = |name: &str| TestAnnotation::Tag(name.into());
    let plan = make_plan(
      vec![
        dummy_test("login", vec![tag("@smoke"), tag("@fast")]),
        dummy_test("login_2", vec![]),
      ],
      vec![],
    );
    let kept = |pattern: &str, invert| {
      let mut plan = plan.clone();
      filter_by_grep(&mut plan, pattern, invert);
      let tests = plan.suites.iter().flat_map(|suite| &suite.tests);
      tests.map(|test| test.id.name.clone()).collect::<Vec<_>>()
    };
    for pattern in [
      "@smoke",
      "login @smoke @fast$",
      "^test.rs > suite > login$",
      "^test.rs suite login @smoke",
      "^(?:suite::login)$",
      "^login$",
    ] {
      assert_eq!(kept(pattern, false), ["login"], "{pattern}");
      assert_eq!(kept(pattern, true), ["login_2"], "not {pattern}");
    }
    assert_eq!(kept("logout", false), [""; 0]);
  }

  #[test]
  fn a_serial_suites_name_selects_all_of_its_tests() {
    let mut plan = make_plan(vec![dummy_test("adds", vec![]), dummy_test("pays", vec![])], vec![]);
    let mut parallel = plan.clone();
    plan.suites[0].scope = Arc::new(crate::scope::SuiteScope {
      mode: Some(crate::model::SuiteMode::Serial),
      ..Default::default()
    });
    filter_by_grep(&mut plan, r"^(?:suite \(serial\))$", false);
    assert_eq!(plan.total_tests, 2);
    filter_by_grep(&mut parallel, r"^(?:suite \(serial\))$", false);
    assert_eq!(parallel.total_tests, 0);
  }

  #[test]
  fn forbid_only_no_only_markers() {
    let plan = make_plan(vec![dummy_test("test1", vec![]), dummy_test("test2", vec![])], vec![]);
    assert!(check_forbid_only(&plan).is_ok());
  }

  #[test]
  fn forbid_only_detects_test_level_only() {
    let plan = make_plan(
      vec![
        dummy_test("normal", vec![]),
        dummy_test("focused", vec![TestAnnotation::Only]),
      ],
      vec![],
    );
    let err = check_forbid_only(&plan).unwrap_err();
    assert_eq!(err.tests.len(), 1);
    assert!(err.tests[0].contains("focused"));
  }

  #[test]
  fn forbid_only_detects_suite_level_only() {
    let plan = make_plan(
      vec![dummy_test("test1", vec![]), dummy_test("test2", vec![])],
      vec![TestAnnotation::Only],
    );
    let err = check_forbid_only(&plan).unwrap_err();
    assert_eq!(err.tests.len(), 2);
  }

  #[test]
  fn filter_by_only_keeps_only_marked_tests() {
    let mut plan = make_plan(
      vec![
        dummy_test("normal1", vec![]),
        dummy_test("focused", vec![TestAnnotation::Only]),
        dummy_test("normal2", vec![]),
      ],
      vec![],
    );
    filter_by_only(&mut plan);
    assert_eq!(plan.total_tests, 1);
    assert_eq!(plan.suites[0].tests[0].id.name, "focused");
  }

  #[test]
  fn filter_by_only_no_only_keeps_all() {
    let mut plan = make_plan(vec![dummy_test("test1", vec![]), dummy_test("test2", vec![])], vec![]);
    filter_by_only(&mut plan);
    assert_eq!(plan.total_tests, 2);
  }

  #[test]
  fn filter_by_only_suite_level_keeps_all_in_suite() {
    let mut plan = make_plan(
      vec![dummy_test("test1", vec![]), dummy_test("test2", vec![])],
      vec![TestAnnotation::Only],
    );
    filter_by_only(&mut plan);
    assert_eq!(plan.total_tests, 2);
  }

  #[test]
  fn forbid_only_error_message_format() {
    let plan = make_plan(vec![dummy_test("focused", vec![TestAnnotation::Only])], vec![]);
    let err = check_forbid_only(&plan).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("test.only() found in 1 test(s)"));
    assert!(msg.contains("focused"));
  }

  #[test]
  fn filter_by_rerun_keeps_matching_tests() {
    let dir = std::env::temp_dir().join("ferrijs_test_rerun_test");
    std::fs::create_dir_all(&dir).unwrap();
    let rerun_path = dir.join("@rerun.txt");
    std::fs::write(&rerun_path, "test.rs:10\n").unwrap();

    let mut plan = make_plan(
      vec![
        {
          let mut t = dummy_test("match", vec![]);
          t.id.line = Some(10);
          t
        },
        dummy_test("nomatch", vec![]),
      ],
      vec![],
    );
    filter_by_rerun(&mut plan, &rerun_path);
    assert_eq!(plan.total_tests, 1);
    assert_eq!(plan.suites[0].tests[0].id.name, "match");

    std::fs::remove_dir_all(&dir).expect("remove the test directory");
  }

  #[test]
  fn filter_by_rerun_missing_file_keeps_all() {
    let mut plan = make_plan(vec![dummy_test("test1", vec![]), dummy_test("test2", vec![])], vec![]);
    filter_by_rerun(&mut plan, Path::new("/nonexistent/@rerun.txt"));
    assert_eq!(plan.total_tests, 2);
  }

  #[test]
  fn filter_by_rerun_empty_file_keeps_all() {
    let dir = std::env::temp_dir().join("ferrijs_test_rerun_empty");
    std::fs::create_dir_all(&dir).unwrap();
    let rerun_path = dir.join("@rerun.txt");
    std::fs::write(&rerun_path, "  \n").unwrap();

    let mut plan = make_plan(vec![dummy_test("test1", vec![]), dummy_test("test2", vec![])], vec![]);
    filter_by_rerun(&mut plan, &rerun_path);
    assert_eq!(plan.total_tests, 2);

    std::fs::remove_dir_all(&dir).expect("remove the test directory");
  }

  #[test]
  fn filter_by_rerun_matches_full_name() {
    let dir = std::env::temp_dir().join("ferrijs_test_rerun_fullname");
    std::fs::create_dir_all(&dir).unwrap();
    let rerun_path = dir.join("@rerun.txt");
    std::fs::write(&rerun_path, "test.rs > suite > focused\n").unwrap();

    let mut plan = make_plan(vec![dummy_test("focused", vec![]), dummy_test("other", vec![])], vec![]);
    filter_by_rerun(&mut plan, &rerun_path);
    assert_eq!(plan.total_tests, 1);
    assert_eq!(plan.suites[0].tests[0].id.name, "focused");

    std::fs::remove_dir_all(&dir).expect("remove the test directory");
  }
}

/// How a path glob reads, as minimatch does with `{ nocase, dot }`: `*`
/// stays within one directory, case is ignored, dotfiles are included.
const PATH_GLOB: glob::MatchOptions = glob::MatchOptions {
  case_sensitive: false,
  require_literal_separator: true,
  require_literal_leading_dot: false,
};

/// Playwright's `createFileMatcher` (`packages/playwright/src/util.ts`): a glob not already
/// starting with `**/` is given one, so `console/**/*.spec.ts` matches wherever `console` sits,
/// and is matched ignoring case, with dotfiles included. A regular expression is searched for.
/// Either way it is the file's absolute path that is matched.
#[derive(Debug, Clone, Default)]
pub struct FileMatcher {
  globs: Vec<glob::Pattern>,
  expressions: Vec<regex::Regex>,
}

impl FileMatcher {
  /// Drops a pattern that does not parse, with a warning naming it.
  #[must_use]
  pub fn new<P: Clone + Into<FilePattern>>(patterns: &[P]) -> Self {
    let mut matcher = Self::default();
    for pattern in patterns {
      match pattern.clone().into() {
        FilePattern::Glob(glob) => matcher.add_glob(&glob),
        FilePattern::RegExp(expression) => match expression.compile() {
          Ok(expression) => matcher.expressions.push(expression),
          Err(error) => tracing::warn!("ignoring a file pattern: {error}"),
        },
      }
    }
    matcher
  }

  fn add_glob(&mut self, glob: &str) {
    for glob in expand_braces(&glob.replace('\\', "/")) {
      let anchored = if glob.starts_with("**/") || Path::new(&glob).is_absolute() {
        glob
      } else {
        format!("**/{}", glob.trim_start_matches('/'))
      };
      match glob::Pattern::new(&anchored) {
        Ok(pattern) => self.globs.push(pattern),
        Err(error) => tracing::warn!("ignoring the file pattern {anchored}: {error}"),
      }
    }
  }

  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.globs.is_empty() && self.expressions.is_empty()
  }

  /// Whether a glob names everything under `directory`, which then need not be read.
  #[must_use]
  pub fn covers(&self, directory: &Path) -> bool {
    let inside = directory.join("file").to_string_lossy().replace('\\', "/");
    self
      .globs
      .iter()
      .any(|glob| glob.as_str().ends_with("/**") && glob.matches_with(&inside, PATH_GLOB))
  }

  /// Whether `file`, an absolute path, matches any pattern.
  #[must_use]
  pub fn matches(&self, file: &Path) -> bool {
    let native = file.to_string_lossy();
    let path = native.replace('\\', "/");
    self.globs.iter().any(|pattern| pattern.matches_with(&path, PATH_GLOB))
      || self
        .expressions
        .iter()
        .any(|expression| expression.is_match(&native) || expression.is_match(&path))
  }
}

/// Every glob a `{a,b}` in `glob` stands for. Braces without a comma are literal, as in
/// minimatch.
#[must_use]
pub fn expand_braces(glob: &str) -> Vec<String> {
  let part = |from: usize, to: usize| glob.get(from..to).unwrap_or_default();
  for (open, _) in glob.match_indices('{') {
    let mut depth = 0;
    let mut cuts = vec![open];
    for (at, c) in glob.char_indices().skip_while(|(at, _)| *at < open) {
      match c {
        '{' => depth += 1,
        '}' => depth -= 1,
        ',' if depth == 1 => cuts.push(at),
        _ => {},
      }
      if depth == 0 {
        cuts.push(at);
        break;
      }
    }
    if depth == 0 && cuts.len() > 2 {
      let (before, after) = (part(0, open), part(cuts[cuts.len() - 1] + 1, glob.len()));
      return cuts
        .windows(2)
        .flat_map(|ends| expand_braces(&format!("{before}{}{after}", part(ends[0] + 1, ends[1]))))
        .collect();
    }
  }
  vec![glob.to_owned()]
}

/// The positional file arguments of a test command (`test a.spec.ts dir/`).
/// Playwright reads each as a regular expression over the absolute path
/// (`forceRegExp`), so `console/dunning` and `dunning.spec.ts` both pick
/// the file; paths and globs are taken as well. An
/// argument naming a file or directory that exists picks that file or
/// what is under it; one with glob characters picks what it matches as a
/// glob from the working directory or as an expression.
#[derive(Debug, Clone, Default)]
pub struct FileFilter {
  entries: Vec<FileFilterEntry>,
}

#[derive(Debug, Clone)]
enum FileFilterEntry {
  Path(std::path::PathBuf),
  Expression(regex::Regex),
  GlobOrExpression(glob::Pattern, Option<regex::Regex>),
}

impl FileFilter {
  #[must_use]
  pub fn new(args: &[String], cwd: &Path) -> Self {
    let entries = args
      .iter()
      .filter_map(|arg| {
        let path = cwd.join(arg);
        if path.exists() {
          return Some(FileFilterEntry::Path(crate::identity::comparable_path(&path)));
        }
        let expression = regex::RegexBuilder::new(arg).case_insensitive(true).build().ok();
        // Anchored at the working directory as files are compared: links
        // followed, so `/var/...` and `/private/var/...` agree.
        let anchored = crate::identity::comparable_path(cwd).join(arg);
        if arg.contains(['*', '?', '['])
          && let Ok(glob) = glob::Pattern::new(&anchored.to_string_lossy().replace('\\', "/"))
        {
          return Some(FileFilterEntry::GlobOrExpression(glob, expression));
        }
        expression.map(FileFilterEntry::Expression)
      })
      .collect();
    Self { entries }
  }

  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  /// Whether `file` is one the arguments pick.
  #[must_use]
  pub fn matches(&self, file: &Path) -> bool {
    let comparable = crate::identity::comparable_path(file);
    let text = comparable.to_string_lossy().replace('\\', "/");
    self.entries.iter().any(|entry| match entry {
      FileFilterEntry::Path(path) => comparable.starts_with(path),
      FileFilterEntry::Expression(expression) => expression.is_match(&text),
      FileFilterEntry::GlobOrExpression(glob, expression) => {
        glob.matches_with(&text, PATH_GLOB) || expression.as_ref().is_some_and(|expression| expression.is_match(&text))
      },
    })
  }
}

/// Keep only the suites whose file `files` names, and the tests from a module that one of
/// `locations` does.
pub fn filter_by_named_files(plan: &mut TestPlan, files: &FileFilter, locations: &[crate::config::TestLocation]) {
  let mut paths = crate::identity::ComparablePaths::default();
  let modules: Vec<std::path::PathBuf> = locations
    .iter()
    .map(|location| crate::identity::comparable_path(Path::new(&location.file)))
    .collect();
  plan.suites.retain_mut(|suite| {
    if !files.matches(&paths.of(Path::new(&suite.file))) {
      suite.tests.retain(|test| {
        let origin = test.id.origin.as_ref();
        origin.is_some_and(|origin| modules.contains(&paths.of(Path::new(&origin.file))))
      });
    }
    !suite.tests.is_empty()
  });
  plan.total_tests = plan.suites.iter().map(|s| s.tests.len()).sum();
}

/// Keep only the suites whose file `keep` accepts.
pub fn filter_by_file(plan: &mut TestPlan, keep: impl Fn(&Path) -> bool) {
  let mut paths = crate::identity::ComparablePaths::default();
  plan.suites.retain(|suite| keep(&paths.of(Path::new(&suite.file))));
  plan.total_tests = plan.suites.iter().map(|s| s.tests.len()).sum();
}

#[cfg(test)]
mod file_selection_tests {
  use super::{FileFilter, FileMatcher};
  use std::path::Path;

  #[test]
  fn a_pattern_matches_wherever_its_directory_sits_ignoring_case() {
    let console = FileMatcher::new(&["console/**/*.spec.ts".to_owned()]);
    assert!(console.matches(Path::new("/repo/e2e/console/dunning.spec.ts")));
    assert!(console.matches(Path::new("/repo/e2e/Console/deep/billing.SPEC.ts")));
    assert!(!console.matches(Path::new("/repo/e2e/learning.spec.ts")));
    let ignore = FileMatcher::new(&["console/**".to_owned()]);
    assert!(ignore.matches(Path::new("/repo/e2e/console/owner.setup.ts")));
    let star = FileMatcher::new(&["*.spec.ts".to_owned()]);
    assert!(star.matches(Path::new("/repo/e2e/a.spec.ts")));
    let dotted = FileMatcher::new(&["**/*.ts".to_owned()]);
    assert!(dotted.matches(Path::new("/repo/.hidden/a.ts")));
  }

  #[test]
  fn positional_files_pick_by_path_by_expression_or_by_glob() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("e2e/console")).expect("dirs");
    for file in ["e2e/console/dunning.spec.ts", "e2e/learning.spec.ts"] {
      std::fs::write(root.join(file), "").expect("write");
    }
    let dunning = root.join("e2e/console/dunning.spec.ts");
    let learning = root.join("e2e/learning.spec.ts");

    let by_path = FileFilter::new(&["e2e/console".to_owned()], root);
    assert!(by_path.matches(&dunning) && !by_path.matches(&learning));
    let by_expression = FileFilter::new(&["DUNNING".to_owned()], root);
    assert!(by_expression.matches(&dunning) && !by_expression.matches(&learning));
    let by_glob = FileFilter::new(&["e2e/*.spec.ts".to_owned()], root);
    assert!(!by_glob.matches(&dunning) && by_glob.matches(&learning));
  }
}
