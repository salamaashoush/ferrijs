//! `globalThis.require` and `node:module` (`createRequire`, `isBuiltin`, `builtinModules`).
//!
//! A CommonJS source (`const { x } = require('node:fs')`) is bundled
//! into an `__require("…")` call for any EXTERNAL specifier, and a
//! bundler's helper defers to a global `require` when one exists.
//! Native specifiers come from the realm's [`ModuleRegistry`]; files on
//! disk (`.js`, `.cjs`, `.json`, and — when `napi` is enabled — `.node`
//! native addons including `napi-rs` packages loaded through their
//! generated `index.js` loader) are resolved with Node's CommonJS
//! algorithm under the realm's [`ModulePolicy`] and `ffi` grant. One that
//! turns out to be an ES module is loaded as that.
//!
//! Compiled CJS wrapper functions are cached as `QuickJS` bytecode
//! process-wide (validated by `(mtime, size)`), so creating hundreds of
//! realms that `createRequire(...)` a large `napi-rs` loader skips disk
//! reads and JS parsing after the first realm.
//!
//! `require.resolve(spec)` is Node's, answered relative to the file that
//! WROTE the call (through the source map, since bundling erased it).
//! The walk reads `package.json` files, so it runs under the `read`
//! grant.

use std::cell::RefCell;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::UNIX_EPOCH;

use ferrijs_std::node::require_resolve::{Form, Found, find};
use rquickjs::function::This;
use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Array, Atom, Ctx, Exception, Function, JsLifetime, Object, Persistent, Value};
use rustc_hash::FxHashMap;

use super::file::ModulePolicy;
use super::registry::{ModuleRegistry, NativeModule};

/// Node's `Cannot find module`, for a file of a bundle.
pub(crate) fn not_found(ctx: &Ctx<'_>, specifier: &str) -> rquickjs::Error {
  let built: rquickjs::Result<Value<'_>> = (|| {
    let ctor: rquickjs::function::Constructor<'_> = ctx.globals().get("Error")?;
    let error: Object<'_> = ctor.construct((format!("Cannot find module '{specifier}'"),))?;
    error.set("code", "MODULE_NOT_FOUND")?;
    Ok(error.into_value())
  })();
  match built {
    Ok(error) => ctx.throw(error),
    Err(error) => error,
  }
}

/// The object a host hook or the realm's registry serves for `specifier`.
pub(crate) fn builtin<'js>(ctx: &Ctx<'js>, specifier: &str) -> rquickjs::Result<Option<Object<'js>>> {
  let Some(state) = ctx.userdata::<RequireState>().map(|state| (*state).clone()) else {
    return match crate::runtime::registry(ctx) {
      Some(registry) => registry.namespace(ctx, specifier),
      None => Ok(None),
    };
  };
  for hook in state.hooks.iter() {
    if let Some(namespace) = hook.namespace(ctx, specifier)? {
      return Ok(Some(namespace));
    }
  }
  state.registry.namespace(ctx, specifier)
}

/// `specifier` loaded from disk under the realm's policy, when it has one.
pub(crate) fn load_file<'js>(
  ctx: &Ctx<'js>,
  base: Option<&Path>,
  specifier: &str,
) -> rquickjs::Result<Option<Value<'js>>> {
  let Some(state) = ctx.userdata::<RequireState>().map(|state| (*state).clone()) else {
    return Ok(None);
  };
  try_load_file_module(ctx, &state, base, specifier)
}

/// `require.resolve(specifier)` from the directory `base`.
pub(crate) fn resolve_from(ctx: &Ctx<'_>, base: &Path, specifier: String) -> rquickjs::Result<String> {
  if is_builtin(ctx.clone(), specifier.clone()) {
    return Ok(specifier);
  }
  ferrijs_std::permissions::check_read(ctx, base)?;
  ferrijs_std::node::require_resolve::resolve(base, &specifier)
    .map(|path| path.to_string_lossy().into_owned())
    .map_err(|_| not_found(ctx, &specifier))
}

/// Something that answers `require()` ahead of the registry: a host
/// serving modules of its own (a package's bytecode already evaluated
/// under a specifier).
pub trait RequireHook: Send + Sync {
  /// The object for `specifier`, or `None` to fall through.
  fn namespace<'js>(&self, ctx: &Ctx<'js>, specifier: &str) -> rquickjs::Result<Option<Object<'js>>>;

  /// Whether `require.resolve(specifier)` should answer the specifier
  /// itself, as Node does for a builtin.
  fn is_builtin(&self, _specifier: &str) -> bool {
    false
  }
}

/// Shared state kept in context userdata so `node:module`'s `createRequire`
/// shares the exact same hooks, registry, module policy, and N-API toggle as
/// `globalThis.require`.
#[derive(Clone)]
struct RequireState {
  registry: Arc<ModuleRegistry>,
  hooks: Arc<Vec<Arc<dyn RequireHook>>>,
  files: bool,
  canonical_root: Option<PathBuf>,
  #[cfg(feature = "napi")]
  napi_enabled: bool,
}

#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for RequireState {
  type Changed<'to> = RequireState;
}

/// Per-realm CommonJS `require.cache` JS object plus a `(base_dir, specifier)`
/// resolution memo so repeated `require()` calls within a realm skip walking
/// `node_modules`.
struct RequireCacheUd {
  cache_obj: Persistent<Object<'static>>,
  resolved: RefCell<FxHashMap<(PathBuf, String), PathBuf>>,
}

#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for RequireCacheUd {
  type Changed<'to> = RequireCacheUd;
}

type FileStamp = (u64, u64);

struct CachedCjsBytecode {
  stamp: FileStamp,
  bytecode: Arc<[u8]>,
}

struct CachedJsonSource {
  stamp: FileStamp,
  source: Arc<str>,
}

static CJS_BYTECODE_CACHE: OnceLock<RwLock<FxHashMap<PathBuf, CachedCjsBytecode>>> = OnceLock::new();
static JSON_SOURCE_CACHE: OnceLock<RwLock<FxHashMap<PathBuf, CachedJsonSource>>> = OnceLock::new();

fn cjs_bytecode_cache() -> &'static RwLock<FxHashMap<PathBuf, CachedCjsBytecode>> {
  CJS_BYTECODE_CACHE.get_or_init(|| RwLock::new(FxHashMap::default()))
}

fn json_source_cache() -> &'static RwLock<FxHashMap<PathBuf, CachedJsonSource>> {
  JSON_SOURCE_CACHE.get_or_init(|| RwLock::new(FxHashMap::default()))
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
  let meta = std::fs::metadata(path).ok()?;
  let mtime = meta
    .modified()
    .ok()
    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
  Some((mtime, meta.len()))
}

fn strip_bom_and_shebang(source: &str) -> &str {
  let s = source.strip_prefix('\u{feff}').unwrap_or(source);
  if s.starts_with("#!") {
    s.find('\n').map_or("", |nl| &s[nl + 1..])
  } else {
    s
  }
}

fn default_base_dir(ctx: &Ctx<'_>) -> PathBuf {
  crate::source_map::caller_source_file(ctx)
    .and_then(|file| file_of(&file.to_string_lossy()).parent().map(Path::to_path_buf))
    .or_else(|| {
      let cwd = ferrijs_std::node::path::cwd(ctx);
      (!cwd.is_empty()).then(|| PathBuf::from(cwd.as_ref()))
    })
    .or_else(|| std::env::current_dir().ok())
    .unwrap_or_else(|| PathBuf::from("."))
}

/// The file that `name` is the path of, or the `file:` URL.
fn file_of(name: &str) -> PathBuf {
  match url::Url::parse(name) {
    Ok(url) if url.scheme() == "file" => url.to_file_path().unwrap_or_default(),
    _ => PathBuf::from(name),
  }
}

/// Whether `import` finds a module of the realm's under `name`.
pub(super) fn serves(ctx: &Ctx<'_>, name: &str) -> bool {
  let state = ctx.userdata::<RequireState>();
  state.is_some_and(|state| state.registry.serves(name))
}

/// Refuse a file that the realm's policy does not let a `require` load.
pub(super) fn admit(ctx: &Ctx<'_>, path: &Path) -> rquickjs::Result<()> {
  let state = ctx.userdata::<RequireState>().map(|state| (*state).clone());
  match state {
    Some(state) if state.files => check_jail(ctx, &state, path),
    _ => Err(not_found(ctx, &path.to_string_lossy())),
  }
}

/// Whether the file at `path` runs now, and has yet to export all that it will.
pub(super) fn is_loading(ctx: &Ctx<'_>, path: &Path) -> rquickjs::Result<bool> {
  let module: Value<'_> = require_cache_object(ctx)?.get(path.to_string_lossy().as_ref())?;
  match module.as_object() {
    Some(module) => Ok(module.get::<_, Value<'_>>("loaded")?.as_bool() == Some(false)),
    None => Ok(false),
  }
}

/// Whether the file at `path` can be compiled as `CommonJS`.
pub(super) fn is_commonjs(ctx: &Ctx<'_>, path: &Path) -> bool {
  let compiled = load_cjs_wrapper_fn(ctx, path).is_ok();
  if !compiled {
    ctx.catch();
  }
  compiled
}

/// `module.exports` of the `CommonJS` file at `path`.
pub(super) fn load_script<'js>(ctx: &Ctx<'js>, path: &Path) -> rquickjs::Result<Value<'js>> {
  if let Some(exports) = cached(ctx, path)? {
    return Ok(exports);
  }
  let state = ctx.userdata::<RequireState>().map(|state| (*state).clone());
  let Some(state) = state else {
    return Err(not_found(ctx, &path.to_string_lossy()));
  };
  let wrapper = load_cjs_wrapper_fn(ctx, path)?;
  load_cjs_module(ctx, &state, path, &wrapper)
}

/// What the file at `path` exports, where it was loaded before.
fn cached<'js>(ctx: &Ctx<'js>, path: &Path) -> rquickjs::Result<Option<Value<'js>>> {
  let cache = require_cache_object(ctx)?;
  if let Ok(existing) = cache.get::<_, Value<'js>>(path.to_string_lossy().as_ref())
    && let Some(module) = existing.as_object()
  {
    return module.get("exports").map(Some);
  }
  Ok(None)
}

/// What the `.js`, `.cjs` or `.mjs` file at `path` exports.
///
/// Its package says which kind its `.js` files are. Where it does not, one is
/// `CommonJS` unless it can only be the other, as in Node.
fn load_code<'js>(ctx: &Ctx<'js>, state: &RequireState, path: &Path, extension: &str) -> rquickjs::Result<Value<'js>> {
  if let Some(exports) = cached(ctx, path)? {
    return Ok(exports);
  }
  let is_plain = extension.eq_ignore_ascii_case("js");
  if extension.eq_ignore_ascii_case("mjs")
    || (is_plain && !is_compiled(path) && super::esm::is_module_package(ctx, path) == Some(true))
  {
    return load_es_module(ctx, path);
  }
  match load_cjs_wrapper_fn(ctx, path) {
    Ok(wrapper) => load_cjs_module(ctx, state, path, &wrapper),
    Err(error) if !is_plain || !error.is_exception() || super::esm::is_module_package(ctx, path).is_some() => {
      Err(error)
    },
    Err(_) => {
      let first = ctx.catch();
      if !is_syntax_error(&first) {
        return Err(ctx.throw(first));
      }
      load_es_module(ctx, path).map_err(|error| {
        if !error.is_exception() {
          return error;
        }
        let second = ctx.catch();
        ctx.throw(if is_syntax_error(&second) { first } else { second })
      })
    },
  }
}

fn is_syntax_error(error: &Value<'_>) -> bool {
  let name = error.as_object().map(|error| error.get::<_, Option<String>>("name"));
  matches!(name, Some(Ok(Some(name))) if name == "SyntaxError")
}

fn load_es_module<'js>(ctx: &Ctx<'js>, path: &Path) -> rquickjs::Result<Value<'js>> {
  let exports = super::esm::require(ctx, path)?;
  let name = path.to_string_lossy();
  let module = Object::new(ctx.clone())?;
  module.set("id", name.as_ref())?;
  module.set("filename", name.as_ref())?;
  module.set(
    "path",
    path.parent().map_or_default(|parent| parent.to_string_lossy()).as_ref(),
  )?;
  module.set("exports", exports.clone())?;
  module.set("loaded", true)?;
  require_cache_object(ctx)?.set(name.as_ref(), module)?;
  Ok(exports)
}

/// Whether some realm of the process has compiled the file at `path`, as it is now, as
/// `CommonJS`.
fn is_compiled(path: &Path) -> bool {
  let Some(stamp) = file_stamp(path) else {
    return false;
  };
  let compiled = cjs_bytecode_cache()
    .read()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  compiled.get(path).is_some_and(|entry| entry.stamp == stamp)
}

fn throw_module_not_found(ctx: &Ctx<'_>, spec: &str, registry: &ModuleRegistry) -> rquickjs::Error {
  let message = format!(
    "require('{spec}') is not available: only the runtime's native modules ({}) or files under the module policy can be require()d",
    registry.names().join(", ")
  );
  let built: rquickjs::Result<Value<'_>> = (|| {
    let ctor: rquickjs::function::Constructor<'_> = ctx.globals().get("Error")?;
    let err: Object<'_> = ctor.construct((message.as_str(),))?;
    err.set("code", "MODULE_NOT_FOUND")?;
    Ok(err.into_value())
  })();
  match built {
    Ok(err) => ctx.throw(err),
    Err(_) => Exception::throw_type(ctx, &message),
  }
}

pub(crate) fn require_cache_object<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  if let Some(ud) = ctx.userdata::<RequireCacheUd>() {
    return ud.cache_obj.clone().restore(ctx);
  }
  let obj = Object::new(ctx.clone())?;
  ferrijs_std::utils::userdata::keep(
    ctx,
    RequireCacheUd {
      cache_obj: Persistent::save(ctx, obj.clone()),
      resolved: RefCell::new(FxHashMap::default()),
    },
  );
  Ok(obj)
}

fn check_jail(ctx: &Ctx<'_>, state: &RequireState, canonical: &Path) -> rquickjs::Result<()> {
  if let Some(root) = &state.canonical_root
    && !canonical.starts_with(root)
  {
    return Err(Exception::throw_message(
      ctx,
      &format!(
        "module {} is outside the module root {}",
        canonical.display(),
        root.display()
      ),
    ));
  }
  Ok(())
}

/// Compile (or restore from the process-wide bytecode cache) the CommonJS
/// wrapper function `(function(exports, require, module, __filename, __dirname) { ... })`
/// for `canonical`.
#[allow(unsafe_code)]
fn load_cjs_wrapper_fn<'js>(ctx: &Ctx<'js>, canonical: &Path) -> rquickjs::Result<Function<'js>> {
  let raw_ctx = ctx.as_raw().as_ptr();
  let stamp = file_stamp(canonical);

  // Fast path: reuse precompiled QuickJS bytecode across realms when file
  // metadata `(mtime, size)` still matches.
  if let Some(st) = stamp {
    let cached_bc = {
      let guard = cjs_bytecode_cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      guard
        .get(canonical)
        .filter(|entry| entry.stamp == st)
        .map(|entry| Arc::clone(&entry.bytecode))
    };
    if let Some(bc) = cached_bc {
      let obj = unsafe {
        rquickjs::qjs::JS_ReadObject(
          raw_ctx,
          bc.as_ptr(),
          bc.len() as _,
          rquickjs::qjs::JS_READ_OBJ_BYTECODE.cast_signed(),
        )
      };
      if unsafe { rquickjs::qjs::JS_VALUE_GET_NORM_TAG(obj) } == rquickjs::qjs::JS_TAG_EXCEPTION {
        return Err(rquickjs::Error::Exception);
      }
      let fn_val = unsafe { rquickjs::qjs::JS_EvalFunction(raw_ctx, obj) };
      if unsafe { rquickjs::qjs::JS_VALUE_GET_NORM_TAG(fn_val) } == rquickjs::qjs::JS_TAG_EXCEPTION {
        return Err(rquickjs::Error::Exception);
      }
      let val = unsafe { Value::from_raw(ctx.clone(), fn_val) };
      if let Some(func) = val.into_function() {
        return Ok(func);
      }
      return Err(Exception::throw_internal(
        ctx,
        &format!(
          "cached CJS wrapper for {} did not produce a function",
          canonical.display()
        ),
      ));
    }
  }

  let raw_source = std::fs::read_to_string(canonical).map_err(|e| {
    Exception::throw_message(
      ctx,
      &format!("failed to read CommonJS module {}: {e}", canonical.display()),
    )
  })?;
  let body = strip_bom_and_shebang(&raw_source);
  // Keep the opening wrapper on line 1 (matching Node's `Module.wrap`) so
  // stack-trace line numbers remain 1:1 with the file on disk.
  let mut wrapped = String::with_capacity(body.len() + 72);
  wrapped.push_str("(function(exports, require, module, __filename, __dirname) { ");
  wrapped.push_str(body);
  wrapped.push_str("\n})");

  let input_len = wrapped.len();
  wrapped.push('\0');
  let filename_cstr = CString::new(canonical.to_string_lossy().as_bytes()).unwrap_or_else(|_| c"<cjs>".to_owned());

  let compiled = unsafe {
    rquickjs::qjs::JS_Eval(
      raw_ctx,
      wrapped.as_ptr().cast(),
      input_len as _,
      filename_cstr.as_ptr(),
      (rquickjs::qjs::JS_EVAL_TYPE_GLOBAL | rquickjs::qjs::JS_EVAL_FLAG_COMPILE_ONLY).cast_signed(),
    )
  };
  if unsafe { rquickjs::qjs::JS_VALUE_GET_NORM_TAG(compiled) } == rquickjs::qjs::JS_TAG_EXCEPTION {
    return Err(rquickjs::Error::Exception);
  }

  // Persist native bytecode for subsequent realms.
  if let Some(st) = stamp {
    let mut out_len: rquickjs::qjs::size_t = 0;
    let out_ptr = unsafe {
      rquickjs::qjs::JS_WriteObject(
        raw_ctx,
        &raw mut out_len,
        compiled,
        rquickjs::qjs::JS_WRITE_OBJ_BYTECODE.cast_signed(),
      )
    };
    if out_ptr.is_null() {
      // Clear any write-object error and still execute the compiled function.
      let exc = unsafe { rquickjs::qjs::JS_GetException(raw_ctx) };
      unsafe { rquickjs::qjs::JS_FreeValue(raw_ctx, exc) };
    } else {
      let slice = unsafe { std::slice::from_raw_parts(out_ptr, usize::try_from(out_len).unwrap_or(0)) };
      let bytecode: Arc<[u8]> = Arc::from(slice);
      unsafe { rquickjs::qjs::js_free(raw_ctx, out_ptr.cast()) };
      let mut guard = cjs_bytecode_cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      guard.insert(canonical.to_path_buf(), CachedCjsBytecode { stamp: st, bytecode });
    }
  }

  let fn_val = unsafe { rquickjs::qjs::JS_EvalFunction(raw_ctx, compiled) };
  if unsafe { rquickjs::qjs::JS_VALUE_GET_NORM_TAG(fn_val) } == rquickjs::qjs::JS_TAG_EXCEPTION {
    return Err(rquickjs::Error::Exception);
  }
  let val = unsafe { Value::from_raw(ctx.clone(), fn_val) };
  val.into_function().ok_or_else(|| {
    Exception::throw_internal(
      ctx,
      &format!("CJS wrapper for {} did not produce a function", canonical.display()),
    )
  })
}

fn load_json_module<'js>(ctx: &Ctx<'js>, canonical: &Path) -> rquickjs::Result<Value<'js>> {
  let cache = require_cache_object(ctx)?;
  let key = canonical.to_string_lossy();
  if let Ok(existing) = cache.get::<_, Value<'js>>(key.as_ref())
    && let Some(mod_obj) = existing.as_object()
  {
    return mod_obj.get("exports");
  }

  let stamp = file_stamp(canonical);
  let source: Arc<str> = if let Some(st) = stamp {
    let hit = {
      let guard = json_source_cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      guard
        .get(canonical)
        .filter(|e| e.stamp == st)
        .map(|e| Arc::clone(&e.source))
    };
    if let Some(s) = hit {
      s
    } else {
      let text = std::fs::read_to_string(canonical).map_err(|e| {
        Exception::throw_message(ctx, &format!("failed to read JSON module {}: {e}", canonical.display()))
      })?;
      let stripped = text.strip_prefix('\u{feff}').unwrap_or(&text);
      let shared: Arc<str> = Arc::from(stripped);
      let mut guard = json_source_cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      guard.insert(
        canonical.to_path_buf(),
        CachedJsonSource {
          stamp: st,
          source: Arc::clone(&shared),
        },
      );
      shared
    }
  } else {
    let text = std::fs::read_to_string(canonical).map_err(|e| {
      Exception::throw_message(ctx, &format!("failed to read JSON module {}: {e}", canonical.display()))
    })?;
    Arc::from(text.strip_prefix('\u{feff}').unwrap_or(&text))
  };

  let parsed = ferrijs_std::json::parse(ctx, source.as_bytes())?;
  let dirname = canonical.parent().map_or_default(|p| p.to_string_lossy().into_owned());
  let module_obj = Object::new(ctx.clone())?;
  module_obj.set("id", key.as_ref())?;
  module_obj.set("filename", key.as_ref())?;
  module_obj.set("path", dirname)?;
  module_obj.set("exports", parsed.clone())?;
  module_obj.set("loaded", true)?;
  cache.set(key.as_ref(), module_obj)?;
  Ok(parsed)
}

/// Run a `CommonJS` file that has not been, by the function it was compiled to.
fn load_cjs_module<'js>(
  ctx: &Ctx<'js>,
  state: &RequireState,
  canonical: &Path,
  wrapper: &Function<'js>,
) -> rquickjs::Result<Value<'js>> {
  let cache = require_cache_object(ctx)?;
  let key = canonical.to_string_lossy();
  super::esm::note_script(ctx, &key);

  let dir = canonical.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf);
  let dirname_str = dir.to_string_lossy().into_owned();
  let filename_str = key.into_owned();

  let exports_obj = Object::new(ctx.clone())?;
  let module_obj = Object::new(ctx.clone())?;
  module_obj.set("id", filename_str.as_str())?;
  module_obj.set("filename", filename_str.as_str())?;
  module_obj.set("path", dirname_str.as_str())?;
  module_obj.set("exports", exports_obj.clone())?;
  module_obj.set("loaded", false)?;

  // Insert before executing so cyclic `require()` sees the live `module` object.
  cache.set(filename_str.as_str(), module_obj.clone())?;

  let result = (|| -> rquickjs::Result<Value<'js>> {
    let child_require = build_require_fn(ctx, state.clone(), Some(dir), false)?;
    let _: Value<'js> = wrapper.call((
      This(exports_obj.clone()),
      exports_obj,
      child_require,
      module_obj.clone(),
      filename_str.as_str(),
      dirname_str.as_str(),
    ))?;
    module_obj.set("loaded", true)?;
    module_obj.get("exports")
  })();

  if result.is_err() {
    let _ = cache.remove(filename_str.as_str());
  }
  result
}

fn try_load_file_module<'js>(
  ctx: &Ctx<'js>,
  state: &RequireState,
  base_dir: Option<&Path>,
  specifier: &str,
) -> rquickjs::Result<Option<Value<'js>>> {
  let looks_like_node = Path::new(specifier)
    .extension()
    .is_some_and(|ext| ext.eq_ignore_ascii_case("node"));

  #[cfg(feature = "napi")]
  if looks_like_node {
    if !state.napi_enabled {
      return Ok(None);
    }
    let path = if Path::new(specifier).is_absolute() {
      PathBuf::from(specifier)
    } else if specifier.starts_with("./") || specifier.starts_with("../") {
      let base = base_dir.map_or_else(|| default_base_dir(ctx), Path::to_path_buf);
      base.join(specifier)
    } else {
      let base = base_dir.map_or_else(|| default_base_dir(ctx), Path::to_path_buf);
      match ferrijs_std::node::require_resolve::resolve_cjs(&base, specifier) {
        Ok(p) => p,
        Err(_) => return Ok(None),
      }
    };
    let val = ferrijs_napi::load_addon_value(ctx, &path)?;
    return Ok(Some(val));
  }

  #[cfg(not(feature = "napi"))]
  if looks_like_node {
    return Ok(None);
  }

  // Do not hit the filesystem for `node:*` built-in specifiers.
  if specifier.starts_with("node:") {
    return Ok(None);
  }

  let base = base_dir.map_or_else(|| default_base_dir(ctx), Path::to_path_buf);

  // Per-realm resolution memo avoids walking `node_modules` repeatedly.
  let cached_path = ctx.userdata::<RequireCacheUd>().and_then(|ud| {
    ud.resolved
      .borrow()
      .get(&(base.clone(), specifier.to_string()))
      .cloned()
  });

  let resolved = if let Some(path) = cached_path {
    path
  } else {
    let path = match find(&base, specifier, Form::Require) {
      Ok(Found::File(path)) => path,
      Ok(Found::Named(name)) => return Ok(state.registry.namespace(ctx, &name)?.map(Object::into_value)),
      Err(_) => return Ok(None),
    };
    if let Some(ud) = ctx.userdata::<RequireCacheUd>() {
      ud.resolved
        .borrow_mut()
        .insert((base, specifier.to_string()), path.clone());
    }
    path
  };

  let ext = resolved.extension().and_then(|e| e.to_str()).unwrap_or("");

  #[cfg(feature = "napi")]
  if ext.eq_ignore_ascii_case("node") {
    if !state.napi_enabled {
      return Ok(None);
    }
    let val = ferrijs_napi::load_addon_value(ctx, &resolved)?;
    return Ok(Some(val));
  }

  if !state.files {
    return Ok(None);
  }
  check_jail(ctx, state, &resolved)?;

  if ext.eq_ignore_ascii_case("json") {
    return Ok(Some(load_json_module(ctx, &resolved)?));
  }
  if ["js", "cjs", "mjs"].iter().any(|known| ext.eq_ignore_ascii_case(known)) {
    return load_code(ctx, state, &resolved, ext).map(Some);
  }
  Ok(None)
}

#[allow(unsafe_code)]
fn build_require_fn<'js>(
  ctx: &Ctx<'js>,
  state: RequireState,
  fixed_base: Option<PathBuf>,
  attach_for_file: bool,
) -> rquickjs::Result<Function<'js>> {
  let st = state.clone();
  let fixed_for_req = fixed_base.clone();
  let require = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, specifier: rquickjs::String<'js>| -> rquickjs::Result<Value<'js>> {
      // Borrow QuickJS's UTF-8 buffer directly to avoid allocating a `String`
      // on every `require('node:...')` lookup.
      let raw_ctx = ctx.as_raw().as_ptr();
      let mut len: rquickjs::qjs::size_t = 0;
      let ptr = unsafe { rquickjs::qjs::JS_ToCStringLen2(raw_ctx, &raw mut len, specifier.as_raw(), false) };
      if ptr.is_null() {
        return Err(rquickjs::Error::Exception);
      }
      let res = {
        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), usize::try_from(len).unwrap_or(0)) };
        let spec = String::from_utf8_lossy(bytes);
        let mut found = None;
        for hook in st.hooks.iter() {
          if let Some(ns) = hook.namespace(&ctx, &spec)? {
            found = Some(ns);
            break;
          }
        }
        if let Some(ns) = found {
          Ok(ns.into_value())
        } else if let Some(ns) = st.registry.namespace(&ctx, &spec)? {
          Ok(ns.into_value())
        } else if let Some(val) = try_load_file_module(&ctx, &st, fixed_for_req.as_deref(), &spec)? {
          Ok(val)
        } else {
          Err(throw_module_not_found(&ctx, &spec, &st.registry))
        }
      };
      unsafe { rquickjs::qjs::JS_FreeCString(raw_ctx, ptr) };
      res
    },
  )?;

  let state_for_resolve = state.clone();
  let resolve = Function::new(ctx.clone(), move |ctx: Ctx<'js>, specifier: String| {
    // Node answers a builtin with the specifier itself.
    if state_for_resolve.registry.serves(&specifier) || state_for_resolve.hooks.iter().any(|h| h.is_builtin(&specifier))
    {
      return Ok(specifier);
    }
    let base = fixed_base.clone().unwrap_or_else(|| default_base_dir(&ctx));
    ferrijs_std::permissions::check_read(&ctx, &base)?;
    ferrijs_std::node::require_resolve::resolve(&base, &specifier)
      .map(|path| path.to_string_lossy().into_owned())
      .map_err(|message| Exception::throw_message(&ctx, &message))
  })?;
  require.set("resolve", resolve)?;
  require.set("cache", require_cache_object(ctx)?)?;

  if attach_for_file {
    // Hidden symbol helper used by bundled CJS wrappers so fallback dynamic
    // `require(...)` and `require.resolve(...)` resolve relative to the CJS
    // file's own directory without requiring `node:module` in `policy.builtins`.
    let symbol_global: Object<'js> = ctx.globals().get("Symbol")?;
    let sym_for: Function<'js> = symbol_global.get("for")?;
    let sym_val: Value<'js> = sym_for.call(("ferrijs.requireForFile",))?;
    let sym_atom = Atom::from_value(ctx.clone(), &sym_val)?;
    let for_file = Function::new(ctx.clone(), move |ctx: Ctx<'js>, filename: String| {
      let filename = file_of(&filename);
      let base = filename.parent().filter(|base| !base.as_os_str().is_empty());
      let base = base.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
      build_require_fn(&ctx, state.clone(), Some(base), false)
    })?;
    require.set(sym_atom, for_file)?;
  }

  Ok(require)
}

/// Install `globalThis.require` with default file-loading policy (unjailed).
///
/// # Errors
///
/// When the global cannot be installed.
pub fn install(
  ctx: &Ctx<'_>,
  registry: Arc<ModuleRegistry>,
  hooks: Vec<Arc<dyn RequireHook>>,
  #[cfg(feature = "napi")] napi_enabled: bool,
) -> rquickjs::Result<()> {
  install_with_policy(
    ctx,
    registry,
    hooks,
    &ModulePolicy::default(),
    #[cfg(feature = "napi")]
    napi_enabled,
  )
}

/// Install `globalThis.require` enforcing `policy` for disk-backed `.js`,
/// `.cjs`, and `.json` modules.
pub(crate) fn install_with_policy(
  ctx: &Ctx<'_>,
  registry: Arc<ModuleRegistry>,
  hooks: Vec<Arc<dyn RequireHook>>,
  policy: &ModulePolicy,
  #[cfg(feature = "napi")] napi_enabled: bool,
) -> rquickjs::Result<()> {
  let canonical_root = policy
    .jail
    .then(|| std::fs::canonicalize(&policy.root).unwrap_or_else(|_| policy.root.clone()));
  let state = RequireState {
    registry,
    hooks: Arc::new(hooks),
    files: policy.files,
    canonical_root,
    #[cfg(feature = "napi")]
    napi_enabled,
  };
  ferrijs_std::utils::userdata::keep(ctx, state.clone());
  let _ = require_cache_object(ctx)?;
  let require = build_require_fn(ctx, state, None, true)?;
  ctx.globals().set("require", require)
}

/// The directory that `createRequire(filename)` looks from: that of a file which need
/// not be there, or one that ends in a slash.
fn directory_of(ctx: &Ctx<'_>, filename: &Value<'_>) -> rquickjs::Result<PathBuf> {
  let wrong = || {
    let reason = "must be a file URL object, file URL string, or absolute path string";
    ferrijs_std::node::check::invalid_value(ctx, "TypeError", "filename", filename, reason)
  };
  let given = match filename.as_object() {
    Some(url) => url.get::<_, Value<'_>>("href")?,
    None => filename.clone(),
  };
  let given = given.as_string().ok_or_else(wrong)?.to_string()?;
  let path = if Path::new(&given).is_absolute() || (cfg!(windows) && given.starts_with(['/', '\\'])) {
    PathBuf::from(&given)
  } else {
    let url = url::Url::parse(&given).ok().filter(|url| url.scheme() == "file");
    url.and_then(|url| url.to_file_path().ok()).ok_or_else(wrong)?
  };
  if given.ends_with('/') {
    return Ok(path);
  }
  Ok(path.parent().map_or_else(|| path.clone(), Path::to_path_buf))
}

fn create_require<'js>(ctx: Ctx<'js>, filename: Value<'js>) -> rquickjs::Result<Function<'js>> {
  let base = directory_of(&ctx, &filename)?;
  let state = ctx
    .userdata::<RequireState>()
    .map(|ud| (*ud).clone())
    .ok_or_else(|| Exception::throw_internal(&ctx, "require state is not installed on this realm"))?;
  build_require_fn(&ctx, state, Some(base), false)
}

fn is_builtin(ctx: Ctx<'_>, specifier: String) -> bool {
  ctx
    .userdata::<RequireState>()
    .is_some_and(|st| st.registry.serves(&specifier) || st.hooks.iter().any(|h| h.is_builtin(&specifier)))
}

fn module_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  let ns = Object::new(ctx.clone())?;
  ns.set("createRequire", Function::new(ctx.clone(), create_require)?)?;
  ns.set("isBuiltin", Function::new(ctx.clone(), is_builtin)?)?;
  let builtins = Array::new(ctx.clone())?;
  if let Some(st) = ctx.userdata::<RequireState>() {
    // The prefixed name only where there is no other, as in Node.
    let has_other = |name: &str| name.strip_prefix("node:").is_some_and(|bare| st.registry.serves(bare));
    let mut names: Vec<&str> = st
      .registry
      .names_iter()
      .filter(|name| !has_other(name) && *name != super::LOWERED)
      .collect();
    names.sort_unstable();
    for (i, name) in names.into_iter().enumerate() {
      builtins.set(i, name)?;
    }
  }
  ns.set("builtinModules", builtins)?;
  Ok(ns)
}

/// `node:module` (`createRequire`, `isBuiltin`, `builtinModules`).
pub struct NodeModuleDef;

impl ModuleDef for NodeModuleDef {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("createRequire")?;
    decl.declare("isBuiltin")?;
    decl.declare("builtinModules")?;
    decl.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    let ns = module_namespace(ctx)?;
    exports.export("createRequire", ns.get::<_, Value<'js>>("createRequire")?)?;
    exports.export("isBuiltin", ns.get::<_, Value<'js>>("isBuiltin")?)?;
    exports.export("builtinModules", ns.get::<_, Value<'js>>("builtinModules")?)?;
    exports.export("default", ns)?;
    Ok(())
  }
}

/// Native module entry for `module` / `node:module`.
#[must_use]
pub fn node_module_entry() -> NativeModule {
  NativeModule::new::<NodeModuleDef, _>(["module", "node:module"], module_namespace)
}
