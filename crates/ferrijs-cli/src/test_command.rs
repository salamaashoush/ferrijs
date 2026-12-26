//! `ferrijs test`: Playwright's test API over the runtime, without a browser.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Args;
use ferrijs_test::{JsFrontend, RealmFactory};
use ferrijs_test_runner::config::{
  CliOverrides, IgnoredTests, Retries, ShardArg, TestConfig, TestLocation, resolve_config_from,
};
use ferrijs_test_runner::exit;
use ferrijs_test_runner::identity::comparable_path;
use ferrijs_test_runner::model::TestPlan;
use ferrijs_test_runner::runner::TestRunner;

use crate::Realm;

// Each is a switch of the command line; no two of them form one state.
#[allow(clippy::struct_excessive_bools)]
#[derive(Args)]
pub struct TestArgs {
  /// Files, directories, globs, or `file:line`. All test files of this directory if none.
  files: Vec<String>,
  /// A JSON file with Playwright's options: `testDir`, `projects`, `retries`, ...
  #[arg(long, short = 'c')]
  config: Option<PathBuf>,
  /// Run the tests whose title matches this expression.
  #[arg(long, short = 'g')]
  grep: Option<String>,
  /// Leave out the tests whose title matches this expression.
  #[arg(long)]
  grep_invert: Option<String>,
  /// How many tests run at once: a number, or a percentage of the cores.
  #[arg(long, short = 'j', value_parser = ferrijs_test_runner::config::parse_workers)]
  workers: Option<u32>,
  /// How often a failed test is tried again.
  #[arg(long)]
  retries: Option<u32>,
  /// Run the tests of one file at the same time too.
  #[arg(long)]
  fully_parallel: bool,
  /// What one test may take, in milliseconds.
  #[arg(long)]
  test_timeout: Option<u64>,
  /// `list`, `line`, `dot`, `json`, `junit`, ..., or `name=file` (repeatable).
  #[arg(long)]
  reporter: Vec<String>,
  /// The part of the tests to run, as in `1/3`.
  #[arg(long, value_parser = ShardArg::parse)]
  shard: Option<ShardArg>,
  /// The projects to run (repeatable). `*` stands for anything.
  #[arg(long)]
  project: Vec<String>,
  /// Run each test so many times.
  #[arg(long)]
  repeat_each: Option<u32>,
  /// Stop after so many failures.
  #[arg(long)]
  max_failures: Option<u32>,
  /// Run only what failed last time.
  #[arg(long)]
  last_failed: bool,
  /// Run only the test files that a change since this commit reaches, through any import.
  /// Changes that are not committed, if none is named.
  #[arg(long, value_name = "REF", num_args = 0..=1, default_missing_value = "HEAD")]
  only_changed: Option<String>,
  /// Run the tests that say they are to be skipped, and no others.
  #[arg(long)]
  ignored: bool,
  /// Run them with the others.
  #[arg(long, conflicts_with = "ignored")]
  include_ignored: bool,
  /// Fail if a test is marked `only`.
  #[arg(long)]
  forbid_only: bool,
  /// Print the tests and do not run them.
  #[arg(long)]
  list: bool,
  /// Write snapshots: `all`, `changed`, `missing` or `none`.
  #[arg(long, short = 'u', num_args = 0..=1, default_missing_value = "changed", value_parser = ferrijs_test_runner::config::UpdateSnapshotsMode::parse)]
  update_snapshots: Option<ferrijs_test_runner::config::UpdateSnapshotsMode>,
  /// Succeed when there are no tests.
  #[arg(long)]
  pass_with_no_tests: bool,
  #[command(flatten)]
  realm: Realm,
}

impl TestArgs {
  fn overrides(&self) -> CliOverrides {
    let (mut test_files, mut locations) = (Vec::new(), Vec::new());
    for file in &self.files {
      match TestLocation::parse(file) {
        Some(location) => {
          test_files.push(location.file.clone());
          locations.push(location);
        },
        None => test_files.push(file.clone()),
      }
    }
    CliOverrides {
      workers: self.workers,
      retries: self.retries.map(Retries::from),
      timeout: self.test_timeout,
      reporter: self.reporter.clone(),
      grep: self.grep.clone(),
      grep_invert: self.grep_invert.clone(),
      shard: self.shard.clone(),
      locations,
      test_files,
      list_only: self.list,
      update_snapshots: self.update_snapshots,
      forbid_only: self.forbid_only,
      last_failed: self.last_failed,
      ignored: match (self.ignored, self.include_ignored) {
        (true, _) => IgnoredTests::Only,
        (_, true) => IgnoredTests::Include,
        _ => IgnoredTests::Skip,
      },
      max_failures: self.max_failures,
      repeat_each: self.repeat_each,
      pass_with_no_tests: self.pass_with_no_tests,
      fully_parallel: self.fully_parallel.then_some(true),
      project_filter: self.project.clone(),
      ..CliOverrides::default()
    }
  }

  fn config(&self) -> Result<TestConfig, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let mut config = match &self.config {
      Some(file) => {
        let named = |e: &dyn std::fmt::Display| format!("{}: {e}", file.display());
        let text = std::fs::read_to_string(file).map_err(|e| named(&e))?;
        let mut config: TestConfig = serde_json::from_str(&text).map_err(|e| named(&e))?;
        let file = std::fs::canonicalize(file).map_err(|e| named(&e))?;
        config.config_dir = file.parent().map(PathBuf::from);
        config
      },
      None => TestConfig::default(),
    };
    config.config_dir.get_or_insert(cwd);
    Ok(config)
  }
}

/// The realms of a run.
struct Realms {
  args: Realm,
  permissions: ferrijs::Permissions,
  root: PathBuf,
}

impl RealmFactory for Realms {
  fn builder(&self) -> ferrijs::Builder {
    let (permissions, root) = (self.permissions.clone(), self.root.clone());
    self.args.apply(ferrijs::Runtime::builder(), permissions, root)
  }

  /// Nothing runs between the collection and the first worker.
  fn keeps_collection(&self) -> bool {
    true
  }
}

/// Run the tests, and answer with one of the statuses of [`ferrijs_test_runner::exit`].
pub async fn test(args: TestArgs) -> ExitCode {
  let code = match Box::pin(run(&args)).await {
    Ok(code) => code,
    Err(message) => {
      eprintln!("Error: {message}");
      exit::USAGE
    },
  };
  ExitCode::from(u8::try_from(code).unwrap_or(1))
}

async fn run(args: &TestArgs) -> Result<i32, String> {
  let mut overrides = args.overrides();
  let config = resolve_config_from(args.config()?, &overrides);
  let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
  // Said once here, since a realm that cannot be built has nobody to say it to.
  let permissions = args.realm.permissions()?;
  let factory = Realms {
    args: args.realm.clone(),
    permissions,
    root: cwd.clone(),
  };
  let frontend = JsFrontend::new(Arc::new(factory), "ferrijs-test");
  let mut files = JsFrontend::select(JsFrontend::discover(&config, &cwd), &config, &overrides, &cwd);
  if let Some(base) = &args.only_changed {
    let within = config.config_dir.as_deref().unwrap_or(&cwd);
    let changed = ferrijs_test::changed::files_changed_since(base, within)?;
    let reached = frontend.reached_by(&changed, &files, &config, &cwd).await;
    let reached = reached.map_err(|e| format!("{e:#}"))?;
    let real = reached.iter().map(|file| comparable_path(file)).collect();
    overrides.affected_files = Some(Arc::new(real));
    files = JsFrontend::select(files, &config, &overrides, &cwd);
  }
  let planned = frontend.plan_files(files, &config, &cwd).await;
  let planned = planned.map_err(|e| format!("{e:#}"))?;
  let (plan, sessions) = planned.map_or_else(|| (TestPlan::default(), None), |(plan, pool)| (plan, Some(pool)));
  let code = Box::pin(TestRunner::new(config, overrides).run_with_signals(plan)).await;
  if let Some(sessions) = sessions {
    sessions.teardown().await;
  }
  Ok(code)
}
