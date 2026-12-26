//! Test runner configuration: the data a host deserializes from its own
//! config file (a `[test]` table, a JSON document) and the command-line
//! overrides layered on top.
//!
//! The schema is Playwright's, without what only a browser host needs. A
//! host's own options travel in the open `use` map, which projects merge
//! into key by key and fixtures read by name.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub use crate::pattern::{FilePattern, RegExpPattern};
use crate::pattern::{file_patterns, optional_file_patterns, title_pattern};
pub use crate::retry_rules::{Retries, RetryRule};
pub use ferrijs_expect::config::{DEFAULT_EXPECT_TIMEOUT_MS, ExpectConfig, ToPassConfig};

/// The `use` options: open, host-defined keys.
pub type UseOptions = serde_json::Map<String, serde_json::Value>;

/// Test runner configuration.
#[expect(
  clippy::struct_excessive_bools,
  reason = "each bool is an independent key of the Playwright config schema; enums would change the wire format"
)]
#[derive(Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TestConfig {
  #[serde(deserialize_with = "file_patterns")]
  pub test_match: Vec<FilePattern>,
  pub test_dir: Option<String>,
  #[serde(deserialize_with = "file_patterns")]
  pub test_ignore: Vec<FilePattern>,
  /// Leave out test files that a `.gitignore` names. Unset, only where there is no
  /// `testDir`, as in Playwright.
  pub respect_git_ignore: Option<bool>,
  /// Per-test timeout, in ms.
  pub timeout: u64,
  pub expect: ExpectConfig,
  /// Directory of the config file this run resolved from, which a
  /// relative `snapshotPathTemplate` resolves against. Set by the host.
  #[serde(skip)]
  pub config_dir: Option<PathBuf>,
  /// Worker count; absent means half the logical cores
  /// ([`Self::worker_count`]).
  #[serde(deserialize_with = "deserialize_optional_workers")]
  pub workers: Option<u32>,
  pub retries: Retries,
  pub retry_strategy: RetryStrategy,
  #[serde(deserialize_with = "one_or_many_reporters")]
  pub reporter: Vec<ReporterConfig>,
  pub output_dir: PathBuf,
  /// Options fixtures read, Playwright's `use`.
  #[serde(rename = "use")]
  pub use_options: UseOptions,
  pub projects: Vec<ProjectConfig>,
  /// Most projects allowed to run at once; `0` means every
  /// dependency-ready project runs at once.
  pub max_parallel_projects: u32,
  #[serde(deserialize_with = "one_or_many_patterns")]
  pub global_setup: Vec<String>,
  #[serde(deserialize_with = "one_or_many_patterns")]
  pub global_teardown: Vec<String>,
  pub repeat_each: u32,
  pub forbid_only: bool,
  pub fully_parallel: bool,
  pub max_failures: u32,
  /// Whole-run timeout, in ms; `0` means none.
  pub global_timeout: u64,
  pub ignore_snapshots: bool,
  pub pass_with_no_tests: bool,
  pub tsconfig: Option<String>,
  pub name: Option<String>,
  pub fail_on_flaky_tests: bool,
  pub capture_git_info: CaptureGitInfo,
  /// The part of the tests this run takes. `--shard` wins over it.
  pub shard: Option<ShardArg>,
  /// Tags that every test of the run has.
  #[serde(deserialize_with = "run_tags")]
  pub tag: Vec<String>,
  pub snapshot_dir: Option<String>,
  pub snapshot_path_template: Option<String>,
  pub update_snapshots: UpdateSnapshotsMode,
  pub preserve_output: String,
  pub report_slow_tests: Option<ReportSlowTestsConfig>,
  pub quiet: bool,
  #[serde(rename = "grep", deserialize_with = "title_pattern")]
  pub config_grep: Option<String>,
  #[serde(rename = "grepInvert", deserialize_with = "title_pattern")]
  pub config_grep_invert: Option<String>,
  pub metadata: serde_json::Value,
  /// Extra import specifiers the module loader answers, mapped onto the
  /// module they alias, so a suite written against another runner's
  /// import names runs unmodified.
  pub module_aliases: BTreeMap<String, String>,
  /// `(name, value)` pairs whose values are replaced by
  /// `<secret>NAME</secret>` in everything the run writes. Set by the host.
  #[serde(skip)]
  pub secrets: Vec<(String, String)>,
  /// What becomes of tests that say they are to be skipped. Set by the command line.
  #[serde(skip)]
  pub ignored: IgnoredTests,
  /// What the host made of this config. See [`TestHost::configure`](crate::host::TestHost::configure).
  #[serde(skip)]
  pub host: HostValue,
  /// The entry of `projects` that this config was merged from.
  #[serde(skip)]
  pub project: Option<std::sync::Arc<ProjectConfig>>,
}

impl Default for TestConfig {
  fn default() -> Self {
    Self {
      test_match: Vec::new(),
      test_dir: None,
      test_ignore: Vec::new(),
      respect_git_ignore: None,
      timeout: 30_000,
      expect: ExpectConfig::default(),
      config_dir: None,
      workers: None,
      retries: Retries::default(),
      retry_strategy: RetryStrategy::default(),
      reporter: Vec::new(),
      output_dir: PathBuf::from("test-results"),
      use_options: UseOptions::new(),
      projects: Vec::new(),
      max_parallel_projects: 0,
      global_setup: Vec::new(),
      global_teardown: Vec::new(),
      repeat_each: 1,
      forbid_only: false,
      fully_parallel: false,
      max_failures: 0,
      global_timeout: 0,
      ignore_snapshots: false,
      pass_with_no_tests: false,
      tsconfig: None,
      name: None,
      fail_on_flaky_tests: false,
      capture_git_info: CaptureGitInfo::default(),
      shard: None,
      tag: Vec::new(),
      snapshot_dir: None,
      snapshot_path_template: None,
      update_snapshots: UpdateSnapshotsMode::default(),
      preserve_output: "always".into(),
      report_slow_tests: Some(ReportSlowTestsConfig::default()),
      quiet: false,
      config_grep: None,
      config_grep_invert: None,
      metadata: serde_json::Value::Null,
      module_aliases: BTreeMap::new(),
      secrets: Vec::new(),
      ignored: IgnoredTests::default(),
      host: HostValue::default(),
      project: None,
    }
  }
}

impl std::fmt::Debug for TestConfig {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("TestConfig")
      .field("test_match", &self.test_match)
      .field("test_dir", &self.test_dir)
      .field("timeout", &self.timeout)
      .field("workers", &self.workers)
      .field("retries", &self.retries)
      .field("use_options", &self.use_options)
      .field("projects", &self.projects)
      .finish_non_exhaustive()
  }
}

impl TestConfig {
  /// Every `use` key across the config and its projects, sorted and
  /// deduplicated. One plan serves every project, so a key only one
  /// project sets still has to be known when the plan is built.
  #[must_use]
  pub fn open_use_keys(&self) -> Vec<&String> {
    let mut keys: Vec<&String> = self.use_options.keys().collect();
    for project in &self.projects {
      if let Some(options) = &project.use_options {
        keys.extend(options.keys());
      }
    }
    keys.sort_unstable();
    keys.dedup();
    keys
  }

  /// The `expect` block a project runs with: its own, whole, when it has
  /// one, else the config's.
  #[must_use]
  pub fn resolved_expect(&self, project: Option<&ProjectConfig>) -> ExpectConfig {
    project
      .and_then(|p| p.expect.clone())
      .unwrap_or_else(|| self.expect.clone())
  }

  /// Whether test files that a `.gitignore` names are left out.
  #[must_use]
  pub fn respects_git_ignore(&self) -> bool {
    self.respect_git_ignore.unwrap_or(self.test_dir.is_none())
  }

  /// The run's worker budget: the configured count, else the default.
  #[must_use]
  pub fn worker_count(&self) -> u32 {
    self.workers.unwrap_or_else(default_workers)
  }

  /// This config with `options` in its `use`, or itself where there are none.
  #[must_use]
  pub fn with_use(self: &std::sync::Arc<Self>, options: Option<&serde_json::Value>) -> std::sync::Arc<Self> {
    let Some(options) = options.and_then(serde_json::Value::as_object) else {
      return std::sync::Arc::clone(self);
    };
    let mut config = Self::clone(self);
    config
      .use_options
      .extend(options.iter().map(|(key, value)| (key.clone(), value.clone())));
    std::sync::Arc::new(config)
  }

  /// The config with `project`'s overrides on top. A project field wins
  /// when present, its `use` keys win key by key, and its name is
  /// recorded in the metadata for reporters.
  #[must_use]
  pub fn merge_project(&self, project: &ProjectConfig) -> Self {
    let mut merged = self.clone();
    merged.expect = self.resolved_expect(Some(project));

    if !project.name.is_empty() {
      // A test's identity is hashed with the name of the project running
      // it; keeping the base config's name would let two projects collide.
      merged.name = Some(project.name.clone());
      if let serde_json::Value::Object(ref mut map) = merged.metadata {
        map.insert("project".into(), serde_json::Value::String(project.name.clone()));
      } else {
        merged.metadata = serde_json::json!({ "project": project.name });
      }
    }
    if let Some(ref patterns) = project.test_match {
      merged.test_match.clone_from(patterns);
    }
    if let Some(ref patterns) = project.test_ignore {
      merged.test_ignore.clone_from(patterns);
    }
    if let Some(ref dir) = project.test_dir {
      merged.test_dir = Some(dir.clone());
    }
    if project.respect_git_ignore.is_some() {
      merged.respect_git_ignore = project.respect_git_ignore;
    }
    if let Some(workers) = project.workers {
      merged.workers = Some(merged.worker_count().min(workers));
    }
    if let Some(retries) = &project.retries {
      merged.retries.clone_from(retries);
    }
    if let Some(timeout) = project.timeout {
      merged.timeout = timeout;
    }
    if let Some(repeat_each) = project.repeat_each {
      merged.repeat_each = repeat_each;
    }
    if let Some(fully_parallel) = project.fully_parallel {
      merged.fully_parallel = fully_parallel;
    }
    if let Some(ref grep) = project.grep {
      merged.config_grep = Some(grep.clone());
    }
    if let Some(ref grep_inv) = project.grep_invert {
      merged.config_grep_invert = Some(grep_inv.clone());
    }
    if let Some(ref dir) = project.output_dir {
      merged.output_dir = PathBuf::from(dir);
    }
    if let Some(ref dir) = project.snapshot_dir {
      merged.snapshot_dir = Some(dir.clone());
    }
    if let Some(ref options) = project.use_options {
      for (key, value) in options {
        merged.use_options.insert(key.clone(), value.clone());
      }
    }
    merged.projects = Vec::new();
    merged.project = Some(std::sync::Arc::new(project.clone()));
    merged
  }
}

/// Project configuration, Playwright's `TestProject`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectConfig {
  pub name: String,
  #[serde(deserialize_with = "optional_file_patterns")]
  pub test_match: Option<Vec<FilePattern>>,
  #[serde(deserialize_with = "optional_file_patterns")]
  pub test_ignore: Option<Vec<FilePattern>>,
  pub respect_git_ignore: Option<bool>,
  pub test_dir: Option<String>,
  #[serde(rename = "use")]
  pub use_options: Option<UseOptions>,
  pub output_dir: Option<String>,
  pub snapshot_dir: Option<String>,
  pub retries: Option<Retries>,
  pub timeout: Option<u64>,
  pub repeat_each: Option<u32>,
  pub fully_parallel: Option<bool>,
  #[serde(deserialize_with = "title_pattern")]
  pub grep: Option<String>,
  #[serde(deserialize_with = "title_pattern")]
  pub grep_invert: Option<String>,
  pub dependencies: Vec<String>,
  pub teardown: Option<String>,
  /// Whether the project runs when no `--project` is given. Absent
  /// means `true`.
  pub default: Option<bool>,
  /// Most workers this project's tests may use at once, within the
  /// run's own `workers` budget.
  #[serde(deserialize_with = "deserialize_optional_workers")]
  pub workers: Option<u32>,
  pub metadata: serde_json::Value,
  #[serde(deserialize_with = "optional_patterns")]
  pub tag: Option<Vec<String>>,
  /// The project's `expect` block, which replaces the config's whole.
  pub expect: Option<ExpectConfig>,
  /// Keys that only the host knows, as they are.
  #[serde(flatten)]
  pub other: serde_json::Map<String, serde_json::Value>,
}

/// Command-line overrides, which win over the config.
#[expect(
  clippy::struct_excessive_bools,
  reason = "each bool is an independent command-line flag with its own `--foo`; no two of them form one state"
)]
#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
  pub workers: Option<u32>,
  pub retries: Option<Retries>,
  pub timeout: Option<u64>,
  pub reporter: Vec<String>,
  /// `--add-reporter`: reporters on top of the configured ones.
  pub add_reporter: Vec<String>,
  pub grep: Option<String>,
  pub grep_invert: Option<String>,
  pub tag: Option<String>,
  /// `--shuffle [seed]`: schedule in an order this seed decides.
  pub shuffle: Option<String>,
  pub shard: Option<ShardArg>,
  /// `--test-id`: run only the tests with these stable ids.
  pub test_ids: Vec<String>,
  /// `file:line` positional arguments: run only the tests declared on
  /// these lines.
  pub locations: Vec<TestLocation>,
  /// `--list` renders a JSON document instead of text.
  pub list_json: bool,
  pub output_dir: Option<String>,
  pub test_files: Vec<String>,
  /// Run only the tests of these files, whose names are real paths, and those that a project
  /// with some of them depends on: what a front-end found for `--only-changed`. That there
  /// are none is no failure.
  pub affected_files: Option<std::sync::Arc<rustc_hash::FxHashSet<std::path::PathBuf>>>,
  pub test_match: Option<Vec<String>>,
  pub list_only: bool,
  pub watch: bool,
  pub update_snapshots: Option<UpdateSnapshotsMode>,
  pub forbid_only: bool,
  pub last_failed: bool,
  pub ignored: IgnoredTests,
  pub max_failures: Option<u32>,
  pub repeat_each: Option<u32>,
  pub global_timeout: Option<u64>,
  pub ignore_snapshots: bool,
  pub pass_with_no_tests: bool,
  pub tsconfig: Option<String>,
  pub fully_parallel: Option<bool>,
  pub project_filter: Vec<String>,
  /// Select `default: false` projects too when no filter is given.
  pub include_non_default_projects: bool,
  pub no_deps: bool,
  /// `--teardown <project>`: run only that project's teardown.
  pub teardown: Option<String>,
  /// `--shard-assignment`: stable test id to 1-based shard index. A test
  /// it names runs on that shard (its whole serial group with it); one it
  /// does not name falls back to hash sharding.
  pub shard_assignment: Option<rustc_hash::FxHashMap<String, u32>>,
  pub fail_on_flaky_tests: bool,
  /// `use` keys set from the command line, over the config's and every
  /// project's.
  pub use_options: UseOptions,
}

/// A config value Playwright spells `string | string[]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StringOrList {
  One(String),
  Many(Vec<String>),
}

impl StringOrList {
  #[must_use]
  pub fn to_vec(&self) -> Vec<String> {
    match self {
      Self::One(s) => vec![s.clone()],
      Self::Many(v) => v.clone(),
    }
  }
}

/// Playwright's `resolveWorkers` (`common/config.ts`): a worker count
/// written as a number, a numeric string, or a percentage of logical
/// cores, resolved to a count of at least one.
///
/// # Errors
/// When the value is neither a number nor a percentage, or is below 1.
pub fn parse_workers(text: &str) -> Result<u32, String> {
  let trimmed = text.trim();
  if let Some(percent) = trimmed.strip_suffix('%') {
    let percent = leading_int(percent).ok_or_else(|| format!("Workers {text} must be a number or percentage."))?;
    if percent < 1 {
      return Err(format!("Workers must be a positive number, received {percent}."));
    }
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let cpus = i64::try_from(cpus).unwrap_or(i64::MAX);
    return Ok(u32::try_from((cpus.saturating_mul(percent) / 100).max(1)).unwrap_or(u32::MAX));
  }
  let count = leading_int(trimmed).ok_or_else(|| format!("Workers {text} must be a number or percentage."))?;
  positive_workers(count)
}

/// Playwright's default, `'50%'`: half the logical cores, at least one.
#[must_use]
pub fn default_workers() -> u32 {
  let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
  u32::try_from((cpus / 2).max(1)).unwrap_or(u32::MAX)
}

fn positive_workers(count: i64) -> Result<u32, String> {
  if count < 1 {
    return Err(format!("Workers must be a positive number, received {count}."));
  }
  Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

/// `parseInt`'s reading of a decimal prefix: optional sign, then digits,
/// anything after ignored. `None` when there are no digits (`NaN`).
fn leading_int(text: &str) -> Option<i64> {
  let text = text.trim_start();
  let (sign, rest) = match text.strip_prefix('-') {
    Some(rest) => (-1, rest),
    None => (1, text.strip_prefix('+').unwrap_or(text)),
  };
  let digits = rest.split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
  if digits.is_empty() {
    return None;
  }
  Some(sign * digits.parse::<i64>().unwrap_or(i64::MAX))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WorkersValue {
  Count(i64),
  Fraction(f64),
  Text(String),
}

impl WorkersValue {
  fn resolve(self) -> Result<u32, String> {
    match self {
      Self::Count(n) => positive_workers(n),
      Self::Fraction(n) => Err(format!("Workers must be a whole number, received {n}.")),
      Self::Text(text) => parse_workers(&text),
    }
  }
}

fn deserialize_optional_workers<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
  Option::<WorkersValue>::deserialize(deserializer)?
    .map(WorkersValue::resolve)
    .transpose()
    .map_err(serde::de::Error::custom)
}

/// One string, or a list of them.
fn one_or_many_patterns<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
  Ok(optional_patterns(deserializer)?.unwrap_or_default())
}

fn optional_patterns<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<String>>, D::Error> {
  #[derive(Deserialize)]
  #[serde(untagged)]
  enum OneOrMany {
    One(String),
    Many(Vec<String>),
  }
  Ok(
    Option::<OneOrMany>::deserialize(deserializer)?.map(|patterns| match patterns {
      OneOrMany::One(pattern) => vec![pattern],
      OneOrMany::Many(patterns) => patterns,
    }),
  )
}

fn run_tags<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
  let tags = one_or_many_patterns(deserializer)?;
  match tags.iter().find(|tag| !tag.starts_with('@')) {
    Some(tag) => Err(serde::de::Error::custom(format!(
      "Tag must start with \"@\" symbol, got \"{tag}\" instead."
    ))),
    None => Ok(tags),
  }
}

/// Playwright's `reporter`: one reporter's name, or a list of entries.
fn one_or_many_reporters<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<ReporterConfig>, D::Error> {
  #[derive(Deserialize)]
  #[serde(untagged)]
  enum OneOrMany {
    One(String),
    Many(Vec<ReporterConfig>),
  }
  Ok(match Option::<OneOrMany>::deserialize(deserializer)? {
    Some(OneOrMany::One(name)) => vec![ReporterConfig {
      name,
      options: BTreeMap::new(),
    }],
    Some(OneOrMany::Many(reporters)) => reporters,
    None => Vec::new(),
  })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReporterConfig {
  pub name: String,
  #[serde(default)]
  pub options: BTreeMap<String, serde_json::Value>,
}

impl ReporterConfig {
  /// The reporter of this name, as it comes.
  #[must_use]
  pub fn named(name: impl Into<String>) -> Self {
    Self {
      name: name.into(),
      options: BTreeMap::new(),
    }
  }
}

/// Accepts both spellings of a reporter entry:
///
/// ```toml
/// [[test.reporter]]
/// name = "junit"
/// outputFile = "junit.xml"        # beside the name
///
/// [[test.reporter]]
/// name = "junit"
/// [test.reporter.options]         # or in the options table
/// outputFile = "junit.xml"
/// ```
///
/// The derived form would take only the second and drop the first
/// without a word, which reads as "the option does nothing".
impl<'de> Deserialize<'de> for ReporterConfig {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    use serde::de::Error as _;

    // A bare string is the shorthand for a reporter with no options.
    // Playwright's `[name]` / `[name, options]` pair is the third.
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
      Name(String),
      Pair(Vec<serde_json::Value>),
      Table(BTreeMap<String, serde_json::Value>),
    }

    let mut table = match Repr::deserialize(deserializer)? {
      Repr::Name(name) => {
        return Ok(ReporterConfig {
          name,
          options: BTreeMap::new(),
        });
      },
      Repr::Pair(pair) => {
        let mut items = pair.into_iter();
        let name = match items.next() {
          Some(serde_json::Value::String(name)) => name,
          other => {
            return Err(D::Error::custom(format!(
              "a reporter pair starts with the reporter's name, got {other:?}"
            )));
          },
        };
        let options = match items.next() {
          Some(serde_json::Value::Object(map)) => map.into_iter().collect(),
          Some(serde_json::Value::Null) | None => BTreeMap::new(),
          Some(other) => {
            return Err(D::Error::custom(format!(
              "a reporter's options must be an object, got {other}"
            )));
          },
        };
        if items.next().is_some() {
          return Err(D::Error::custom(
            "a reporter pair holds a name and its options, nothing more",
          ));
        }
        return Ok(ReporterConfig { name, options });
      },
      Repr::Table(table) => table,
    };

    let name = match table.remove("name") {
      Some(serde_json::Value::String(name)) => name,
      Some(other) => {
        return Err(D::Error::custom(format!(
          "reporter `name` must be a string, got {other}"
        )));
      },
      None => return Err(D::Error::missing_field("name")),
    };

    let mut options = match table.remove("options") {
      Some(serde_json::Value::Object(map)) => map.into_iter().collect(),
      Some(serde_json::Value::Null) | None => BTreeMap::new(),
      Some(other) => {
        return Err(D::Error::custom(format!(
          "reporter `options` must be a table, got {other}"
        )));
      },
    };
    // Keys written beside `name` are options too; an explicit `options`
    // table wins on a collision.
    for (key, value) in table {
      options.entry(key).or_insert(value);
    }

    Ok(ReporterConfig { name, options })
  }
}

/// What the run's `metadata` says of the repository. Playwright: `captureGitInfo`. A part
/// that is unset is captured on CI. `true` stands for the commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CaptureGitInfo {
  pub commit: Option<bool>,
  pub diff: Option<bool>,
}

impl<'de> Deserialize<'de> for CaptureGitInfo {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Parts {
      commit: Option<bool>,
      diff: Option<bool>,
    }
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "expected a boolean or { commit, diff }")]
    enum Setting {
      All(bool),
      Parts(Parts),
    }
    Ok(match Setting::deserialize(deserializer)? {
      Setting::All(on) => Self {
        commit: Some(on),
        diff: (!on).then_some(false),
      },
      Setting::Parts(Parts { commit, diff }) => Self { commit, diff },
    })
  }
}

/// Which tests a run takes by whether they are to be skipped, as `cargo test` has it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IgnoredTests {
  /// They are skipped.
  #[default]
  Skip,
  /// `--include-ignored`: they run with the others.
  Include,
  /// `--ignored`: they run alone.
  Only,
}

/// A value of the host's own type that goes with a config, shared by its clones.
#[derive(Clone, Default)]
pub struct HostValue {
  value: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
  /// Whose it is.
  host: Option<std::sync::Arc<dyn crate::host::TestHost>>,
  /// The settled configs of the projects, once there are any.
  projects: std::sync::Arc<std::sync::OnceLock<Vec<std::sync::Arc<TestConfig>>>>,
}

impl HostValue {
  #[must_use]
  pub fn new<T: Send + Sync + 'static>(value: T) -> Self {
    Self {
      value: Some(std::sync::Arc::new(value)),
      ..Self::default()
    }
  }

  /// The value, where there is one and it is a `T`.
  #[must_use]
  pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
    self.value.as_deref()?.downcast_ref()
  }

  /// [`Self::get`], to keep.
  #[must_use]
  pub fn share<T: Send + Sync + 'static>(&self) -> Option<std::sync::Arc<T>> {
    std::sync::Arc::downcast(self.value.clone()?).ok()
  }

  pub(crate) fn belongs_to(&mut self, host: std::sync::Arc<dyn crate::host::TestHost>) {
    self.host = Some(host);
    // Not those of the config that this one was made from.
    self.projects = std::sync::Arc::default();
  }

  pub(crate) fn settled(&self, projects: &[std::sync::Arc<TestConfig>]) {
    let _ = self.projects.set(projects.to_vec());
  }

  pub(crate) fn host(&self) -> Option<&dyn crate::host::TestHost> {
    self.host.as_deref()
  }

  /// The settled config of `project`.
  pub(crate) fn project(&self, project: &ProjectConfig) -> Option<&std::sync::Arc<TestConfig>> {
    let named =
      |config: &&std::sync::Arc<TestConfig>| config.project.as_ref().is_some_and(|of| of.name == project.name);
    self.projects.get()?.iter().find(named)
  }
}

impl std::fmt::Debug for HostValue {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(if self.value.is_some() {
      "HostValue(..)"
    } else {
      "HostValue"
    })
  }
}

/// When a failed test is retried. Playwright: `retryStrategy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetryStrategy {
  /// At once, before the tests that are declared after it.
  #[default]
  Immediate,
  /// After the tests that have not run yet.
  Deferred,
  /// After everything else has run, one at a time, so a retry shares the
  /// machine with nothing.
  Isolated,
}

/// Snapshot update mode. Playwright: `updateSnapshots`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateSnapshotsMode {
  All,
  Changed,
  Missing,
  None,
  /// Missing baselines are written, but the tests that write them fail,
  /// so a run never silently passes on a baseline it just created.
  #[default]
  Default,
}

impl UpdateSnapshotsMode {
  /// The mode a CLI or protocol value names.
  ///
  /// # Errors
  /// When the value is not one of Playwright's five modes.
  pub fn parse(value: &str) -> Result<Self, String> {
    match value {
      "all" => Ok(Self::All),
      "changed" => Ok(Self::Changed),
      "missing" => Ok(Self::Missing),
      "none" => Ok(Self::None),
      "default" => Ok(Self::Default),
      other => Err(format!(
        "updateSnapshots: expected one of 'all', 'changed', 'missing', 'none', 'default', got '{other}'"
      )),
    }
  }
}

/// Configuration for slow test reporting. Playwright: `reportSlowTests`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReportSlowTestsConfig {
  pub max: usize,
  pub threshold: u64,
}

impl Default for ReportSlowTestsConfig {
  fn default() -> Self {
    Self {
      max: 5,
      threshold: 15_000,
    }
  }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShardArg {
  pub current: u32,
  pub total: u32,
}

impl<'de> Deserialize<'de> for ShardArg {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Shard {
      current: u32,
      total: u32,
    }
    let Shard { current, total } = Shard::deserialize(deserializer)?;
    if current == 0 || current > total {
      return Err(serde::de::Error::custom(format!(
        "shard.current must be between 1 and shard.total ({total}), got {current}"
      )));
    }
    Ok(Self { current, total })
  }
}

impl ShardArg {
  /// Parse `"X/N"` format.
  ///
  /// # Errors
  ///
  /// Returns the reason when the input is malformed,
  /// when either component fails to parse as `u32`, or when `current` is
  /// outside `1..=total`.
  pub fn parse(s: &str) -> Result<Self, String> {
    let parts: Vec<&str> = s.split('/').collect();
    if parts.len() != 2 {
      return Err(format!("invalid shard format: {s:?} (expected X/N)"));
    }
    let current: u32 = parts[0].parse().map_err(|e| format!("invalid shard current: {e}"))?;
    let total: u32 = parts[1].parse().map_err(|e| format!("invalid shard total: {e}"))?;
    if current == 0 || current > total {
      return Err(format!("shard {current}/{total}: current must be 1..={total}"));
    }
    Ok(Self { current, total })
  }
}

/// A `file:line[:column]` selection. Playwright's location filter: the
/// file is matched as a path, the line against each test's own line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestLocation {
  pub file: String,
  pub line: u32,
  pub column: Option<u32>,
}

impl TestLocation {
  /// Split `arg` into a path and a location when it ends in `:line` or
  /// `:line:column`; `None` for a plain path or glob.
  #[must_use]
  pub fn parse(arg: &str) -> Option<Self> {
    let (rest, last) = arg.rsplit_once(':')?;
    let last: u32 = last.parse().ok()?;
    if let Some((file, line)) = rest.rsplit_once(':')
      && let Ok(line) = line.parse::<u32>()
      && !file.is_empty()
    {
      return Some(Self {
        file: file.to_string(),
        line,
        column: Some(last),
      });
    }
    (!rest.is_empty()).then(|| Self {
      file: rest.to_string(),
      line: last,
      column: None,
    })
  }
}

#[cfg(test)]
#[cfg(test)]
mod reporter_config_tests {
  use std::collections::BTreeMap;

  use super::{FilePattern, ReporterConfig};

  fn parse(toml_src: &str) -> Vec<ReporterConfig> {
    #[derive(serde::Deserialize)]
    struct Wrapper {
      reporter: Vec<ReporterConfig>,
    }
    toml::from_str::<Wrapper>(toml_src).expect("parse").reporter
  }

  #[test]
  fn options_beside_the_name_are_options() {
    let parsed = parse(
      r#"
        [[reporter]]
        name = "junit"
        outputFile = "j.xml"
        includeRetries = true
      "#,
    );
    assert_eq!(parsed[0].name, "junit");
    assert_eq!(parsed[0].options["outputFile"], serde_json::json!("j.xml"));
    assert_eq!(parsed[0].options["includeRetries"], serde_json::json!(true));
  }

  #[test]
  fn an_explicit_options_table_still_works_and_wins() {
    let parsed = parse(
      r#"
        [[reporter]]
        name = "junit"
        outputFile = "beside.xml"
        [reporter.options]
        outputFile = "table.xml"
      "#,
    );
    assert_eq!(parsed[0].options["outputFile"], serde_json::json!("table.xml"));
  }

  #[test]
  fn a_bare_string_names_a_reporter_without_options() {
    let parsed = parse(r#"reporter = ["list", "html"]"#);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].name, "list");
    assert!(parsed[1].options.is_empty());
  }

  #[test]
  fn playwright_pairs_name_a_reporter_and_its_options() {
    let parsed = parse(r#"reporter = [["list"], ["junit", { outputFile = "j.xml" }]]"#);
    assert_eq!(parsed[0].name, "list");
    assert!(parsed[0].options.is_empty());
    assert_eq!(parsed[1].name, "junit");
    assert_eq!(parsed[1].options["outputFile"], serde_json::json!("j.xml"));
  }

  #[test]
  fn a_pair_without_a_name_or_with_a_third_entry_is_an_error() {
    #[derive(serde::Deserialize)]
    struct Wrapper {
      reporter: Vec<ReporterConfig>,
    }
    let parse = |src: &str| toml::from_str::<Wrapper>(src).map(|wrapper| wrapper.reporter);
    assert!(parse("reporter = [[{ outputFile = \"x\" }]]\n").is_err());
    assert!(parse("reporter = [[\"list\", {}, {}]]\n").is_err());
  }

  #[test]
  fn a_test_section_takes_playwright_single_values() {
    let config: super::TestConfig = serde_json::from_value(serde_json::json!({
      "reporter": "html",
      "testMatch": "e2e/**/*.spec.ts",
      "testIgnore": "e2e/console/**",
      "projects": [{ "name": "console", "testMatch": "console/*.spec.ts", "testIgnore": ["a/**", "b/**"] }],
    }))
    .expect("parse");
    assert_eq!(config.reporter.len(), 1);
    assert_eq!(config.reporter[0].name, "html");
    assert_eq!(config.test_match, ["e2e/**/*.spec.ts"]);
    assert_eq!(config.test_ignore, ["e2e/console/**"]);
    assert_eq!(
      config.projects[0].test_match.as_deref(),
      Some(&[FilePattern::from("console/*.spec.ts")][..])
    );
    assert_eq!(
      config.projects[0].test_ignore.as_deref().map(<[FilePattern]>::len),
      Some(2)
    );
  }

  #[test]
  fn a_missing_name_is_an_error_rather_than_a_nameless_reporter() {
    let parsed = toml::from_str::<BTreeMap<String, Vec<ReporterConfig>>>("[[reporter]]\noutputFile = \"x\"\n");
    assert!(parsed.is_err());
  }
}

#[cfg(test)]
#[cfg(test)]
mod location_tests {
  use super::TestLocation;

  #[test]
  fn a_trailing_line_and_column_are_a_location() {
    assert_eq!(
      TestLocation::parse("tests/cart.spec.ts:12"),
      Some(TestLocation {
        file: "tests/cart.spec.ts".into(),
        line: 12,
        column: None,
      })
    );
    assert_eq!(
      TestLocation::parse("tests/cart.spec.ts:12:5"),
      Some(TestLocation {
        file: "tests/cart.spec.ts".into(),
        line: 12,
        column: Some(5),
      })
    );
  }

  #[test]
  fn a_plain_path_or_glob_is_not() {
    assert_eq!(TestLocation::parse("tests/**/*.spec.ts"), None);
    assert_eq!(TestLocation::parse("tests/a:b.spec.ts"), None);
    assert_eq!(TestLocation::parse(":12"), None);
  }
}

#[cfg(test)]
mod embedding_tests {
  use super::{FilePattern, HostValue, ProjectConfig, TestConfig};

  /// What a host with settings of its own reads its file into.
  #[derive(serde::Deserialize)]
  #[serde(default, rename_all = "camelCase")]
  struct HostConfig {
    #[serde(flatten)]
    test: TestConfig,
    base_url: Option<String>,
    has_video: bool,
  }

  impl Default for HostConfig {
    fn default() -> Self {
      Self {
        test: TestConfig::default(),
        base_url: None,
        has_video: true,
      }
    }
  }

  const FILE: &str = r#"
    testMatch = ["**/*.spec.ts", { regExp = "smoke\\.ts$", flags = "i" }]
    testIgnore = "old/**"
    grep = [{ regExp = "cart" }, "checkout"]
    tag = "@nightly"
    workers = "3"
    retries = 2
    captureGitInfo = { commit = true }
    shard = { current = 1, total = 4 }
    baseUrl = "https://example.com"
    [expect]
    timeout = 1500
    [expect.toHaveScreenshot]
    maxDiffPixels = 10
    [[projects]]
    name = "firefox"
    testMatch = { regExp = "ff" }
    webServer = { port = 3000 }
    [projects.expect.toMatchSnapshot]
    threshold = 0.5
  "#;

  #[test]
  fn a_host_reads_its_own_keys_beside_the_shared_ones() {
    let config: HostConfig = toml::from_str(FILE).expect("a config");
    assert_eq!(config.base_url.as_deref(), Some("https://example.com"));
    assert!(config.has_video);
    let test = &config.test;
    assert_eq!((test.workers, test.timeout), (Some(3), 30_000));
    assert_eq!(test.test_match[0], "**/*.spec.ts");
    assert!(matches!(&test.test_match[1], FilePattern::RegExp(expression) if expression.flags == "i"));
    assert_eq!(test.test_ignore, ["old/**"]);
    assert_eq!(test.config_grep.as_deref(), Some("(?:cart)|(?:checkout)"));
    assert_eq!(test.tag, ["@nightly"]);
    assert_eq!(
      (test.capture_git_info.commit, test.capture_git_info.diff),
      (Some(true), None)
    );
    assert_eq!(test.shard.as_ref().map(|shard| shard.total), Some(4));
    assert_eq!(test.expect.other["toHaveScreenshot"]["maxDiffPixels"], 10);
    assert_eq!(test.projects[0].other["webServer"]["port"], 3000);
  }

  #[test]
  fn a_projects_expect_takes_the_place_of_the_configs_whole() {
    let config: HostConfig = toml::from_str(FILE).expect("a config");
    let merged = config.test.merge_project(&config.test.projects[0]);
    assert_eq!(merged.expect.timeout, None);
    assert!(!merged.expect.other.contains_key("toHaveScreenshot"));
    assert_eq!(merged.expect.other["toMatchSnapshot"]["threshold"], 0.5);
    let project = merged
      .project
      .as_deref()
      .map(|project: &ProjectConfig| project.name.as_str());
    assert_eq!(project, Some("firefox"));
  }

  #[test]
  fn a_shard_that_is_none_of_the_shards_is_refused() {
    let read = |shard: serde_json::Value| serde_json::from_value::<TestConfig>(serde_json::json!({ "shard": shard }));
    assert!(read(serde_json::json!({ "current": 2, "total": 2 })).is_ok());
    for wrong in [
      serde_json::json!({ "current": 0, "total": 2 }),
      serde_json::json!({ "current": 3, "total": 2 }),
      serde_json::json!({ "current": 1, "total": 2, "of": 3 }),
    ] {
      assert!(read(wrong.clone()).is_err(), "{wrong}");
    }
  }

  #[test]
  fn a_tag_without_its_sign_is_refused() {
    assert!(serde_json::from_value::<TestConfig>(serde_json::json!({ "tag": "nightly" })).is_err());
  }

  #[test]
  fn a_host_value_is_found_by_its_type_and_shared_by_clones() {
    let config = TestConfig {
      host: HostValue::new(String::from("chromium")),
      ..TestConfig::default()
    };
    let clone = config.clone();
    assert_eq!(clone.host.get::<String>().map(String::as_str), Some("chromium"));
    assert_eq!(clone.host.get::<u8>(), None);
    let (one, other) = (config.host.share::<String>(), clone.host.share::<String>());
    assert!(
      one
        .zip(other)
        .is_some_and(|(one, other)| std::sync::Arc::ptr_eq(&one, &other))
    );
  }
}
