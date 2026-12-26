//! What a host is told of the time that test files take to load.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ferrijs_bundle::BytecodeCache;
use ferrijs_test::loads::{LoadReport, ModuleLoad};
use ferrijs_test::{JsFrontend, RealmFactory};
use ferrijs_test_runner::config::TestConfig;

#[derive(Debug)]
struct Plain;

impl RealmFactory for Plain {
  fn builder(&self) -> ferrijs::Builder {
    ferrijs::Runtime::builder()
  }
}

const WAIT: &str = "{ const end = performance.now() + 20; while (performance.now() < end); }";

fn project() -> (tempfile::TempDir, PathBuf) {
  let dir = tempfile::tempdir().expect("folder");
  let root = std::fs::canonicalize(dir.path()).expect("root");
  let log = |name: &str| format!("(globalThis.ran ??= []).push('{name}');");
  let files = [
    (
      "a.spec.ts",
      format!(
        "import {{ test }} from 'ferrijs/test'; import {{ slow }} from 'slow'; import './left'; import cjs from 'acme-cjs'; {} test('a ' + ran.join(), () => {{ slow; cjs }});",
        log("a")
      ),
    ),
    (
      "b.spec.ts",
      format!(
        "import {{ test }} from 'ferrijs/test'; import './shared'; {} test('b ' + ran.join(), () => {{}});",
        log("b")
      ),
    ),
    (
      "shared.ts",
      format!("{} export const shared: number = 1;", log("shared")),
    ),
    // `after` runs between the two that import each other.
    (
      "left.ts",
      format!("import './shared'; import './right'; import './after'; {}", log("left")),
    ),
    ("right.ts", format!("import './left'; {}", log("right"))),
    ("after.ts", log("after")),
    (
      "node_modules/slow/package.json",
      r#"{"name":"slow","type":"module","main":"index.js"}"#.to_owned(),
    ),
    (
      "node_modules/slow/index.js",
      format!("{} {WAIT} export const slow = 1;", log("slow")),
    ),
    (
      "node_modules/acme-cjs/index.js",
      format!("require('./inner'); {} module.exports = 1;", log("cjs")),
    ),
    ("node_modules/acme-cjs/inner.js", format!("{} {WAIT}", log("inner"))),
  ];
  for (name, text) in files {
    let file = root.join(name);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
  }
  (dir, root)
}

async fn titles(frontend: &JsFrontend, root: &Path) -> Vec<String> {
  let config = TestConfig::default();
  let source = Box::pin(frontend.load(&config, root)).await;
  let source = source.expect("loads").expect("tests");
  source.collected.tests.iter().map(|test| test.title.clone()).collect()
}

fn module<'a>(report: &'a LoadReport, name: &str) -> &'a ModuleLoad {
  let found = report.modules.iter().find(|module| module.path.ends_with(name));
  found.unwrap_or_else(|| {
    panic!(
      "{name} in {:?}",
      report.modules.iter().map(|m| &m.path).collect::<Vec<_>>()
    )
  })
}

#[tokio::test]
async fn a_file_is_told_what_it_waited_for() {
  let (_dir, root) = project();
  let cache = BytecodeCache::at(root.join("cache"));
  let plain = JsFrontend::new(Arc::new(Plain), "load-report").with_cache(BytecodeCache::disabled());
  let expected = titles(&plain, &root).await;
  assert_eq!(expected[0], "a slow,shared,right,after,left,inner,cjs,a");
  assert!(plain.load_report().is_none());

  let timed = JsFrontend::new(Arc::new(Plain), "load-report")
    .with_cache(cache)
    .with_load_report();
  assert!(timed.load_report().is_none());
  assert_eq!(
    titles(&timed, &root).await,
    expected,
    "the same modules in the same order"
  );
  let report = timed.load_report().expect("report");

  let slow = module(&report, "slow/index.js");
  assert!(slow.cost.evaluate_ms >= 20.0, "{slow:?}");
  assert_eq!(slow.package.as_deref(), Some("slow"));
  assert_eq!(slow.imported_by, Some(root.join("a.spec.ts")));
  let (outer, inner) = (
    module(&report, "acme-cjs/index.js"),
    module(&report, "acme-cjs/inner.js"),
  );
  assert!(
    inner.cost.evaluate_ms >= 20.0 && outer.cost.evaluate_ms < 20.0,
    "{outer:?} {inner:?}"
  );
  assert!(outer.evaluate_total_ms >= 20.0, "{outer:?}");
  assert_eq!(inner.imported_by, Some(outer.path.clone()));
  let left = module(&report, "left.ts");
  assert_eq!(left.timed_with, [root.join("after.ts"), root.join("right.ts")]);
  assert!(module(&report, "a.spec.ts").evaluate_total_ms >= 40.0);
  assert!(
    report
      .modules
      .iter()
      .any(|module| module.cost.transform_ms > 0.0 && module.cost.bytecode_ms > 0.0)
  );

  let [a, b] = report.files.as_slice() else {
    panic!("two files")
  };
  assert_eq!((&a.file, &b.file), (&root.join("a.spec.ts"), &root.join("b.spec.ts")));
  assert_eq!((a.cost.modules, b.cost.modules), (8, 2), "{a:?} {b:?}");
  assert!(a.cost.evaluate_ms >= 40.0 && b.cost.evaluate_ms < 20.0);
  let mut packages: Vec<_> = a
    .packages
    .iter()
    .map(|package| (package.name.as_str(), package.cost.modules))
    .collect();
  packages.sort_unstable();
  assert_eq!(packages, [("acme-cjs", 2), ("slow", 1)]);
  assert_eq!(a.cost.cached, 0);

  // Again, now that all of it is in the cache, and then with one file changed.
  assert_eq!(titles(&timed, &root).await, expected);
  let warm = timed.load_report().expect("report");
  assert_eq!(warm.files[0].cost.cached, 8);
  assert!(
    warm
      .modules
      .iter()
      .all(|module| module.cost.transform_ms + module.cost.bytecode_ms == 0.0)
  );
  std::fs::write(
    root.join("shared.ts"),
    "(globalThis.ran ??= []).push('shared'); export const other = 2;",
  )
  .unwrap();
  assert_eq!(titles(&timed, &root).await, expected);
  let edited = timed.load_report().expect("report");
  assert_eq!((edited.files[0].cost.cached, edited.files[1].cost.cached), (7, 1));

  // A file alone is compiled as the bundle itself.
  let only = timed
    .load_files(vec![root.join("b.spec.ts")], &TestConfig::default(), &root)
    .await;
  assert!(only.is_ok_and(|source| source.is_some()));
  let report = timed.load_report().expect("report");
  assert_eq!((report.files.len(), report.files[0].cost.modules), (1, 2), "{report:?}");
  assert_eq!(module(&report, "shared.ts").imported_by, Some(root.join("b.spec.ts")));
}

#[tokio::test]
async fn what_a_module_throws_is_told_as_ever() {
  let (_dir, root) = project();
  std::fs::write(root.join("shared.ts"), "\nthrow new TypeError('no');").unwrap();
  let plain = JsFrontend::new(Arc::new(Plain), "load-report").with_cache(BytecodeCache::disabled());
  let expected = plain
    .load(&TestConfig::default(), &root)
    .await
    .err()
    .expect("fails")
    .to_string();
  let timed = JsFrontend::new(Arc::new(Plain), "load-report")
    .with_cache(BytecodeCache::disabled())
    .with_load_report();
  let error = timed
    .load(&TestConfig::default(), &root)
    .await
    .err()
    .expect("fails")
    .to_string();
  assert!(error.contains("no") && error.contains("shared.ts:2"), "{error}");
  assert_eq!(error, expected);
  assert!(timed.load_report().is_none());
}
