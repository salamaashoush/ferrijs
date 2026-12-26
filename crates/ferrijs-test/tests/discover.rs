//! Which files a test run collects.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use ferrijs_test::JsFrontend;
use ferrijs_test_runner::config::TestConfig;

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
    test_match: vec!["*.check.ts".into()],
    test_ignore: vec!["**/skip.*".into()],
    ..TestConfig::default()
  };
  assert_eq!(names(root, &config), ["tests/keep.check.ts"]);
}

#[test]
fn what_git_ignores_is_left_out_unless_a_test_dir_is_named() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  for file in ["built/a.spec.ts", "src/b.spec.ts", "src/c.gen.spec.ts"] {
    touch(root, file);
  }
  std::fs::write(root.join(".gitignore"), "built/\n*.gen.spec.ts\n").unwrap();
  let config = TestConfig::default();
  assert_eq!(names(root, &config), ["src/b.spec.ts"]);
  let all = ["built/a.spec.ts", "src/b.spec.ts", "src/c.gen.spec.ts"];
  let config = TestConfig {
    respect_git_ignore: Some(false),
    ..config
  };
  assert_eq!(names(root, &config), all);
  let config = TestConfig {
    test_dir: Some(".".into()),
    respect_git_ignore: None,
    ..config
  };
  assert_eq!(names(root, &config).len(), all.len());
}

#[test]
fn projects_have_their_files_by_glob_brace_or_expression() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  for file in ["a.setup.ts", "a.check.ts", "b.spec.ts", "Smoke.ts", "old/z.spec.ts"] {
    touch(root, file);
  }
  let config: TestConfig = serde_json::from_value(serde_json::json!({
    "testIgnore": "old/**",
    "projects": [
      { "name": "setup", "testMatch": "*.{setup,check}.ts" },
      { "name": "smoke", "testMatch": { "regExp": "smoke\\.ts$", "flags": "i" } },
      { "name": "all" },
    ],
  }))
  .unwrap();
  assert_eq!(
    names(root, &config),
    ["Smoke.ts", "a.check.ts", "a.setup.ts", "b.spec.ts"]
  );
}
