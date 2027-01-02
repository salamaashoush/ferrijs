//! Which test files a change reaches, for `--only-changed`.

use std::path::{Path, PathBuf};
use std::process::Command;

use ferrijs_bundle::CompiledModule;
use rustc_hash::FxHashSet;

use crate::imports::ImportGraph;

/// The files that git says differ from `base` in the working copy that `within` is in, those
/// it does not know yet among them. What is ignored is left out.
///
/// # Errors
///
/// Whatever git says, when `within` is in no working copy or there is no such `base`.
pub fn files_changed_since(base: &str, within: &Path) -> Result<Vec<PathBuf>, String> {
  if base.starts_with('-') {
    return Err(format!("`{base}` names no commit"));
  }
  let root = git(within, &["rev-parse", "--show-toplevel"])?;
  let root = PathBuf::from(String::from_utf8_lossy(&root).trim_end_matches(['\r', '\n']));
  let tracked = git(&root, &["diff", "--name-only", "-z", base, "--"])?;
  let unknown = git(&root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
  let names = tracked.split(|byte| *byte == 0).chain(unknown.split(|byte| *byte == 0));
  let files = names
    .filter(|name| !name.is_empty())
    .map(|name| root.join(&*String::from_utf8_lossy(name)));
  // As the bundler names a file. One that is gone has only the name it had.
  Ok(files.map(|file| real_path(&file)).collect())
}

fn git(within: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
  let failed = |why: String| format!("cannot tell which files have changed: git {}: {why}", args.join(" "));
  let ran = Command::new("git").current_dir(within).args(args).output();
  let ran = ran.map_err(|error| failed(error.to_string()))?;
  if ran.status.success() {
    return Ok(ran.stdout);
  }
  let said = String::from_utf8_lossy(&ran.stderr).trim().to_owned();
  let is_shallow = said.contains("unknown revision") && within.join(".git/shallow").exists();
  let hint = if is_shallow {
    "\nThis is a shallow clone, as CI makes them, which does not have that commit."
  } else {
    ""
  };
  Err(failed(said + hint))
}

pub(crate) fn real_path(file: &Path) -> PathBuf {
  let real = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
  // `\\?\C:\…`, which a bundler does not write.
  match real.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
    Some(plain) if !plain.starts_with("UNC") => PathBuf::from(plain),
    _ => real,
  }
}

/// Those of `tests` that `changed` reaches: a file that changed itself, or that imports one,
/// however far away. `bundle` is what all of them were compiled to.
pub(crate) fn reached(tests: &[PathBuf], changed: &[PathBuf], bundle: &CompiledModule) -> Vec<PathBuf> {
  let graph = ImportGraph::of(tests, bundle);
  let importers = graph.importers();
  let changed: Vec<&str> = changed.iter().filter_map(|file| file.to_str()).collect();
  let is_known = |file: &str| importers.contains_key(file) || graph.entries.iter().any(|entry| entry == file);

  // An input that nothing imports, such as a `tsconfig.json`, is one of every file.
  let inputs: FxHashSet<&str> = bundle.inputs.iter().filter_map(|(file, _)| file.to_str()).collect();
  if changed.iter().any(|file| inputs.contains(file) && !is_known(file)) {
    return tests.to_vec();
  }
  let reached = graph.reaching(changed);
  let tests = tests.iter().zip(&graph.entries);
  let is_reached = tests.filter(|(_, entry)| reached.contains(entry.as_str()));
  is_reached.map(|(test, _)| test.clone()).collect()
}
