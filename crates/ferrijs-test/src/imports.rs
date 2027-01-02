//! Which module of the test files imports which.

use std::cell::OnceCell;
use std::path::PathBuf;

use ferrijs::modules::CJS_PREFIX;
use ferrijs_bundle::CompiledModule;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::changed::real_path;

/// The modules of a bundle by the names of their files.
pub(crate) struct ImportGraph<'a> {
  bundle: &'a CompiledModule,
  /// The test files.
  pub(crate) entries: Vec<String>,
  imports: FxHashMap<String, Vec<String>>,
  /// `imports` the other way round, once somebody asks.
  importers: OnceCell<FxHashMap<String, Vec<String>>>,
}

impl<'a> ImportGraph<'a> {
  /// `bundle` is what `tests` were compiled to.
  pub(crate) fn of(tests: &[PathBuf], bundle: &'a CompiledModule) -> Self {
    let entries = tests.iter().map(|test| real_path(test).to_string_lossy().into_owned());
    let mut graph = Self {
      bundle,
      entries: entries.collect(),
      imports: FxHashMap::default(),
      importers: OnceCell::new(),
    };
    for (base, _, target) in bundle.graph.iter().flat_map(|edges| edges.iter_edges()) {
      let (base, target) = (graph.name(base).to_owned(), graph.name(target).to_owned());
      // A script is reached through the module that stands for it.
      if base != target {
        graph.imports.entry(base).or_default().push(target);
      }
    }
    graph
  }

  /// The file that the module `id` is of. One entry is compiled under the name of the bundle.
  /// Of more, that is a list of them.
  pub(crate) fn name<'i>(&'i self, id: &'i str) -> &'i str {
    let id = id.strip_prefix(CJS_PREFIX).unwrap_or(id);
    match self.entries.as_slice() {
      [only] if id == self.bundle.module_name => only,
      _ => id,
    }
  }

  /// `entry` and all that it leads to.
  pub(crate) fn reach<'i>(&'i self, entry: &'i str) -> FxHashSet<&'i str> {
    follow(&self.imports, [entry])
  }

  /// `modules` and all that lead to one of them.
  pub(crate) fn reaching<'i>(&'i self, modules: impl IntoIterator<Item = &'i str>) -> FxHashSet<&'i str> {
    follow(self.importers(), modules)
  }

  /// By module, those that import it.
  pub(crate) fn importers(&self) -> &FxHashMap<String, Vec<String>> {
    self.importers.get_or_init(|| {
      let mut importers: FxHashMap<String, Vec<String>> = FxHashMap::default();
      for (importer, imports) in &self.imports {
        for target in imports {
          importers.entry(target.clone()).or_default().push(importer.clone());
        }
      }
      importers
    })
  }
}

/// `start` and all that `edges` lead to from there.
fn follow<'a>(
  edges: &'a FxHashMap<String, Vec<String>>,
  start: impl IntoIterator<Item = &'a str>,
) -> FxHashSet<&'a str> {
  let mut next: Vec<&str> = start.into_iter().collect();
  let mut reached = FxHashSet::from_iter(next.iter().copied());
  while let Some(id) = next.pop() {
    let targets = edges.get(id).into_iter().flatten().map(String::as_str);
    next.extend(targets.filter(|target| reached.insert(target)));
  }
  reached
}
