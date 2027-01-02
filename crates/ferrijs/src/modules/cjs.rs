//! `CommonJS` files of a staged [`ModuleGraph`](super::ModuleGraph), run the
//! way Node runs them.
//!
//! The bundler compiles each one to a script of its own holding the function
//! `(function (exports, require, module, __filename, __dirname) { ... })`,
//! staged under [`CJS_PREFIX`] and its path. A file runs when something first
//! requires it and not before, in sloppy mode unless it says otherwise, and
//! a cycle sees what the other file has exported so far. `require.cache` is
//! the one the realm's own `require` keeps, so a file has one instance
//! however it is reached.
//!
//! An ES module that imports such a file gets a facade the bundler wrote,
//! which calls [`load`] through the [`RUNTIME`] module and exports the
//! result. What a script requires that is itself an ES module, or that only
//! the host's loaders serve, cannot be loaded from inside a call, so the
//! facade imports those first and hands their namespaces over.

use std::path::{Path, PathBuf};

use rquickjs::function::{Opt, This};
use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::object::Property;
use rquickjs::{Array, Ctx, Exception, Function, JsLifetime, Object, Persistent, Value, qjs};

use super::require;
use super::staged::{staged_script, staged_target};

/// What the id of a staged `CommonJS` script starts with, before its path.
pub const CJS_PREFIX: &str = "ferrijs-cjs:";
/// The module a facade imports `load` from.
pub const RUNTIME: &str = "ferrijs:cjs";

/// The namespaces facades have handed over, and what they became as the
/// result of a `require`.
struct HoistedUd(Persistent<Object<'static>>);

// SAFETY: a `Persistent` is restored on the runtime it was saved on.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for HoistedUd {
  type Changed<'to> = HoistedUd;
}

fn hoisted<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  if let Some(ud) = ctx.userdata::<HoistedUd>() {
    return ud.0.clone().restore(ctx);
  }
  let object = Object::new(ctx.clone())?;
  object.set_prototype(None)?;
  ferrijs_std::utils::userdata::keep(ctx, HoistedUd(Persistent::save(ctx, object.clone())));
  Ok(object)
}

pub(super) fn script_path(id: &str) -> &str {
  id.strip_prefix(CJS_PREFIX).unwrap_or(id)
}

/// The function a staged script evaluates to.
#[allow(unsafe_code)]
fn wrapper<'js>(ctx: &Ctx<'js>, id: &str) -> rquickjs::Result<Function<'js>> {
  let Some(bytecode) = staged_script(ctx, id) else {
    return Err(require::not_found(ctx, script_path(id)));
  };
  let raw = ctx.as_raw().as_ptr();
  // SAFETY: the bytes were written by `JS_WriteObject` on an engine whose
  // ABI tag matched, as every staged module's are.
  let function = unsafe {
    let script = qjs::JS_ReadObject(
      raw,
      bytecode.as_ptr(),
      bytecode.len() as _,
      qjs::JS_READ_OBJ_BYTECODE.cast_signed(),
    );
    if qjs::JS_VALUE_GET_NORM_TAG(script) == qjs::JS_TAG_EXCEPTION {
      return Err(rquickjs::Error::Exception);
    }
    let function = qjs::JS_EvalFunction(raw, script);
    if qjs::JS_VALUE_GET_NORM_TAG(function) == qjs::JS_TAG_EXCEPTION {
      return Err(rquickjs::Error::Exception);
    }
    Value::from_raw(ctx.clone(), function)
  };
  function
    .into_function()
    .ok_or_else(|| Exception::throw_internal(ctx, &format!("`{id}` is not a CommonJS script")))
}

/// `module.exports` of the script `id`, running it on the first call.
fn run<'js>(ctx: &Ctx<'js>, id: &str, main: bool) -> rquickjs::Result<Value<'js>> {
  let path = script_path(id);
  let cache = require::require_cache_object(ctx)?;
  if let Ok(existing) = cache.get::<_, Value<'js>>(path)
    && let Some(module) = existing.as_object()
  {
    return module.get("exports");
  }

  let dirname = Path::new(path)
    .parent()
    .map_or_else(|| String::from("."), |dir| dir.to_string_lossy().into_owned());
  let exports = Object::new(ctx.clone())?;
  let module = Object::new(ctx.clone())?;
  module.set("id", if main { "." } else { path })?;
  module.set("filename", path)?;
  module.set("path", dirname.as_str())?;
  module.set("exports", exports.clone())?;
  module.set("loaded", false)?;
  module.set("children", Array::new(ctx.clone())?)?;
  module.set("paths", Array::new(ctx.clone())?)?;
  let require = require_for(ctx, id, main.then_some(&module))?;
  module.set("require", require.clone())?;
  // Cached before it runs, for a cycle to find.
  cache.set(path, module.clone())?;

  let time = super::times::start(ctx, id);
  let outcome = wrapper(ctx, id).and_then(|body| {
    body.call::<_, Value<'js>>((
      This(exports.clone()),
      exports.clone(),
      require,
      module.clone(),
      path,
      dirname.as_str(),
    ))
  });
  drop(time);
  if let Err(error) = outcome {
    let _ = cache.remove(path);
    return Err(error);
  }
  module.set("loaded", true)?;
  module.get("exports")
}

/// Whether the script `id` has begun to run and is not done.
#[must_use]
pub fn is_script_running(ctx: &Ctx<'_>, id: &str) -> bool {
  let module = require::require_cache_object(ctx).and_then(|cache| cache.get::<_, Option<Object<'_>>>(script_path(id)));
  let loaded = module.map(|module| module.map(|module| module.get::<_, bool>("loaded")));
  matches!(loaded, Ok(Some(Ok(false))))
}

/// The `require` of the script `id`.
fn require_for<'js>(ctx: &Ctx<'js>, id: &str, main: Option<&Object<'js>>) -> rquickjs::Result<Function<'js>> {
  let from = id.to_owned();
  let require = Function::new(ctx.clone(), move |ctx: Ctx<'js>, specifier: String| {
    require_from(&ctx, &from, &specifier)
  })?
  .with_name("require")?;

  let from = id.to_owned();
  let resolve = Function::new(ctx.clone(), move |ctx: Ctx<'js>, specifier: String| {
    if let Some(target) = staged_target(&ctx, &from, &specifier) {
      return Ok(target);
    }
    require::resolve_from(&ctx, &directory(&from), specifier)
  })?;
  require.set("resolve", resolve)?;
  require.set("cache", require::require_cache_object(ctx)?)?;
  match main {
    Some(module) => require.set("main", module.clone())?,
    None => require.set("main", Value::new_undefined(ctx.clone()))?,
  }
  Ok(require)
}

fn directory(id: &str) -> PathBuf {
  Path::new(script_path(id))
    .parent()
    .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn require_from<'js>(ctx: &Ctx<'js>, id: &str, specifier: &str) -> rquickjs::Result<Value<'js>> {
  if let Some(target) = staged_target(ctx, id, specifier) {
    let script = format!("{CJS_PREFIX}{target}");
    if staged_script(ctx, &script).is_some() {
      return run(ctx, &script, false);
    }
    if let Some(exports) = from_hoisted(ctx, &target, false)? {
      return Ok(exports);
    }
    // A native addon, which only its own `require` may open.
    if let Some(exports) = require::load_file(ctx, None, &target)? {
      return Ok(exports);
    }
  }
  if let Some(namespace) = require::builtin(ctx, specifier)? {
    return Ok(namespace.into_value());
  }
  if let Some(exports) = from_hoisted(ctx, specifier, true)? {
    return Ok(exports);
  }
  match require::load_file(ctx, Some(&directory(id)), specifier)? {
    Some(exports) => Ok(exports),
    None => Err(require::not_found(ctx, specifier)),
  }
}

/// What `require` answers for a module only an `import` could load.
///
/// Node's rule for an ES module: the value it exports as `module.exports`,
/// or its namespace, marked `__esModule` when it has a default export so a
/// transpiled importer reads that. Data (JSON, text) is its default, and so
/// is a host's module that has nothing else.
fn from_hoisted<'js>(ctx: &Ctx<'js>, key: &str, external: bool) -> rquickjs::Result<Option<Value<'js>>> {
  let table = hoisted(ctx)?;
  let converted = format!("require {key}");
  if table.contains_key(converted.as_str())? {
    return table.get(converted.as_str()).map(Some);
  }
  let Some(namespace) = table.get::<_, Option<Object<'js>>>(key)? else {
    return Ok(None);
  };
  let is_code = Path::new(key)
    .extension()
    .and_then(|ext| ext.to_str())
    .is_some_and(|ext| matches!(ext, "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx"));
  let is_data = (!external && !is_code) || (external && namespace.keys::<String>().count() == 1);
  let exports: Value<'js> =
    if is_data && namespace.contains_key("default")? && !namespace.contains_key("module.exports")? {
      namespace.get("default")?
    } else {
      as_required(ctx, namespace)?
    };
  table.set(converted, exports.clone())?;
  Ok(Some(exports))
}

/// What `require` answers for an ES module with this namespace, once it has run.
pub(super) fn as_required<'js>(ctx: &Ctx<'js>, namespace: Object<'js>) -> rquickjs::Result<Value<'js>> {
  if namespace.contains_key("module.exports")? {
    return namespace.get("module.exports");
  }
  if !namespace.contains_key("default")? || namespace.contains_key("__esModule")? {
    return Ok(namespace.into_value());
  }
  let copy = Object::new(ctx.clone())?;
  copy.set("__esModule", true)?;
  for name in namespace.keys::<String>() {
    let name = name?;
    copy.set(name.as_str(), namespace.get::<_, Value<'js>>(name.as_str())?)?;
  }
  let tag: Value<'js> = ferrijs_std::utils::primordials::original::<Object<'js>>(ctx, "Symbol")?.get("toStringTag")?;
  copy.prop(rquickjs::Atom::from_value(ctx.clone(), &tag)?, Property::from("Module"))?;
  Ok(copy.into_value())
}

/// Run the script `id` for a facade, once the namespaces it needs are in.
fn load<'js>(ctx: Ctx<'js>, id: String, namespaces: Opt<Object<'js>>, main: Opt<bool>) -> rquickjs::Result<Value<'js>> {
  if let Some(namespaces) = namespaces.0 {
    let table = hoisted(&ctx)?;
    for entry in namespaces.props::<String, Value<'js>>() {
      let (key, namespace) = entry?;
      table.set(key, namespace)?;
    }
  }
  run(&ctx, &id, main.0.unwrap_or(false))
}

/// The [`RUNTIME`] module.
pub(crate) struct CjsRuntime;

impl ModuleDef for CjsRuntime {
  fn declare(declare: &Declarations<'_>) -> rquickjs::Result<()> {
    declare.declare("load")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    exports.export("load", Function::new(ctx.clone(), load)?)?;
    Ok(())
  }
}
