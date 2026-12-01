//! Rolldown-free multi-file TypeScript + `node_modules` graph compiler over
//! `oxc` and `oxc_resolver`.
//!
//! Instead of concatenating an entire import graph into one monolithic chunk
//! on every build, [`OxcGraphCompiler`] walks imports from `entry_paths` with
//! `oxc_resolver` (supporting `tsconfig.json` `paths`, `package.json`
//! `exports`/`imports`/`main`/`module`, `node_modules`, aliases, virtual
//! modules, and externals), transpiles each `.ts`/`.tsx`/`.js`/`.cjs`/`.json`
//! module individually through `oxc`, caches each module's `QuickJS` bytecode
//! separately on disk, and packages the result as a [`CompiledModule`] whose
//! [`ModuleGraph`] `QuickJS` links natively in C with zero runtime parsing.
//!
//! Editing one file in a 100-file automation suite only re-transpiles and
//! re-compiles that single file (~100 µs) while the other 99 hit the per-file
//! bytecode cache.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use ferrijs::ScriptError;
use ferrijs::modules::{ModuleGraph, ModuleRegistry, StagedModule};
use ferrijs::source_map::{CompiledModule, LazyMap};
use oxc::allocator::Allocator;
use oxc::ast::ast::{
  Argument, AssignmentExpression, AssignmentTarget, CallExpression, Expression, MemberExpression, ObjectPropertyKind,
  PropertyKey, Statement,
};
use oxc::ast_visit::{VisitJs, walk_js};
use oxc::codegen::{Codegen, CodegenOptions};
use oxc::parser::Parser;
use oxc::semantic::SemanticBuilder;
use oxc::span::SourceType;
use oxc::transformer::{TransformOptions, Transformer};
use oxc_resolver::{
  EnforceExtension, ResolveOptions, Resolver as OxcResolver, TsconfigDiscovery, TsconfigOptions, TsconfigReferences,
};
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{CatchResultExt, Context, Ctx, Module, Runtime as SyncRuntime, WriteOptions, WriteOptionsEndianness};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::bundle::BundlerOptions;
use crate::cache::BytecodeCache;

/// Synthetic entry id when compiling multiple entry files into one graph.
const GRAPH_MULTI_ENTRY_ID: &str = "\0ferrijs-graph-entry.js";
/// Id prefix for host-declared virtual modules.
const VIRTUAL_PREFIX: &str = "\0ferrijs-virtual:";
/// Binary magic + format version for whole-graph cache blobs (`FJSG` v1).
const GRAPH_BLOB_MAGIC: &[u8; 5] = b"FJSG\x01";
/// Header line identifying a serialized multi-file `oxc` source graph in
/// [`crate::BundledSource::code`] (used when `Bundler::bundle` runs without
/// `rolldown` and feeds into `Bundler::compile_source`, e.g. across IPC).
pub(crate) const SOURCE_GRAPH_HEADER: &str = "// ferrijs-oxc-graph-v1\n";
/// Placeholder entry id inside a serialized source graph before the receiver
/// chooses the final `module_name`.
const SERIALIZED_ENTRY_PLACEHOLDER: &str = "\0ferrijs-entry";

/// Rolldown-free multi-file TypeScript + `node_modules` compiler.
///
/// Produces a standard [`CompiledModule`] with an attached [`ModuleGraph`], so
/// [`ferrijs::Runtime::eval_module`] and [`CompiledModule::evaluate`] link and
/// execute it with zero API changes.
pub struct OxcGraphCompiler {
  options: Arc<BundlerOptions>,
  registry: Arc<ModuleRegistry>,
  cache: BytecodeCache,
}

#[derive(Debug, Clone)]
enum NodeKind {
  File(PathBuf),
  Virtual { specifier: String, source: String },
  SyntheticMultiEntry(String),
}

struct ParsedNode {
  id: String,
  kind: NodeKind,
  /// Transformed ESM JavaScript source ready for `Module::declare`, or `None`
  /// when satisfied directly from the per-file disk bytecode cache.
  js_code: Option<String>,
  /// Cached bytecode when the per-file disk cache hit.
  cached_bytecode: Option<Arc<[u8]>>,
  source_map_json: Option<String>,
  /// Raw specifiers imported by this module -> resolved target id (or external
  /// specifier if external).
  imports: Vec<(String, String, bool)>,
  /// Named exports declared by this module (used for `shim_missing_exports`).
  exported_names: FxHashSet<String>,
  /// Whether this module has `export * from ...` (so missing-export shimming
  /// defers to the star targets).
  has_star_export: bool,
  /// Specific named imports `(target_id, imported_name)` requested from local
  /// graph modules (used for `shim_missing_exports`).
  named_imports: Vec<(String, String)>,
  /// Source file path for cache stamp bookkeeping.
  cache_path: Option<PathBuf>,
}

/// Statistics returned alongside a compiled graph by [`OxcGraphCompiler::compile_with_stats`].
#[derive(Debug, Clone, Default)]
pub struct GraphCompileStats {
  pub total_modules: usize,
  pub cache_hits: usize,
  pub cache_misses: usize,
  pub resolve_ms: f64,
  pub transpile_ms: f64,
  pub bytecode_ms: f64,
}

impl OxcGraphCompiler {
  #[must_use]
  pub fn new(options: BundlerOptions, registry: Arc<ModuleRegistry>, cache: BytecodeCache) -> Self {
    Self {
      options: Arc::new(options),
      registry,
      cache,
    }
  }

  #[must_use]
  pub fn env_fingerprint(&self) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    "oxc-graph-v1".hash(&mut h);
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
    let (compiled, _stats) = self.compile_with_stats(entry_paths, cwd, module_name)?;
    Ok(compiled)
  }

  /// Like [`Self::compile`], also returning timing and per-file cache hit
  /// statistics.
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
    if entry_paths.is_empty() {
      return Err(ScriptError::internal("no entry files".to_string()));
    }
    let cwd = dunce::simplified(cwd).to_path_buf();
    let entry_paths: Vec<PathBuf> = entry_paths
      .iter()
      .map(|p| {
        let abs = if p.is_absolute() { p.clone() } else { cwd.join(p) };
        dunce::simplified(&abs).to_path_buf()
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
    let tsconfig_path: Option<PathBuf> = self.options.tsconfig.clone().or_else(|| {
      let candidate = cwd.join("tsconfig.json");
      candidate.is_file().then_some(candidate)
    });

    // Fast warm-cache path: one single compact binary blob stores the entire
    // compiled graph (entry + all staged modules + edges + per-file stamps).
    // On an unchanged run, `cache.load` validates all stamps in one pass and
    // unpacks straight from bytes (~0.3 ms even for 200+ modules).
    let whole_graph_key = crate::cache::entry_key(&format!("oxc-graph:{module_name}"), &entry_paths, &cwd, env_fp);
    if let Some(hit) = self.cache.load(whole_graph_key)
      && let Some(decoded) = decode_graph_blob(&hit.bytecode)
    {
      let total = 1 + decoded.staged.len();
      stats.total_modules = total;
      stats.cache_hits = total;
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
      return Ok((compiled, stats));
    }

    // Incremental reuse path: if a previous graph blob exists on disk, load it
    // without rejecting on whole-graph stamp mismatch and check each file's
    // individual stamp. Any unchanged file reuses its precompiled bytecode and
    // raw import list straight from memory — zero disk re-reads, zero `oxc`,
    // zero `QuickJS` compile!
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
          if let (Some(path), Some(saved_stamp)) = (rec.path, rec.stamp)
            && crate::cache::source_stamp(&path) == Some(saved_stamp)
          {
            map.insert(
              rec.id,
              PrevCachedNode {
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

    let resolver = build_resolver(&self.options, &cwd);
    let t_resolve_start = Instant::now();
    let mut transpile_secs = 0.0f64;

    // Determine entry node.
    let (entry_id, entry_kind) = if entry_paths.len() == 1 {
      (module_name.to_string(), NodeKind::File(entry_paths[0].clone()))
    } else {
      use std::fmt::Write as _;
      let mut src = String::new();
      for p in &entry_paths {
        let _ = writeln!(
          src,
          "import {};",
          serde_json::to_string(&p.to_string_lossy()).unwrap_or_else(|_| String::from("\"\""))
        );
      }
      (module_name.to_string(), NodeKind::SyntheticMultiEntry(src))
    };

    let mut frontier: Vec<(String, NodeKind)> = vec![(entry_id.clone(), entry_kind)];
    let mut visited: FxHashSet<String> = FxHashSet::default();
    visited.insert(entry_id.clone());
    let mut nodes: Vec<ParsedNode> = Vec::new();
    let mut id_to_idx: FxHashMap<String, usize> = FxHashMap::default();
    let mut edges: Vec<((String, String), String)> = Vec::new();
    let max_threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);

    // Parallel wave-by-wave BFS: small waves run inline with zero thread
    // overhead; wider waves fan out file reads + `oxc` transpile + `oxc_resolver`
    // across CPU cores, then merge deterministically in frontier order.
    while !frontier.is_empty() {
      let wave = std::mem::take(&mut frontier);
      let wave_t0 = Instant::now();
      let wave_results: Vec<WaveItemResult> = if wave.len() <= 4 || max_threads <= 1 {
        let mut out = Vec::with_capacity(wave.len());
        for (id, kind) in wave {
          out.push(self.process_wave_item(&id, kind, &cwd, &resolver, &prev_modules)?);
        }
        out
      } else {
        let workers = wave.len().div_ceil(4).min(max_threads);
        let chunk_size = wave.len().div_ceil(workers);
        std::thread::scope(|scope| {
          let mut handles = Vec::with_capacity(workers);
          for chunk in wave.chunks(chunk_size) {
            let resolver_ref = &resolver;
            let cwd_ref = &cwd;
            let prev_ref = &prev_modules;
            handles.push(scope.spawn(move || {
              let mut part = Vec::with_capacity(chunk.len());
              for (id, kind) in chunk {
                part.push(self.process_wave_item(id, kind.clone(), cwd_ref, resolver_ref, prev_ref)?);
              }
              Ok::<_, ScriptError>(part)
            }));
          }
          let mut merged = Vec::with_capacity(wave.len());
          for handle in handles {
            let part = handle
              .join()
              .map_err(|_| ScriptError::internal("oxc transpile worker panicked"))??;
            merged.extend(part);
          }
          Ok::<_, ScriptError>(merged)
        })?
      };
      let wave_wall = wave_t0.elapsed().as_secs_f64();
      let wave_any_miss = wave_results.iter().any(|r| !r.cache_hit);
      if wave_any_miss {
        transpile_secs += wave_wall;
      }

      for item in wave_results {
        if item.cache_hit {
          stats.cache_hits += 1;
        } else {
          stats.cache_misses += 1;
        }
        let id = item.node.id.clone();
        for (raw_spec, target) in item.resolved_targets {
          match target {
            ResolvedTarget::File(path) => {
              let target_id = path.to_string_lossy().into_owned();
              edges.push(((id.clone(), raw_spec), target_id.clone()));
              if visited.insert(target_id.clone()) {
                frontier.push((target_id, NodeKind::File(path)));
              }
            },
            ResolvedTarget::Virtual { specifier, source } => {
              let target_id = format!("{VIRTUAL_PREFIX}{specifier}");
              edges.push(((id.clone(), raw_spec), target_id.clone()));
              if visited.insert(target_id.clone()) {
                frontier.push((target_id, NodeKind::Virtual { specifier, source }));
              }
            },
            ResolvedTarget::External(_) | ResolvedTarget::CjsBuiltin(_) => {},
          }
        }
        let idx = nodes.len();
        id_to_idx.insert(id, idx);
        nodes.push(item.node);
      }
    }

    let total_walk_secs = t_resolve_start.elapsed().as_secs_f64();
    stats.resolve_ms = (total_walk_secs - transpile_secs).max(0.0) * 1000.0;
    stats.transpile_ms = transpile_secs * 1000.0;
    stats.total_modules = nodes.len();

    // Optional `shim_missing_exports`: append `export var <name> = undefined;`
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
          for name in names {
            if is_valid_js_ident(&name) {
              code.push_str("\nexport var ");
              code.push_str(&name);
              code.push_str(" = undefined;");
              target.exported_names.insert(name);
            }
          }
        }
      }
    }

    // Compile every cache-miss module to QuickJS bytecode in parallel across
    // cores using minimal synchronous `Context::custom::<(Eval,)>` runtimes
    // (no async overhead, no O(N^2) single-context `loaded_modules` buildup).
    let t_bc = Instant::now();
    let mut compiled_bytecodes: Vec<Option<Arc<[u8]>>> = nodes.iter().map(|n| n.cached_bytecode.clone()).collect();

    let to_compile: Vec<(usize, String, String)> = nodes
      .iter()
      .enumerate()
      .filter_map(|(idx, node)| {
        if node.cached_bytecode.is_some() {
          return None;
        }
        let code = node.js_code.clone()?;
        Some((idx, node.id.clone(), code))
      })
      .collect();

    if !to_compile.is_empty() {
      let stub_specs: Arc<FxHashSet<String>> = {
        let mut set = FxHashSet::default();
        for ext in &self.options.externals {
          set.insert(ext.clone());
        }
        for node in &nodes {
          set.insert(node.id.clone());
          for (raw, target, _) in &node.imports {
            set.insert(raw.clone());
            set.insert(target.clone());
          }
        }
        Arc::new(set)
      };

      // Only spawn worker threads when there are enough modules to amortize
      // thread/context creation; chunk size ~16 keeps `loaded_modules` tiny.
      let workers = if to_compile.len() <= 12 {
        1
      } else {
        to_compile.len().div_ceil(16).min(max_threads)
      };
      let chunk_size = to_compile.len().div_ceil(workers);
      let written: Vec<(usize, Vec<u8>)> = if workers == 1 {
        compile_batch_sync(&self.registry, &stub_specs, &to_compile)?
      } else {
        std::thread::scope(|scope| {
          let mut handles = Vec::with_capacity(workers);
          for chunk in to_compile.chunks(chunk_size) {
            let reg = &self.registry;
            let specs = &stub_specs;
            handles.push(scope.spawn(move || compile_batch_sync(reg, specs, chunk)));
          }
          let mut merged = Vec::with_capacity(to_compile.len());
          for handle in handles {
            let part = handle
              .join()
              .map_err(|_| ScriptError::internal("oxc bytecode worker panicked"))??;
            merged.extend(part);
          }
          Ok::<_, ScriptError>(merged)
        })?
      };

      for (idx, bytes) in written {
        compiled_bytecodes[idx] = Some(Arc::from(bytes.into_boxed_slice()));
      }
    }
    stats.bytecode_ms = t_bc.elapsed().as_secs_f64() * 1000.0;

    // Assemble the `CompiledModule` (entry is index 0; remaining nodes become
    // staged dependencies in `ModuleGraph`).
    let entry_bc = compiled_bytecodes[0]
      .take()
      .ok_or_else(|| ScriptError::internal("missing entry bytecode"))?;
    let entry_map = LazyMap::from_json(nodes[0].source_map_json.as_deref());

    let mut staged_modules = Vec::with_capacity(nodes.len().saturating_sub(1));
    let mut all_file_inputs: Vec<PathBuf> = Vec::with_capacity(nodes.len() + 1);
    for idx in 0..nodes.len() {
      if let Some(p) = &nodes[idx].cache_path {
        all_file_inputs.push(p.clone());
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

    // Persist ONE single compact binary graph blob to disk when cache is enabled.
    if self.cache.is_enabled() {
      let tsconfig_stamped = tsconfig_path
        .as_ref()
        .and_then(|p| Some((p.clone(), crate::cache::source_stamp(p)?)));
      if let Some((p, _)) = &tsconfig_stamped {
        all_file_inputs.push(p.clone());
      }
      let blob = encode_graph_blob(
        tsconfig_stamped.as_ref(),
        &nodes[0],
        &entry_bc,
        &nodes[1..],
        &staged_modules,
        &edges,
      );
      let inputs = crate::cache::input_set(&entry_paths, &all_file_inputs);
      self.cache.store(
        whole_graph_key,
        &blob,
        module_name,
        nodes[0].source_map_json.as_deref(),
        None,
        &inputs,
      );
    }

    let mut compiled = CompiledModule::single(entry_id, entry_bc, entry_map, Some(cwd));
    if !staged_modules.is_empty() || !edges.is_empty() {
      compiled = compiled.with_graph(Arc::new(ModuleGraph::new(staged_modules, edges)));
    }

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
    let cwd = dunce::simplified(cwd).to_path_buf();
    let entry_paths: Vec<PathBuf> = entry_paths
      .iter()
      .map(|p| {
        let abs = if p.is_absolute() { p.clone() } else { cwd.join(p) };
        dunce::simplified(&abs).to_path_buf()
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
    let tsconfig_path: Option<PathBuf> = self.options.tsconfig.clone().or_else(|| {
      let candidate = cwd.join("tsconfig.json");
      candidate.is_file().then_some(candidate)
    });

    let resolver = build_resolver(&self.options, &cwd);
    let empty_prev: FxHashMap<String, PrevCachedNode> = FxHashMap::default();
    let entry_id = SERIALIZED_ENTRY_PLACEHOLDER.to_string();
    let entry_kind = if entry_paths.len() == 1 {
      NodeKind::File(entry_paths[0].clone())
    } else {
      use std::fmt::Write as _;
      let mut src = String::new();
      for p in &entry_paths {
        let _ = writeln!(
          src,
          "import {};",
          serde_json::to_string(&p.to_string_lossy()).unwrap_or_else(|_| String::from("\"\""))
        );
      }
      NodeKind::SyntheticMultiEntry(src)
    };

    let mut frontier: Vec<(String, NodeKind)> = vec![(entry_id.clone(), entry_kind)];
    let mut visited: FxHashSet<String> = FxHashSet::default();
    visited.insert(entry_id);
    let mut nodes: Vec<ParsedNode> = Vec::new();
    let mut id_to_idx: FxHashMap<String, usize> = FxHashMap::default();
    let mut edges: Vec<(String, String, String)> = Vec::new();
    let max_threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);

    while !frontier.is_empty() {
      let wave = std::mem::take(&mut frontier);
      let wave_results: Vec<WaveItemResult> = if wave.len() <= 4 || max_threads <= 1 {
        let mut out = Vec::with_capacity(wave.len());
        for (id, kind) in wave {
          out.push(self.process_wave_item(&id, kind, &cwd, &resolver, &empty_prev)?);
        }
        out
      } else {
        let workers = wave.len().div_ceil(4).min(max_threads);
        let chunk_size = wave.len().div_ceil(workers);
        std::thread::scope(|scope| {
          let mut handles = Vec::with_capacity(workers);
          for chunk in wave.chunks(chunk_size) {
            let resolver_ref = &resolver;
            let cwd_ref = &cwd;
            let prev_ref = &empty_prev;
            handles.push(scope.spawn(move || {
              let mut part = Vec::with_capacity(chunk.len());
              for (id, kind) in chunk {
                part.push(self.process_wave_item(id, kind.clone(), cwd_ref, resolver_ref, prev_ref)?);
              }
              Ok::<_, ScriptError>(part)
            }));
          }
          let mut merged = Vec::with_capacity(wave.len());
          for handle in handles {
            let part = handle
              .join()
              .map_err(|_| ScriptError::internal("oxc transpile worker panicked"))??;
            merged.extend(part);
          }
          Ok::<_, ScriptError>(merged)
        })?
      };
      for item in wave_results {
        let id = item.node.id.clone();
        for (raw_spec, target) in item.resolved_targets {
          match target {
            ResolvedTarget::File(path) => {
              let target_id = path.to_string_lossy().into_owned();
              edges.push((id.clone(), raw_spec, target_id.clone()));
              if visited.insert(target_id.clone()) {
                frontier.push((target_id, NodeKind::File(path)));
              }
            },
            ResolvedTarget::Virtual { specifier, source } => {
              let target_id = format!("{VIRTUAL_PREFIX}{specifier}");
              edges.push((id.clone(), raw_spec, target_id.clone()));
              if visited.insert(target_id.clone()) {
                frontier.push((target_id, NodeKind::Virtual { specifier, source }));
              }
            },
            ResolvedTarget::External(_) | ResolvedTarget::CjsBuiltin(_) => {},
          }
        }
        let idx = nodes.len();
        id_to_idx.insert(id, idx);
        nodes.push(item.node);
      }
    }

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
          for name in names {
            if is_valid_js_ident(&name) {
              code.push_str("\nexport var ");
              code.push_str(&name);
              code.push_str(" = undefined;");
              target.exported_names.insert(name);
            }
          }
        }
      }
    }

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
    let envelope = SerializedSourceGraph {
      cwd: Some(cwd.to_string_lossy().into_owned()),
      entry_js,
      entry_map: entry_map.clone(),
      staged,
      edges,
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
    let mut to_compile: Vec<(usize, String, String)> = Vec::with_capacity(1 + envelope.staged.len());
    to_compile.push((0, module_name.to_string(), envelope.entry_js));
    for (i, m) in envelope.staged.iter().enumerate() {
      to_compile.push((i + 1, m.id.clone(), m.js.clone()));
    }
    let mut stub_specs = FxHashSet::default();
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
    let stub_specs = Arc::new(stub_specs);
    let max_threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let workers = if to_compile.len() <= 12 {
      1
    } else {
      to_compile.len().div_ceil(16).min(max_threads)
    };
    let chunk_size = to_compile.len().div_ceil(workers);
    let written = if workers == 1 {
      compile_batch_sync(&self.registry, &stub_specs, &to_compile)?
    } else {
      std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for chunk in to_compile.chunks(chunk_size) {
          let reg = &self.registry;
          let specs = &stub_specs;
          handles.push(scope.spawn(move || compile_batch_sync(reg, specs, chunk)));
        }
        let mut merged = Vec::with_capacity(to_compile.len());
        for handle in handles {
          let part = handle
            .join()
            .map_err(|_| ScriptError::internal("oxc bytecode worker panicked"))??;
          merged.extend(part);
        }
        Ok::<_, ScriptError>(merged)
      })?
    };

    let mut bytecodes: Vec<Option<Arc<[u8]>>> = vec![None; to_compile.len()];
    for (idx, bytes) in written {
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

  fn process_wave_item(
    &self,
    id: &str,
    kind: NodeKind,
    cwd: &Path,
    resolver: &OxcResolver,
    prev_modules: &FxHashMap<String, PrevCachedNode>,
  ) -> Result<WaveItemResult, ScriptError> {
    let (mut node, cache_hit) = parse_and_transpile_node(id.to_string(), kind, cwd, prev_modules)?;

    let (importer_file, base_dir) = match &node.kind {
      NodeKind::File(p) => (Some(p.clone()), p.parent().unwrap_or(cwd).to_path_buf()),
      NodeKind::Virtual { .. } | NodeKind::SyntheticMultiEntry(_) => (None, cwd.to_path_buf()),
    };

    let mut resolved_imports = Vec::with_capacity(node.imports.len());
    let mut resolved_named = Vec::with_capacity(node.named_imports.len());
    let mut resolved_targets = Vec::with_capacity(node.imports.len());
    let mut spec_to_target: FxHashMap<String, (String, bool)> = FxHashMap::default();

    for (raw_spec, _, _is_cjs_req) in &node.imports {
      if let Some((target, is_ext)) = spec_to_target.get(raw_spec) {
        resolved_imports.push((raw_spec.clone(), target.clone(), *is_ext));
        continue;
      }
      let target = self.resolve_specifier(resolver, importer_file.as_deref(), &base_dir, raw_spec, id)?;
      match &target {
        ResolvedTarget::External(ext_spec) | ResolvedTarget::CjsBuiltin(ext_spec) => {
          spec_to_target.insert(raw_spec.clone(), (ext_spec.clone(), true));
          resolved_imports.push((raw_spec.clone(), ext_spec.clone(), true));
        },
        ResolvedTarget::File(path) => {
          let target_id = path.to_string_lossy().into_owned();
          spec_to_target.insert(raw_spec.clone(), (target_id.clone(), false));
          resolved_imports.push((raw_spec.clone(), target_id, false));
          resolved_targets.push((raw_spec.clone(), target));
        },
        ResolvedTarget::Virtual { specifier, .. } => {
          let target_id = format!("{VIRTUAL_PREFIX}{specifier}");
          spec_to_target.insert(raw_spec.clone(), (target_id.clone(), false));
          resolved_imports.push((raw_spec.clone(), target_id, false));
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
    resolver: &OxcResolver,
    importer_file: Option<&Path>,
    base_dir: &Path,
    specifier: &str,
    importer_id: &str,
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
      let simplified = dunce::simplified(target).to_path_buf();
      return Ok(ResolvedTarget::File(simplified));
    }
    // Native addon `.node` files stay external for runtime `require()` / dlopen.
    if Path::new(specifier)
      .extension()
      .is_some_and(|ext| ext.eq_ignore_ascii_case("node"))
    {
      return Ok(ResolvedTarget::External(specifier.to_string()));
    }
    let outcome = match importer_file {
      Some(file) => resolver.resolve_file(file, specifier),
      None => resolver.resolve(base_dir, specifier),
    };
    match outcome {
      Ok(resolution) => {
        let path = dunce::simplified(resolution.path()).to_path_buf();
        if path.extension().and_then(|e| e.to_str()) == Some("node") {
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

#[derive(serde::Serialize, serde::Deserialize)]
struct SerializedStagedSource {
  id: String,
  js: String,
  map: Option<String>,
}

fn parse_and_transpile_node(
  id: String,
  kind: NodeKind,
  cwd: &Path,
  prev_modules: &FxHashMap<String, PrevCachedNode>,
) -> Result<(ParsedNode, bool), ScriptError> {
  match kind {
    NodeKind::File(path) => {
      if let Some(prev) = prev_modules.get(&id)
        && prev.path == path
      {
        return Ok((
          ParsedNode {
            id,
            kind: NodeKind::File(path.clone()),
            js_code: None,
            cached_bytecode: Some(Arc::clone(&prev.bytecode)),
            source_map_json: prev.source_map_json.clone(),
            imports: prev
              .imports
              .iter()
              .map(|(raw, cjs)| (raw.clone(), String::new(), *cjs))
              .collect(),
            exported_names: FxHashSet::default(),
            has_star_export: true,
            named_imports: Vec::new(),
            cache_path: Some(path),
          },
          true,
        ));
      }
      let raw_source = std::fs::read_to_string(&path)
        .map_err(|e| ScriptError::internal(format!("failed to read `{}`: {e}", path.display())))?;
      let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
      if ext.eq_ignore_ascii_case("json") {
        return Ok((
          ParsedNode {
            id,
            kind: NodeKind::File(path.clone()),
            js_code: Some(format!("export default {raw_source};\n")),
            cached_bytecode: None,
            source_map_json: None,
            imports: Vec::new(),
            exported_names: FxHashSet::from_iter([String::from("default")]),
            has_star_export: false,
            named_imports: Vec::new(),
            cache_path: Some(path),
          },
          false,
        ));
      }
      if is_empty_asset_ext(ext) {
        return Ok((
          ParsedNode {
            id,
            kind: NodeKind::File(path.clone()),
            js_code: Some("export {};\n".to_string()),
            cached_bytecode: None,
            source_map_json: None,
            imports: Vec::new(),
            exported_names: FxHashSet::default(),
            has_star_export: false,
            named_imports: Vec::new(),
            cache_path: Some(path),
          },
          false,
        ));
      }
      if is_text_asset_ext(ext) {
        let escaped = serde_json::to_string(&raw_source).unwrap_or_else(|_| "\"\"".to_string());
        return Ok((
          ParsedNode {
            id,
            kind: NodeKind::File(path.clone()),
            js_code: Some(format!("export default {escaped};\n")),
            cached_bytecode: None,
            source_map_json: None,
            imports: Vec::new(),
            exported_names: FxHashSet::from_iter([String::from("default")]),
            has_star_export: false,
            named_imports: Vec::new(),
            cache_path: Some(path),
          },
          false,
        ));
      }

      let map_path = path.strip_prefix(cwd).unwrap_or(&path).to_path_buf();
      let node = transpile_module_source(
        id,
        NodeKind::File(path.clone()),
        &raw_source,
        &path,
        Some(map_path),
        Some(path.clone()),
      )?;
      Ok((node, false))
    },
    NodeKind::Virtual { specifier, source } => {
      let fake_path = PathBuf::from(format!("{specifier}.ts"));
      let raw = source.clone();
      let node = transpile_module_source(
        id,
        NodeKind::Virtual { specifier, source },
        &raw,
        &fake_path,
        None,
        None,
      )?;
      Ok((node, false))
    },
    NodeKind::SyntheticMultiEntry(source) => {
      let fake_path = PathBuf::from(GRAPH_MULTI_ENTRY_ID);
      let raw = source.clone();
      let node = transpile_module_source(id, NodeKind::SyntheticMultiEntry(source), &raw, &fake_path, None, None)?;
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

struct WaveItemResult {
  node: ParsedNode,
  resolved_targets: Vec<(String, ResolvedTarget)>,
  cache_hit: bool,
}

struct PrevCachedNode {
  path: PathBuf,
  #[allow(dead_code)] // Retained for diagnostics and future multi-stamp verification.
  stamp: u64,
  bytecode: Arc<[u8]>,
  source_map_json: Option<String>,
  imports: Vec<(String, bool)>,
}

struct DecodedModuleRecord {
  id: String,
  path: Option<PathBuf>,
  stamp: Option<u64>,
  bytecode: Vec<u8>,
  source_map_json: Option<String>,
  imports: Vec<(String, bool)>,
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
  match &node.cache_path {
    Some(p) => {
      if let Some(stamp) = crate::cache::source_stamp(p) {
        buf.push(1);
        put_str(buf, &p.to_string_lossy());
        buf.extend_from_slice(&stamp.to_le_bytes());
      } else {
        buf.push(0);
      }
    },
    None => buf.push(0),
  }
  put_bytes(buf, bytecode);
  put_opt_str(buf, node.source_map_json.as_deref());
  put_u32(buf, node.imports.len());
  for (raw, _, is_cjs) in &node.imports {
    put_str(buf, raw);
    buf.push(u8::from(*is_cjs));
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
    entry_bc.len() + staged_modules.iter().map(|m| m.bytecode.len() + 128).sum::<usize>() + edges.len() * 64 + 256;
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
    let bytecode = self.bytes()?.to_vec();
    let source_map_json = self.opt_string().ok()?;
    let n_imports = self.u32()?;
    let mut imports = Vec::with_capacity(n_imports);
    for _ in 0..n_imports {
      let raw = self.string()?;
      let is_cjs = self.u8()? != 0;
      imports.push((raw, is_cjs));
    }
    Some(DecodedModuleRecord {
      id,
      path,
      stamp,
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
  let tsconfig = match r.u8()? {
    0 => None,
    _ => Some((PathBuf::from(r.string()?), r.u64()?)),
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

fn compile_batch_sync(
  registry: &Arc<ModuleRegistry>,
  stub_specs: &Arc<FxHashSet<String>>,
  batch: &[(usize, String, String)],
) -> Result<Vec<(usize, Vec<u8>)>, ScriptError> {
  let runtime = SyncRuntime::new().map_err(|e| ScriptError::internal(format!("bytecode runtime: {e}")))?;
  let (native_resolver, native_loader) = registry.loader();
  let stubs = CompileTimeStubs {
    allowed: Arc::clone(stub_specs),
  };
  runtime.set_loader((native_resolver, stubs.clone()), (native_loader, stubs));
  let ctx = Context::custom::<(
    rquickjs::context::intrinsic::Eval,
    rquickjs::context::intrinsic::RegExpCompiler,
  )>(&runtime)
  .map_err(|e| ScriptError::internal(format!("bytecode context: {e}")))?;
  ctx.with(|ctx| {
    let mut out = Vec::with_capacity(batch.len());
    for (idx, name, code) in batch {
      let module = Module::declare(ctx.clone(), name.as_bytes(), code.as_bytes())
        .catch(&ctx)
        .map_err(|e| ScriptError::from_caught_unmapped(e, name, 0))?;
      let bytes = module
        .write(WriteOptions {
          endianness: WriteOptionsEndianness::Native,
          ..Default::default()
        })
        .map_err(|e| ScriptError::internal(format!("module write `{name}`: {e}")))?;
      out.push((*idx, bytes));
    }
    Ok(out)
  })
}

enum ResolvedTarget {
  External(String),
  File(PathBuf),
  Virtual { specifier: String, source: String },
  CjsBuiltin(String),
}

fn build_resolver(options: &BundlerOptions, cwd: &Path) -> OxcResolver {
  let tsconfig = Some(match &options.tsconfig {
    Some(path) => TsconfigDiscovery::Manual(TsconfigOptions {
      config_file: path.clone(),
      references: TsconfigReferences::Auto,
    }),
    None => TsconfigDiscovery::Auto,
  });
  let mut condition_names = vec![
    "import".to_string(),
    "module".to_string(),
    "node".to_string(),
    "default".to_string(),
  ];
  for c in &options.conditions {
    if !condition_names.contains(c) {
      condition_names.push(c.clone());
    }
  }
  OxcResolver::new(ResolveOptions {
    cwd: Some(cwd.to_path_buf()),
    tsconfig,
    condition_names,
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
    ],
    extension_alias: vec![
      (".js".into(), vec![".ts".into(), ".tsx".into(), ".js".into()]),
      (".mjs".into(), vec![".mts".into(), ".mjs".into()]),
      (".cjs".into(), vec![".cts".into(), ".cjs".into()]),
      (".jsx".into(), vec![".tsx".into(), ".jsx".into()]),
    ],
    ..ResolveOptions::default()
  })
}

fn transpile_module_source(
  id: String,
  kind: NodeKind,
  source: &str,
  path: &Path,
  source_map_path: Option<PathBuf>,
  cache_path: Option<PathBuf>,
) -> Result<ParsedNode, ScriptError> {
  let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("ts");
  let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());

  let allocator = Allocator::default();
  let parsed = Parser::new(&allocator, source, source_type).parse();
  if !parsed.diagnostics.is_empty() {
    let msgs: Vec<String> = parsed.diagnostics.iter().map(ToString::to_string).collect();
    return Err(ScriptError::internal(format!(
      "oxc parse `{}`: {}",
      path.display(),
      msgs.join("; ")
    )));
  }

  let has_esm = parsed.module_record.has_module_syntax;
  let mut program = parsed.program;

  // Rewrite `import.meta.{url,filename,dirname}` and free `__dirname`/`__filename`
  // for real files, matching the rolldown plugin.
  if matches!(kind, NodeKind::File(_)) {
    crate::import_meta::rewrite(&mut program, &allocator, path);
  }

  let semantic = SemanticBuilder::new()
    .with_excess_capacity(2.0)
    .with_enum_eval(true)
    .build(&program);
  if !semantic.diagnostics.is_empty() {
    let msgs: Vec<String> = semantic.diagnostics.iter().map(ToString::to_string).collect();
    return Err(ScriptError::internal(format!(
      "oxc semantic `{}`: {}",
      path.display(),
      msgs.join("; ")
    )));
  }
  let scoping = semantic.semantic.into_scoping();
  let transform_options = TransformOptions::default();
  let transformed = Transformer::new(&allocator, path, &transform_options).build_with_scoping(scoping, &mut program);
  if !transformed.diagnostics.is_empty() {
    let msgs: Vec<String> = transformed.diagnostics.iter().map(ToString::to_string).collect();
    return Err(ScriptError::internal(format!(
      "oxc transform `{}`: {}",
      path.display(),
      msgs.join("; ")
    )));
  }

  // Inspect post-transform AST for CommonJS usage (`require(...)`, `exports`,
  // `module.exports`) and post-strip ESM imports/exports (so `import type` and
  // `export type` already erased by the TS transformer are NOT treated as
  // runtime imports!).
  let mut cjs_scan = CjsScanner::default();
  cjs_scan.visit_program(&program);

  let is_cjs_ext = matches!(ext, "cjs" | "cts");
  let is_cjs = is_cjs_ext || (!has_esm && (cjs_scan.uses_module_exports || !cjs_scan.requires.is_empty()));

  let codegen_options = CodegenOptions {
    source_map_path,
    ..CodegenOptions::default()
  };
  let generated = Codegen::new().with_options(codegen_options).build(&program);
  let source_map_json = generated.map.map(|m| m.to_json_string());

  if is_cjs {
    return Ok(wrap_cjs_as_esm(
      id,
      kind,
      &generated.code,
      source_map_json,
      cjs_scan,
      cache_path,
    ));
  }

  // Re-collect runtime ESM imports & exports from the transformed program so
  // stripped TS `import type` / `export type` never trigger runtime loads!
  let esm_info = collect_runtime_esm(&program);
  let imports = esm_info
    .specifiers
    .into_iter()
    .map(|spec| (spec, String::new(), false))
    .collect();

  Ok(ParsedNode {
    id,
    kind,
    js_code: Some(generated.code),
    cached_bytecode: None,
    source_map_json,
    imports,
    exported_names: esm_info.exported_names,
    has_star_export: esm_info.has_star_export,
    named_imports: esm_info.named_imports,
    cache_path,
  })
}

/// Wrap a CommonJS module body into an ES module that statically imports all
/// literal `require("...")` targets and exposes both `export default` and any
/// statically detected named exports (`exports.foo = ...`).
fn wrap_cjs_as_esm(
  id: String,
  kind: NodeKind,
  body: &str,
  source_map_json: Option<String>,
  scan: CjsScanner,
  cache_path: Option<PathBuf>,
) -> ParsedNode {
  use std::fmt::Write as _;

  let mut out = String::with_capacity(body.len() + 256);
  let mut imports = Vec::new();
  let mut unique_reqs: Vec<String> = Vec::new();
  for req in scan.requires {
    if !unique_reqs.contains(&req) {
      unique_reqs.push(req);
    }
  }

  for (i, req) in unique_reqs.iter().enumerate() {
    let lit = serde_json::to_string(req).unwrap_or_else(|_| "\"\"".to_string());
    let _ = writeln!(out, "import * as __cjs_dep_{i} from {lit};");
    imports.push((req.clone(), String::new(), true));
  }
  out.push_str("const __cjs_deps = Object.create(null);\n");
  for (i, req) in unique_reqs.iter().enumerate() {
    let lit = serde_json::to_string(req).unwrap_or_else(|_| "\"\"".to_string());
    let _ = writeln!(
      out,
      "__cjs_deps[{lit}] = ('default' in __cjs_dep_{i} && Object.keys(__cjs_dep_{i}).length === 1) ? __cjs_dep_{i}.default : __cjs_dep_{i};"
    );
  }
  out.push_str(
    "const module = { exports: {} };\n\
     const exports = module.exports;\n\
     const require = (spec) => {\n\
       if (spec in __cjs_deps) return __cjs_deps[spec];\n\
       if (typeof globalThis.require === 'function') return globalThis.require(spec);\n\
       throw new Error('Cannot find module ' + spec);\n\
     };\n\
     (function(exports, require, module) {\n",
  );
  out.push_str(body);
  out.push_str("\n})(exports, require, module);\nexport default module.exports;\n");

  let mut exported_names = FxHashSet::from_iter([String::from("default")]);
  for name in scan.named_cjs_exports {
    if name != "default" && is_valid_js_ident(&name) && exported_names.insert(name.clone()) {
      let _ = writeln!(out, "export const {name} = module.exports?.{name};");
    }
  }

  ParsedNode {
    id,
    kind,
    js_code: Some(out),
    cached_bytecode: None,
    source_map_json,
    imports,
    exported_names,
    has_star_export: false,
    named_imports: Vec::new(),
    cache_path,
  }
}

#[derive(Default)]
struct CjsScanner {
  requires: Vec<String>,
  uses_module_exports: bool,
  named_cjs_exports: Vec<String>,
}

impl<'a> VisitJs<'a> for CjsScanner {
  fn visit_call_expression(&mut self, expr: &CallExpression<'a>) {
    if let Expression::Identifier(ident) = &expr.callee
      && ident.name.as_str() == "require"
      && let Some(Argument::StringLiteral(lit)) = expr.arguments.first()
      && let Some(spec) = lit.value.as_str()
    {
      self.requires.push(spec.to_string());
    }
    walk_js::walk_call_expression(self, expr);
  }

  fn visit_assignment_expression(&mut self, expr: &AssignmentExpression<'a>) {
    if let AssignmentTarget::StaticMemberExpression(member) = &expr.left
      && let Expression::Identifier(ident) = &member.object
      && ident.name.as_str() == "module"
      && member.property.name.as_str() == "exports"
    {
      self.uses_module_exports = true;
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

fn collect_runtime_esm(program: &oxc::ast::ast::Program<'_>) -> RuntimeEsmInfo {
  let mut specifiers = Vec::new();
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
        if decl.import_kind.is_type() {
          continue;
        }
        let Some(spec) = decl.source.value.as_str() else {
          continue;
        };
        push_spec(spec);
        if let Some(specs) = &decl.specifiers {
          for item in specs {
            match item {
              oxc::ast::ast::ImportDeclarationSpecifier::ImportSpecifier(s) if !s.import_kind.is_type() => {
                if let Some(name) = export_name_str(&s.imported) {
                  named_imports.push((spec.to_string(), name));
                }
              },
              oxc::ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                named_imports.push((spec.to_string(), "default".to_string()));
              },
              _ => {},
            }
          }
        }
      },
      Statement::ExportFromDeclaration(decl) => {
        if decl.export_kind.is_type() {
          continue;
        }
        let Some(spec) = decl.source.value.as_str() else {
          continue;
        };
        push_spec(spec);
        for s in &decl.specifiers {
          if !s.export_kind.is_type() {
            if let Some(local) = export_name_str(&s.local) {
              named_imports.push((spec.to_string(), local));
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
        collect_decl_names(&decl.declaration, &mut exported_names);
      },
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
    exported_names,
    has_star_export,
    named_imports,
  }
}

fn collect_decl_names(decl: &oxc::ast::ast::Declaration<'_>, out: &mut FxHashSet<String>) {
  use oxc::ast::ast::{BindingPattern, Declaration};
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
        for elem in arr.elements.iter().flatten() {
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
