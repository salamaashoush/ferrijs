//! Multi-file TypeScript, JavaScript, and `node_modules` graph compilation to
//! `QuickJS` bytecode via `oxc` + `oxc_resolver`.
//!
//! [`Bundler`] resolves the import graph (supporting `tsconfig.json` `paths`,
//! `package.json` `exports`/`imports`/`main`/`module`, ESM and CommonJS
//! `node_modules`, aliases, virtual modules, and asset imports), transpiles
//! each TypeScript/JSX/CJS module with `oxc`, compiles modules to `QuickJS`
//! bytecode in parallel across CPU cores, and persists the result in a compact
//! binary [`BytecodeCache`] with per-file incremental rebuild reuse.
//!
//! Native modules served by the host's [`ModuleRegistry`] stay external:
//! bare specifiers like `node:fs` remain intact in the bytecode and re-link
//! against whatever realm loads the [`CompiledModule`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use ferrijs::ScriptError;
use ferrijs::modules::ModuleRegistry;
use ferrijs::source_map::{CompiledModule, LazyMap};
use rquickjs::{CatchResultExt, Context, Module, Runtime as SyncRuntime, WriteOptions, WriteOptionsEndianness};

use crate::cache::BytecodeCache;

/// How a module graph resolves: shim aliases, inline virtual modules,
/// module resolution controls, and `tsconfig.json` selection.
#[derive(Debug, Clone)]
pub struct BundlerOptions {
  /// `specifier -> absolute shim file path`. The shim is transpiled like any
  /// other source (so `.ts` works) and tracked in the cache's input set.
  pub alias: Vec<(String, PathBuf)>,
  /// `specifier -> inline ES-module source` (never touches the filesystem).
  pub virtual_modules: Vec<(String, String)>,
  /// `exports`/`imports` condition names presented besides `import`, `module` and `default`
  /// for an `import`, or `require` and `default` for a `require`.
  pub conditions: Vec<String>,
  /// `package.json` fields consulted when no `exports` entry matches.
  /// Defaults to `["module", "main"]`.
  pub main_fields: Vec<String>,
  /// `package.json` field paths holding a legacy path-remapping object.
  pub alias_fields: Vec<Vec<String>>,
  /// The tsconfig whose `paths` / `baseUrl` govern resolution. `None` leaves
  /// per-module upward `tsconfig.json` discovery enabled; `Some(path)` pins
  /// one file for the whole graph (e.g., `tsconfig.test.json`).
  pub tsconfig: Option<PathBuf>,
  /// Specifiers to keep external beyond the registry's own: a host that
  /// serves modules of its own at load time (such as a package provider
  /// evaluated under a specifier) names them here so imports re-link against
  /// that provider instead of loading a second copy.
  pub externals: Vec<String>,
  /// Bind an import of a name the target module does not export to
  /// `undefined` instead of failing linking. A TypeScript file that
  /// re-exports a type with plain `export { T } from` relies on this.
  pub shim_missing_exports: bool,
  /// Compile each module with only the exports its importers in this graph name,
  /// skipping the rest of a pure barrel. Turn it off when several graphs share one
  /// realm: `QuickJS` links a module by name, so the first copy loaded serves every
  /// graph, including one that needed an export it dropped.
  pub prune_unused_exports: bool,
  /// The runtime exports of host-served externals, by specifier. Under
  /// `shim_missing_exports`, an import of a name its external does not export binds
  /// `undefined` instead of failing to link, as it does for a module in the graph.
  /// An external left out here is linked as written.
  pub external_exports: Vec<(String, Vec<String>)>,
}

impl Default for BundlerOptions {
  fn default() -> Self {
    Self {
      alias: Vec::new(),
      virtual_modules: Vec::new(),
      conditions: Vec::new(),
      main_fields: vec!["module".to_string(), "main".to_string()],
      alias_fields: Vec::new(),
      tsconfig: None,
      externals: Vec::new(),
      shim_missing_exports: false,
      prune_unused_exports: true,
      external_exports: Vec::new(),
    }
  }
}

impl BundlerOptions {
  /// Add a shim: `specifier` resolves to `target`, a file transpiled like any
  /// other source. A relative target is resolved against `base`.
  #[must_use]
  pub fn alias(mut self, specifier: impl Into<String>, target: impl AsRef<Path>, base: &Path) -> Self {
    let p = target.as_ref();
    let abs = if p.is_absolute() { p.to_path_buf() } else { base.join(p) };
    self.alias.push((specifier.into(), abs));
    self
  }

  /// Add an inline ES module under `specifier`.
  #[must_use]
  pub fn virtual_module(mut self, specifier: impl Into<String>, source: impl Into<String>) -> Self {
    self.virtual_modules.push((specifier.into(), source.into()));
    self
  }

  /// Pin the tsconfig governing resolution, resolved against `base` when
  /// relative.
  #[must_use]
  pub fn with_tsconfig(mut self, tsconfig: Option<&str>, base: &Path) -> Self {
    self.tsconfig = tsconfig.map(|t| {
      let p = Path::new(t);
      if p.is_absolute() { p.to_path_buf() } else { base.join(p) }
    });
    self
  }

  /// Stable content fingerprint folded into every bundle cache key so editing
  /// an alias mapping, virtual module source, or resolution control
  /// invalidates cached bytecode.
  #[must_use]
  pub fn fingerprint(&self) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (spec, path) in &self.alias {
      spec.hash(&mut h);
      path.hash(&mut h);
    }
    for (spec, src) in &self.virtual_modules {
      spec.hash(&mut h);
      src.hash(&mut h);
    }
    self.conditions.hash(&mut h);
    self.main_fields.hash(&mut h);
    self.alias_fields.hash(&mut h);
    self.tsconfig.hash(&mut h);
    self.externals.hash(&mut h);
    self.shim_missing_exports.hash(&mut h);
    self.prune_unused_exports.hash(&mut h);
    let mut sorted_externals: Vec<(&str, Vec<&str>)> = self
      .external_exports
      .iter()
      .map(|(spec, names)| {
        let mut sorted: Vec<&str> = names.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        (spec.as_str(), sorted)
      })
      .collect();
    sorted_externals.sort_unstable_by(|a, b| a.0.cmp(b.0));
    sorted_externals.hash(&mut h);
    h.finish()
  }
}

/// One compilation request passed to [`Bundler::compile_many`].
#[derive(Debug, Clone)]
pub struct CompileJob {
  pub entry_paths: Vec<PathBuf>,
  pub cwd: PathBuf,
  pub module_name: String,
}

impl CompileJob {
  /// Create a compilation job for one or more entry files under `cwd`.
  #[must_use]
  pub fn new(entry_paths: Vec<PathBuf>, cwd: impl Into<PathBuf>, module_name: impl Into<String>) -> Self {
    Self {
      entry_paths,
      cwd: cwd.into(),
      module_name: module_name.into(),
    }
  }
}

/// The transpiled source output of [`Bundler::bundle`].
pub struct BundledSource {
  /// Plain ESM JavaScript for standalone single-file entries, or a portable
  /// `// ferrijs-oxc-graph-v1` source-graph envelope for multi-file graphs
  /// consumed by [`Bundler::compile_source`].
  pub code: String,
  /// Hidden source map JSON for translating positions back to original source.
  pub source_map_json: Option<String>,
  /// Every file in the resolved module graph.
  pub modules: Vec<PathBuf>,
  /// Non-module config files consulted by the resolver (e.g., `tsconfig.json`).
  pub config_inputs: Vec<PathBuf>,
}

/// The compilation front-end for one runtime configuration: its options, the
/// native module table whose specifiers stay external, and the disk cache.
#[derive(Debug, Clone)]
pub struct Bundler {
  options: Arc<BundlerOptions>,
  registry: Arc<ModuleRegistry>,
  cache: BytecodeCache,
}

impl Bundler {
  /// Create a bundler for realms built over `registry`.
  #[must_use]
  pub fn new(options: BundlerOptions, registry: Arc<ModuleRegistry>, cache: BytecodeCache) -> Self {
    Self {
      options: Arc::new(options),
      registry,
      cache,
    }
  }

  #[must_use]
  pub fn options(&self) -> &BundlerOptions {
    &self.options
  }

  #[must_use]
  pub fn registry(&self) -> &Arc<ModuleRegistry> {
    &self.registry
  }

  #[must_use]
  pub fn cache(&self) -> &BytecodeCache {
    &self.cache
  }

  /// Everything outside the entry files that can change compilation output
  /// for byte-identical sources: options and native module table.
  #[must_use]
  pub fn env_fingerprint(&self) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    crate::oxc_graph::OXC_GRAPH_CACHE_VERSION.hash(&mut h);
    self.options.fingerprint().hash(&mut h);
    self.registry.fingerprint().hash(&mut h);
    h.finish()
  }

  /// A cache key for `entry_paths` compiled from `cwd` under `kind`.
  #[must_use]
  pub fn cache_key(&self, kind: &str, entry_paths: &[PathBuf], cwd: &Path) -> u64 {
    crate::cache::entry_key(kind, entry_paths, cwd, self.env_fingerprint())
  }

  /// Walk and transpile `entry_paths` (and their `node_modules` / local
  /// imports) without compiling to `QuickJS` bytecode. Exposed for diagnostics
  /// and split client/host IPC; [`Self::compile`] is the production path.
  ///
  /// # Errors
  ///
  /// Returns [`ScriptError`] on missing entries, unresolved imports, or
  /// syntax/transform errors.
  // Keeps the public `async fn` signature stable for existing callers.
  #[allow(unknown_lints, clippy::unused_async, clippy::unused_async_trait_impl)]
  pub async fn bundle(&self, entry_paths: &[PathBuf], cwd: &Path) -> Result<BundledSource, ScriptError> {
    if entry_paths.is_empty() {
      return Err(ScriptError::internal("no entry files".to_string()));
    }
    let entry_paths: Vec<PathBuf> = entry_paths.iter().map(|p| dunce::simplified(p).to_path_buf()).collect();
    let entry_paths = entry_paths.as_slice();
    let cwd = dunce::simplified(cwd);

    let env = Arc::clone(&self.options);
    if let Some(ts) = &env.tsconfig
      && !ts.is_file()
    {
      return Err(ScriptError::internal(format!(
        "tsconfig points at {}, which is not a file",
        ts.display()
      )));
    }

    // Fast path: a single standalone `.ts`/`.mts`/`.js`/`.mjs` entry whose
    // imports (if any) are all external and that needs no CJS/`import.meta`/
    // alias/tsconfig rewriting transpiles directly with `oxc` in tens of µs.
    if entry_paths.len() == 1
      && env.alias.is_empty()
      && env.virtual_modules.is_empty()
      && env.tsconfig.is_none()
      && !env.shim_missing_exports
      && let Ok(source) = std::fs::read_to_string(&entry_paths[0])
    {
      let entry = &entry_paths[0];
      let map_path = entry.strip_prefix(cwd).unwrap_or(entry).to_path_buf();
      let fast = crate::transpile::try_transpile_standalone(&source, entry, map_path, |spec| {
        self.registry.serves(spec) || env.externals.iter().any(|e| e == spec)
      });
      if let Some(transpiled) = fast {
        return Ok(BundledSource {
          code: transpiled.code,
          source_map_json: transpiled.source_map_json,
          modules: vec![entry.clone()],
          config_inputs: Vec::new(),
        });
      }
    }

    let compiler = crate::oxc_graph::OxcGraphCompiler::from_arc(env, Arc::clone(&self.registry), self.cache.clone());
    compiler.bundle_source(entry_paths, cwd)
  }

  /// Compile `entry_paths` synchronously through the `oxc` + `oxc_resolver`
  /// multi-file graph compiler, with whole-graph warm caching and per-file
  /// incremental rebuild reuse.
  ///
  /// # Errors
  ///
  /// Returns [`ScriptError`] on resolution, syntax, transform, or declaration
  /// failure.
  pub fn compile_oxc_graph(
    &self,
    entry_paths: &[PathBuf],
    cwd: &Path,
    module_name: &str,
  ) -> Result<CompiledModule, ScriptError> {
    crate::oxc_graph::OxcGraphCompiler::from_arc(
      Arc::clone(&self.options),
      Arc::clone(&self.registry),
      self.cache.clone(),
    )
    .compile(entry_paths, cwd, module_name)
  }

  /// Resolve, transpile, and compile `entry_paths` (TypeScript, JavaScript,
  /// `node_modules`, `tsconfig.json` `paths`, CJS, JSON) to `QuickJS` bytecode
  /// under `module_name`. Done once; every realm stages and links the result
  /// in O(1) time.
  ///
  /// # Errors
  ///
  /// A resolution, syntax, transform, or `QuickJS` declaration failure.
  // Keeps the public `async fn` signature stable for existing callers.
  #[allow(unknown_lints, clippy::unused_async, clippy::unused_async_trait_impl)]
  pub async fn compile(
    &self,
    entry_paths: &[PathBuf],
    cwd: &Path,
    module_name: &str,
  ) -> Result<CompiledModule, ScriptError> {
    self.compile_oxc_graph(entry_paths, cwd, module_name)
  }

  /// [`Self::compile`], with what each module took. The time of a whole is less than that of
  /// its modules together, since they are shared among threads.
  ///
  /// # Errors
  ///
  /// The same.
  pub fn compile_with_stats(
    &self,
    entry_paths: &[PathBuf],
    cwd: &Path,
    module_name: &str,
  ) -> Result<(CompiledModule, crate::GraphCompileStats), ScriptError> {
    crate::oxc_graph::OxcGraphCompiler::from_arc(
      Arc::clone(&self.options),
      Arc::clone(&self.registry),
      self.cache.clone(),
    )
    .compile_with_stats(entry_paths, cwd, module_name)
  }

  /// Compile many entry groups concurrently across CPU cores (up to
  /// `concurrency` in flight, defaulting to `min(cores, 8)` when `0`),
  /// returning results in the exact order of `jobs`.
  ///
  /// # Errors
  ///
  /// Returns the first compilation error encountered.
  // Keeps the public `async fn` signature stable for existing callers.
  #[allow(unknown_lints, clippy::unused_async, clippy::unused_async_trait_impl)]
  pub async fn compile_many(
    &self,
    jobs: Vec<CompileJob>,
    concurrency: usize,
  ) -> Result<Vec<CompiledModule>, ScriptError> {
    if jobs.is_empty() {
      return Ok(Vec::new());
    }
    if jobs.len() == 1 || concurrency == 1 {
      return jobs
        .iter()
        .map(|job| self.compile_oxc_graph(&job.entry_paths, &job.cwd, &job.module_name))
        .collect();
    }
    let max_threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let workers = if concurrency == 0 {
      max_threads.min(8)
    } else {
      concurrency.min(max_threads)
    }
    .min(jobs.len());

    let chunk_size = jobs.len().div_ceil(workers);
    std::thread::scope(|scope| {
      let mut handles = Vec::with_capacity(workers);
      for chunk in jobs.chunks(chunk_size) {
        handles.push(scope.spawn(move || {
          let mut part = Vec::with_capacity(chunk.len());
          for job in chunk {
            part.push(self.compile_oxc_graph(&job.entry_paths, &job.cwd, &job.module_name)?);
          }
          Ok::<_, ScriptError>(part)
        }));
      }
      let mut out = Vec::with_capacity(jobs.len());
      for handle in handles {
        let part = handle
          .join()
          .map_err(|_| ScriptError::internal("compile_many worker panicked"))??;
        out.extend(part);
      }
      Ok(out)
    })
  }

  /// Compile already-transpiled ESM `code` (or a `// ferrijs-oxc-graph-v1`
  /// source graph emitted by [`Self::bundle`]) to `QuickJS` bytecode.
  ///
  /// Does not touch the disk cache: the caller owns the key, because only it
  /// knows which inputs the code was built from.
  ///
  /// # Errors
  ///
  /// [`ScriptError`] if the module fails to declare (a syntax error, or an
  /// import the native loader cannot resolve) or to serialize.
  // Keeps the public `async fn` signature stable for existing callers.
  #[allow(unknown_lints, clippy::unused_async, clippy::unused_async_trait_impl)]
  pub async fn compile_source(
    &self,
    code: &str,
    module_name: &str,
    source_map_json: Option<&str>,
  ) -> Result<CompiledModule, ScriptError> {
    if let Some(json_payload) = code.strip_prefix(crate::oxc_graph::SOURCE_GRAPH_HEADER) {
      let compiler = crate::oxc_graph::OxcGraphCompiler::from_arc(
        Arc::clone(&self.options),
        Arc::clone(&self.registry),
        self.cache.clone(),
      );
      return compiler.compile_serialized_graph(json_payload, module_name, source_map_json);
    }

    let rt_started = Instant::now();
    let runtime = SyncRuntime::new().map_err(|e| ScriptError::internal(format!("bytecode runtime: {e}")))?;
    let (resolver, loader) = self.registry.loader();
    let externals = ExternalStubs(self.options.externals.clone());
    runtime.set_loader((resolver, externals.clone()), (loader, externals));
    let ctx = Context::custom::<(
      rquickjs::context::intrinsic::Eval,
      rquickjs::context::intrinsic::RegExpCompiler,
    )>(&runtime)
    .map_err(|e| ScriptError::internal(format!("bytecode context: {e}")))?;
    let rt_elapsed = rt_started.elapsed();

    let bytecode: Vec<u8> = ctx.with(|ctx| {
      let declare_started = Instant::now();
      let module = Module::declare(ctx.clone(), module_name.as_bytes(), code.as_bytes())
        .catch(&ctx)
        .map_err(|e| ScriptError::from_caught_unmapped(e, "", 0))?;
      let declare_elapsed = declare_started.elapsed();
      let write_started = Instant::now();
      let out = module
        .write(WriteOptions {
          endianness: WriteOptionsEndianness::Native,
          ..Default::default()
        })
        .map_err(|e| ScriptError::internal(format!("module write: {e}")));
      tracing::debug!(
        target: "ferrijs::bundle",
        runtime_ms = rt_elapsed.as_secs_f64() * 1000.0,
        declare_ms = declare_elapsed.as_secs_f64() * 1000.0,
        write_ms = write_started.elapsed().as_secs_f64() * 1000.0,
        "bundle compile split"
      );
      out
    })?;

    Ok(CompiledModule::single(
      module_name.to_string(),
      Arc::from(bytecode.into_boxed_slice()),
      LazyMap::from_json(source_map_json),
      None,
    ))
  }
}

/// Resolver/loader for host-served externals in a throwaway compile realm:
/// each declares as an empty module so the entry links cleanly.
#[derive(Clone)]
struct ExternalStubs(Vec<String>);

impl rquickjs::loader::Resolver for ExternalStubs {
  fn resolve<'js>(
    &mut self,
    _ctx: &rquickjs::Ctx<'js>,
    base: &str,
    name: &str,
    _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
  ) -> rquickjs::Result<String> {
    if self.0.iter().any(|e| e == name) {
      Ok(name.to_string())
    } else {
      Err(rquickjs::Error::new_resolving(base, name))
    }
  }
}

impl rquickjs::loader::Loader for ExternalStubs {
  fn load<'js>(
    &mut self,
    ctx: &rquickjs::Ctx<'js>,
    name: &str,
    _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
  ) -> rquickjs::Result<Module<'js>> {
    if self.0.iter().any(|e| e == name) {
      Module::declare(ctx.clone(), name, "export {};\n")
    } else {
      Err(rquickjs::Error::new_loading(name))
    }
  }
}

/// True when a path's extension marks it as TypeScript (`.ts`/`.tsx`/
/// `.mts`/`.cts`) and so must be transpiled through the bundler.
#[must_use]
pub fn is_typescript_path(path: &Path) -> bool {
  matches!(
    path.extension().and_then(|e| e.to_str()),
    Some("ts" | "tsx" | "mts" | "cts")
  )
}

/// Heuristic: the source begins a line with a static `import`/`export`
/// and so must run as an ES module. Dynamic `import(...)` is intentionally
/// NOT matched — it is valid in a plain script, so such a script keeps
/// top-level `return`.
#[must_use]
pub fn source_is_es_module(source: &str) -> bool {
  source.lines().any(|line| {
    let t = line.trim_start();
    let static_import = t
      .strip_prefix("import")
      .is_some_and(|rest| matches!(rest.as_bytes().first(), Some(b' ' | b'\t' | b'{' | b'\'' | b'"')));
    static_import
      || t.starts_with("export ")
      || t.starts_with("export\t")
      || t.starts_with("export{")
      || t.starts_with("export*")
  })
}
