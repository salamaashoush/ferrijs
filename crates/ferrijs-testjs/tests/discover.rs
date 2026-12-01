//! Which files a test run collects.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use ferrijs_test::config::TestConfig;
use ferrijs_testjs::JsFrontend;

fn touch(root: &Path, file: &str) {
  let path = root.join(file);
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, "").unwrap();
}

fn names(root: &Path, config: &TestConfig) -> Vec<String> {
  JsFrontend::discover(config, root)
    .iter()
    .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"))
    .collect()
}

#[test]
fn the_default_patterns_find_test_and_spec_files_at_any_depth_in_name_order() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  for file in [
    "b.spec.ts",
    "a/deep/c.test.js",
    "a/one.test.ts",
    "helpers.ts",
    "notes.test.md",
  ] {
    touch(root, file);
  }
  assert_eq!(
    names(root, &TestConfig::default()),
    ["a/deep/c.test.js", "a/one.test.ts", "b.spec.ts"]
  );
}

#[test]
fn node_modules_is_never_collected() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  touch(root, "node_modules/pkg/index.test.ts");
  touch(root, "tests/node_modules/x.spec.ts");
  touch(root, "tests/real.spec.ts");
  assert_eq!(names(root, &TestConfig::default()), ["tests/real.spec.ts"]);
}

#[test]
fn test_dir_test_match_and_test_ignore_narrow_the_set() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  for file in ["tests/keep.check.ts", "tests/skip.check.ts", "other/keep.check.ts"] {
    touch(root, file);
  }
  let config = TestConfig {
    test_dir: Some("tests".to_owned()),
    test_match: vec!["*.check.ts".to_owned()],
    test_ignore: vec!["**/skip.*".to_owned()],
    ..TestConfig::default()
  };
  assert_eq!(names(root, &config), ["tests/keep.check.ts"]);
}
