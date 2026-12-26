//! Multi-file TypeScript, JavaScript, and `node_modules` graph compiler over
//! `oxc` and `oxc_resolver`.
//!
//! [`OxcGraphCompiler`] walks imports from `entry_paths` in parallel BFS waves
//! using `oxc_resolver` (supporting `tsconfig.json` `paths`, `package.json`
//! `exports`/`imports`/`main`/`module`, `node_modules`, aliases, virtual
//! modules, and externals), prunes unused re-exports in pure barrel modules,
//! skips AST transformation on plain ESM `.js`/`.mjs` files, compiles modules
//! to `QuickJS` bytecode in parallel across CPU cores, and stores the entire
//! graph in a compact binary [`BytecodeCache`] record (`FJSG\x02`) with
//! per-file incremental rebuild reuse.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::crew::Crew;
use crate::transform::mentions;
use ferrijs::ScriptError;
use ferrijs::modules::{CJS_PREFIX, CJS_RUNTIME, ModuleGraph, ModuleRegistry, StagedModule};
use ferrijs::source_map::{CompiledModule, LazyMap, SourceMapper};
use oxc::allocator::Allocator;
use oxc::ast::ast::{
  Argument, AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression, Declaration, Expression,
  IdentifierReference, ImportExpression, MemberExpression, ObjectPropertyKind, PropertyKey, Statement, TryStatement,
  WithStatement,
};
use oxc::ast_visit::{VisitJs, walk_js};
use oxc::codegen::{Codegen, CodegenOptions};
use oxc::parser::{ParseOptions, Parser};
use oxc::span::SourceType;
use oxc_resolver::{
  EnforceExtension, ResolveError, ResolveOptions, Resolver as OxcResolver, TsconfigDiscovery, TsconfigOptions,
  TsconfigReferences,
};
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{CatchResultExt, Context, Ctx, Module, Runtime as SyncRuntime, WriteOptions, WriteOptionsEndianness};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::bundle::BundlerOptions;

use crate::cache::BytecodeCache;

/// Synthetic entry id when compiling multiple entry files into one graph.
/// Must not contain embedded NUL bytes (`QuickJS` takes C strings for module names).
const GRAPH_MULTI_ENTRY_ID: &str = "__ferrijs_graph_entry__.js";
/// Id prefix for host-declared virtual modules (NUL-free for `QuickJS`).
const VIRTUAL_PREFIX: &str = "ferrijs-virtual:";
/// Binary magic + format version for whole-graph cache blobs (`FJSG` v5).
const GRAPH_BLOB_MAGIC: &[u8; 5] = b"FJSG\x05";
/// Version tag folded into [`crate::Bundler::env_fingerprint`] and
/// [`OxcGraphCompiler::env_fingerprint`]. Bump whenever emitted JS/wrapper
/// semantics change so stale disk caches are invalidated automatically.
pub(crate) const OXC_GRAPH_CACHE_VERSION: &str = "oxc-graph-v9";

/// Have the parser say what a file imports and whether it is a module.
pub(crate) fn module_record_options() -> ParseOptions {
  ParseOptions {
    build_module_record: true,
    ..ParseOptions::default()
  }
}
/// Header line identifying a serialized multi-file `oxc` source graph in
/// [`crate::BundledSource::code`] (for split client/host IPC via
/// [`crate::Bundler::compile_source`]).
pub(crate) const SOURCE_GRAPH_HEADER: &str = "// ferrijs-oxc-graph-v1\n";
/// Placeholder entry id inside a serialized source graph before the receiver
/// chooses the final `module_name`.
const SERIALIZED_ENTRY_PLACEHOLDER: &str = "__ferrijs_entry__";

/// Multi-file TypeScript, JavaScript, and `node_modules` graph compiler.
///
/// Produces a standard [`CompiledModule`] with an attached [`ModuleGraph`], so
/// [`ferrijs::Runtime::eval_module`] and [`CompiledModule::evaluate`] stage and
/// link it natively in `QuickJS` with zero runtime parsing.
pub struct OxcGraphCompiler {
  options: Arc<BundlerOptions>,
  registry: Arc<ModuleRegistry>,
  cache: BytecodeCache,
  /// `BundlerOptions::external_exports` indexed, empty unless missing exports are shimmed.
  external_exports: ExternalExports,
}

type ExternalExports = FxHashMap<String, FxHashSet<String>>;

#[derive(Debug, Clone)]
enum NodeKind {
  File(PathBuf),
  Virtual { specifier: String, source: String },
  SyntheticMultiEntry(String),
}

impl NodeKind {
  /// How much text it has.
  fn size(&self) -> u64 {
    match self {
      Self::File(path) => std::fs::metadata(path).map_or(0, |file| file.len()),
      Self::Virtual { source, .. } | Self::SyntheticMultiEntry(source) => source.len() as u64,
    }
  }
}

/// Which exports of a target module are needed by its importers:
/// `Whole` means side-effect / namespace / entry / CJS import (keep everything);
/// `Named(set)` means only those specific exported names are requested (enables
/// pure barrel re-export pruning).
#[derive(Debug, Clone)]
enum RequestedExports {
  Whole,
  Named(FxHashSet<String>),
}

impl RequestedExports {
  /// Merge `incoming` demand into `self`. Returns `true` if `self` widened
  /// (so a previously pruned barrel must be re-evaluated with the wider set).
  fn widen(&mut self, incoming: &Self) -> bool {
    match (self, incoming) {
      (Self::Whole, _) => false,
      (slot @ Self::Named(_), Self::Whole) => {
        *slot = Self::Whole;
        true
      },
      (Self::Named(existing), Self::Named(more)) => {
        let mut grew = false;
        for name in more {
          if existing.insert(name.clone()) {
            grew = true;
          }
        }
        grew
      },
    }
  }
}

/// One resolved import edge stored inside a module node and persisted in the
/// binary graph cache (`FJSG\x02`) so unchanged modules skip `oxc_resolver` on
/// incremental rebuilds.
#[derive(Debug, Clone)]
struct ModuleImportEdge {
  raw_spec: String,
  target_id: String,
  is_external: bool,
  is_cjs: bool,
}

struct ParsedNode {
  id: String,
  /// Transformed ESM JavaScript source ready for `Module::declare`, or `None`
  /// when satisfied directly from the incremental graph cache.
  js_code: Option<String>,
  /// Cached bytecode when the incremental graph cache hit.
  cached_bytecode: Option<Arc<[u8]>>,
  source_map_json: Option<String>,
  /// Raw/resolved imports of this module.
  imports: Vec<ModuleImportEdge>,
  /// Per-raw-specifier export demand (`Whole` or `Named(set)`) propagated to
  /// child modules for pure barrel pruning.
  spec_demand: FxHashMap<String, RequestedExports>,
  /// Named exports declared by this module (used for `shim_missing_exports`).
  exported_names: FxHashSet<String>,
  /// Whether this module has `export * from ...`.
  has_star_export: bool,
  /// Specific named imports `(target_id, imported_name)` requested from local
  /// graph modules (used for `shim_missing_exports`).
  named_imports: Vec<(String, String)>,
  /// Source file path for cache stamp bookkeeping.
  cache_path: Option<PathBuf>,
  /// Pre-computed `source_stamp` for `cache_path` (avoids redundant `stat()`s).
  cache_stamp: Option<u64>,
  /// Whether this node was emitted as a pruned pure barrel (cannot be blindly
  /// reused across different export demand sets).
  is_pruned_barrel: bool,
  /// Set for a `CommonJS` file, whose `js_code` is a script and no module.
  cjs: Option<CjsExports>,
}

/// What the text of a `CommonJS` file says it exports, for the names an ES
/// module may import from it.
#[derive(Debug, Clone, Default)]
struct CjsExports {
  names: Vec<String>,
  /// Specifiers it exports all of: `module.exports = require('./x')`.
  from: Vec<String>,
}

/// Statistics returned alongside a compiled graph by
/// [`OxcGraphCompiler::compile_with_stats`].
#[derive(Debug, Clone, Default)]
pub struct GraphCompileStats {
  pub total_modules: usize,
  pub cache_hits: usize,
  pub cache_misses: usize,
  pub pruned_barrels: usize,
  pub resolve_ms: f64,
  pub transpile_ms: f64,
  pub bytecode_ms: f64,
  /// Each module, in no order that means anything.
  pub modules: Vec<ModuleCompile>,
}

/// What it took to make bytecode of one module, on whichever thread that was.
#[derive(Debug, Clone, Default)]
pub struct ModuleCompile {
  /// The file, or what the bundler calls something that is none.
  pub id: String,
  /// Whether its bytecode was there from an earlier time, and nothing was done.
  pub is_cached: bool,
  /// To read it, transform it, and find what it imports.
  pub transform: Duration,
  pub bytecode: Duration,
}

/// One resolved graph edge `((importer_id, raw_specifier), target_id)`.
type GraphEdge = ((String, String), String);

impl OxcGraphCompiler {
  #[must_use]
  pub fn new(options: BundlerOptions, registry: Arc<ModuleRegistry>, cache: BytecodeCache) -> Self {
    Self::from_arc(Arc::new(options), registry, cache)
  }

  #[must_use]
  pub(crate) fn from_arc(options: Arc<BundlerOptions>, registry: Arc<ModuleRegistry>, cache: BytecodeCache) -> Self {
    let external_exports = if options.shim_missing_exports {
      options
        .external_exports
        .iter()
        .map(|(specifier, names)| (specifier.clone(), names.iter().cloned().collect()))
        .collect()
    } else {
      ExternalExports::default()
    };
    Self {
      options,
      registry,
      cache,
      external_exports,
    }
  }

  /// Must match [`crate::Bundler::env_fingerprint`] so `Bundler::cache_key`
  /// and `OxcGraphCompiler` share the exact same cache namespace.
  #[must_use]
  pub fn env_fingerprint(&self) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    OXC_GRAPH_CACHE_VERSION.hash(&mut h);
    self.options.fingerprint().hash(&mut h);
    self.registry.fingerprint().hash(&mut h);
    h.finish()
  }

  /// Compile `entry_paths` and all transitive TypeScript / JavaScript /
  /// `node_modules` dependencies into a [`CompiledModule`] with an attached
  /// [`ModuleGraph`].
  ///
  /// # Errors
  ///
  /// Returns [`ScriptError`] on unresolved imports, syntax/transform errors,
  /// or `QuickJS` module declaration failures.
  pub fn compile(&self, entry_paths: &[PathBuf], cwd: &Path, module_name: &str) -> Result<CompiledModule, ScriptError> {
    let (compiled, _stats) = self.compile_counted(entry_paths, cwd, module_name, false)?;
    Ok(compiled)
  }

  /// Like [`Self::compile`], also returning timing, barrel pruning, and
  /// incremental cache hit statistics.
  ///
  /// # Errors
  ///
  /// Propagates any compilation error from [`Self::compile`].
  pub fn compile_with_stats(
    &self,
    entry_paths: &[PathBuf],
    cwd: &Path,
    module_name: &str,
  ) -> Result<(CompiledModule, GraphCompileStats), ScriptError> {
    self.compile_counted(entry_paths, cwd, module_name, true)
  }

  fn compile_counted(
    &self,
    entry_paths: &[PathBuf],
    cwd: &Path,
    module_name: &str,
    lists_modules: bool,
  ) -> Result<(CompiledModule, GraphCompileStats), ScriptError> {
    if entry_paths.is_empty() {
      return Err(ScriptError::internal("no entry files".to_string()));
    }
    let cwd_simplified = dunce::simplified(cwd).to_path_buf();
    let cwd = dunce::canonicalize(&cwd_simplified).unwrap_or(cwd_simplified);
    let entry_paths: Vec<PathBuf> = entry_paths
      .iter()
      .map(|p| {
        let abs = if p.is_absolute() { p.clone() } else { cwd.join(p) };
        let simple = dunce::simplified(&abs).to_path_buf();
        dunce::canonicalize(&simple).unwrap_or(simple)
      })
      .collect();

    if let Some(ts) = &self.options.tsconfig
      && !ts.is_file()
    {
      return Err(ScriptError::internal(format!(
        "tsconfig points at {}, which is not a file",
        ts.display()
      )));
    }

    let env_fp = self.env_fingerprint();
    let mut stats = GraphCompileStats::default();
    let tsconfig_path: Option<PathBuf> = self
      .options
      .tsconfig
      .clone()
      .or_else(|| {
        let candidate = cwd.join("tsconfig.json");
        candidate.is_file().then_some(candidate)
      })
      .map(|p| dunce::canonicalize(&p).unwrap_or(p));

    // Fast warm-cache path: one compact binary blob (`FJSG\x02`) stores the
    // whole compiled graph. On an unchanged run, `cache.load` validates all
    // recorded stamps in one pass and unpacks directly (~0.17-0.29 ms even for
    // 200+ modules).
    // With the `tsconfig.json` there is: one that is new is no input of what was compiled
    // without it, which would look current.
    let kind = match &tsconfig_path {
      Some(tsconfig) => format!("bundle:{module_name}:{}", tsconfig.display()),
      None => format!("bundle:{module_name}"),
    };
    let whole_graph_key = crate::cache::entry_key(&kind, &entry_paths, &cwd, env_fp);
    if let Some(hit) = self.cache.load(whole_graph_key)
      && let Some(decoded) = decode_graph_blob(&hit.bytecode)
    {
      let total = 1 + decoded.staged.len();
      stats.total_modules = total;
      stats.cache_hits = total;
      if lists_modules {
        let ids = decoded.staged.iter().map(|module| module.id.as_str());
        stats.modules = std::iter::once(module_name).chain(ids).map(cached_module).collect();
      }
      let staged_modules: Vec<StagedModule> = decoded
        .staged
        .into_iter()
        .map(|m| StagedModule {
          id: m.id,
          bytecode: Arc::from(m.bytecode.into_boxed_slice()),
          source_map: LazyMap::from_json(m.source_map_json.as_deref()),
          cwd: Some(cwd.clone()),
        })
        .collect();
      let mut compiled = CompiledModule::single(
        module_name.to_string(),
        Arc::from(decoded.entry.bytecode.into_boxed_slice()),
        LazyMap::from_json(decoded.entry.source_map_json.as_deref()),
        Some(cwd),
      );
      if !staged_modules.is_empty() || !decoded.edges.is_empty() {
        compiled = compiled.with_graph(Arc::new(ModuleGraph::new(
          staged_modules,
          decoded.edges.into_iter().map(|(b, r, t)| ((b, r), t)),
        )));
      }
      compiled.inputs = hit.inputs.into_iter().zip(hit.stamps).collect();
      return Ok((compiled, stats));
    }

    // Incremental reuse path: load stale blob once, validate each file's stamp
    // once, and keep BOTH precompiled bytecode AND pre-resolved edges for every
    // unchanged module so 1-file edits skip `oxc`, `oxc_resolver`, and
    // `QuickJS` on all untouched modules!
    let prev_modules: FxHashMap<String, PrevCachedNode> = if !self.options.shim_missing_exports
      && let Some(stale) = self.cache.load_stale(whole_graph_key)
      && let Some(decoded) = decode_graph_blob(&stale.bytecode)
    {
      let tsconfig_ok = match (&tsconfig_path, &decoded.tsconfig) {
        (None, None) => true,
        (Some(cur), Some((prev_path, prev_stamp))) => {
          cur == prev_path && crate::cache::source_stamp(cur) == Some(*prev_stamp)
        },
        _ => false,
      };
      if tsconfig_ok {
        let mut map = FxHashMap::with_capacity_and_hasher(1 + decoded.staged.len(), rustc_hash::FxBuildHasher);
        for rec in std::iter::once(decoded.entry).chain(decoded.staged) {
          if !rec.is_pruned_barrel
            && let (Some(path), Some(saved_stamp)) = (rec.path, rec.stamp)
            && crate::cache::source_stamp(&path) == Some(saved_stamp)
          {
            // A `CommonJS` file is staged as its script, and walked as its path.
            let id = rec.id.strip_prefix(CJS_PREFIX).map(str::to_owned).unwrap_or(rec.id);
            map.insert(
              id,
              PrevCachedNode {
                cjs: rec.cjs,
                path,
                stamp: saved_stamp,
                bytecode: Arc::from(rec.bytecode.into_boxed_slice()),
                source_map_json: rec.source_map_json,
                imports: rec.imports,
              },
            );
          }
        }
        map
      } else {
        FxHashMap::default()
      }
    } else {
      FxHashMap::default()
    };

    let resolver = Resolvers::new(&self.options, &cwd);
    let (nodes, edges, mut compiled_bytecodes) = std::thread::scope(|scope| {
      let crew = Crew::new(scope);
      let walk = Walk {
        cwd: &cwd,
        entry_id: module_name,
        prev_modules: &prev_modules,
        resolver: &resolver,
        lists_modules,
      };
      let (nodes, edges) = self.walk_graph(&crew, &entry_paths, walk, &mut stats)?;

      let started = Instant::now();
      let mut stub_specs = FxHashSet::default();
      stub_specs.insert(CJS_RUNTIME.to_string());
      stub_specs.extend(self.options.externals.iter().cloned());
      for node in &nodes {
        stub_specs.insert(node.id.clone());
        for import in &node.imports {
          stub_specs.insert(import.raw_spec.clone());
          stub_specs.insert(import.target_id.clone());
        }
      }
      // A module is compiled from its text, which nothing after this needs.
      let nodes = Arc::new(nodes);
      let to_compile = (0..nodes.len())
        .filter(|index| nodes[*index].cached_bytecode.is_none() && nodes[*index].js_code.is_some())
        .collect();
      let compiled = compile_all(&crew, &self.registry, stub_specs, to_compile, Arc::clone(&nodes));
      let mut bytecodes: Vec<Option<Arc<[u8]>>> = nodes.iter().map(|node| node.cached_bytecode.clone()).collect();
      let mut took: FxHashMap<&str, Duration> = FxHashMap::default();
      for (index, bytecode, time) in compiled
        .map_err(|(index, error)| located(error, &nodes[index].id, nodes[index].source_map_json.as_deref(), &cwd))?
      {
        if lists_modules {
          *took.entry(module_file(&nodes[index].id)).or_default() += time;
        }
        bytecodes[index] = Some(Arc::from(bytecode.into_boxed_slice()));
      }
      for module in &mut stats.modules {
        module.bytecode = took.get(module.id.as_str()).copied().unwrap_or_default();
      }
      stats.bytecode_ms = started.elapsed().as_secs_f64() * 1000.0;
      Ok::<_, ScriptError>((nodes, edges, bytecodes))
    })?;

    // Assemble the `CompiledModule` (entry is index 0; remaining nodes become
    // staged dependencies in `ModuleGraph`).
    let entry_bc = compiled_bytecodes[0]
      .take()
      .ok_or_else(|| ScriptError::internal("missing entry bytecode"))?;
    let entry_map = LazyMap::from_json(nodes[0].source_map_json.as_deref());

    let mut staged_modules = Vec::with_capacity(nodes.len().saturating_sub(1));
    let mut stamped_inputs: Vec<(String, u64)> = Vec::with_capacity(nodes.len() + 2);
    let mut seen_input_paths: FxHashSet<String> = FxHashSet::default();
    for idx in 0..nodes.len() {
      if let (Some(p), Some(stamp)) = (&nodes[idx].cache_path, nodes[idx].cache_stamp) {
        let s = p.to_string_lossy().into_owned();
        if seen_input_paths.insert(s.clone()) {
          stamped_inputs.push((s, stamp));
        }
      }
      if idx == 0 {
        continue;
      }
      let bc = compiled_bytecodes[idx]
        .take()
        .ok_or_else(|| ScriptError::internal(format!("missing dependency bytecode for `{}`", nodes[idx].id)))?;
      staged_modules.push(StagedModule {
        id: nodes[idx].id.clone(),
        bytecode: bc,
        source_map: LazyMap::from_json(nodes[idx].source_map_json.as_deref()),
        cwd: Some(cwd.clone()),
      });
    }

    let tsconfig_stamped = tsconfig_path
      .as_ref()
      .and_then(|p| Some((p.clone(), crate::cache::source_stamp(p)?)));
    if let Some((p, stamp)) = &tsconfig_stamped {
      let s = p.to_string_lossy().into_owned();
      if seen_input_paths.insert(s.clone()) {
        stamped_inputs.push((s, *stamp));
      }
    }

    // Persist ONE single compact binary graph blob to disk using pre-computed
    // stamps (zero redundant `canonicalize()` or `stat()` syscalls!).
    if self.cache.is_enabled() {
      let blob = encode_graph_blob(
        tsconfig_stamped.as_ref(),
        &nodes[0],
        &entry_bc,
        &nodes[1..],
        &staged_modules,
        &edges,
      );
      self.cache.store_stamped(
        whole_graph_key,
        &blob,
        module_name,
        nodes[0].source_map_json.as_deref(),
        None,
        &stamped_inputs,
      );
    }

    let mut compiled = CompiledModule::single(module_name.to_string(), entry_bc, entry_map, Some(cwd));
    if !staged_modules.is_empty() || !edges.is_empty() {
      compiled = compiled.with_graph(Arc::new(ModuleGraph::new(staged_modules, edges)));
    }
    let inputs = stamped_inputs.into_iter();
    compiled.inputs = inputs.map(|(path, stamp)| (PathBuf::from(path), stamp)).collect();

    Ok((compiled, stats))
  }

  /// Walk and transpile `entry_paths` without compiling to `QuickJS` bytecode,
  /// returning a [`crate::BundledSource`] compatible with
  /// [`crate::Bundler::compile_source`].
  ///
  /// Single-module entries emit plain ESM JavaScript; multi-file graphs emit a
  /// portable source-graph envelope (`// ferrijs-oxc-graph-v1\n...`) that
  /// `compile_source` compiles in parallel into a staged [`ModuleGraph`].
  ///
  /// # Errors
  ///
  /// Returns [`ScriptError`] on missing entries, unresolved imports, or
  /// syntax/transform errors.
  pub fn bundle_source(&self, entry_paths: &[PathBuf], cwd: &Path) -> Result<crate::BundledSource, ScriptError> {
    if entry_paths.is_empty() {
      return Err(ScriptError::internal("no entry files".to_string()));
    }
    let cwd_simplified = dunce::simplified(cwd).to_path_buf();
    let cwd = dunce::canonicalize(&cwd_simplified).unwrap_or(cwd_simplified);
    let entry_paths: Vec<PathBuf> = entry_paths
      .iter()
      .map(|p| {
        let abs = if p.is_absolute() { p.clone() } else { cwd.join(p) };
        let simple = dunce::simplified(&abs).to_path_buf();
        dunce::canonicalize(&simple).unwrap_or(simple)
      })
      .collect();
    if let Some(ts) = &self.options.tsconfig
      && !ts.is_file()
    {
      return Err(ScriptError::internal(format!(
        "tsconfig points at {}, which is not a file",
        ts.display()
      )));
    }
    let tsconfig_path: Option<PathBuf> = self
      .options
      .tsconfig
      .clone()
      .or_else(|| {
        let candidate = cwd.join("tsconfig.json");
        candidate.is_file().then_some(candidate)
      })
      .map(|p| dunce::canonicalize(&p).unwrap_or(p));

    let empty_prev: FxHashMap<String, PrevCachedNode> = FxHashMap::default();
    let mut stats = GraphCompileStats::default();
    let resolver = Resolvers::new(&self.options, &cwd);
    let (nodes, edges) = std::thread::scope(|scope| {
      let walk = Walk {
        cwd: &cwd,
        entry_id: SERIALIZED_ENTRY_PLACEHOLDER,
        prev_modules: &empty_prev,
        resolver: &resolver,
        lists_modules: false,
      };
      self.walk_graph(&Crew::new(scope), &entry_paths, walk, &mut stats)
    })?;

    let modules: Vec<PathBuf> = nodes.iter().filter_map(|n| n.cache_path.clone()).collect();
    let config_inputs: Vec<PathBuf> = tsconfig_path.into_iter().collect();
    let entry_map = nodes[0].source_map_json.clone();
    let entry_js = nodes[0].js_code.clone().unwrap_or_default();

    if nodes.len() == 1 && edges.is_empty() {
      return Ok(crate::BundledSource {
        code: entry_js,
        source_map_json: entry_map,
        modules,
        config_inputs,
      });
    }

    let staged: Vec<SerializedStagedSource> = nodes[1..]
      .iter()
      .map(|n| SerializedStagedSource {
        id: n.id.clone(),
        js: n.js_code.clone().unwrap_or_default(),
        map: n.source_map_json.clone(),
      })
      .collect();
    let wire_edges: Vec<(String, String, String)> = edges.into_iter().map(|((b, r), t)| (b, r, t)).collect();
    let envelope = SerializedSourceGraph {
      cwd: Some(cwd.to_string_lossy().into_owned()),
      entry_js,
      entry_map: entry_map.clone(),
      staged,
      edges: wire_edges,
    };
    let json = serde_json::to_string(&envelope)
      .map_err(|e| ScriptError::internal(format!("serialize oxc source graph: {e}")))?;
    Ok(crate::BundledSource {
      code: format!("{SOURCE_GRAPH_HEADER}{json}"),
      source_map_json: entry_map,
      modules,
      config_inputs,
    })
  }

  /// Compile a serialized source graph emitted by [`Self::bundle_source`] into
  /// a [`CompiledModule`] with an attached [`ModuleGraph`].
  ///
  /// # Errors
  ///
  /// Returns [`ScriptError`] if the envelope is malformed or any module fails
  /// to declare in `QuickJS`.
  pub(crate) fn compile_serialized_graph(
    &self,
    json_payload: &str,
    module_name: &str,
    source_map_override: Option<&str>,
  ) -> Result<CompiledModule, ScriptError> {
    let envelope: SerializedSourceGraph =
      serde_json::from_str(json_payload).map_err(|e| ScriptError::internal(format!("decode oxc source graph: {e}")))?;
    let cwd = envelope.cwd.map(PathBuf::from);
    let mut to_compile: Vec<(String, String)> = Vec::with_capacity(1 + envelope.staged.len());
    to_compile.push((module_name.to_string(), envelope.entry_js));
    for m in &envelope.staged {
      to_compile.push((m.id.clone(), m.js.clone()));
    }
    let mut stub_specs = FxHashSet::default();
    stub_specs.insert(CJS_RUNTIME.to_string());
    for ext in &self.options.externals {
      stub_specs.insert(ext.clone());
    }
    stub_specs.insert(module_name.to_string());
    for m in &envelope.staged {
      stub_specs.insert(m.id.clone());
    }
    let mut edges: Vec<((String, String), String)> = Vec::with_capacity(envelope.edges.len());
    for (base, raw, target) in envelope.edges {
      let mapped_base = if base == SERIALIZED_ENTRY_PLACEHOLDER {
        module_name.to_string()
      } else {
        base
      };
      stub_specs.insert(raw.clone());
      stub_specs.insert(target.clone());
      edges.push(((mapped_base, raw), target));
    }
    let to_compile = Arc::new(to_compile);
    let written = std::thread::scope(|scope| {
      let all = (0..to_compile.len()).collect();
      compile_all(
        &Crew::new(scope),
        &self.registry,
        stub_specs,
        all,
        Arc::clone(&to_compile),
      )
    })
    .map_err(|(idx, error)| {
      let map = match idx.checked_sub(1) {
        Some(staged) => envelope.staged[staged].map.as_deref(),
        None => source_map_override.or(envelope.entry_map.as_deref()),
      };
      located(error, &to_compile[idx].0, map, cwd.as_deref().unwrap_or(Path::new("")))
    })?;

    let mut bytecodes: Vec<Option<Arc<[u8]>>> = vec![None; to_compile.len()];
    for (idx, bytes, _) in written {
      bytecodes[idx] = Some(Arc::from(bytes.into_boxed_slice()));
    }
    let entry_bc = bytecodes[0]
      .take()
      .ok_or_else(|| ScriptError::internal("missing entry bytecode"))?;
    let entry_map_str = source_map_override.or(envelope.entry_map.as_deref());
    let mut staged_modules = Vec::with_capacity(envelope.staged.len());
    for (i, m) in envelope.staged.into_iter().enumerate() {
      let bc = bytecodes[i + 1]
        .take()
        .ok_or_else(|| ScriptError::internal(format!("missing dependency bytecode for `{}`", m.id)))?;
      staged_modules.push(StagedModule {
        id: m.id,
        bytecode: bc,
        source_map: LazyMap::from_json(m.map.as_deref()),
        cwd: cwd.clone(),
      });
    }
    let mut compiled = CompiledModule::single(
      module_name.to_string(),
      entry_bc,
      LazyMap::from_json(entry_map_str),
      cwd,
    );
    if !staged_modules.is_empty() || !edges.is_empty() {
      compiled = compiled.with_graph(Arc::new(ModuleGraph::new(staged_modules, edges)));
    }
    Ok(compiled)
  }

  /// Core parallel wave-by-wave BFS graph walker shared by `compile_with_stats`
  /// and `bundle_source`.
  ///
  /// Handles:
  /// - Incremental bytecode + resolved-edge reuse via `prev_modules`
  /// - Pure barrel re-export pruning (with diamond-widening on demand)
  /// - Optional `shim_missing_exports`
  fn walk_graph<'scope, 'env: 'scope>(
    &'env self,
    crew: &Crew<'scope, 'env>,
    entry_paths: &[PathBuf],
    walk: Walk<'env>,
    stats: &mut GraphCompileStats,
  ) -> Result<(Vec<ParsedNode>, Vec<GraphEdge>), ScriptError> {
    let Walk {
      cwd,
      entry_id,
      prev_modules,
      resolver,
      lists_modules,
    } = walk;
    let mut modules: FxHashMap<String, ModuleCompile> = FxHashMap::default();
    let t_resolve_start = Instant::now();
    let mut transpile_secs = 0.0f64;

    let entry_kind = if entry_paths.len() == 1 {
      NodeKind::File(entry_paths[0].clone())
    } else {
      let mut src = String::new();
      for p in entry_paths {
        let _ = writeln!(
          src,
          "import {};",
          serde_json::to_string(&p.to_string_lossy()).unwrap_or_else(|_| String::from("\"\""))
        );
      }
      NodeKind::SyntheticMultiEntry(src)
    };

    let mut demand_by_id: FxHashMap<String, RequestedExports> = FxHashMap::default();
    demand_by_id.insert(entry_id.to_string(), RequestedExports::Whole);

    let mut frontier: Vec<(String, NodeKind)> = vec![(entry_id.to_string(), entry_kind)];
    let mut queued: FxHashSet<String> = FxHashSet::default();
    queued.insert(entry_id.to_string());

    let mut nodes: Vec<ParsedNode> = Vec::new();
    let mut id_to_idx: FxHashMap<String, usize> = FxHashMap::default();

    while !frontier.is_empty() {
      let prune = self.options.prune_unused_exports;
      let wave: Vec<(String, NodeKind, RequestedExports)> = std::mem::take(&mut frontier)
        .into_iter()
        .map(|(id, kind)| {
          let demand = if prune {
            demand_by_id.get(&id).cloned().unwrap_or(RequestedExports::Whole)
          } else {
            RequestedExports::Whole
          };
          (id, kind, demand)
        })
        .collect();
      // Only items processed under a partial (`Named`) demand can be pruned and later
      // widened by another importer in this same wave.
      let processed_named: Vec<(String, NodeKind, RequestedExports)> = if prune {
        wave
          .iter()
          .filter(|(_, _, demand)| matches!(demand, RequestedExports::Named(_)))
          .map(|(id, kind, demand)| (id.clone(), kind.clone(), demand.clone()))
          .collect()
      } else {
        Vec::new()
      };
      let wave_t0 = Instant::now();
      let size = if wave.len() > 4 {
        u64::MAX
      } else {
        wave.iter().map(|(_, kind, _)| kind.size()).sum()
      };
      let answers = crew.map(
        wave,
        size,
        || (),
        move |(), (id, kind, demand)| {
          let started = Instant::now();
          let done = self.process_wave_item(&id, kind, &demand, cwd, resolver, prev_modules);
          done.map(|done| (done, started.elapsed()))
        },
      );
      let mut wave_results: Vec<WaveItemResult> = Vec::with_capacity(answers.len());
      for answer in answers {
        let (item, took) = answer.ok_or_else(|| ScriptError::internal("the oxc transpiler panicked"))??;
        if lists_modules {
          let id = item.node.id.clone();
          let known = modules.entry(id.clone()).or_default();
          known.id = id;
          known.is_cached = item.cache_hit;
          if !item.cache_hit {
            known.transform += took;
          }
        }
        wave_results.push(item);
      }
      let wave_wall = wave_t0.elapsed().as_secs_f64();
      if wave_results.iter().any(|r| !r.cache_hit) {
        transpile_secs += wave_wall;
      }

      for item in wave_results {
        let id = item.node.id.clone();
        queued.remove(&id);
        let is_revisit = id_to_idx.contains_key(&id);
        if !is_revisit {
          if item.cache_hit {
            stats.cache_hits += 1;
          } else {
            stats.cache_misses += 1;
          }
        }

        for (raw_spec, target) in item.resolved_targets {
          let child_demand = item
            .node
            .spec_demand
            .get(&raw_spec)
            .cloned()
            .unwrap_or(RequestedExports::Whole);
          match target {
            ResolvedTarget::File(path) => {
              let target_id = path.to_string_lossy().into_owned();
              enqueue_if_needed(
                &target_id,
                NodeKind::File(path),
                &child_demand,
                &nodes,
                &id_to_idx,
                &mut demand_by_id,
                &mut queued,
                &mut frontier,
              );
            },
            ResolvedTarget::Virtual { specifier, source } => {
              let target_id = format!("{VIRTUAL_PREFIX}{specifier}");
              enqueue_if_needed(
                &target_id,
                NodeKind::Virtual { specifier, source },
                &child_demand,
                &nodes,
                &id_to_idx,
                &mut demand_by_id,
                &mut queued,
                &mut frontier,
              );
            },
            ResolvedTarget::External(_) | ResolvedTarget::CjsBuiltin(_) => {},
          }
        }

        if let Some(&existing_idx) = id_to_idx.get(&id) {
          nodes[existing_idx] = item.node;
        } else {
          let idx = nodes.len();
          id_to_idx.insert(id, idx);
          nodes.push(item.node);
        }
      }

      // An importer later in this wave can widen the demand on a module this same wave
      // already pruned; `enqueue_if_needed` cannot see it yet, since the module's result
      // had not been recorded when the importer's was.
      for (id, kind, mut processed) in processed_named {
        let (Some(current), Some(&idx)) = (demand_by_id.get(&id), id_to_idx.get(&id)) else {
          continue;
        };
        if nodes[idx].is_pruned_barrel && processed.widen(current) && queued.insert(id.clone()) {
          frontier.push((id, kind));
        }
      }
    }

    let (mut nodes, edges) = self.link_commonjs(nodes, entry_id);
    let id_to_idx: FxHashMap<String, usize> = nodes
      .iter()
      .enumerate()
      .map(|(idx, node)| (node.id.clone(), idx))
      .collect();

    let total_walk_secs = t_resolve_start.elapsed().as_secs_f64();
    stats.resolve_ms = (total_walk_secs - transpile_secs).max(0.0) * 1000.0;
    stats.transpile_ms = transpile_secs * 1000.0;
    stats.total_modules = nodes.len();
    stats.modules = modules.into_values().collect();
    stats.pruned_barrels = nodes.iter().filter(|n| n.is_pruned_barrel).count();

    // Optional `shim_missing_exports`: append synthetic `undefined` exports
    // for any named import referencing a binding absent from the target module
    // (such as TypeScript `export { SomeInterface } from './types'` re-exports).
    if self.options.shim_missing_exports {
      let mut needed_shims: FxHashMap<usize, Vec<String>> = FxHashMap::default();
      for node in &nodes {
        for (target_id, name) in &node.named_imports {
          if let Some(&target_idx) = id_to_idx.get(target_id) {
            let target = &nodes[target_idx];
            if !target.has_star_export && !target.exported_names.contains(name) && target.js_code.is_some() {
              let list = needed_shims.entry(target_idx).or_default();
              if !list.iter().any(|existing| existing == name) {
                list.push(name.clone());
              }
            }
          }
        }
      }
      for (target_idx, names) in needed_shims {
        let target = &mut nodes[target_idx];
        if let Some(code) = &mut target.js_code {
          append_undefined_exports(code, "__ferrijs_shim", &names);
          for name in names {
            target.exported_names.insert(name);
          }
        }
      }
    }

    Ok((nodes, edges))
  }

  /// Give each `CommonJS` file the id its script is staged under, and write a
  /// facade for each one an ES module imports, or that is the entry.
  ///
  /// This waits for the whole graph, because what a facade has to import
  /// first is every ES module and host module its file can come to require.
  fn link_commonjs(&self, mut nodes: Vec<ParsedNode>, entry_id: &str) -> (Vec<ParsedNode>, Vec<GraphEdge>) {
    let path_of = |node: &ParsedNode| match &node.cache_path {
      Some(path) if node.id == entry_id => path.to_string_lossy().into_owned(),
      _ => node.id.clone(),
    };
    // An entry that a file of its own graph requires is in there twice.
    if nodes.first().is_some_and(|entry| entry.cjs.is_some()) {
      let entry_path = path_of(&nodes[0]);
      let mut first = true;
      nodes.retain(|node| std::mem::take(&mut first) || node.id != entry_path);
    }
    let commonjs: FxHashMap<String, usize> = nodes
      .iter()
      .enumerate()
      .filter(|(_, node)| node.cjs.is_some())
      .map(|(idx, node)| (path_of(node), idx))
      .collect();

    let mut facades = Vec::new();
    if !commonjs.is_empty() {
      let mut wanted: Vec<&String> = nodes
        .iter()
        .flat_map(|node| &node.imports)
        .filter(|import| !import.is_cjs && !import.is_external && commonjs.contains_key(&import.target_id))
        .map(|import| &import.target_id)
        .collect();
      wanted.sort_unstable();
      wanted.dedup();
      if nodes[0].cjs.is_some() {
        facades.push(self.commonjs_facade(&nodes, &commonjs, &path_of(&nodes[0]), entry_id));
      }
      for path in wanted {
        facades.push(self.commonjs_facade(&nodes, &commonjs, path, path));
      }
      for idx in commonjs.values() {
        nodes[*idx].id = format!("{CJS_PREFIX}{}", path_of(&nodes[*idx]));
      }
      if facades.first().is_some_and(|facade| facade.id == entry_id) {
        nodes.insert(0, facades.remove(0));
      }
      nodes.append(&mut facades);
    }

    let mut edges: FxHashMap<(String, String), String> = FxHashMap::default();
    for node in &nodes {
      for import in &node.imports {
        // `import()` in a script is resolved from the name its frames carry.
        let base = match node.id.strip_prefix(CJS_PREFIX) {
          Some(path) if !import.is_cjs => path,
          _ => node.id.as_str(),
        };
        if !import.is_external || (import.is_cjs && is_node_addon_specifier(&import.target_id)) {
          edges.insert((base.to_owned(), import.raw_spec.clone()), import.target_id.clone());
        }
      }
    }
    (nodes, edges.into_iter().collect())
  }

  /// The ES module that stands for the `CommonJS` file at `path`.
  fn commonjs_facade(
    &self,
    nodes: &[ParsedNode],
    commonjs: &FxHashMap<String, usize>,
    path: &str,
    id: &str,
  ) -> ParsedNode {
    let quote = |text: &str| serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());

    let mut hoisted: Vec<ModuleImportEdge> = Vec::new();
    let mut seen: FxHashSet<&str> = FxHashSet::default();
    let mut reachable: Vec<&str> = vec![path];
    while let Some(file) = reachable.pop() {
      let Some(&idx) = commonjs.get(file) else { continue };
      for import in nodes[idx].imports.iter().filter(|import| import.is_cjs) {
        let target = import.target_id.as_str();
        if !seen.insert(target) {
          continue;
        }
        if commonjs.contains_key(target) {
          reachable.push(target);
        } else if !import.is_external || !(self.registry.serves(target) || is_node_addon_specifier(target)) {
          hoisted.push(ModuleImportEdge {
            raw_spec: target.to_owned(),
            target_id: target.to_owned(),
            is_external: import.is_external,
            is_cjs: false,
          });
        }
      }
    }
    hoisted.sort_unstable_by(|a, b| a.raw_spec.cmp(&b.raw_spec));

    // Every name the file exports, by itself or from another it hands on.
    let mut exported_names = FxHashSet::default();
    let mut visited: FxHashSet<&str> = FxHashSet::default();
    let mut sources: Vec<&str> = vec![path];
    while let Some(file) = sources.pop() {
      if !visited.insert(file) {
        continue;
      }
      let Some(node) = commonjs.get(file).map(|&idx| &nodes[idx]) else {
        continue;
      };
      let Some(exports) = &node.cjs else { continue };
      exported_names.extend(exports.names.iter().filter(|name| *name != "default").cloned());
      for from in &exports.from {
        sources.extend(
          node
            .imports
            .iter()
            .filter(|import| import.is_cjs && import.raw_spec == *from)
            .map(|import| import.target_id.as_str()),
        );
      }
    }

    let mut code = format!("import {{ load }} from {};\n", quote(CJS_RUNTIME));
    for (at, import) in hoisted.iter().enumerate() {
      let _ = writeln!(code, "import * as hoisted{at} from {};", quote(&import.raw_spec));
    }
    let _ = write!(
      code,
      "const exported = load({}, {{",
      quote(&format!("{CJS_PREFIX}{path}"))
    );
    for (at, import) in hoisted.iter().enumerate() {
      let _ = write!(code, " {}: hoisted{at},", quote(&import.raw_spec));
    }
    let _ = writeln!(code, " }}, {});", id != path);
    code.push_str("export { exported as default, exported as \"module.exports\" };\n");
    let mut names: Vec<&String> = exported_names.iter().collect();
    names.sort_unstable();
    for (at, name) in names.into_iter().enumerate() {
      let name = quote(name);
      let _ = writeln!(
        code,
        "const name{at} = exported?.[{name}];\nexport {{ name{at} as {name} }};"
      );
    }

    exported_names.insert("default".to_string());
    exported_names.insert("module.exports".to_string());
    ParsedNode {
      id: id.to_owned(),
      js_code: Some(code),
      cached_bytecode: None,
      source_map_json: None,
      imports: hoisted,
      spec_demand: FxHashMap::default(),
      exported_names,
      has_star_export: false,
      named_imports: Vec::new(),
      cache_path: None,
      cache_stamp: None,
      is_pruned_barrel: false,
      cjs: None,
    }
  }

  fn process_wave_item(
    &self,
    id: &str,
    kind: NodeKind,
    demand: &RequestedExports,
    cwd: &Path,
    resolver: &Resolvers,
    prev_modules: &FxHashMap<String, PrevCachedNode>,
  ) -> Result<WaveItemResult, ScriptError> {
    // Fast incremental cache hit: if this file's stamp matched AND all its
    // pre-resolved local edges still exist on disk (or are already in
    // `prev_modules`), skip file read, `oxc`, `oxc_resolver`, AND `QuickJS`!
    if let NodeKind::File(path) = &kind
      && let Some(prev) = prev_modules.get(id)
      && prev.path == *path
      && prev.imports.iter().all(|imp| {
        imp.is_external
          || (!imp.target_id.starts_with(VIRTUAL_PREFIX)
            && (prev_modules.contains_key(&imp.target_id) || Path::new(&imp.target_id).is_file()))
      })
    {
      let mut resolved_targets = Vec::with_capacity(prev.imports.len());
      for imp in &prev.imports {
        if !imp.is_external {
          resolved_targets.push((
            imp.raw_spec.clone(),
            ResolvedTarget::File(PathBuf::from(&imp.target_id)),
          ));
        }
      }
      let node = ParsedNode {
        id: id.to_string(),
        js_code: None,
        cached_bytecode: Some(Arc::clone(&prev.bytecode)),
        source_map_json: prev.source_map_json.clone(),
        imports: prev.imports.clone(),
        spec_demand: FxHashMap::default(),
        exported_names: FxHashSet::default(),
        has_star_export: true,
        named_imports: Vec::new(),
        cache_path: Some(prev.path.clone()),
        cache_stamp: Some(prev.stamp),
        is_pruned_barrel: false,
        cjs: prev.cjs.clone(),
      };
      return Ok(WaveItemResult {
        node,
        resolved_targets,
        cache_hit: true,
      });
    }

    let (importer_file, base_dir) = match &kind {
      NodeKind::File(p) => (Some(p.clone()), p.parent().unwrap_or(cwd).to_path_buf()),
      NodeKind::Virtual { .. } | NodeKind::SyntheticMultiEntry(_) => (None, cwd.to_path_buf()),
    };

    let mut pre_resolved_cjs: FxHashMap<String, ResolvedTarget> = FxHashMap::default();
    let demand = if self.options.prune_unused_exports {
      demand
    } else {
      &RequestedExports::Whole
    };
    let (mut node, cache_hit) = parse_and_transpile_node(
      id.to_string(),
      kind,
      demand,
      cwd,
      prev_modules,
      &self.external_exports,
      &mut |spec, wanted| {
        if is_node_addon_specifier(spec)
          && !is_script_named_as_addon(resolver, importer_file.as_deref(), &base_dir, spec, wanted.form())
        {
          let addon_path = if Path::new(spec).is_absolute() {
            spec.to_string()
          } else if spec.starts_with("./") || spec.starts_with("../") {
            let joined = base_dir.join(spec);
            if joined.is_file() {
              dunce::canonicalize(&joined)
                .unwrap_or(joined)
                .to_string_lossy()
                .into_owned()
            } else {
              joined.to_string_lossy().into_owned()
            }
          } else {
            let found = resolver.resolve(importer_file.as_deref(), &base_dir, spec, wanted.form());
            found.map_or_else(|_| spec.to_string(), |path| path.to_string_lossy().into_owned())
          };
          pre_resolved_cjs.insert(spec.to_string(), ResolvedTarget::External(addon_path));
          return Ok(CjsDepResolution::Bundled);
        }

        match self.resolve_specifier(resolver, importer_file.as_deref(), &base_dir, spec, id, wanted.form()) {
          // Not served here. Its `require` throws when it runs, which a file
          // that only sometimes needs it never does.
          Ok(ResolvedTarget::CjsBuiltin(_)) => Ok(CjsDepResolution::AtRuntime),
          Ok(target) => {
            // A specifier names one file for a module, and `require` came first.
            pre_resolved_cjs.entry(spec.to_string()).or_insert(target);
            Ok(CjsDepResolution::Bundled)
          },
          Err(_) if wanted.is_optional() => {
            // Optional `require(...)` inside a `try` block (such as napi-rs's
            // per-platform fallback packages): leave unresolved for runtime
            // `require()` to throw `MODULE_NOT_FOUND` inside the `try/catch`.
            Ok(CjsDepResolution::AtRuntime)
          },
          Err(err) => Err(err),
        }
      },
    )?;

    let mut resolved_imports = Vec::with_capacity(node.imports.len());
    let mut resolved_named = Vec::with_capacity(node.named_imports.len());
    let mut resolved_targets = Vec::with_capacity(node.imports.len());
    let mut spec_to_target: FxHashMap<String, (String, bool)> = FxHashMap::default();

    for imp in &node.imports {
      let raw_spec = &imp.raw_spec;
      if let Some((target, is_ext)) = spec_to_target.get(raw_spec) {
        resolved_imports.push(ModuleImportEdge {
          raw_spec: raw_spec.clone(),
          target_id: target.clone(),
          is_external: *is_ext,
          is_cjs: imp.is_cjs,
        });
        continue;
      }
      let form = if imp.is_cjs { Form::Require } else { Form::Import };
      let target = pre_resolved_cjs.remove(raw_spec).map_or_else(
        || self.resolve_specifier(resolver, importer_file.as_deref(), &base_dir, raw_spec, id, form),
        Ok,
      )?;
      match &target {
        ResolvedTarget::External(ext_spec) | ResolvedTarget::CjsBuiltin(ext_spec) => {
          spec_to_target.insert(raw_spec.clone(), (ext_spec.clone(), true));
          resolved_imports.push(ModuleImportEdge {
            raw_spec: raw_spec.clone(),
            target_id: ext_spec.clone(),
            is_external: true,
            is_cjs: imp.is_cjs,
          });
        },
        ResolvedTarget::File(path) => {
          let target_id = path.to_string_lossy().into_owned();
          spec_to_target.insert(raw_spec.clone(), (target_id.clone(), false));
          resolved_imports.push(ModuleImportEdge {
            raw_spec: raw_spec.clone(),
            target_id,
            is_external: false,
            is_cjs: imp.is_cjs,
          });
          resolved_targets.push((raw_spec.clone(), target));
        },
        ResolvedTarget::Virtual { specifier, .. } => {
          let target_id = format!("{VIRTUAL_PREFIX}{specifier}");
          spec_to_target.insert(raw_spec.clone(), (target_id.clone(), false));
          resolved_imports.push(ModuleImportEdge {
            raw_spec: raw_spec.clone(),
            target_id,
            is_external: false,
            is_cjs: imp.is_cjs,
          });
          resolved_targets.push((raw_spec.clone(), target));
        },
      }
    }

    for (raw_spec, imported_name) in &node.named_imports {
      if let Some((target_id, false)) = spec_to_target.get(raw_spec) {
        resolved_named.push((target_id.clone(), imported_name.clone()));
      }
    }

    node.imports = resolved_imports;
    node.named_imports = resolved_named;

    Ok(WaveItemResult {
      node,
      resolved_targets,
      cache_hit,
    })
  }

  fn resolve_specifier(
    &self,
    resolver: &Resolvers,
    importer_file: Option<&Path>,
    base_dir: &Path,
    specifier: &str,
    importer_id: &str,
    form: Form,
  ) -> Result<ResolvedTarget, ScriptError> {
    if self.registry.serves(specifier) || self.options.externals.iter().any(|e| e == specifier) {
      return Ok(ResolvedTarget::External(specifier.to_string()));
    }
    if let Some((_, source)) = self.options.virtual_modules.iter().find(|(s, _)| s == specifier) {
      return Ok(ResolvedTarget::Virtual {
        specifier: specifier.to_string(),
        source: source.clone(),
      });
    }
    if let Some((_, target)) = self.options.alias.iter().find(|(s, _)| s == specifier) {
      let simple = dunce::simplified(target).to_path_buf();
      let canonical = dunce::canonicalize(&simple).unwrap_or(simple);
      return Ok(ResolvedTarget::File(canonical));
    }
    // Native addon `.node` files stay external for runtime `require()` / dlopen.
    if is_node_addon_specifier(specifier)
      && !is_script_named_as_addon(resolver, importer_file, base_dir, specifier, form)
    {
      return Ok(ResolvedTarget::External(specifier.to_string()));
    }
    match resolver.resolve(importer_file, base_dir, specifier, form) {
      Ok(path) => {
        if path
          .extension()
          .and_then(|e| e.to_str())
          .is_some_and(|e| e.eq_ignore_ascii_case("node"))
        {
          return Ok(ResolvedTarget::External(path.to_string_lossy().into_owned()));
        }
        Ok(ResolvedTarget::File(path))
      },
      Err(err) => {
        if specifier.starts_with("node:") {
          return Ok(ResolvedTarget::CjsBuiltin(specifier.to_string()));
        }
        Err(ScriptError::internal(format!(
          "oxc resolve `{specifier}` from `{importer_id}`: {err}"
        )))
      },
    }
  }
}

#[allow(clippy::too_many_arguments)] // Internal BFS helper avoiding a throwaway context struct.
fn enqueue_if_needed(
  target_id: &str,
  kind: NodeKind,
  child_demand: &RequestedExports,
  nodes: &[ParsedNode],
  id_to_idx: &FxHashMap<String, usize>,
  demand_by_id: &mut FxHashMap<String, RequestedExports>,
  queued: &mut FxHashSet<String>,
  frontier: &mut Vec<(String, NodeKind)>,
) {
  if let Some(existing_demand) = demand_by_id.get_mut(target_id) {
    let grew = existing_demand.widen(child_demand);
    // Only re-enqueue an already-visited node if it was a pruned barrel whose
    // export demand widened (e.g., cross-wave diamond import requesting another
    // export). Same-wave widenings are picked up automatically when the next
    // wave reads `demand_by_id`.
    if grew
      && let Some(&idx) = id_to_idx.get(target_id)
      && nodes[idx].is_pruned_barrel
      && queued.insert(target_id.to_string())
    {
      frontier.push((target_id.to_string(), kind));
    }
  } else {
    demand_by_id.insert(target_id.to_string(), child_demand.clone());
    queued.insert(target_id.to_string());
    frontier.push((target_id.to_string(), kind));
  }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SerializedStagedSource {
  id: String,
  js: String,
  map: Option<String>,
}

/// What a literal `require("...")` in a `CommonJS` file comes to.
enum CjsDepResolution {
  /// Something the graph, the realm or a native addon answers.
  Bundled,
  /// Nothing the bundler found: the realm's own `require` has the last word,
  /// inside the `try` or the function the call is in.
  AtRuntime,
}

#[allow(clippy::too_many_arguments)] // Internal BFS helper avoiding a throwaway context struct.
fn parse_and_transpile_node(
  id: String,
  kind: NodeKind,
  demand: &RequestedExports,
  cwd: &Path,
  prev_modules: &FxHashMap<String, PrevCachedNode>,
  external_exports: &ExternalExports,
  resolve_cjs: &mut impl FnMut(&str, CjsLookup) -> Result<CjsDepResolution, ScriptError>,
) -> Result<(ParsedNode, bool), ScriptError> {
  match kind {
    NodeKind::File(path) => {
      if let Some(prev) = prev_modules.get(&id)
        && prev.path == path
      {
        return Ok((
          ParsedNode {
            id,
            js_code: None,
            cached_bytecode: Some(Arc::clone(&prev.bytecode)),
            source_map_json: prev.source_map_json.clone(),
            imports: prev.imports.clone(),
            spec_demand: FxHashMap::default(),
            exported_names: FxHashSet::default(),
            has_star_export: true,
            named_imports: Vec::new(),
            cache_path: Some(path),
            cache_stamp: Some(prev.stamp),
            is_pruned_barrel: false,
            cjs: prev.cjs.clone(),
          },
          true,
        ));
      }
      let cache_stamp = crate::cache::source_stamp(&path);
      let raw_source = std::fs::read_to_string(&path)
        .map_err(|e| ScriptError::internal(format!("failed to read `{}`: {e}", path.display())))?;
      let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
      if ext.eq_ignore_ascii_case("json") {
        return Ok((
          ParsedNode {
            id,
            js_code: Some(format!("export default {raw_source};\n")),
            cached_bytecode: None,
            source_map_json: None,
            imports: Vec::new(),
            spec_demand: FxHashMap::default(),
            exported_names: FxHashSet::from_iter([String::from("default")]),
            has_star_export: false,
            named_imports: Vec::new(),
            cache_path: Some(path),
            cache_stamp,
            is_pruned_barrel: false,
            cjs: None,
          },
          false,
        ));
      }
      if is_empty_asset_ext(ext) {
        return Ok((
          ParsedNode {
            id,
            js_code: Some("export {};\n".to_string()),
            cached_bytecode: None,
            source_map_json: None,
            imports: Vec::new(),
            spec_demand: FxHashMap::default(),
            exported_names: FxHashSet::default(),
            has_star_export: false,
            named_imports: Vec::new(),
            cache_path: Some(path),
            cache_stamp,
            is_pruned_barrel: false,
            cjs: None,
          },
          false,
        ));
      }
      if is_text_asset_ext(ext) {
        let escaped = serde_json::to_string(&raw_source).unwrap_or_else(|_| "\"\"".to_string());
        return Ok((
          ParsedNode {
            id,
            js_code: Some(format!("export default {escaped};\n")),
            cached_bytecode: None,
            source_map_json: None,
            imports: Vec::new(),
            spec_demand: FxHashMap::default(),
            exported_names: FxHashSet::from_iter([String::from("default")]),
            has_star_export: false,
            named_imports: Vec::new(),
            cache_path: Some(path),
            cache_stamp,
            is_pruned_barrel: false,
            cjs: None,
          },
          false,
        ));
      }

      let map_path = path.strip_prefix(cwd).unwrap_or(&path).to_path_buf();
      let node = transpile_module_source(
        id,
        true,
        &raw_source,
        &path,
        Some(map_path),
        Some(path.clone()),
        cache_stamp,
        demand,
        external_exports,
        resolve_cjs,
      )?;
      Ok((node, false))
    },
    NodeKind::Virtual { specifier, source } => {
      let fake_path = PathBuf::from(format!("{specifier}.ts"));
      let node = transpile_module_source(
        id,
        false,
        &source,
        &fake_path,
        None,
        None,
        None,
        demand,
        external_exports,
        resolve_cjs,
      )?;
      Ok((node, false))
    },
    NodeKind::SyntheticMultiEntry(source) => {
      let fake_path = PathBuf::from(GRAPH_MULTI_ENTRY_ID);
      let node = transpile_module_source(
        id,
        false,
        &source,
        &fake_path,
        None,
        None,
        None,
        demand,
        external_exports,
        resolve_cjs,
      )?;
      Ok((node, false))
    },
  }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SerializedSourceGraph {
  cwd: Option<String>,
  entry_js: String,
  entry_map: Option<String>,
  staged: Vec<SerializedStagedSource>,
  edges: Vec<(String, String, String)>,
}

/// The file that a module was made of, whichever way it is run.
fn module_file(id: &str) -> &str {
  id.strip_prefix(CJS_PREFIX).unwrap_or(id)
}

fn cached_module(id: &str) -> ModuleCompile {
  ModuleCompile {
    id: module_file(id).to_owned(),
    is_cached: true,
    ..ModuleCompile::default()
  }
}

struct WaveItemResult {
  node: ParsedNode,
  resolved_targets: Vec<(String, ResolvedTarget)>,
  cache_hit: bool,
}

struct PrevCachedNode {
  cjs: Option<CjsExports>,
  path: PathBuf,
  stamp: u64,
  bytecode: Arc<[u8]>,
  source_map_json: Option<String>,
  imports: Vec<ModuleImportEdge>,
}

struct DecodedModuleRecord {
  id: String,
  path: Option<PathBuf>,
  stamp: Option<u64>,
  is_pruned_barrel: bool,
  cjs: Option<CjsExports>,
  bytecode: Vec<u8>,
  source_map_json: Option<String>,
  imports: Vec<ModuleImportEdge>,
}

struct DecodedGraphBlob {
  tsconfig: Option<(PathBuf, u64)>,
  entry: DecodedModuleRecord,
  staged: Vec<DecodedModuleRecord>,
  edges: Vec<(String, String, String)>,
}

fn put_u32(buf: &mut Vec<u8>, v: usize) {
  buf.extend_from_slice(&u32::try_from(v).unwrap_or(u32::MAX).to_le_bytes());
}

fn put_bytes(buf: &mut Vec<u8>, data: &[u8]) {
  put_u32(buf, data.len());
  buf.extend_from_slice(data);
}

fn put_str(buf: &mut Vec<u8>, s: &str) {
  put_bytes(buf, s.as_bytes());
}

fn put_opt_str(buf: &mut Vec<u8>, s: Option<&str>) {
  match s {
    Some(v) => {
      buf.push(1);
      put_str(buf, v);
    },
    None => buf.push(0),
  }
}

fn encode_module_record(buf: &mut Vec<u8>, node: &ParsedNode, bytecode: &[u8]) {
  put_str(buf, &node.id);
  match (&node.cache_path, node.cache_stamp) {
    (Some(p), Some(stamp)) => {
      buf.push(1);
      put_str(buf, &p.to_string_lossy());
      buf.extend_from_slice(&stamp.to_le_bytes());
    },
    _ => buf.push(0),
  }
  buf.push(u8::from(node.is_pruned_barrel));
  match &node.cjs {
    Some(exports) => {
      buf.push(1);
      for list in [&exports.names, &exports.from] {
        put_u32(buf, list.len());
        for item in list {
          put_str(buf, item);
        }
      }
    },
    None => buf.push(0),
  }
  put_bytes(buf, bytecode);
  put_opt_str(buf, node.source_map_json.as_deref());
  put_u32(buf, node.imports.len());
  for imp in &node.imports {
    put_str(buf, &imp.raw_spec);
    put_str(buf, &imp.target_id);
    let flags = u8::from(imp.is_external) | (u8::from(imp.is_cjs) << 1);
    buf.push(flags);
  }
}

fn encode_graph_blob(
  tsconfig: Option<&(PathBuf, u64)>,
  entry_node: &ParsedNode,
  entry_bc: &[u8],
  staged_nodes: &[ParsedNode],
  staged_modules: &[StagedModule],
  edges: &[((String, String), String)],
) -> Vec<u8> {
  let est =
    entry_bc.len() + staged_modules.iter().map(|m| m.bytecode.len() + 160).sum::<usize>() + edges.len() * 64 + 256;
  let mut buf = Vec::with_capacity(est);
  buf.extend_from_slice(GRAPH_BLOB_MAGIC);
  match tsconfig {
    Some((path, stamp)) => {
      buf.push(1);
      put_str(&mut buf, &path.to_string_lossy());
      buf.extend_from_slice(&stamp.to_le_bytes());
    },
    None => buf.push(0),
  }
  encode_module_record(&mut buf, entry_node, entry_bc);
  put_u32(&mut buf, staged_modules.len());
  for (node, staged) in staged_nodes.iter().zip(staged_modules.iter()) {
    encode_module_record(&mut buf, node, &staged.bytecode);
  }
  put_u32(&mut buf, edges.len());
  for ((base, raw), target) in edges {
    put_str(&mut buf, base);
    put_str(&mut buf, raw);
    put_str(&mut buf, target);
  }
  buf
}

struct BlobReader<'a> {
  raw: &'a [u8],
  at: usize,
}

impl<'a> BlobReader<'a> {
  fn take(&mut self, n: usize) -> Option<&'a [u8]> {
    let end = self.at.checked_add(n)?;
    let out = self.raw.get(self.at..end)?;
    self.at = end;
    Some(out)
  }

  fn u8(&mut self) -> Option<u8> {
    Some(self.take(1)?[0])
  }

  fn u32(&mut self) -> Option<usize> {
    let bytes: [u8; 4] = self.take(4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes) as usize)
  }

  fn u64(&mut self) -> Option<u64> {
    let bytes: [u8; 8] = self.take(8)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
  }

  fn bytes(&mut self) -> Option<&'a [u8]> {
    let len = self.u32()?;
    self.take(len)
  }

  fn string(&mut self) -> Option<String> {
    Some(std::str::from_utf8(self.bytes()?).ok()?.to_string())
  }

  fn strings(&mut self) -> Option<Vec<String>> {
    (0..self.u32()?).map(|_| self.string()).collect()
  }

  fn opt_string(&mut self) -> Result<Option<String>, ()> {
    match self.u8().ok_or(())? {
      0 => Ok(None),
      _ => Ok(Some(self.string().ok_or(())?)),
    }
  }

  fn module_record(&mut self) -> Option<DecodedModuleRecord> {
    let id = self.string()?;
    let (path, stamp) = if self.u8()? == 0 {
      (None, None)
    } else {
      let p = PathBuf::from(self.string()?);
      let s = self.u64()?;
      (Some(p), Some(s))
    };
    let is_pruned_barrel = self.u8()? != 0;
    let cjs = if self.u8()? == 0 {
      None
    } else {
      Some(CjsExports {
        names: self.strings()?,
        from: self.strings()?,
      })
    };
    let bytecode = self.bytes()?.to_vec();
    let source_map_json = self.opt_string().ok()?;
    let n_imports = self.u32()?;
    let mut imports = Vec::with_capacity(n_imports);
    for _ in 0..n_imports {
      let raw_spec = self.string()?;
      let target_id = self.string()?;
      let flags = self.u8()?;
      imports.push(ModuleImportEdge {
        raw_spec,
        target_id,
        is_external: (flags & 1) != 0,
        is_cjs: (flags & 2) != 0,
      });
    }
    Some(DecodedModuleRecord {
      id,
      path,
      stamp,
      is_pruned_barrel,
      cjs,
      bytecode,
      source_map_json,
      imports,
    })
  }
}

fn decode_graph_blob(raw: &[u8]) -> Option<DecodedGraphBlob> {
  let mut r = BlobReader { raw, at: 0 };
  if r.take(GRAPH_BLOB_MAGIC.len())? != GRAPH_BLOB_MAGIC {
    return None;
  }
  let tsconfig = if r.u8()? == 0 {
    None
  } else {
    Some((PathBuf::from(r.string()?), r.u64()?))
  };
  let entry = r.module_record()?;
  let n_staged = r.u32()?;
  let mut staged = Vec::with_capacity(n_staged);
  for _ in 0..n_staged {
    staged.push(r.module_record()?);
  }
  let n_edges = r.u32()?;
  let mut edges = Vec::with_capacity(n_edges);
  for _ in 0..n_edges {
    edges.push((r.string()?, r.string()?, r.string()?));
  }
  Some(DecodedGraphBlob {
    tsconfig,
    entry,
    staged,
    edges,
  })
}

/// `code` compiled as a script named `path`, in the mode it asks for itself.
#[allow(unsafe_code)]
fn compile_script(ctx: &Ctx<'_>, path: &str, code: &str) -> Result<Vec<u8>, ScriptError> {
  let raw = ctx.as_raw().as_ptr();
  let failed = |ctx: &Ctx<'_>| {
    let caught = rquickjs::CaughtError::from_error(ctx, rquickjs::Error::Exception);
    ScriptError::from_caught_unmapped(caught, code, 0)
  };
  let name = std::ffi::CString::new(path).map_err(|e| ScriptError::internal(format!("`{path}`: {e}")))?;
  let source =
    std::ffi::CString::new(code).map_err(|_| ScriptError::internal(format!("`{path}` holds a NUL character")))?;
  // SAFETY: `source` is NUL-terminated past its length, as `JS_Eval` asks,
  // and what the engine allocates is freed here on every path.
  unsafe {
    let script = rquickjs::qjs::JS_Eval(
      raw,
      source.as_ptr(),
      code.len() as _,
      name.as_ptr(),
      (rquickjs::qjs::JS_EVAL_TYPE_GLOBAL | rquickjs::qjs::JS_EVAL_FLAG_COMPILE_ONLY).cast_signed(),
    );
    if rquickjs::qjs::JS_VALUE_GET_NORM_TAG(script) == rquickjs::qjs::JS_TAG_EXCEPTION {
      return Err(failed(ctx));
    }
    let mut length: rquickjs::qjs::size_t = 0;
    let bytes = rquickjs::qjs::JS_WriteObject(
      raw,
      &raw mut length,
      script,
      rquickjs::qjs::JS_WRITE_OBJ_BYTECODE.cast_signed(),
    );
    rquickjs::qjs::JS_FreeValue(raw, script);
    if bytes.is_null() {
      return Err(failed(ctx));
    }
    let bytecode = std::slice::from_raw_parts(bytes, usize::try_from(length).unwrap_or(0)).to_vec();
    rquickjs::qjs::js_free(raw, bytes.cast());
    Ok(bytecode)
  }
}

/// `error`, met while compiling the module `id`, at its place in the file that was written.
fn located(mut error: ScriptError, id: &str, map: Option<&str>, cwd: &Path) -> ScriptError {
  let id = id.strip_prefix(CJS_PREFIX).unwrap_or(id);
  let mapped = error.line.and_then(|line| {
    SourceMapper::new(id, LazyMap::from_json(map))
      .with_cwd(cwd)
      .remap(line, error.column.unwrap_or(1))
  });
  if let Some((_, line, column)) = mapped {
    error.line = Some(line);
    error.column = Some(column);
  }
  error.message = format!("`{}`: {}", id.strip_prefix(VIRTUAL_PREFIX).unwrap_or(id), error.message);
  error
}

/// Modules to compile, by their index.
trait Texts: Send + Sync {
  /// Its name and its text.
  fn text(&self, index: usize) -> (&str, &str);
}

impl Texts for Vec<ParsedNode> {
  fn text(&self, index: usize) -> (&str, &str) {
    (&self[index].id, self[index].js_code.as_deref().unwrap_or_default())
  }
}

impl Texts for Vec<(String, String)> {
  fn text(&self, index: usize) -> (&str, &str) {
    (&self[index].0, &self[index].1)
  }
}

/// A module's index, what it was compiled to, and how long that took.
type Bytecode = (usize, Vec<u8>, Duration);

/// The bytecode of each of `modules` of `source`, or the first that failed.
fn compile_all<'scope>(
  crew: &Crew<'scope, '_>,
  registry: &Arc<ModuleRegistry>,
  stub_specs: FxHashSet<String>,
  mut modules: Vec<usize>,
  source: Arc<impl Texts + 'scope>,
) -> Result<Vec<Bytecode>, (usize, ScriptError)> {
  // The longest first, for none to be left to one thread at the end.
  modules.sort_by_key(|index| std::cmp::Reverse(source.text(*index).1.len()));
  let registry = Arc::clone(registry);
  let stub_specs = Arc::new(stub_specs);
  let order = modules.clone();
  let size = modules.iter().map(|index| source.text(*index).1.len() as u64).sum();
  let answers = crew.map(
    modules,
    size,
    move || Compiler::new(&registry, &stub_specs),
    move |compiler, index| {
      let (name, code) = source.text(index);
      let started = Instant::now();
      let bytecode = compiler.as_ref().map_err(Clone::clone)?.compile(name, code)?;
      Ok((bytecode, started.elapsed()))
    },
  );
  let mut compiled = Vec::with_capacity(order.len());
  let mut failed: Option<(usize, ScriptError)> = None;
  for (index, answer) in order.into_iter().zip(answers) {
    match answer.unwrap_or_else(|| Err(ScriptError::internal("the bytecode compiler panicked"))) {
      Ok((bytecode, took)) => compiled.push((index, bytecode, took)),
      Err(error) if failed.as_ref().is_none_or(|(first, _)| index < *first) => failed = Some((index, error)),
      Err(_) => {},
    }
  }
  failed.map_or(Ok(compiled), Err)
}

/// An engine that compiles modules, and runs none.
struct Compiler {
  context: Context,
}

impl Compiler {
  fn new(registry: &Arc<ModuleRegistry>, stub_specs: &Arc<FxHashSet<String>>) -> Result<Self, ScriptError> {
    let failed = |what: &str, error: rquickjs::Error| ScriptError::internal(format!("bytecode {what}: {error}"));
    let runtime = SyncRuntime::new_with_alloc(ferrijs::alloc::MiAllocator).map_err(|error| failed("runtime", error))?;
    // Nothing is run, so there is next to no garbage, and looking for it takes longer the
    // more is compiled.
    runtime.set_gc_threshold(usize::MAX);
    let (native_resolver, native_loader) = registry.loader();
    let stubs = CompileTimeStubs {
      allowed: Arc::clone(stub_specs),
    };
    runtime.set_loader((native_resolver, stubs.clone()), (native_loader, stubs));
    let context = Context::custom::<(
      rquickjs::context::intrinsic::Eval,
      rquickjs::context::intrinsic::RegExpCompiler,
    )>(&runtime)
    .map_err(|error| failed("context", error))?;
    Ok(Self { context })
  }

  fn compile(&self, name: &str, code: &str) -> Result<Vec<u8>, ScriptError> {
    self.context.with(|ctx| {
      if let Some(path) = name.strip_prefix(CJS_PREFIX) {
        return compile_script(&ctx, path, code);
      }
      Module::declare(ctx.clone(), name.as_bytes(), code.as_bytes())
        .catch(&ctx)
        .map_err(|error| ScriptError::from_caught_unmapped(error, code, 0))?
        .write(WriteOptions {
          endianness: WriteOptionsEndianness::Native,
          ..Default::default()
        })
        .map_err(|error| ScriptError::internal(format!("module write: {error}")))
    })
  }
}

/// What stays the same for a whole walk of a graph.
#[derive(Clone, Copy)]
struct Walk<'a> {
  cwd: &'a Path,
  entry_id: &'a str,
  prev_modules: &'a FxHashMap<String, PrevCachedNode>,
  resolver: &'a Resolvers,
  /// Whether [`GraphCompileStats::modules`] is wanted.
  lists_modules: bool,
}

enum ResolvedTarget {
  External(String),
  File(PathBuf),
  Virtual { specifier: String, source: String },
  CjsBuiltin(String),
}

/// How a module names another, which a package may answer with a file of its own for each.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
  Import,
  Require,
}

/// What a `CommonJS` file asks for.
#[derive(Clone, Copy)]
enum CjsLookup {
  Require {
    is_optional: bool,
  },
  /// `import()`, which fails when it runs and not before.
  Import,
}

impl CjsLookup {
  fn form(self) -> Form {
    match self {
      Self::Require { .. } => Form::Require,
      Self::Import => Form::Import,
    }
  }

  fn is_optional(self) -> bool {
    matches!(self, Self::Import | Self::Require { is_optional: true })
  }
}

/// One resolver for each [`Form`], over one cache. A package lists the conditions of its
/// `exports` in an order of its own and the first that is presented counts, so a resolver
/// that presented both would give an `import` the `CommonJS` build of some packages.
struct Resolvers {
  import: OxcResolver,
  require: OxcResolver,
}

impl Resolvers {
  fn new(options: &BundlerOptions, cwd: &Path) -> Self {
    let options_for = |form| {
      let own: &[&str] = match form {
        Form::Import => &["import", "module", "default"],
        Form::Require => &["require", "default"],
      };
      let mut resolve = resolve_options(options, cwd);
      let missing = own
        .iter()
        .filter(|name| !options.conditions.iter().any(|known| known == *name));
      resolve.condition_names.extend(missing.map(|name| (*name).to_owned()));
      resolve
    };
    let import = OxcResolver::new(options_for(Form::Import));
    let require = import.clone_with_options(options_for(Form::Require));
    Self { import, require }
  }

  /// A package that is only there for the other form is taken in that, since either kind of
  /// module can be used from the other here.
  fn resolve(
    &self,
    importer: Option<&Path>,
    base: &Path,
    specifier: &str,
    form: Form,
  ) -> Result<PathBuf, ResolveError> {
    let with = |resolver: &OxcResolver| match importer {
      Some(file) => resolver.resolve_file(file, specifier),
      None => resolver.resolve(base, specifier),
    };
    let (own, other) = match form {
      Form::Import => (&self.import, &self.require),
      Form::Require => (&self.require, &self.import),
    };
    let found = with(own).or_else(|error| match error {
      ResolveError::PackagePathNotExported { .. } | ResolveError::PackageImportNotDefined(..) => {
        with(other).map_err(|_| error)
      },
      _ => Err(error),
    })?;
    Ok(dunce::simplified(found.path()).to_path_buf())
  }
}

fn resolve_options(options: &BundlerOptions, cwd: &Path) -> ResolveOptions {
  let tsconfig = Some(match &options.tsconfig {
    Some(path) => TsconfigDiscovery::Manual(TsconfigOptions {
      config_file: path.clone(),
      references: TsconfigReferences::Auto,
    }),
    None => TsconfigDiscovery::Auto,
  });
  ResolveOptions {
    cwd: Some(cwd.to_path_buf()),
    tsconfig,
    condition_names: options.conditions.clone(),
    main_fields: options.main_fields.clone(),
    alias_fields: options.alias_fields.clone(),
    enforce_extension: EnforceExtension::Auto,
    extensions: vec![
      ".ts".into(),
      ".tsx".into(),
      ".mts".into(),
      ".cts".into(),
      ".js".into(),
      ".jsx".into(),
      ".mjs".into(),
      ".cjs".into(),
      ".json".into(),
      ".node".into(),
    ],
    extension_alias: vec![
      (".js".into(), vec![".ts".into(), ".tsx".into(), ".js".into()]),
      (".mjs".into(), vec![".mts".into(), ".mjs".into()]),
      (".cjs".into(), vec![".cts".into(), ".cjs".into()]),
      (".jsx".into(), vec![".tsx".into(), ".jsx".into()]),
    ],
    ..ResolveOptions::default()
  }
}

#[allow(clippy::too_many_arguments)] // Internal transpile helper keeping parameters explicit without a one-off struct.
fn transpile_module_source(
  id: String,
  is_file: bool,
  source: &str,
  path: &Path,
  source_map_path: Option<PathBuf>,
  cache_path: Option<PathBuf>,
  cache_stamp: Option<u64>,
  demand: &RequestedExports,
  external_exports: &ExternalExports,
  resolve_cjs: &mut impl FnMut(&str, CjsLookup) -> Result<CjsDepResolution, ScriptError>,
) -> Result<ParsedNode, ScriptError> {
  let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("ts");
  let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());

  let allocator = Allocator::default();
  let parsed = Parser::new(&allocator, source, source_type)
    .with_options(module_record_options())
    .parse();
  if !parsed.diagnostics.is_empty() {
    let msgs: Vec<String> = parsed.diagnostics.iter().map(ToString::to_string).collect();
    return Err(ScriptError::internal(format!(
      "oxc parse `{}`: {}",
      path.display(),
      msgs.join("; ")
    )));
  }

  let has_esm = parsed
    .module_record
    .as_ref()
    .is_some_and(|record| record.has_module_syntax);
  // `import('x')` of what the bundler can find is an edge like any other. The
  // rest is left for the realm to refuse when it runs.
  let mut dynamic_imports = Vec::new();
  if has_esm {
    for found in parsed.module_record.iter().flat_map(|record| &record.dynamic_imports) {
      let argument = found.module_request.source_text(source).trim();
      let Some(specifier) = argument
        .strip_prefix(['"', '\'', '`'])
        .and_then(|rest| rest.strip_suffix(['"', '\'', '`']))
        .filter(|specifier| !specifier.contains(['\\', '$', '"', '\'', '`']))
      else {
        continue;
      };
      if matches!(resolve_cjs(specifier, CjsLookup::Import)?, CjsDepResolution::Bundled) {
        dynamic_imports.push(specifier.to_owned());
      }
    }
  }
  let with_dynamic = |mut node: ParsedNode| {
    for specifier in dynamic_imports {
      node.spec_demand.insert(specifier.clone(), RequestedExports::Whole);
      if !node.imports.iter().any(|import| import.raw_spec == specifier) {
        node.imports.push(ModuleImportEdge {
          raw_spec: specifier,
          target_id: String::new(),
          is_external: false,
          is_cjs: false,
        });
      }
    }
    node
  };
  let mut program = parsed.program;

  // Optimization #3: Pure barrel pruning. If this module consists solely of
  // `export { ... } from '...'` statements (no local code, no `export *`) and
  // importers only requested a subset of names, emit ONLY the requested
  // re-exports so unused sub-modules are never read, transpiled, or compiled!
  if let RequestedExports::Named(needed) = demand
    && let Some(pruned) = try_prune_pure_barrel(&program, &id, needed, cache_path.as_ref(), cache_stamp)
  {
    return Ok(pruned);
  }

  let needs_ts_or_jsx = matches!(ext, "ts" | "tsx" | "mts" | "cts" | "jsx");
  let is_cjs_ext = matches!(ext, "cjs" | "cts");
  let has_import_meta = is_file && mentions(&program, source, "import.meta");
  let may_need_meta_rewrite =
    is_file && (has_import_meta || mentions(&program, source, "__dirname") || mentions(&program, source, "__filename"));

  // Optimization #1: Plain JS zero-transform fast path!
  // - Plain ESM `.js`/`.mjs` with no TS/JSX and no `import.meta`/`__dirname`/`__filename`
  //   keeps its source verbatim (1:1 line coordinates).
  // - Plain CJS `.js`/`.cjs` with no TS/JSX and no `import.meta` skips `Codegen`
  //   and `import_meta::rewrite` because the CJS IIFE binds `__filename`/`__dirname`.
  let must_transform = needs_ts_or_jsx || crate::transform::needs_lowering(&program, source);
  if !must_transform && !has_import_meta {
    let mut cjs_scan = CjsScanner::default();
    if is_cjs_ext || !has_esm {
      cjs_scan.visit_program(&program);
    }
    let is_cjs = is_cjs_ext || (!has_esm && (cjs_scan.uses_module_exports || !cjs_scan.requires.is_empty()));
    if is_cjs {
      let map = source_map_path.as_deref().map(|p| identity_source_map_json(p, source));
      return commonjs_script(id, source, map, cjs_scan, cache_path, cache_stamp, resolve_cjs);
    }
    if !may_need_meta_rewrite
      && !has_missing_external_binding(&program, external_exports)
      && !crate::reexport::has_any(&program)
    {
      let esm_info = collect_runtime_esm(&program);
      let imports = esm_info
        .specifiers
        .into_iter()
        .map(|raw_spec| ModuleImportEdge {
          raw_spec,
          target_id: String::new(),
          is_external: false,
          is_cjs: false,
        })
        .collect();
      let source_map_json = source_map_path.as_deref().map(|p| identity_source_map_json(p, source));
      return Ok(with_dynamic(ParsedNode {
        id,
        js_code: Some(source.to_string()),
        cached_bytecode: None,
        source_map_json,
        imports,
        spec_demand: esm_info.spec_demand,
        exported_names: esm_info.exported_names,
        has_star_export: esm_info.has_star_export,
        named_imports: esm_info.named_imports,
        cache_path,
        cache_stamp,
        is_pruned_barrel: false,
        cjs: None,
      }));
    }
  }

  // A TypeScript module that nothing below has to rewrite only needs its types
  // gone, which takes no semantic analysis, transform or printing.
  let must_print = may_need_meta_rewrite
    || has_missing_external_binding(&program, external_exports)
    || crate::reexport::has_any(&program)
    || matches!(demand, RequestedExports::Named(needed)
      if program.body.iter().any(|statement| prunable_export_name(statement, needed).is_some()));
  if has_esm
    && matches!(ext, "ts" | "mts")
    && !must_print
    && let Some(code) = crate::strip::strip_types(&program, source)
  {
    let esm_info = collect_runtime_esm(&program);
    let imports = esm_info
      .specifiers
      .into_iter()
      .map(|raw_spec| ModuleImportEdge {
        raw_spec,
        target_id: String::new(),
        is_external: false,
        is_cjs: false,
      })
      .collect();
    return Ok(with_dynamic(ParsedNode {
      id,
      source_map_json: source_map_path.as_deref().map(|p| identity_source_map_json(p, source)),
      js_code: Some(code),
      cached_bytecode: None,
      imports,
      spec_demand: esm_info.spec_demand,
      exported_names: esm_info.exported_names,
      has_star_export: esm_info.has_star_export,
      named_imports: esm_info.named_imports,
      cache_path,
      cache_stamp,
      is_pruned_barrel: false,
      cjs: None,
    }));
  }

  // Rewrite `import.meta.{url,filename,dirname}` and free `__dirname`/`__filename`
  // for real files.
  if may_need_meta_rewrite {
    crate::import_meta::rewrite(&mut program, &allocator, path);
  }

  if must_transform {
    crate::transform::transform(&mut program, &allocator, path)?;
  }

  // Inspect post-transform AST for CommonJS usage (`require(...)`, `exports`,
  // `module.exports`) and post-strip ESM imports/exports (so `import type` and
  // `export type` already erased by the TS transformer are NOT treated as
  // runtime imports).
  let mut cjs_scan = CjsScanner::default();
  if is_cjs_ext || !has_esm {
    cjs_scan.visit_program(&program);
  }
  let is_cjs = is_cjs_ext || (!has_esm && (cjs_scan.uses_module_exports || !cjs_scan.requires.is_empty()));

  // Optimization #4: Prune unreferenced pure named exports (`export function`
  // and pure `export const = (...) => ...` / literals) when importers only
  // requested a known subset of names.
  let shimmed_externals = if is_cjs {
    ShimmedExternals::default()
  } else {
    drop_missing_external_imports(&mut program, external_exports)
  };

  if !is_cjs {
    crate::reexport::rewrite(&mut program, &allocator);
  }

  let pruned_exports = if !is_cjs && let RequestedExports::Named(needed) = demand {
    prune_unused_pure_exports(&mut program, needed)
  } else {
    false
  };

  let codegen_options = CodegenOptions {
    source_map_path,
    ..CodegenOptions::default()
  };
  let mut generated = Codegen::new().with_options(codegen_options).build(&program);
  if !shimmed_externals.imports.is_empty() {
    // Appended so the source map's lines stay put; `var` hoists, so the binding reads
    // `undefined` from the module's first statement on.
    generated.code.push_str("\nvar ");
    generated.code.push_str(&shimmed_externals.imports.join(", "));
    generated.code.push_str(";\n");
  }
  if !shimmed_externals.reexports.is_empty() {
    append_undefined_exports(&mut generated.code, "__ferrijs_ext", &shimmed_externals.reexports);
  }
  let source_map_json = generated.map.as_ref().map(|m| {
    let j = m.to_json();
    crate::transpile::compact_sourcemap_json(&j.sources, &j.names, &j.mappings).unwrap_or_else(|| m.to_json_string())
  });

  if is_cjs {
    return commonjs_script(
      id,
      &generated.code,
      source_map_json,
      cjs_scan,
      cache_path,
      cache_stamp,
      resolve_cjs,
    );
  }

  let mut esm_info = collect_runtime_esm(&program);
  for name in shimmed_externals.reexports {
    esm_info.exported_names.insert(name);
  }
  let imports = esm_info
    .specifiers
    .into_iter()
    .map(|raw_spec| ModuleImportEdge {
      raw_spec,
      target_id: String::new(),
      is_external: false,
      is_cjs: false,
    })
    .collect();

  Ok(with_dynamic(ParsedNode {
    id,
    js_code: Some(generated.code),
    cached_bytecode: None,
    source_map_json,
    imports,
    spec_demand: esm_info.spec_demand,
    exported_names: esm_info.exported_names,
    has_star_export: esm_info.has_star_export,
    named_imports: esm_info.named_imports,
    cache_path,
    cache_stamp,
    is_pruned_barrel: pruned_exports,
    cjs: None,
  }))
}

/// Emit a compact 1:1 Source Map v3 JSON for a module whose positions are the
/// authored file's: a zero-transform `.js`/`.mjs`, or a `.ts` with its types
/// blanked. `x_ferrijs_identity` tells `ferrijs::source_map` that columns
/// match too, which the line-only `mappings` cannot say.
pub(crate) fn identity_source_map_json(path: &Path, source: &str) -> String {
  let line_count = source.bytes().filter(|&b| b == b'\n').count() + 1;
  let mut mappings = String::with_capacity(line_count.saturating_mul(5));
  mappings.push_str("AAAA");
  for _ in 1..line_count {
    mappings.push_str(";AACA");
  }
  serde_json::json!({
    "version": 3,
    "sources": [path.to_string_lossy()],
    "names": [],
    "mappings": mappings,
    "x_ferrijs_identity": true,
  })
  .to_string()
}

/// Collect identifier references (plus `eval`/`with` bail-outs) inside a statement.
#[derive(Default)]
struct IdentRefCollector {
  refs: FxHashSet<String>,
  has_dynamic_scope: bool,
}

impl<'a> VisitJs<'a> for IdentRefCollector {
  fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
    let name = it.name.as_str();
    if name == "eval" {
      self.has_dynamic_scope = true;
    }
    self.refs.insert(name.to_string());
  }

  fn visit_with_statement(&mut self, it: &WithStatement<'a>) {
    self.has_dynamic_scope = true;
    walk_js::walk_with_statement(self, it);
  }
}

/// The names `path` exports at runtime, as this compiler would link them, or `None`
/// when they cannot be listed: the file fails to compile, or re-exports with `export *`.
/// A host serving the file under a specifier passes these as
/// [`BundlerOptions::external_exports`].
#[must_use]
pub fn module_export_names(path: &Path) -> Option<Vec<String>> {
  let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
  if ext.eq_ignore_ascii_case("json") || is_text_asset_ext(ext) {
    return path.is_file().then(|| vec!["default".to_string()]);
  }
  if is_empty_asset_ext(ext) {
    return path.is_file().then(Vec::new);
  }

  let source = std::fs::read_to_string(path).ok()?;
  let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
  let allocator = Allocator::default();
  let parsed = Parser::new(&allocator, &source, source_type)
    .with_options(module_record_options())
    .parse();
  if !parsed.diagnostics.is_empty() {
    return None;
  }

  let has_esm = parsed.module_record.is_some_and(|record| record.has_module_syntax);
  let mut program = parsed.program;
  let needs_ts_or_jsx = matches!(ext, "ts" | "tsx" | "mts" | "cts" | "jsx");
  let is_cjs_ext = matches!(ext, "cjs" | "cts");

  if (needs_ts_or_jsx || crate::transform::needs_lowering(&program, &source))
    && crate::transform::transform(&mut program, &allocator, path).is_err()
  {
    return None;
  }

  let mut cjs_scan = CjsScanner::default();
  if is_cjs_ext || !has_esm {
    cjs_scan.visit_program(&program);
  }
  let is_cjs = is_cjs_ext || (!has_esm && (cjs_scan.uses_module_exports || !cjs_scan.requires.is_empty()));
  if is_cjs {
    let mut exported = FxHashSet::from_iter([String::from("default"), String::from("module.exports")]);
    for name in cjs_scan.named_cjs_exports {
      if name != "default" && is_valid_js_ident(&name) {
        exported.insert(name);
      }
    }
    let mut names: Vec<String> = exported.into_iter().collect();
    names.sort_unstable();
    return Some(names);
  }

  let esm_info = collect_runtime_esm(&program);
  if esm_info.has_star_export {
    return None;
  }
  let mut names: Vec<String> = esm_info.exported_names.into_iter().collect();
  names.sort_unstable();
  Some(names)
}

#[derive(Default)]
struct ShimmedExternals {
  imports: Vec<String>,
  reexports: Vec<String>,
}

/// Fast read-only check used by the zero-transform `.js`/`.mjs` path so it never
/// skips [`drop_missing_external_imports`] when a listed external is missing a name.
fn has_missing_external_binding(program: &oxc::ast::ast::Program<'_>, external_exports: &ExternalExports) -> bool {
  use oxc::ast::ast::ImportDeclarationSpecifier;

  if external_exports.is_empty() {
    return false;
  }
  for stmt in &program.body {
    match stmt {
      Statement::ImportDeclaration(decl) if !decl.import_kind.is_type() => {
        let Some(exports) = decl.source.value.as_str().and_then(|spec| external_exports.get(spec)) else {
          continue;
        };
        let Some(specifiers) = &decl.specifiers else {
          continue;
        };
        for item in specifiers {
          let missing = match item {
            ImportDeclarationSpecifier::ImportSpecifier(s) if !s.import_kind.is_type() => {
              export_name_str(&s.imported).is_some_and(|name| !exports.contains(&name))
            },
            ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => !exports.contains("default"),
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(_)
            | ImportDeclarationSpecifier::ImportSpecifier(_) => false,
          };
          if missing {
            return true;
          }
        }
      },
      Statement::ExportFromDeclaration(decl) if !decl.export_kind.is_type() => {
        let Some(exports) = decl.source.value.as_str().and_then(|spec| external_exports.get(spec)) else {
          continue;
        };
        for s in &decl.specifiers {
          if !s.export_kind.is_type() && export_name_str(&s.local).is_some_and(|name| !exports.contains(&name)) {
            return true;
          }
        }
      },
      _ => {},
    }
  }
  false
}

/// Remove from each import and `export { ... } from` of a host-served external the
/// bindings it names that the external does not export, returning the local names
/// and re-exported names that need `undefined` shims.
fn drop_missing_external_imports(
  program: &mut oxc::ast::ast::Program<'_>,
  external_exports: &ExternalExports,
) -> ShimmedExternals {
  use oxc::ast::ast::ImportDeclarationSpecifier;

  let mut shimmed = ShimmedExternals::default();
  if external_exports.is_empty() {
    return shimmed;
  }
  for stmt in &mut program.body {
    match stmt {
      Statement::ImportDeclaration(decl) if !decl.import_kind.is_type() => {
        let Some(exports) = decl.source.value.as_str().and_then(|spec| external_exports.get(spec)) else {
          continue;
        };
        let Some(specifiers) = decl.specifiers.as_mut() else {
          continue;
        };
        specifiers.retain(|item| {
          let (imported, local) = match item {
            ImportDeclarationSpecifier::ImportSpecifier(s) if !s.import_kind.is_type() => {
              (export_name_str(&s.imported), s.local.name.as_str())
            },
            ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
              (Some("default".to_string()), s.local.name.as_str())
            },
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(_)
            | ImportDeclarationSpecifier::ImportSpecifier(_) => return true,
          };
          match imported {
            Some(name) if !exports.contains(&name) => {
              shimmed.imports.push(local.to_string());
              false
            },
            _ => true,
          }
        });
      },
      Statement::ExportFromDeclaration(decl) if !decl.export_kind.is_type() => {
        let Some(exports) = decl.source.value.as_str().and_then(|spec| external_exports.get(spec)) else {
          continue;
        };
        decl.specifiers.retain(|s| {
          if s.export_kind.is_type() {
            return true;
          }
          match export_name_str(&s.local) {
            Some(name) if !exports.contains(&name) => {
              if let Some(exported) = export_name_str(&s.exported)
                && !shimmed.reexports.iter().any(|existing| existing == &exported)
              {
                shimmed.reexports.push(exported);
              }
              false
            },
            _ => true,
          }
        });
      },
      _ => {},
    }
  }
  shimmed
}

/// Append synthetic `undefined` exports using unique local bindings so they never
/// collide with an existing local variable of the same name and never shift source
/// map line coordinates.
fn append_undefined_exports(code: &mut String, prefix: &str, names: &[String]) {
  if names.is_empty() {
    return;
  }
  let _ = writeln!(code, "\nconst {prefix}_u = undefined;");
  for name in names {
    if is_valid_js_ident(name) || name == "default" {
      let _ = writeln!(code, "export {{ {prefix}_u as {name} }};");
    } else if let Ok(lit) = serde_json::to_string(name) {
      let _ = writeln!(code, "export {{ {prefix}_u as {lit} }};");
    }
  }
}

fn is_pure_export_init(expr: &Expression<'_>) -> bool {
  matches!(
    expr,
    Expression::ArrowFunctionExpression(_)
      | Expression::FunctionExpression(_)
      | Expression::BooleanLiteral(_)
      | Expression::NullLiteral(_)
      | Expression::NumericLiteral(_)
      | Expression::BigIntLiteral(_)
      | Expression::StringLiteral(_)
      | Expression::RegExpLiteral(_)
  )
}

/// If `stmt` is an `export function name(...) {}` or pure single-declarator
/// `export const/let/var name = <pure>;` whose exported name is not in `needed`,
/// return that identifier name so it can be pruned when unreferenced internally.
fn prunable_export_name<'a>(stmt: &'a Statement<'a>, needed: &FxHashSet<String>) -> Option<&'a str> {
  let Statement::ExportDeclaration(decl) = stmt else {
    return None;
  };
  match &decl.declaration {
    Declaration::FunctionDeclaration(f) => {
      let name = f.id.as_ref()?.name.as_str();
      (!needed.contains(name)).then_some(name)
    },
    Declaration::VariableDeclaration(v) if v.declarations.len() == 1 => {
      let declarator = &v.declarations[0];
      let BindingPattern::BindingIdentifier(id) = &declarator.id else {
        return None;
      };
      let init = declarator.init.as_ref()?;
      let name = id.name.as_str();
      (!needed.contains(name) && is_pure_export_init(init)).then_some(name)
    },
    _ => None,
  }
}

/// Remove unreferenced pure named exports that are not in `needed`. Returns
/// `true` if at least one statement was dropped.
fn prune_unused_pure_exports(program: &mut oxc::ast::ast::Program<'_>, needed: &FxHashSet<String>) -> bool {
  let mut candidates: Vec<(usize, String)> = Vec::new();
  for (idx, stmt) in program.body.iter().enumerate() {
    if let Some(name) = prunable_export_name(stmt, needed) {
      candidates.push((idx, name.to_string()));
    }
  }
  if candidates.is_empty() {
    return false;
  }

  let mut stmt_refs: Vec<FxHashSet<String>> = Vec::with_capacity(program.body.len());
  for stmt in &program.body {
    let mut collector = IdentRefCollector::default();
    collector.visit_statement(stmt);
    if collector.has_dynamic_scope {
      return false;
    }
    stmt_refs.push(collector.refs);
  }

  let mut drop_indices = FxHashSet::default();
  for (idx, name) in &candidates {
    let used_elsewhere = stmt_refs
      .iter()
      .enumerate()
      .any(|(other_idx, refs)| other_idx != *idx && refs.contains(name.as_str()));
    if !used_elsewhere {
      drop_indices.insert(*idx);
    }
  }
  if drop_indices.is_empty() {
    return false;
  }

  let mut i = 0usize;
  program.body.retain(|_| {
    let keep = !drop_indices.contains(&i);
    i += 1;
    keep
  });
  true
}

/// If `program` is a pure barrel (every runtime statement is an
/// `export { ... } from '...'` declaration with zero local statements and zero
/// `export *`), prune it to only the re-exports whose exported name is in
/// `needed`. Returns `None` if the module is not a pure barrel or nothing
/// would be pruned.
fn try_prune_pure_barrel(
  program: &oxc::ast::ast::Program<'_>,
  id: &str,
  needed: &FxHashSet<String>,
  cache_path: Option<&PathBuf>,
  cache_stamp: Option<u64>,
) -> Option<ParsedNode> {
  if program.body.is_empty() || needed.is_empty() {
    return None;
  }
  // Every statement must be either a TS type-only declaration (erased at
  // runtime) or an `export { ... } from '...'` re-export declaration.
  let mut total_specifiers = 0usize;
  let mut kept: Vec<(String, Vec<(String, String)>)> = Vec::new();
  let mut exported_names = FxHashSet::default();
  let mut named_imports = Vec::new();
  let mut spec_demand: FxHashMap<String, RequestedExports> = FxHashMap::default();
  let mut kept_specs_count = 0usize;

  for stmt in &program.body {
    match stmt {
      Statement::TSTypeAliasDeclaration(_) | Statement::TSInterfaceDeclaration(_) | Statement::EmptyStatement(_) => {},
      Statement::ExportFromDeclaration(decl) => {
        if decl.export_kind.is_type() {
          continue;
        }
        let spec = decl.source.value.as_str()?;
        let mut matched = Vec::new();
        for item in &decl.specifiers {
          if item.export_kind.is_type() {
            continue;
          }
          total_specifiers += 1;
          let local = export_name_str(&item.local)?;
          let exported = export_name_str(&item.exported)?;
          if needed.contains(&exported) {
            kept_specs_count += 1;
            exported_names.insert(exported.clone());
            named_imports.push((spec.to_string(), local.clone()));
            match spec_demand
              .entry(spec.to_string())
              .or_insert_with(|| RequestedExports::Named(FxHashSet::default()))
            {
              RequestedExports::Whole => {},
              RequestedExports::Named(set) => {
                set.insert(local.clone());
              },
            }
            matched.push((local, exported));
          }
        }
        if !matched.is_empty() {
          kept.push((spec.to_string(), matched));
        }
      },
      Statement::ExportNamedDeclaration(decl) if decl.export_kind.is_type() => {},
      Statement::ExportAllDeclaration(decl) if decl.export_kind.is_type() => {},
      Statement::ImportDeclaration(decl) if decl.import_kind.is_type() => {},
      _ => return None,
    }
  }

  // Only prune when there are at least 2 re-exports and we actually skip at
  // least one unused re-export.
  if total_specifiers < 2 || kept_specs_count >= total_specifiers {
    return None;
  }

  let mut js = String::new();
  let mut imports = Vec::new();
  let mut seen_specs = FxHashSet::default();
  for (spec, items) in kept {
    let lit = serde_json::to_string(&spec).unwrap_or_else(|_| "\"\"".to_string());
    let parts: Vec<String> = items
      .into_iter()
      .map(|(local, exported)| {
        if local == exported {
          local
        } else {
          format!("{local} as {exported}")
        }
      })
      .collect();
    let _ = writeln!(js, "export {{ {} }} from {lit};", parts.join(", "));
    if seen_specs.insert(spec.clone()) {
      imports.push(ModuleImportEdge {
        raw_spec: spec,
        target_id: String::new(),
        is_external: false,
        is_cjs: false,
      });
    }
  }
  if js.is_empty() {
    js.push_str("export {};\n");
  }

  Some(ParsedNode {
    id: id.to_string(),
    js_code: Some(js),
    cached_bytecode: None,
    source_map_json: None,
    imports,
    spec_demand,
    exported_names,
    has_star_export: false,
    named_imports,
    cache_path: cache_path.cloned(),
    cache_stamp,
    is_pruned_barrel: true,
    cjs: None,
  })
}

/// The script a `CommonJS` file is staged as: an expression whose value is
/// the function Node wraps the file in, opened on the file's first line so
/// that every other keeps its number.
#[allow(clippy::too_many_arguments)] // Internal transpile helper keeping parameters explicit without a one-off struct.
fn commonjs_script(
  id: String,
  body: &str,
  source_map_json: Option<String>,
  scan: CjsScanner,
  cache_path: Option<PathBuf>,
  cache_stamp: Option<u64>,
  resolve_cjs: &mut impl FnMut(&str, CjsLookup) -> Result<CjsDepResolution, ScriptError>,
) -> Result<ParsedNode, ScriptError> {
  let body = body.strip_prefix('\u{feff}').unwrap_or(body);
  let comment = if body.starts_with("#!") { "//" } else { "" };
  let js_code = format!("(function (exports, require, module, __filename, __dirname) {{ {comment}{body}\n}})");

  // A specifier is optional only while every `require` of it is in a `try`.
  let mut requires: Vec<CjsRequire> = Vec::new();
  for found in scan.requires {
    match requires.iter_mut().find(|known| known.spec == found.spec) {
      Some(known) => known.in_try &= found.in_try,
      None => requires.push(found),
    }
  }
  let mut imports = Vec::new();
  let edge = |raw_spec: String, is_cjs: bool| ModuleImportEdge {
    raw_spec,
    target_id: String::new(),
    is_external: false,
    is_cjs,
  };
  for required in requires {
    let wanted = CjsLookup::Require {
      is_optional: required.in_try,
    };
    if matches!(resolve_cjs(&required.spec, wanted)?, CjsDepResolution::Bundled) {
      imports.push(edge(required.spec, true));
    }
  }
  for spec in scan.dynamic_imports {
    if matches!(resolve_cjs(&spec, CjsLookup::Import)?, CjsDepResolution::Bundled) {
      imports.push(edge(spec, false));
    }
  }
  let spec_demand = imports
    .iter()
    .map(|import| (import.raw_spec.clone(), RequestedExports::Whole))
    .collect();

  let mut names: Vec<String> = Vec::new();
  for name in scan.named_cjs_exports {
    if !names.contains(&name) {
      names.push(name);
    }
  }
  Ok(ParsedNode {
    id,
    js_code: Some(js_code),
    cached_bytecode: None,
    source_map_json,
    imports,
    spec_demand,
    exported_names: FxHashSet::default(),
    has_star_export: true,
    named_imports: Vec::new(),
    cache_path,
    cache_stamp,
    is_pruned_barrel: false,
    cjs: Some(CjsExports {
      names,
      from: scan.exported_from,
    }),
  })
}

struct CjsRequire {
  spec: String,
  in_try: bool,
}

#[derive(Default)]
struct CjsScanner {
  requires: Vec<CjsRequire>,
  try_depth: usize,
  uses_module_exports: bool,
  named_cjs_exports: Vec<String>,
  /// Specifiers of `module.exports = require('x')` and of the helpers
  /// TypeScript and Babel write for `export * from 'x'`.
  exported_from: Vec<String>,
  dynamic_imports: Vec<String>,
}

/// The specifier of `require('...')`, also through an interop helper.
fn required_specifier(expr: &Expression<'_>) -> Option<String> {
  let Expression::CallExpression(call) = expr else {
    return None;
  };
  match call.arguments.first()? {
    Argument::StringLiteral(specifier) if matches!(&call.callee, Expression::Identifier(callee) if callee.name.as_str() == "require") => {
      specifier.value.as_str().map(str::to_owned)
    },
    argument => required_specifier(argument.as_expression()?),
  }
}

fn is_exports_target(expr: &Expression<'_>) -> bool {
  match expr {
    Expression::Identifier(id) => id.name.as_str() == "exports",
    Expression::StaticMemberExpression(member) => {
      matches!(&member.object, Expression::Identifier(id) if id.name.as_str() == "module")
        && member.property.name.as_str() == "exports"
    },
    _ => false,
  }
}

impl<'a> VisitJs<'a> for CjsScanner {
  /// Any use of `module` or `exports` tells, whatever is done with it:
  /// `Object.defineProperty(module, 'exports', ...)` names no member.
  fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
    self.uses_module_exports |= matches!(it.name.as_str(), "module" | "exports");
  }

  fn visit_try_statement(&mut self, it: &TryStatement<'a>) {
    self.try_depth += 1;
    self.visit_block_statement(&it.block);
    self.try_depth -= 1;
    if let Some(handler) = &it.handler {
      self.visit_catch_clause(handler);
    }
    if let Some(finalizer) = &it.finalizer {
      self.visit_block_statement(finalizer);
    }
  }

  fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
    if let Expression::StringLiteral(specifier) = &it.source
      && let Some(specifier) = specifier.value.as_str()
      && !self.dynamic_imports.iter().any(|known| known == specifier)
    {
      self.dynamic_imports.push(specifier.to_owned());
    }
    walk_js::walk_import_expression(self, it);
  }

  fn visit_call_expression(&mut self, expr: &CallExpression<'a>) {
    let helper = match &expr.callee {
      Expression::Identifier(ident) => Some(ident.name.as_str()),
      Expression::StaticMemberExpression(member) => Some(member.property.name.as_str()),
      _ => None,
    };
    if matches!(
      helper,
      Some("__exportStar" | "__export" | "__reExport" | "_export_star")
    ) && let Some(specifier) = expr
      .arguments
      .iter()
      .find_map(|argument| argument.as_expression().and_then(required_specifier))
    {
      self.exported_from.push(specifier);
    }
    if let Expression::Identifier(ident) = &expr.callee
      && ident.name.as_str() == "require"
      && let Some(Argument::StringLiteral(lit)) = expr.arguments.first()
      && let Some(spec) = lit.value.as_str()
    {
      self.requires.push(CjsRequire {
        spec: spec.to_string(),
        in_try: self.try_depth > 0,
      });
    } else if let Expression::StaticMemberExpression(member) = &expr.callee
      && matches!(&member.object, Expression::Identifier(id) if id.name.as_str() == "Object")
      && member.property.name.as_str() == "defineProperty"
      && expr.arguments.len() >= 2
      && let Some(target_expr) = expr.arguments[0].as_expression()
      && is_exports_target(target_expr)
      && let Some(Argument::StringLiteral(name_lit)) = expr.arguments.get(1)
      && let Some(name) = name_lit.value.as_str()
    {
      self.uses_module_exports = true;
      if name != "__esModule" {
        self.named_cjs_exports.push(name.to_string());
      }
    }
    walk_js::walk_call_expression(self, expr);
  }

  fn visit_assignment_expression(&mut self, expr: &AssignmentExpression<'a>) {
    if let AssignmentTarget::StaticMemberExpression(member) = &expr.left {
      match &member.object {
        // `module.exports = { foo, bar }`
        Expression::Identifier(ident)
          if ident.name.as_str() == "module" && member.property.name.as_str() == "exports" =>
        {
          self.uses_module_exports = true;
          self.exported_from.extend(required_specifier(&expr.right));
          if let Expression::ObjectExpression(obj) = &expr.right {
            for prop in &obj.properties {
              if let ObjectPropertyKind::ObjectProperty(p) = prop {
                match &p.key {
                  PropertyKey::StaticIdentifier(id) => self.named_cjs_exports.push(id.name.to_string()),
                  PropertyKey::StringLiteral(lit) => {
                    if let Some(s) = lit.value.as_str() {
                      self.named_cjs_exports.push(s.to_string());
                    }
                  },
                  _ => {},
                }
              }
            }
          }
        },
        // `module.exports.foo = ...` (used by `@napi-rs/cli` 3.x loaders)
        Expression::StaticMemberExpression(inner)
          if matches!(&inner.object, Expression::Identifier(id) if id.name.as_str() == "module")
            && inner.property.name.as_str() == "exports" =>
        {
          self.uses_module_exports = true;
          self.named_cjs_exports.push(member.property.name.to_string());
        },
        _ => {},
      }
    }
    walk_js::walk_assignment_expression(self, expr);
  }

  fn visit_member_expression(&mut self, expr: &MemberExpression<'a>) {
    if let Expression::Identifier(ident) = expr.object() {
      let obj_name = ident.name.as_str();
      if obj_name == "module" && expr.static_property_name().and_then(oxc::str::JSStr::as_str) == Some("exports") {
        self.uses_module_exports = true;
      } else if obj_name == "exports" {
        self.uses_module_exports = true;
        if let Some(prop) = expr.static_property_name().and_then(oxc::str::JSStr::as_str) {
          self.named_cjs_exports.push(prop.to_string());
        }
      }
    }
    walk_js::walk_member_expression(self, expr);
  }
}

struct RuntimeEsmInfo {
  specifiers: Vec<String>,
  spec_demand: FxHashMap<String, RequestedExports>,
  exported_names: FxHashSet<String>,
  has_star_export: bool,
  named_imports: Vec<(String, String)>,
}

fn export_name_str(name: &oxc::ast::ast::ModuleExportName<'_>) -> Option<String> {
  match name {
    oxc::ast::ast::ModuleExportName::IdentifierName(id) => Some(id.name.to_string()),
    oxc::ast::ast::ModuleExportName::IdentifierReference(id) => Some(id.name.to_string()),
    oxc::ast::ast::ModuleExportName::StringLiteral(lit) => lit.value.as_str().map(str::to_string),
  }
}

fn add_named_demand(map: &mut FxHashMap<String, RequestedExports>, spec: &str, name: String) {
  match map
    .entry(spec.to_string())
    .or_insert_with(|| RequestedExports::Named(FxHashSet::default()))
  {
    RequestedExports::Whole => {},
    RequestedExports::Named(set) => {
      set.insert(name);
    },
  }
}

///
/// `program` may still hold its types: a statement whose every binding is a
/// type is no edge, since both ways of compiling the module drop it.
fn collect_runtime_esm(program: &oxc::ast::ast::Program<'_>) -> RuntimeEsmInfo {
  let mut specifiers = Vec::new();
  let mut spec_demand: FxHashMap<String, RequestedExports> = FxHashMap::default();
  let mut exported_names = FxHashSet::default();
  let mut has_star_export = false;
  let mut named_imports = Vec::new();

  let mut push_spec = |s: &str| {
    if !specifiers.iter().any(|existing: &String| existing == s) {
      specifiers.push(s.to_string());
    }
  };

  for stmt in &program.body {
    match stmt {
      Statement::ImportDeclaration(decl) => {
        let only_types = decl.specifiers.as_ref().is_some_and(|items| {
          !items.is_empty()
            && items.iter().all(|item| {
              matches!(item, oxc::ast::ast::ImportDeclarationSpecifier::ImportSpecifier(s) if s.import_kind.is_type())
            })
        });
        if decl.import_kind.is_type() || only_types {
          continue;
        }
        let Some(spec) = decl.source.value.as_str() else {
          continue;
        };
        push_spec(spec);
        match &decl.specifiers {
          None => {
            // Side-effect import `import './x';` demands the whole module.
            spec_demand.insert(spec.to_string(), RequestedExports::Whole);
          },
          Some(specs) if specs.is_empty() => {
            spec_demand.insert(spec.to_string(), RequestedExports::Whole);
          },
          Some(specs) => {
            for item in specs {
              match item {
                oxc::ast::ast::ImportDeclarationSpecifier::ImportSpecifier(s) if !s.import_kind.is_type() => {
                  if let Some(name) = export_name_str(&s.imported) {
                    named_imports.push((spec.to_string(), name.clone()));
                    add_named_demand(&mut spec_demand, spec, name);
                  }
                },
                oxc::ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                  named_imports.push((spec.to_string(), "default".to_string()));
                  add_named_demand(&mut spec_demand, spec, "default".to_string());
                },
                oxc::ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {
                  spec_demand.insert(spec.to_string(), RequestedExports::Whole);
                },
                oxc::ast::ast::ImportDeclarationSpecifier::ImportSpecifier(_) => {},
              }
            }
          },
        }
      },
      Statement::ExportFromDeclaration(decl) => {
        let only_types = !decl.specifiers.is_empty() && decl.specifiers.iter().all(|item| item.export_kind.is_type());
        if decl.export_kind.is_type() || only_types {
          continue;
        }
        let Some(spec) = decl.source.value.as_str() else {
          continue;
        };
        push_spec(spec);
        if decl.specifiers.is_empty() {
          spec_demand.insert(spec.to_string(), RequestedExports::Whole);
        }
        for s in &decl.specifiers {
          if !s.export_kind.is_type() {
            if let Some(local) = export_name_str(&s.local) {
              named_imports.push((spec.to_string(), local.clone()));
              add_named_demand(&mut spec_demand, spec, local);
            }
            if let Some(exported) = export_name_str(&s.exported) {
              exported_names.insert(exported);
            }
          }
        }
      },
      Statement::ExportNamedDeclaration(decl) => {
        if decl.export_kind.is_type() {
          continue;
        }
        for s in &decl.specifiers {
          if !s.export_kind.is_type()
            && let Some(exported) = export_name_str(&s.exported)
          {
            exported_names.insert(exported);
          }
        }
      },
      Statement::ExportDeclaration(decl) => {
        if !is_ambient(&decl.declaration) {
          collect_decl_names(&decl.declaration, &mut exported_names);
        }
      },
      Statement::ExportDefaultDeclaration(decl)
        if matches!(
          decl.declaration,
          oxc::ast::ast::ExportDefaultDeclarationKind::TSInterfaceDeclaration(_)
        ) => {},
      Statement::ExportDefaultDeclaration(_) => {
        exported_names.insert("default".to_string());
      },
      Statement::ExportAllDeclaration(decl) => {
        if decl.export_kind.is_type() {
          continue;
        }
        let Some(spec) = decl.source.value.as_str() else {
          continue;
        };
        push_spec(spec);
        spec_demand.insert(spec.to_string(), RequestedExports::Whole);
        if let Some(exported) = &decl.exported {
          if let Some(name) = export_name_str(exported) {
            exported_names.insert(name);
          }
        } else {
          has_star_export = true;
        }
      },
      _ => {},
    }
  }

  RuntimeEsmInfo {
    specifiers,
    spec_demand,
    exported_names,
    has_star_export,
    named_imports,
  }
}

/// Whether `decl` only declares: `declare`, or an overload with no body.
fn is_ambient(decl: &Declaration<'_>) -> bool {
  match decl {
    Declaration::VariableDeclaration(it) => it.declare,
    Declaration::FunctionDeclaration(it) => it.declare,
    Declaration::ClassDeclaration(it) => it.declare,
    _ => false,
  }
}

pub(crate) fn collect_decl_names(decl: &oxc::ast::ast::Declaration<'_>, out: &mut FxHashSet<String>) {
  use oxc::ast::ast::{ArrayPatternElement, BindingPattern, Declaration};
  fn collect_pattern_names(pat: &BindingPattern<'_>, out: &mut FxHashSet<String>) {
    match pat {
      BindingPattern::BindingIdentifier(id) => {
        out.insert(id.name.to_string());
      },
      BindingPattern::ObjectPattern(obj) => {
        for p in &obj.properties {
          collect_pattern_names(&p.value, out);
        }
        if let Some(rest) = &obj.rest {
          collect_pattern_names(&rest.argument, out);
        }
      },
      BindingPattern::ArrayPattern(arr) => {
        for elem in arr.elements.iter().filter_map(ArrayPatternElement::as_binding_pattern) {
          collect_pattern_names(elem, out);
        }
        if let Some(rest) = &arr.rest {
          collect_pattern_names(&rest.argument, out);
        }
      },
      BindingPattern::AssignmentPattern(a) => collect_pattern_names(&a.left, out),
    }
  }
  match decl {
    Declaration::VariableDeclaration(v) => {
      for d in &v.declarations {
        collect_pattern_names(&d.id, out);
      }
    },
    Declaration::FunctionDeclaration(f) => {
      if let Some(id) = &f.id {
        out.insert(id.name.to_string());
      }
    },
    Declaration::ClassDeclaration(c) => {
      if let Some(id) = &c.id {
        out.insert(id.name.to_string());
      }
    },
    _ => {},
  }
}

fn is_node_addon_specifier(spec: &str) -> bool {
  Path::new(spec)
    .extension()
    .is_some_and(|ext| ext.eq_ignore_ascii_case("node"))
}

/// Whether `spec`, which ends as an addon's name does, is found to be a script: `./a.node`
/// may be `./a.node.js`.
fn is_script_named_as_addon(
  resolver: &Resolvers,
  importer: Option<&Path>,
  base_dir: &Path,
  spec: &str,
  form: Form,
) -> bool {
  let found = resolver.resolve(importer, base_dir, spec, form);
  found.is_ok_and(|path| !path.to_str().is_none_or(is_node_addon_specifier))
}

fn is_empty_asset_ext(ext: &str) -> bool {
  matches!(
    ext,
    "css"
      | "scss"
      | "sass"
      | "less"
      | "styl"
      | "stylus"
      | "png"
      | "jpg"
      | "jpeg"
      | "gif"
      | "webp"
      | "avif"
      | "ico"
      | "woff"
      | "woff2"
      | "ttf"
      | "eot"
      | "mp4"
      | "webm"
  )
}

fn is_text_asset_ext(ext: &str) -> bool {
  matches!(ext, "svg" | "txt" | "md" | "graphql" | "gql" | "html")
}

fn is_valid_js_ident(s: &str) -> bool {
  let mut chars = s.chars();
  let Some(first) = chars.next() else {
    return false;
  };
  (first.is_ascii_alphabetic() || first == '_' || first == '$')
    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Compile-time resolver/loader allowing any discovered graph edge or external
/// specifier to declare cleanly during `Module::write` (linking happens at
/// runtime in the real realm).
#[derive(Clone)]
struct CompileTimeStubs {
  allowed: Arc<FxHashSet<String>>,
}

impl Resolver for CompileTimeStubs {
  fn resolve<'js>(
    &mut self,
    _ctx: &Ctx<'js>,
    base: &str,
    name: &str,
    _attributes: Option<ImportAttributes<'js>>,
  ) -> rquickjs::Result<String> {
    if self.allowed.contains(name) {
      Ok(name.to_string())
    } else {
      Err(rquickjs::Error::new_resolving(base, name))
    }
  }
}

impl Loader for CompileTimeStubs {
  fn load<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    name: &str,
    _attributes: Option<ImportAttributes<'js>>,
  ) -> rquickjs::Result<Module<'js>> {
    if self.allowed.contains(name) {
      Module::declare(ctx.clone(), name, "export {};\n")
    } else {
      Err(rquickjs::Error::new_loading(name))
    }
  }
}
