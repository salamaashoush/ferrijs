//! `globalThis.require` and `node:module` (`createRequire`, `isBuiltin`, `builtinModules`).
//!
//! A CommonJS source (`const { x } = require('node:fs')`) is bundled
//! into an `__require("…")` call for any EXTERNAL specifier, and a
//! bundler's helper defers to a global `require` when one exists.
//! Native specifiers come from the realm's [`ModuleRegistry`]; when the
//! `napi` feature is enabled, `.node` native addons (including `napi-rs`
//! packages) are also resolved and loaded under the realm's `ffi` grant.
//!
//! `require.resolve(spec)` is Node's, answered relative to the file that
//! WROTE the call (through the source map, since bundling erased it).
//! The walk reads `package.json` files, so it runs under the `read`
//! grant.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Array, Ctx, Exception, Function, JsLifetime, Object, Value};

use super::registry::{ModuleRegistry, NativeModule};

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
/// shares the exact same hooks, registry, and N-API toggle as `globalThis.require`.
#[derive(Clone)]
struct RequireState {
  registry: Arc<ModuleRegistry>,
  hooks: Arc<Vec<Arc<dyn RequireHook>>>,
  #[cfg(feature = "napi")]
  napi_enabled: bool,
}

#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for RequireState {
  type Changed<'to> = RequireState;
}

fn default_base_dir(ctx: &Ctx<'_>) -> PathBuf {
  crate::source_map::caller_source_file(ctx)
    .and_then(|file| file.parent().map(Path::to_path_buf))
    .or_else(|| {
      let cwd = ferrijs_std::node::path::cwd(ctx);
      (!cwd.is_empty()).then(|| PathBuf::from(cwd.as_ref()))
    })
    .or_else(|| std::env::current_dir().ok())
    .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(feature = "napi")]
fn try_load_napi_addon<'js>(
  ctx: &Ctx<'js>,
  base_dir: Option<&Path>,
  specifier: &str,
) -> rquickjs::Result<Option<Object<'js>>> {
  let looks_like_node = Path::new(specifier)
    .extension()
    .is_some_and(|ext| ext.eq_ignore_ascii_case("node"));
  let base = base_dir.map_or_else(|| default_base_dir(ctx), Path::to_path_buf);

  let resolved = if Path::new(specifier).is_absolute() && looks_like_node {
    Some(PathBuf::from(specifier))
  } else if looks_like_node && (specifier.starts_with("./") || specifier.starts_with("../")) {
    Some(base.join(specifier))
  } else {
    // Try Node's resolution (handles `@scope/pkg-darwin-arm64` whose package.json main is `*.node`,
    // or `./addon` without the `.node` suffix).
    ferrijs_std::node::require_resolve::resolve(&base, specifier)
      .ok()
      .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("node"))
  };

  let Some(path) = resolved else {
    return Ok(None);
  };
  let obj = ferrijs_napi::load_addon(ctx, &path)?;
  Ok(Some(obj))
}

#[allow(unsafe_code)]
fn build_require_fn<'js>(
  ctx: &Ctx<'js>,
  state: RequireState,
  fixed_base: Option<PathBuf>,
) -> rquickjs::Result<Function<'js>> {
  let st = state.clone();
  #[cfg(feature = "napi")]
  let fixed_for_req = fixed_base.clone();
  let require = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, specifier: rquickjs::String<'js>| -> rquickjs::Result<Object<'js>> {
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
          Ok(ns)
        } else if let Some(ns) = st.registry.namespace(&ctx, &spec)? {
          Ok(ns)
        } else {
          #[cfg(feature = "napi")]
          if st.napi_enabled
            && let Some(addon) = try_load_napi_addon(&ctx, fixed_for_req.as_deref(), &spec)?
          {
            unsafe { rquickjs::qjs::JS_FreeCString(raw_ctx, ptr) };
            return Ok(addon);
          }
          Err(Exception::throw_type(
            &ctx,
            &format!(
              "require('{spec}') is not available: only the runtime's native modules ({}) can be require()d",
              st.registry.names().join(", ")
            ),
          ))
        }
      };
      unsafe { rquickjs::qjs::JS_FreeCString(raw_ctx, ptr) };
      res
    },
  )?;

  let resolve = Function::new(ctx.clone(), move |ctx: Ctx<'js>, specifier: String| {
    // Node answers a builtin with the specifier itself.
    if state.registry.serves(&specifier) || state.hooks.iter().any(|h| h.is_builtin(&specifier)) {
      return Ok(specifier);
    }
    let base = fixed_base.clone().unwrap_or_else(|| default_base_dir(&ctx));
    ferrijs_std::permissions::check_read(&ctx, &base)?;
    ferrijs_std::node::require_resolve::resolve(&base, &specifier)
      .map(|path| path.to_string_lossy().into_owned())
      .map_err(|message| Exception::throw_message(&ctx, &message))
  })?;
  require.set("resolve", resolve)?;
  Ok(require)
}

/// Install `globalThis.require`.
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
  let state = RequireState {
    registry,
    hooks: Arc::new(hooks),
    #[cfg(feature = "napi")]
    napi_enabled,
  };
  let _ = ctx.store_userdata(state.clone());
  let require = build_require_fn(ctx, state, None)?;
  ctx.globals().set("require", require)
}

/// Convert a `createRequire(filenameOrUrl)` argument (file path or `file://` URL) into its base directory.
fn parse_create_require_base(ctx: &Ctx<'_>, input: &str) -> rquickjs::Result<PathBuf> {
  let file_path = if input.starts_with("file://") {
    let url = url::Url::parse(input)
      .map_err(|e| Exception::throw_type(ctx, &format!("createRequire: invalid URL '{input}': {e}")))?;
    url
      .to_file_path()
      .map_err(|()| Exception::throw_type(ctx, &format!("createRequire: URL '{input}' is not a file path")))?
  } else {
    PathBuf::from(input)
  };
  Ok(
    file_path
      .parent()
      .filter(|p| !p.as_os_str().is_empty())
      .map_or_else(|| PathBuf::from("."), Path::to_path_buf),
  )
}

fn create_require<'js>(ctx: Ctx<'js>, filename: Value<'js>) -> rquickjs::Result<Function<'js>> {
  let raw = if let Some(s) = filename.as_string() {
    s.to_string()?
  } else if let Some(obj) = filename.as_object() {
    // Support `URL` instances (`createRequire(new URL(import.meta.url))`).
    obj
      .get::<_, String>("href")
      .map_err(|_| Exception::throw_type(&ctx, "createRequire expects a file path or file URL"))?
  } else {
    return Err(Exception::throw_type(
      &ctx,
      "createRequire expects a file path or file URL",
    ));
  };
  let base = parse_create_require_base(&ctx, &raw)?;
  let state = ctx
    .userdata::<RequireState>()
    .map(|ud| (*ud).clone())
    .ok_or_else(|| Exception::throw_internal(&ctx, "require state is not installed on this realm"))?;
  build_require_fn(&ctx, state, Some(base))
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
    for (i, name) in st.registry.names_iter().enumerate() {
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
