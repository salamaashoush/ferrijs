//! What a module declares outside of a `describe` is for each test file that imports it, however
//! many of them one realm has evaluated it for.

#![allow(clippy::expect_used, clippy::unwrap_used, reason = "a test says so by failing")]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ferrijs_test::JsFrontend;
use ferrijs_test_runner::config::{CliOverrides, ShardArg, TestConfig, TestLocation};
use ferrijs_test_runner::identity::comparable_path;
use ferrijs_test_runner::model::TestOutcome;
use ferrijs_test_runner::reporter::{Reporter, ReporterEvent, product};
use ferrijs_test_runner::runner::TestRunner;

/// Logs each hook with the name that the helper gives itself.
const HOOKS: &str = "
  import { test } from 'ferrijs/test';
  import { log } from './log';
  for (const kind of ['beforeAll', 'beforeEach', 'afterEach', 'afterAll'] as const) test[kind](() => log(`NAME ${kind}`));
";

fn hooks(name: &str) -> String {
  HOOKS.replace("NAME", name)
}

/// A test file with one test, `name`, after `imports`.
fn spec(name: &str, imports: &str) -> String {
  format!(
    "import {{ test }} from 'ferrijs/test'; import {{ log }} from './log'; {imports}
     test('{name}', () => log('{name}'));"
  )
}

struct Project {
  dir: tempfile::TempDir,
  log: PathBuf,
}

impl Project {
  fn of(files: &[(&str, String)]) -> Self {
    let dir = tempfile::tempdir().expect("folder");
    let log = dir.path().join("log.txt");
    let place = serde_json::to_string(&log).expect("a path in UTF-8");
    let logger = format!(
      "import {{ appendFileSync }} from 'node:fs'; export const log = (line: string) => appendFileSync({place}, line + '\\n');"
    );
    std::fs::write(dir.path().join("log.ts"), logger).unwrap();
    for (name, text) in files {
      std::fs::write(dir.path().join(name), text).unwrap();
    }
    Self { dir, log }
  }

  fn path(&self) -> &Path {
    self.dir.path()
  }

  async fn run(&self, workers: u32, overrides: CliOverrides) -> Vec<String> {
    Box::pin(self.run_on(workers, overrides)).await.0
  }

  async fn outcomes(&self, overrides: CliOverrides) -> (Vec<String>, Vec<Arc<TestOutcome>>) {
    Box::pin(self.run_on(1, overrides)).await
  }

  /// The log of a run, and the outcome of each attempt.
  async fn run_on(&self, workers: u32, overrides: CliOverrides) -> (Vec<String>, Vec<Arc<TestOutcome>>) {
    std::fs::write(&self.log, "").unwrap();
    // The next run would start with what took longest.
    let _ = std::fs::remove_file(self.path().join(product().data_dir).join("test-timings.json"));
    let config = TestConfig {
      test_dir: Some(self.path().display().to_string()),
      config_dir: Some(self.path().to_path_buf()),
      output_dir: self.path().join("results"),
      workers: Some(workers),
      timeout: 5000,
      reporter: Vec::new(),
      ..TestConfig::default()
    };
    let realm = || ferrijs::Runtime::builder().permissions(ferrijs::Permissions::all());
    let files = JsFrontend::select(
      JsFrontend::discover(&config, self.path()),
      &config,
      &overrides,
      self.path(),
    );
    let (plan, sessions) = JsFrontend::new(Arc::new(realm), "ferrijs-test-imported")
      .plan_files(files, &config, self.path())
      .await
      .expect("plan")
      .expect("a test file");
    let seen = Arc::default();
    let mut runner = TestRunner::new(config, overrides);
    runner.add_reporter(Box::new(Seen(Arc::clone(&seen))));
    runner.run(plan).await;
    sessions.teardown().await;
    let log = std::fs::read_to_string(&self.log).unwrap();
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    (log.lines().map(str::to_owned).collect(), seen)
  }
}

struct Seen(Arc<Mutex<Vec<Arc<TestOutcome>>>>);

#[async_trait::async_trait]
impl Reporter for Seen {
  async fn on_event(&mut self, event: &ReporterEvent) {
    if let ReporterEvent::TestFinished { outcome } = event {
      self.0.lock().unwrap().push(Arc::clone(outcome));
    }
  }
}

async fn run(files: &[(&str, String)]) -> Vec<String> {
  Box::pin(Project::of(files).run(1, CliOverrides::default())).await
}

/// What a test sees of the hooks that `names` declared, in the order they were evaluated.
fn around(names: &[&str], test: &str) -> Vec<String> {
  let of = |kind: &str| names.iter().map(|name| format!("{name} {kind}")).collect::<Vec<_>>();
  [
    of("beforeAll"),
    of("beforeEach"),
    vec![test.to_owned()],
    of("afterEach"),
    of("afterAll"),
  ]
  .concat()
}

#[tokio::test(flavor = "multi_thread")]
async fn hooks_are_for_the_file_that_imports_them() {
  let files = [
    ("helper.ts", hooks("helper")),
    ("a.spec.ts", spec("a", "import './helper';")),
  ];
  assert_eq!(Box::pin(run(&files)).await, around(&["helper"], "a"));
}

#[tokio::test(flavor = "multi_thread")]
async fn hooks_are_for_each_file_that_imports_them_and_no_other() {
  let project = Project::of(&[
    ("helper.ts", hooks("helper")),
    ("a.spec.ts", spec("a", "import './helper';")),
    ("b.spec.ts", spec("b", "import './helper';")),
    ("c.spec.ts", spec("c", "")),
  ]);
  let log = Box::pin(project.run(1, CliOverrides::default())).await;
  let expected = [around(&["helper"], "a"), around(&["helper"], "b"), vec!["c".to_owned()]].concat();
  assert_eq!(log, expected);

  let mut apart = Box::pin(project.run(3, CliOverrides::default())).await;
  let mut expected = expected;
  apart.sort();
  expected.sort();
  assert_eq!(apart, expected, "on a worker for each file");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_that_two_paths_lead_to_counts_once_and_the_innermost_is_first() {
  let outer = |name: &str| format!("import './inner'; {}", hooks(name));
  let files = [
    ("inner.ts", hooks("inner")),
    ("left.ts", outer("left")),
    ("right.ts", outer("right")),
    (
      "a.spec.ts",
      spec(
        "a",
        &format!(
          "import './left'; import './right'; {}",
          hooks("own").replace("import", "//")
        ),
      ),
    ),
  ];
  let log = Box::pin(run(&files)).await;
  assert_eq!(log, around(&["inner", "left", "right", "own"], "a"));
}

#[tokio::test(flavor = "multi_thread")]
async fn options_modes_and_modifiers_are_for_each_importing_file() {
  let base = "import { test as base } from 'ferrijs/test'; import { log } from './log';
    export const test = base.extend<{ who: string }>({ who: ['nobody', { option: true }] });";
  let helper = "import { test } from './base'; import { log } from './log';
    test.use({ who: 'helper' });
    test.describe.configure({ retries: 1 });
    test.skip(({ who }) => who === 'skipped', 'by the helper');";
  let file = |name: &str, imports: &str| {
    format!(
      "import {{ test }} from './base'; import {{ log }} from './log'; {imports}
       test('{name}', ({{ who }}, info) => {{ log(`{name} ${{who}} ${{info.retry}}`); if (!info.retry) throw new Error('once'); }});
       test.describe('inside', () => {{ test.use({{ who: 'skipped' }}); test('not run', () => log('{name} ran it')); }});"
    )
  };
  let files = [
    ("base.ts", base.to_owned()),
    ("helper.ts", helper.to_owned()),
    ("a.spec.ts", file("a", "import './helper';")),
    ("b.spec.ts", file("b", "import './helper'; test.use({ who: 'own' });")),
  ];
  let log = Box::pin(run(&files)).await;
  assert_eq!(log, ["a helper 0", "a helper 1", "b own 0", "b own 1"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_modifier_of_a_module_is_for_each_importing_file_as_if_it_were_its_own() {
  for kind in ["skip", "fixme", "fail", "slow"] {
    for condition in ["true, 'here'", "() => true, 'here'"] {
      let modifier = format!("test.{kind}({condition});");
      let helper = format!("import {{ test }} from 'ferrijs/test'; {modifier}");
      let files = [
        ("helper.ts", helper),
        ("a.spec.ts", spec("a", "import './helper';")),
        ("b.spec.ts", spec("b", "import './helper';")),
        ("c.spec.ts", spec("c", "")),
        ("own.spec.ts", spec("own", &modifier)),
      ];
      let (log, seen) = Box::pin(Project::of(&files).outcomes(CliOverrides::default())).await;
      let of = |name: &str| {
        let outcome = seen.iter().find(|outcome| outcome.test_id.name == name);
        let outcome = outcome.expect("an outcome");
        (outcome.status, outcome.expected_status, outcome.timeout)
      };
      let runs = matches!(kind, "fail" | "slow");
      let expected = if runs { vec!["a", "b", "c", "own"] } else { vec!["c"] };
      assert_eq!(log, expected, "{modifier}");
      assert_ne!(of("own"), of("c"), "{modifier}");
      assert_eq!(of("a"), of("own"), "{modifier}");
      assert_eq!(of("b"), of("own"), "{modifier}");
    }
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_called_function_declares_is_for_the_file_that_calls_it() {
  let setup = "import { test } from 'ferrijs/test'; import { log } from './log';
    export const setup = (name: string) => test.beforeEach(() => log(`for ${name}`));";
  let files = [
    ("helper.ts", setup.to_owned()),
    ("a.spec.ts", spec("a", "import { setup } from './helper'; setup('a');")),
    ("b.spec.ts", spec("b", "import { setup } from './helper'; void setup;")),
  ];
  assert_eq!(Box::pin(run(&files)).await, ["for a", "a", "b"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_is_required_declares_for_each_file_too() {
  let helper = "const { test } = require('ferrijs/test'); const { appendFileSync } = require('node:fs');
    test.beforeEach(() => appendFileSync(LOG, 'helper\\n'));";
  let project = Project::of(&[
    ("a.spec.ts", spec("a", "import './helper.cjs';")),
    ("b.spec.ts", spec("b", "import './outer.cjs';")),
    ("outer.cjs", "require('./helper.cjs');".to_owned()),
  ]);
  let helper = helper.replace("LOG", &serde_json::to_string(&project.log).unwrap());
  std::fs::write(project.path().join("helper.cjs"), helper).unwrap();
  let log = Box::pin(project.run(1, CliOverrides::default())).await;
  assert_eq!(log, ["helper", "a", "helper", "b"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hooks_are_the_same_for_a_part_of_the_run_and_after_a_failure() {
  let two = |name: &str| {
    format!(
      "{}\ntest('{name} fails', () => {{ log('{name} fails'); throw new Error('no'); }});\ntest('{name} last', () => log('{name} last'));",
      spec(name, "import './helper';")
    )
  };
  let project = Project::of(&[
    ("helper.ts", hooks("helper")),
    ("a.spec.ts", two("a")),
    ("b.spec.ts", two("b")),
  ]);
  let grep = CliOverrides {
    grep: Some("b last".to_owned()),
    ..CliOverrides::default()
  };
  assert_eq!(Box::pin(project.run(1, grep)).await, around(&["helper"], "b last"));

  let place = format!("{}:4", project.path().join("b.spec.ts").display());
  let location = TestLocation::parse(&place).expect("a location");
  let by_line = CliOverrides {
    locations: vec![location],
    ..CliOverrides::default()
  };
  assert_eq!(Box::pin(project.run(1, by_line)).await, around(&["helper"], "b last"));

  let log = Box::pin(project.run(1, CliOverrides::default())).await;
  // The worker ends with the test that fails, and the next one has the hooks again.
  let one = |name: &str| {
    let each = |test: &str| {
      vec![
        "helper beforeEach".to_owned(),
        format!("{name}{test}"),
        "helper afterEach".to_owned(),
      ]
    };
    let all = |kind: &str| vec![format!("helper {kind}")];
    [
      all("beforeAll"),
      each(""),
      each(" fails"),
      all("afterAll"),
      around(&["helper"], &format!("{name} last")),
    ]
    .concat()
  };
  assert_eq!(log, [one("a"), one("b")].concat());
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_declared_while_a_test_runs() {
  let declares = [
    ("test.beforeAll()", "test.beforeAll(() => {});"),
    ("test.afterEach()", "test.afterEach(() => {});"),
    ("test.use()", "test.use({});"),
    ("test.describe()", "test.describe('inside', () => {});"),
    ("test.describe.configure()", "test.describe.configure({ retries: 1 });"),
  ];
  let body: Vec<String> = (0..declares.len())
    .map(|at| format!("await import('./late{at}').then(() => log('{at} loaded'), error => log(error.message));"))
    .collect();
  let mut files = vec![(
    "a.spec.ts".to_owned(),
    format!(
      "import {{ test }} from 'ferrijs/test'; import {{ log }} from './log'; test('a', async () => {{ {} }});",
      body.join("\n")
    ),
  )];
  for (at, (_, code)) in declares.iter().enumerate() {
    files.push((
      format!("late{at}.ts"),
      format!("import {{ test }} from 'ferrijs/test'; {code}"),
    ));
  }
  let files: Vec<(&str, String)> = files.iter().map(|(name, text)| (name.as_str(), text.clone())).collect();
  let log = Box::pin(run(&files)).await;
  let refused = |(what, _): &(&str, &str)| {
    format!(
      "{what} was called while a test is running; it belongs at the top level of a test file, or of a module that one imports"
    )
  };
  assert_eq!(log, declares.iter().map(refused).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_loaded_at_the_top_level_declares_for_its_file() {
  let files = [
    ("helper.ts", hooks("helper")),
    ("a.spec.ts", spec("a", "await import('./helper');")),
  ];
  assert_eq!(Box::pin(run(&files)).await, around(&["helper"], "a"));
}

const SHARED: &str = "import { test } from 'ferrijs/test'; import { log } from './log';
  export const works = (name: string) => test.describe(`suite ${name}`, () => {
    test.beforeEach(() => log('suite beforeEach'));
    test('works', ({}, info) => log([name, info.file.split('/').pop(), info.line, info.titlePath[0].split('/').pop(), info.snapshotPath('x').split('/').at(-2)].join(' ')));
  });";

fn shared() -> Project {
  let caller = |name: &str| {
    format!(
      "import {{ test }} from 'ferrijs/test'; import {{ log }} from './log'; import {{ works }} from './shared';
       test.beforeEach(() => log('{name} beforeEach'));
       works('one');
       works('two');"
    )
  };
  Project::of(&[
    ("shared.ts", SHARED.to_owned()),
    ("a.spec.ts", caller("a")),
    ("b.spec.ts", caller("b")),
  ])
}

/// What a run of the suites `names` of the file `of` logs.
fn works(of: &str, names: &[&str]) -> Vec<String> {
  let one = |name: &&str| {
    let file = format!("{of}.spec.ts");
    [
      format!("{of} beforeEach"),
      "suite beforeEach".to_owned(),
      format!("{name} shared.ts 4 {file} {file}-snapshots"),
    ]
  };
  names.iter().flat_map(one).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suite_that_a_called_function_declares_belongs_to_the_calling_file() {
  let project = shared();
  let (log, seen) = Box::pin(project.outcomes(CliOverrides::default())).await;
  assert_eq!(log, [works("a", &["one", "two"]), works("b", &["one", "two"])].concat());

  let mut ids: Vec<String> = seen.iter().map(|outcome| outcome.test_id.stable_id("")).collect();
  ids.sort();
  ids.dedup();
  assert_eq!(ids.len(), 4);
  let (_, again) = Box::pin(project.outcomes(CliOverrides::default())).await;
  let mut same: Vec<String> = again.iter().map(|outcome| outcome.test_id.stable_id("")).collect();
  same.sort();
  assert_eq!(same, ids);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_suite_is_selected_by_its_file_its_place_and_its_call() {
  let project = shared();
  let only = |file: &str, line: Option<u32>| {
    let file = project.path().join(file).display().to_string();
    CliOverrides {
      locations: line
        .map(|line| TestLocation {
          file: file.clone(),
          line,
          column: None,
        })
        .into_iter()
        .collect(),
      test_files: vec![file],
      ..CliOverrides::default()
    }
  };
  let both = [works("a", &["one", "two"]), works("b", &["one", "two"])].concat();
  for (file, line, expected) in [
    ("b.spec.ts", None, works("b", &["one", "two"])),
    ("b.spec.ts", Some(4), works("b", &["two"])),
    ("shared.ts", Some(4), both),
    ("shared.ts", Some(1), Vec::new()),
    ("a.spec.ts", Some(1), Vec::new()),
  ] {
    let (log, _) = Box::pin(project.outcomes(only(file, line))).await;
    assert_eq!(log, expected, "{file} {line:?}");
  }

  let file = comparable_path(&project.path().join("b.spec.ts"));
  let changed = CliOverrides {
    affected_files: Some(Arc::new(std::iter::once(file).collect())),
    ..CliOverrides::default()
  };
  assert_eq!(Box::pin(project.run(1, changed)).await, works("b", &["one", "two"]));
  let titled = CliOverrides {
    grep: Some("b.spec.*two".to_owned()),
    ..CliOverrides::default()
  };
  assert_eq!(Box::pin(project.run(1, titled)).await, works("b", &["two"]));
  let mut ran = Vec::new();
  for current in [1, 2] {
    let shard = CliOverrides {
      shard: Some(ShardArg { current, total: 2 }),
      ..CliOverrides::default()
    };
    ran.push(Box::pin(project.run(1, shard)).await);
  }
  // A file is whole on one of the shards.
  let (a, b) = (works("a", &["one", "two"]), works("b", &["one", "two"]));
  let of = |file: &[String]| ran.iter().flatten().filter(|line| file.contains(line)).count();
  assert!(ran.iter().all(|log| log.len() % 6 == 0), "{ran:?}");
  assert_eq!((of(&a[2..3]), of(&b[2..3])), (1, 1), "{ran:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_test_at_the_top_of_a_module_is_one_of_each_importing_file() {
  let helper = format!("{} test('shared', () => log('shared'));", hooks("helper"));
  let files = [
    ("helper.ts", helper),
    ("a.spec.ts", spec("a", "import './helper';")),
    ("b.spec.ts", spec("b", "")),
    // It has no test but that of the module.
    ("c.spec.ts", "import './helper';".to_owned()),
  ];
  let log = Box::pin(run(&files)).await;
  let each = |test: &str| {
    ["helper beforeEach", test, "helper afterEach"]
      .map(str::to_owned)
      .to_vec()
  };
  let all = |kind: &str| vec![format!("helper {kind}")];
  let expected = [
    all("beforeAll"),
    each("shared"),
    each("a"),
    all("afterAll"),
    vec!["b".to_owned()],
    around(&["helper"], "shared"),
  ];
  assert_eq!(log, expected.concat());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_test_of_a_module_is_found_again_for_its_file_alone() {
  let shared = "import { test } from 'ferrijs/test'; import { log } from './log';
    export const works = (name: string) => test('works', () => { log(name); if (name === 'b') throw new Error('no'); });";
  let caller = |name: &str| format!("import {{ works }} from './shared'; works('{name}');");
  let project = Project::of(&[
    ("shared.ts", shared.to_owned()),
    ("a.spec.ts", caller("a")),
    ("b.spec.ts", caller("b")),
  ]);
  assert_eq!(Box::pin(project.run(1, CliOverrides::default())).await, ["a", "b"]);
  let failed = CliOverrides {
    last_failed: true,
    ..CliOverrides::default()
  };
  assert_eq!(Box::pin(project.run(1, failed)).await, ["b"]);
}
