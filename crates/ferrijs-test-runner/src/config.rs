//! Resolving a run's configuration: a host's loaded [`TestConfig`] with
//! the command line's [`CliOverrides`] on top.

pub use crate::config_schema::*;

use std::path::PathBuf;

/// A `--reporter` value: a name, or `name=target` where the target is the
/// reporter's `outputFile` (`junit=results.xml`).
fn reporter_from_flag(spec: &str) -> ReporterConfig {
  let mut options = std::collections::BTreeMap::new();
  let name = match spec.split_once('=') {
    Some((name, target)) if !name.is_empty() => {
      options.insert("outputFile".to_string(), serde_json::Value::String(target.to_string()));
      name
    },
    _ => spec,
  };
  ReporterConfig {
    name: name.to_string(),
    options,
  }
}

/// `config` with `overrides` applied, and its worker count settled.
#[must_use]
pub fn resolve_config_from(mut config: TestConfig, overrides: &CliOverrides) -> TestConfig {
  apply_reporter_overrides(&mut config, overrides);
  apply_run_overrides(&mut config, overrides);
  config.workers = Some(config.worker_count());
  config
}

/// `--reporter` and `--add-reporter`.
fn apply_reporter_overrides(config: &mut TestConfig, overrides: &CliOverrides) {
  if !overrides.reporter.is_empty() {
    config.reporter = overrides.reporter.iter().map(|spec| reporter_from_flag(spec)).collect();
  }
  for spec in &overrides.add_reporter {
    let entry = reporter_from_flag(spec);
    if !config.reporter.iter().any(|r| r.name == entry.name) {
      config.reporter.push(entry);
    }
  }
}

/// Flags that shape the run itself.
fn apply_run_overrides(config: &mut TestConfig, overrides: &CliOverrides) {
  if let Some(w) = overrides.workers {
    config.workers = Some(w);
  }
  if let Some(t) = overrides.timeout {
    config.timeout = t;
  }
  if let Some(retries) = &overrides.retries {
    config.retries.clone_from(retries);
  }
  if let Some(dir) = &overrides.output_dir {
    config.output_dir = PathBuf::from(dir);
  }
  if let Some(ref patterns) = overrides.test_match {
    config.test_match = patterns.iter().map(|pattern| pattern.as_str().into()).collect();
  }
  if overrides.shard.is_some() {
    config.shard.clone_from(&overrides.shard);
  }
  if overrides.ignored != IgnoredTests::Skip {
    config.ignored = overrides.ignored;
  }
  if overrides.forbid_only {
    config.forbid_only = true;
  }
  if let Some(mode) = overrides.update_snapshots {
    config.update_snapshots = mode;
  }
  if let Some(n) = overrides.max_failures {
    config.max_failures = n;
  }
  // With projects it is for those that no other depends on, which the runner knows.
  if let Some(n) = overrides.repeat_each
    && config.projects.is_empty()
  {
    config.repeat_each = n;
  }
  if let Some(t) = overrides.global_timeout {
    config.global_timeout = t;
  }
  if overrides.ignore_snapshots {
    config.ignore_snapshots = true;
  }
  if overrides.pass_with_no_tests {
    config.pass_with_no_tests = true;
  }
  if let Some(ref ts) = overrides.tsconfig {
    config.tsconfig = Some(ts.clone());
  }
  if let Some(p) = overrides.fully_parallel {
    config.fully_parallel = p;
  }
  if overrides.fail_on_flaky_tests {
    config.fail_on_flaky_tests = true;
  }
  // A command-line `use` key is the most specific spelling there is: it
  // wins over the config's and every project's.
  for (key, value) in &overrides.use_options {
    config.use_options.insert(key.clone(), value.clone());
    for project in &mut config.projects {
      if let Some(options) = project.use_options.as_mut() {
        options.insert(key.clone(), value.clone());
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::{CliOverrides, TestConfig, resolve_config_from};

  #[test]
  fn a_command_line_use_key_wins_over_config_and_projects() {
    let config: TestConfig = serde_json::from_value(serde_json::json!({
      "use": { "chain": "simulator" },
      "projects": [{ "name": "a", "use": { "chain": "localdev" } }],
    }))
    .expect("config");
    let mut overrides = CliOverrides::default();
    overrides.use_options.insert("chain".into(), "preview".into());
    let resolved = resolve_config_from(config, &overrides);
    assert_eq!(resolved.use_options["chain"], "preview");
    let project = resolved.projects[0].use_options.as_ref().expect("project use");
    assert_eq!(project["chain"], "preview");
  }

  #[test]
  fn a_reporter_flag_with_a_target_names_its_output_file() {
    let overrides = CliOverrides {
      reporter: vec!["junit=out.xml".into()],
      ..CliOverrides::default()
    };
    let resolved = resolve_config_from(TestConfig::default(), &overrides);
    assert_eq!(resolved.reporter[0].name, "junit");
    assert_eq!(resolved.reporter[0].options["outputFile"], "out.xml");
  }
}
