//! Per-context staged multi-module bytecode loader for `ModuleGraph`.
//!
//! When a multi-file TypeScript / `node_modules` graph is compiled per-file
//! (for example by `ferrijs-bundle`'s `oxc` + `oxc_resolver` pipeline), each
//! module keeps its own precompiled QuickJS bytecode and per-file source map.
//! Staging a [`ModuleGraph`] on a context simply stores an `Arc<ModuleGraph>`
//! in context userdata (O(1), zero allocations); `QuickJS`'s native C module
//! linker then loads and links the whole ESM graph with zero runtime parsing
//! and zero filesystem I/O.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;

use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{Ctx, JsLifetime, Module};
use rustc_hash::FxHashMap;

use super::cjs::{CJS_PREFIX, CjsRuntime, RUNTIME};
use crate::source_map::{LazyMap, SourceMapper};

/// One precompiled dependency module belonging to a [`ModuleGraph`].
#[derive(Clone)]
pub struct StagedModule {
  /// Canonical module id used as the `QuickJS` module name and lookup key.
  pub id: String,
  /// Precompiled `QuickJS` bytecode produced by `Module::write`.
  pub bytecode: Arc<[u8]>,
  /// Per-file source map for stack-frame remapping.
  pub source_map: LazyMap,
  /// Root directory for resolving relative paths inside `source_map`.
  pub cwd: Option<PathBuf>,
}

impl std::fmt::Debug for StagedModule {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("StagedModule")
      .field("id", &self.id)
      .field("bytecode_len", &self.bytecode.len())
      .field("mapped", &self.source_map.is_some())
      .field("cwd", &self.cwd)
      .finish()
  }
}

/// A multi-file dependency graph attached to a [`crate::CompiledModule`].
///
/// Pre-indexes modules by id and edges by `(importer_id -> (raw_spec ->
/// target_id))` so staging into a fresh realm is O(1) (`Arc::clone`) and
/// `QuickJS` loader/resolver lookups do zero allocations.
#[derive(Clone, Debug, Default)]
pub struct ModuleGraph {
  /// Non-entry modules loaded on demand by `QuickJS` when linking the entry.
  pub modules: Vec<StagedModule>,
  /// O(1) index from `StagedModule::id` into `modules`.
  module_index: FxHashMap<String, usize>,
  /// Pre-resolved `importer_id -> (raw_specifier -> target_id)` lookup table.
  edges_by_base: FxHashMap<String, FxHashMap<String, String>>,
}

impl ModuleGraph {
  /// Construct an indexed [`ModuleGraph`] from staged modules and flat
  /// `(importer_id, raw_specifier) -> target_id` edges.
  #[must_use]
  pub fn new(modules: Vec<StagedModule>, edges: impl IntoIterator<Item = ((String, String), String)>) -> Self {
    let mut module_index = FxHashMap::with_capacity_and_hasher(modules.len(), rustc_hash::FxBuildHasher);
    for (idx, m) in modules.iter().enumerate() {
      module_index.insert(m.id.clone(), idx);
    }
    let mut edges_by_base: FxHashMap<String, FxHashMap<String, String>> = FxHashMap::default();
    for ((base, raw), target) in edges {
      edges_by_base.entry(base).or_default().insert(raw, target);
    }
    Self {
      modules,
      module_index,
      edges_by_base,
    }
  }

  /// Resolve `(base, raw_specifier)` without allocating.
  #[must_use]
  pub fn resolve(&self, base: &str, spec: &str) -> Option<&str> {
    if let Some(target) = self.edges_by_base.get(base).and_then(|m| m.get(spec)) {
      return Some(target.as_str());
    }
    if let Some(&idx) = self.module_index.get(spec) {
      return self.modules.get(idx).map(|m| m.id.as_str());
    }
    None
  }

  /// Look up a staged module by its canonical id.
  #[must_use]
  pub fn get_module(&self, id: &str) -> Option<&StagedModule> {
    let &idx = self.module_index.get(id)?;
    self.modules.get(idx)
  }

  /// Iterate over all `(importer_id, raw_specifier, target_id)` resolution edges.
  pub fn iter_edges(&self) -> impl Iterator<Item = (&str, &str, &str)> {
    self.edges_by_base.iter().flat_map(|(base, map)| {
      map
        .iter()
        .map(move |(raw, target)| (base.as_str(), raw.as_str(), target.as_str()))
    })
  }

  /// Total number of resolution edges in this graph.
  #[must_use]
  pub fn edge_count(&self) -> usize {
    self.edges_by_base.values().map(FxHashMap::len).sum()
  }

  /// Whether the graph contains neither staged modules nor resolution edges.
  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.modules.is_empty() && self.edges_by_base.is_empty()
  }
}

#[derive(Default)]
struct StagedTable {
  graphs: RefCell<Vec<Arc<ModuleGraph>>>,
}

// SAFETY: `StagedTable` holds only `'static` `Arc<ModuleGraph>` values (no JS
// values), so restating the unused `'js` lifetime is sound.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for StagedTable {
  type Changed<'to> = StagedTable;
}

/// Register `graph` on `ctx` in O(1) time so `QuickJS` links its staged
/// modules natively when evaluating the entry module, and stack-trace
/// remapping can resolve frames from any staged dependency on error.
pub fn stage_graph(ctx: &Ctx<'_>, graph: &Arc<ModuleGraph>) {
  if ctx.userdata::<StagedTable>().is_none() {
    ferrijs_std::utils::userdata::keep(ctx, StagedTable::default());
  }
  if let Some(table) = ctx.userdata::<StagedTable>() {
    let mut graphs = table.graphs.borrow_mut();
    if !graphs.iter().any(|existing| Arc::ptr_eq(existing, graph)) {
      graphs.push(Arc::clone(graph));
    }
  }
}

/// The bytecode of the staged script `id`, from the graph staged last.
pub(crate) fn staged_script(ctx: &Ctx<'_>, id: &str) -> Option<Arc<[u8]>> {
  let table = ctx.userdata::<StagedTable>()?;
  let graphs = table.graphs.borrow();
  graphs
    .iter()
    .rev()
    .find_map(|graph| graph.get_module(id).map(|m| Arc::clone(&m.bytecode)))
}

/// What the bundler resolved `specifier` to from `base`.
pub(crate) fn staged_target(ctx: &Ctx<'_>, base: &str, specifier: &str) -> Option<String> {
  let table = ctx.userdata::<StagedTable>()?;
  let graphs = table.graphs.borrow();
  graphs
    .iter()
    .rev()
    .find_map(|graph| graph.edges_by_base.get(base)?.get(specifier).cloned())
}

/// Look up a [`SourceMapper`] for a staged module frame `file` on `ctx` (only
/// invoked on the error/source-remap path, keeping happy-path staging O(1)).
pub(crate) fn find_staged_mapper(ctx: &Ctx<'_>, file: &str) -> Option<SourceMapper> {
  let table = ctx.userdata::<StagedTable>()?;
  let graphs = table.graphs.borrow();
  // A `CommonJS` script's frames name its path, and so does its facade, which
  // has no map.
  let script = format!("{CJS_PREFIX}{file}");
  for graph in graphs.iter().rev() {
    let staged = [file, script.as_str()]
      .into_iter()
      .filter_map(|id| graph.get_module(id));
    if let Some(m) = staged.into_iter().find(|m| m.source_map.is_some()) {
      let mut mapper = SourceMapper::new(file, m.source_map.clone());
      if let Some(cwd) = &m.cwd {
        mapper = mapper.with_cwd(cwd.clone());
      }
      return Some(mapper);
    }
  }
  None
}

/// Resolves `(base, name)` against any [`ModuleGraph`] staged on the context.
#[derive(Default, Clone, Copy)]
pub struct StagedResolver;

impl Resolver for StagedResolver {
  fn resolve<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    base: &str,
    name: &str,
    _attributes: Option<ImportAttributes<'js>>,
  ) -> rquickjs::Result<String> {
    if name == RUNTIME {
      return Ok(name.to_owned());
    }
    let Some(table) = ctx.userdata::<StagedTable>() else {
      return Err(rquickjs::Error::new_resolving(base, name));
    };
    let graphs = table.graphs.borrow();
    for graph in graphs.iter().rev() {
      if let Some(target) = graph.resolve(base, name) {
        super::times::asked(ctx, base, target);
        return Ok(target.to_string());
      }
    }
    Err(rquickjs::Error::new_resolving(base, name))
  }
}

/// Loads precompiled bytecode for any module id staged on the context.
#[derive(Default, Clone, Copy)]
pub struct StagedLoader;

impl Loader for StagedLoader {
  fn load<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    name: &str,
    _attributes: Option<ImportAttributes<'js>>,
  ) -> rquickjs::Result<Module<'js>> {
    if name == RUNTIME {
      return Module::declare_def::<CjsRuntime, _>(ctx.clone(), name);
    }
    let bytecode = {
      let Some(table) = ctx.userdata::<StagedTable>() else {
        return Err(rquickjs::Error::new_loading(name));
      };
      let graphs = table.graphs.borrow();
      graphs
        .iter()
        .rev()
        .find_map(|g| g.get_module(name).map(|m| Arc::clone(&m.bytecode)))
    };
    let Some(bytecode) = bytecode else {
      return Err(rquickjs::Error::new_loading(name));
    };
    // SAFETY: `bytecode` was produced by `Module::write` on this exact
    // rquickjs/QuickJS build with native endianness, matching `eval_bytecode`.
    #[allow(unsafe_code)]
    unsafe {
      Module::load(ctx.clone(), &bytecode)
    }
  }
}
