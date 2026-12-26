//! What it took to load the test files, by file, package and module, for a host that shows
//! it. See [`JsFrontend::with_load_report`](crate::JsFrontend::with_load_report).

use std::path::{Path, PathBuf};
use std::time::Duration;

use ferrijs::modules::{CJS_PREFIX, ModuleTime};
use ferrijs_bundle::{CompiledModule, GraphCompileStats};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use crate::changed::real_path;

/// How many modules and packages of a file are named.
const SLOWEST: usize = 20;

/// The loading of all test files at once. Times are in milliseconds.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadReport {
  /// From the files on disk to bytecode. Many threads share this, so it is less than what
  /// its modules took together.
  pub compile_ms: f64,
  /// All modules, one after the other.
  pub evaluate_ms: f64,
  /// In the order they were given.
  pub files: Vec<FileLoad>,
  /// Of all files, the slowest first.
  pub modules: Vec<ModuleLoad>,
}

/// What one test file needs, with all that it imports. What two files import counts for
/// both, though it is loaded once: so long would each take by itself.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileLoad {
  pub file: PathBuf,
  #[serde(flatten)]
  pub cost: Cost,
  /// By their cost, the slowest 20.
  pub packages: Vec<PackageLoad>,
  /// The same of modules.
  pub slowest: Vec<ModuleLoad>,
}

/// How long some modules took, on whichever threads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cost {
  pub modules: usize,
  /// How many of them had bytecode from an earlier run, and were not compiled.
  pub cached: usize,
  /// To read, transform, and find what is imported.
  pub transform_ms: f64,
  pub bytecode_ms: f64,
  pub evaluate_ms: f64,
}

impl Cost {
  #[must_use]
  pub fn total_ms(&self) -> f64 {
    self.transform_ms + self.bytecode_ms + self.evaluate_ms
  }

  fn add(&mut self, other: &Self) {
    self.modules += other.modules;
    self.cached += other.cached;
    self.transform_ms += other.transform_ms;
    self.bytecode_ms += other.bytecode_ms;
    self.evaluate_ms += other.evaluate_ms;
  }
}

/// The modules of one package, those that it depends on not among them.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageLoad {
  pub name: String,
  #[serde(flatten)]
  pub cost: Cost,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleLoad {
  /// The file, or the specifier of a module that the host serves.
  pub path: PathBuf,
  /// The package in `node_modules` that it is of.
  pub package: Option<String>,
  #[serde(flatten)]
  pub cost: Cost,
  /// To evaluate it and whatever it was the first to import.
  pub evaluate_total_ms: f64,
  /// Who that was for this one. A test file has none.
  pub imported_by: Option<PathBuf>,
  /// Modules that import each other are evaluated in one go. Their time is with the first of
  /// them, which names the others here.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub timed_with: Vec<PathBuf>,
}

fn ms(time: Duration) -> f64 {
  time.as_secs_f64() * 1000.0
}

/// The name of the package that a file in `node_modules` is of.
fn package_of(path: &Path) -> Option<String> {
  let parts: Vec<&str> = path.iter().filter_map(|part| part.to_str()).collect();
  let at = parts.iter().rposition(|part| *part == "node_modules")?;
  let name = parts.get(at + 1)?;
  if name.starts_with('@') {
    return Some(format!("{name}/{}", parts.get(at + 2)?));
  }
  Some((*name).to_owned())
}

/// The slowest first, and those that take as long by name.
fn slowest_first<T>(items: &mut [T], of: impl Fn(&T) -> (f64, &str)) {
  items.sort_by(|a, b| {
    let ((time, name), (other_time, other_name)) = (of(a), of(b));
    other_time.total_cmp(&time).then_with(|| name.cmp(other_name))
  });
}

struct Graph {
  imports: FxHashMap<String, Vec<String>>,
}

impl Graph {
  /// `entry` and all that it leads to.
  fn reach<'a>(&'a self, entry: &'a str) -> FxHashSet<&'a str> {
    let mut reached = FxHashSet::from_iter([entry]);
    let mut next = vec![entry];
    while let Some(id) = next.pop() {
      for target in self.imports.get(id).into_iter().flatten() {
        if reached.insert(target) {
          next.push(target);
        }
      }
    }
    reached
  }
}

/// Put together what the bundler and the engine say of `tests`, which `bundle` was made of.
pub(crate) fn report(
  tests: &[PathBuf],
  bundle: &CompiledModule,
  compile: Duration,
  stats: &GraphCompileStats,
  times: &[ModuleTime],
) -> LoadReport {
  let entries: Vec<String> = tests
    .iter()
    .map(|test| real_path(test).to_string_lossy().into_owned())
    .collect();
  // One entry is compiled under the name of the bundle. Of more, that is a list of them.
  let own_name = |id: &str| {
    let id = id.strip_prefix(CJS_PREFIX).unwrap_or(id);
    match entries.as_slice() {
      [only] if id == bundle.module_name => only.clone(),
      _ => id.to_owned(),
    }
  };
  let mut graph = Graph {
    imports: FxHashMap::default(),
  };
  if let Some(edges) = &bundle.graph {
    for (base, _, target) in edges.iter_edges() {
      let (base, target) = (own_name(base), own_name(target));
      // A script is reached through the module that stands for it.
      if base != target {
        graph.imports.entry(base).or_default().push(target);
      }
    }
  }

  let mut modules: FxHashMap<String, ModuleLoad> = FxHashMap::default();
  let mut module = |id: &str| -> String {
    let id = own_name(id);
    modules.entry(id.clone()).or_insert_with(|| ModuleLoad {
      path: PathBuf::from(&id),
      package: package_of(Path::new(&id)),
      cost: Cost {
        modules: 1,
        ..Cost::default()
      },
      ..ModuleLoad::default()
    });
    id
  };
  let compiled: Vec<_> = stats.modules.iter().map(|known| (module(&known.id), known)).collect();
  let ran: Vec<_> = times.iter().map(|time| (module(&time.id), time)).collect();
  for (id, known) in compiled {
    if let Some(module) = modules.get_mut(&id) {
      module.cost.cached = usize::from(known.is_cached);
      module.cost.transform_ms += ms(known.transform);
      module.cost.bytecode_ms += ms(known.bytecode);
    }
  }
  let evaluate_ms = ran.iter().map(|(_, time)| ms(time.own)).sum();
  // An importer is done after all that it was the first to import.
  for (id, time) in ran {
    let by = time.imported_by.as_deref().map(&own_name);
    let total = modules.get_mut(&id).map(|module| {
      module.cost.evaluate_ms += ms(time.own);
      module.evaluate_total_ms += ms(time.own);
      module.timed_with = time.with.iter().map(|id| PathBuf::from(own_name(id))).collect();
      module.imported_by = by
        .clone()
        .filter(|by| *by != bundle.module_name && *by != id)
        .map(PathBuf::from);
      module.evaluate_total_ms
    });
    if let (Some(total), Some(by)) = (total, by)
      && by != id
      && let Some(importer) = modules.get_mut(&by)
    {
      importer.evaluate_total_ms += total;
    }
  }
  // The list of the entries is nobody's.
  modules.remove(&bundle.module_name);

  let files = tests.iter().zip(&entries);
  let files = files
    .map(|(file, entry)| file_load(file, &graph.reach(entry), &modules))
    .collect();
  let mut modules: Vec<ModuleLoad> = modules.into_values().collect();
  slowest_first(&mut modules, |module| {
    (module.cost.total_ms(), module.path.to_str().unwrap_or_default())
  });
  LoadReport {
    compile_ms: ms(compile),
    evaluate_ms,
    files,
    modules,
  }
}

fn file_load(file: &Path, reached: &FxHashSet<&str>, modules: &FxHashMap<String, ModuleLoad>) -> FileLoad {
  let mut slowest: Vec<&ModuleLoad> = reached.iter().filter_map(|id| modules.get(*id)).collect();
  slowest_first(&mut slowest, |module| {
    (module.cost.total_ms(), module.path.to_str().unwrap_or_default())
  });
  let mut cost = Cost::default();
  let mut packages: FxHashMap<&str, Cost> = FxHashMap::default();
  for module in &slowest {
    cost.add(&module.cost);
    if let Some(package) = &module.package {
      packages.entry(package).or_default().add(&module.cost);
    }
  }
  let packages = packages.into_iter().map(|(name, cost)| PackageLoad {
    name: name.to_owned(),
    cost,
  });
  let mut packages: Vec<PackageLoad> = packages.collect();
  slowest_first(&mut packages, |package| (package.cost.total_ms(), &package.name));
  packages.truncate(SLOWEST);
  FileLoad {
    file: file.to_path_buf(),
    cost,
    packages,
    slowest: slowest.into_iter().take(SLOWEST).cloned().collect(),
  }
}
