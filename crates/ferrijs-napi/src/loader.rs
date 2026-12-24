//! Dynamic `.node` addon loading, symbol table retention, process-wide library cache,
//! `process.dlopen`, and native QuickJS ES module bridging.

#![allow(unsafe_code)]

use std::cell::Cell;
use std::ffi::{CStr, c_char, c_int};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use rquickjs::module::Declared;
use rquickjs::{Ctx, Exception, Module, Object, Value, qjs};
use rustc_hash::FxHashMap;

use crate::env::{canonical_path, js_is_exception, loaded_exports, new_env, remember_exports, with_handle_scope};
use crate::sys::{napi_addon_register_func, napi_module};

thread_local! {
  /// Captures `napi_module_register()` called from a `.node` library's static
  /// constructor (`__attribute__((constructor))` / `ctor` crate) during `dlopen`.
  static PENDING_REGISTER: Cell<napi_addon_register_func> = const { Cell::new(None) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_module_register(mod_: *mut napi_module) {
  if !mod_.is_null() {
    let reg = unsafe { (*mod_).nm_register_func };
    PENDING_REGISTER.with(|slot| slot.set(reg));
  }
}

struct LoadedAddon {
  /// Kept alive for the process lifetime: Rust `napi-rs` addons hold `OnceLock`/TLS/static
  /// state that is unsafe to `dlclose` and re-open, and POSIX `dlopen` will not re-run
  /// `ctor` constructors on a second open anyway.
  _library: libloading::Library,
  register: unsafe extern "C" fn(crate::sys::napi_env, crate::sys::napi_value) -> crate::sys::napi_value,
  api_version: i32,
}

// SAFETY: `libloading::Library` handles and function pointers are immutable process-wide
// symbols safe to share across threads.
unsafe impl Send for LoadedAddon {}
unsafe impl Sync for LoadedAddon {}

static LOADED_ADDONS: OnceLock<RwLock<FxHashMap<PathBuf, Arc<LoadedAddon>>>> = OnceLock::new();
static DLOPEN_MUTEX: Mutex<()> = Mutex::new(());

fn addon_cache() -> &'static RwLock<FxHashMap<PathBuf, Arc<LoadedAddon>>> {
  LOADED_ADDONS.get_or_init(|| RwLock::new(FxHashMap::default()))
}

/// Open a library with every symbol it needs bound now. Bound on first use,
/// a function this host does not have (libuv's, or V8's) is a jump to
/// address zero in the middle of a script; bound here, it is an error that
/// names the function.
unsafe fn open_library(path: &Path) -> Result<libloading::Library, libloading::Error> {
  #[cfg(unix)]
  {
    use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};
    unsafe { Library::open(Some(path), RTLD_NOW | RTLD_LOCAL) }.map(Into::into)
  }
  #[cfg(not(unix))]
  unsafe {
    libloading::Library::new(path)
  }
}

fn open_addon_library(canonical: &Path) -> Result<Arc<LoadedAddon>, String> {
  ensure_symbols_exported();
  {
    let cache = addon_cache().read().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(found) = cache.get(canonical) {
      return Ok(Arc::clone(found));
    }
  }

  let _dlopen_guard = DLOPEN_MUTEX.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

  // Double-check after acquiring the dlopen lock.
  {
    let cache = addon_cache().read().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(found) = cache.get(canonical) {
      return Ok(Arc::clone(found));
    }
  }

  PENDING_REGISTER.with(|slot| slot.set(None));
  let library = unsafe { open_library(canonical) }.map_err(|e| {
    // The library names what went wrong, a missing function say, only as
    // the error's source.
    let cause = std::error::Error::source(&e).map_or_else(|| e.to_string(), ToString::to_string);
    format!("failed to load native addon {}: {cause}", canonical.display())
  })?;

  // 1. Check whether `ctor` / `NAPI_MODULE` invoked `napi_module_register` during dlopen.
  let register = if let Some(reg) = PENDING_REGISTER.with(|slot| slot.replace(None)) {
    reg
  } else {
    // 2. Otherwise look up the standard Node-API v1+ entry point (`napi_register_module_v1`,
    //    used by `napi-rs` v3 and `NAPI_MODULE_INIT()`).
    let sym: libloading::Symbol<
      '_,
      unsafe extern "C" fn(crate::sys::napi_env, crate::sys::napi_value) -> crate::sys::napi_value,
    > = unsafe { library.get(b"napi_register_module_v1\0") }.map_err(|e| {
      format!(
        "native addon {} has neither `napi_module_register` nor `napi_register_module_v1`: {e}",
        canonical.display()
      )
    })?;
    *sym
  };

  let api_version = unsafe { library.get::<unsafe extern "C" fn() -> i32>(b"node_api_module_get_api_version_v1\0") }
    .map_or(crate::sys::NAPI_VERSION_DEFAULT, |version| unsafe { version() });

  let loaded = Arc::new(LoadedAddon {
    _library: library,
    register,
    api_version,
  });
  addon_cache()
    .write()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .insert(canonical.to_path_buf(), Arc::clone(&loaded));
  Ok(loaded)
}

/// Run the addon's initializer in an environment of its own.
fn initialize<'js>(
  ctx: &Ctx<'js>,
  canonical: &Path,
  addon: &LoadedAddon,
  exports: &Value<'js>,
) -> rquickjs::Result<Value<'js>> {
  let env_box = new_env(ctx, canonical, addon.api_version)?;
  let env = unsafe { env_box.get_mut() };
  let raw_ctx = env.ctx;
  let returned = unsafe {
    with_handle_scope(env, |env| {
      let exports_handle = env.push_value(qjs::JS_DupValue(raw_ctx, exports.as_raw()));
      let returned = (addon.register)(env.as_napi_env(), exports_handle);
      if qjs::JS_HasException(raw_ctx) {
        return None;
      }
      Some(if returned.is_null() {
        exports.clone()
      } else {
        let value = *returned.cast::<qjs::JSValue>();
        Value::from_raw(ctx.clone(), qjs::JS_DupValue(raw_ctx, value))
      })
    })
  };
  returned.ok_or(rquickjs::Error::Exception)
}

/// Load a native `.node` addon into `ctx`'s realm (caching per-realm by canonical path)
/// and return its exports value.
///
/// Checks the realm's `ffi` permission before opening the dynamic library.
///
/// # Errors
///
/// Throws `PermissionDeniedError` when `ffi` is denied, or a JS `Error` when
/// the file cannot be opened or its initializer fails.
pub fn load_addon_value<'js>(ctx: &Ctx<'js>, path: &Path) -> rquickjs::Result<Value<'js>> {
  ferrijs_std::permissions::check_ffi(ctx, path)?;
  let canonical = canonical_path(ctx, path)?;
  if let Some(exports) = loaded_exports(ctx, &canonical)? {
    return Ok(exports);
  }
  let addon = open_addon_library(&canonical).map_err(|msg| Exception::throw_message(ctx, &msg))?;
  let exports = initialize(ctx, &canonical, &addon, &Object::new(ctx.clone())?.into_value())?;
  remember_exports(ctx, canonical, &exports)?;
  Ok(exports)
}

/// Load a native `.node` addon and return its exports as an [`Object`].
///
/// # Errors
///
/// Propagates [`load_addon_value`], or throws a `TypeError` if the addon returned a non-object.
pub fn load_addon<'js>(ctx: &Ctx<'js>, path: &Path) -> rquickjs::Result<Object<'js>> {
  let val = load_addon_value(ctx, path)?;
  val.into_object().ok_or_else(|| {
    Exception::throw_type(
      ctx,
      &format!("native addon {} did not export an object", path.display()),
    )
  })
}

/// Node's `process.dlopen(module, filename[, flags])`.
///
/// Checks the realm's `ffi` permission, runs the addon initializer against `module.exports`,
/// and writes the returned exports back to `module.exports`.
///
/// # Errors
///
/// Propagates permission refusals, load failures, and addon exceptions.
pub fn dlopen<'js>(ctx: &Ctx<'js>, module: &Object<'js>, path: &Path, _flags: i32) -> rquickjs::Result<()> {
  ferrijs_std::permissions::check_ffi(ctx, path)?;
  let canonical = canonical_path(ctx, path)?;
  let addon = open_addon_library(&canonical).map_err(|msg| Exception::throw_message(ctx, &msg))?;
  let given: Value<'js> = module.get("exports")?;
  let exports = if given.is_object() {
    given
  } else {
    Object::new(ctx.clone())?.into_value()
  };
  let exports = initialize(ctx, &canonical, &addon, &exports)?;
  module.set("exports", exports)
}

// --- Native ES Module wrapper for `import addon, { foo } from './addon.node'` ---

unsafe extern "C" fn napi_esm_init(ctx: *mut qjs::JSContext, m: *mut qjs::JSModuleDef) -> c_int {
  let exports_val = unsafe { qjs::JS_GetModulePrivateValue(ctx, m) };
  if js_is_exception(exports_val) {
    return -1;
  }
  if unsafe { qjs::JS_SetModuleExport(ctx, m, c"default".as_ptr(), qjs::JS_DupValue(ctx, exports_val)) } < 0 {
    unsafe { qjs::JS_FreeValue(ctx, exports_val) };
    return -1;
  }
  if unsafe { qjs::JS_VALUE_GET_NORM_TAG(exports_val) } == qjs::JS_TAG_OBJECT {
    let mut tab: *mut qjs::JSPropertyEnum = ptr::null_mut();
    let mut count: u32 = 0;
    let flags = (qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_ENUM_ONLY) as i32;
    if unsafe { qjs::JS_GetOwnPropertyNames(ctx, &raw mut tab, &raw mut count, exports_val, flags) } == 0 {
      for i in 0..count as usize {
        let atom = unsafe { (*tab.add(i)).atom };
        let cstr = unsafe { qjs::JS_AtomToCStringLen(ctx, ptr::null_mut(), atom) };
        if !cstr.is_null() {
          if unsafe { CStr::from_ptr(cstr) } != c"default" {
            let prop_val = unsafe { qjs::JS_GetProperty(ctx, exports_val, atom) };
            if js_is_exception(prop_val) {
              unsafe {
                qjs::JS_FreeCString(ctx, cstr);
                qjs::JS_FreePropertyEnum(ctx, tab, count);
                qjs::JS_FreeValue(ctx, exports_val);
              }
              return -1;
            }
            let r = unsafe { qjs::JS_SetModuleExport(ctx, m, cstr, prop_val) };
            if r < 0 {
              unsafe {
                qjs::JS_FreeCString(ctx, cstr);
                qjs::JS_FreePropertyEnum(ctx, tab, count);
                qjs::JS_FreeValue(ctx, exports_val);
              }
              return -1;
            }
          }
          unsafe { qjs::JS_FreeCString(ctx, cstr) };
        }
      }
      unsafe { qjs::JS_FreePropertyEnum(ctx, tab, count) };
    }
  }
  unsafe { qjs::JS_FreeValue(ctx, exports_val) };
  0
}

thread_local! {
  static PENDING_ESM_EXPORTS: Cell<Option<qjs::JSValue>> = const { Cell::new(None) };
}

unsafe extern "C" fn napi_esm_load_fn(ctx: *mut qjs::JSContext, name: *const c_char) -> *mut qjs::JSModuleDef {
  let Some(exports_val) = PENDING_ESM_EXPORTS.with(|slot| slot.replace(None)) else {
    return ptr::null_mut();
  };
  let m = unsafe { qjs::JS_NewCModule(ctx, name, Some(napi_esm_init)) };
  if m.is_null() {
    unsafe { qjs::JS_FreeValue(ctx, exports_val) };
    return ptr::null_mut();
  }
  if unsafe { qjs::JS_AddModuleExport(ctx, m, c"default".as_ptr()) } < 0 {
    unsafe { qjs::JS_FreeValue(ctx, exports_val) };
    return ptr::null_mut();
  }
  if unsafe { qjs::JS_VALUE_GET_NORM_TAG(exports_val) } == qjs::JS_TAG_OBJECT {
    let mut tab: *mut qjs::JSPropertyEnum = ptr::null_mut();
    let mut count: u32 = 0;
    let flags = (qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_ENUM_ONLY) as i32;
    if unsafe { qjs::JS_GetOwnPropertyNames(ctx, &raw mut tab, &raw mut count, exports_val, flags) } == 0 {
      for i in 0..count as usize {
        let atom = unsafe { (*tab.add(i)).atom };
        let cstr = unsafe { qjs::JS_AtomToCStringLen(ctx, ptr::null_mut(), atom) };
        if !cstr.is_null() {
          if unsafe { CStr::from_ptr(cstr) } != c"default" {
            let _ = unsafe { qjs::JS_AddModuleExport(ctx, m, cstr) };
          }
          unsafe { qjs::JS_FreeCString(ctx, cstr) };
        }
      }
      unsafe { qjs::JS_FreePropertyEnum(ctx, tab, count) };
    }
  }
  // `JS_SetModulePrivateValue` takes ownership of `exports_val`.
  if unsafe { qjs::JS_SetModulePrivateValue(ctx, m, exports_val) } < 0 {
    return ptr::null_mut();
  }
  m
}

/// Declare an ES module backed by a `.node` addon, exporting `default` and every own
/// enumerable string export property.
///
/// # Errors
///
/// Propagates permission checks, addon loading, and module declaration errors.
pub fn declare_addon_module<'js>(ctx: &Ctx<'js>, name: &str, path: &Path) -> rquickjs::Result<Module<'js, Declared>> {
  let exports = load_addon_value(ctx, path)?;
  let owned = unsafe { qjs::JS_DupValue(ctx.as_raw().as_ptr(), exports.as_raw()) };
  PENDING_ESM_EXPORTS.with(|slot| slot.set(Some(owned)));
  let result = unsafe { Module::from_load_fn(ctx.clone(), name.as_bytes(), napi_esm_load_fn) };
  if let Some(leftover) = PENDING_ESM_EXPORTS.with(|slot| slot.replace(None)) {
    unsafe { qjs::JS_FreeValue(ctx.as_raw().as_ptr(), leftover) };
  }
  result
}

macro_rules! define_napi_exports {
  ($($sym:ident),* $(,)?) => {
    /// Table referencing every exported `napi_*` / `node_api_*` / `uv_*` symbol so
    /// LTO and dead-stripping never remove symbols that `.node` addons resolve dynamically
    /// via `dlopen` (`-undefined dynamic_lookup` / `-Wl,--export-dynamic` / `GetProcAddress`).
    #[inline(never)]
    pub fn ensure_symbols_exported() {
      use crate::async_work::*;
      use crate::buffer::*;
      use crate::error::*;
      use crate::function::*;
      use crate::object::*;
      use crate::value::*;
      use crate::wrap::*;

      let symbols: &[*const ()] = &[
        $($sym as *const (),)*
      ];
      std::hint::black_box(symbols);
    }

    // On Windows MSVC, executables do not export `#[no_mangle]` C functions in
    // their PE export table by default. Embedding `/EXPORT:<sym>` directives in
    // the COFF `.drectve` section ensures any `.exe` linking `ferrijs-napi`
    // exports every Node-API symbol for `GetProcAddress(GetModuleHandleW(NULL), ...)`
    // (which `napi-rs` delay-load hooks use), without failing links that do not
    // pull in `ferrijs-napi`.
    #[cfg(all(
      target_os = "windows",
      target_env = "msvc",
      any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    const NAPI_MSVC_DRECTVE_BYTES: &[u8] = concat!($( " /EXPORT:", stringify!($sym), )* " ").as_bytes();

    #[cfg(all(
      target_os = "windows",
      target_env = "msvc",
      any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[used]
    #[unsafe(link_section = ".drectve")]
    static NAPI_MSVC_EXPORTS: [u8; NAPI_MSVC_DRECTVE_BYTES.len()] = {
      let mut buf = [0u8; NAPI_MSVC_DRECTVE_BYTES.len()];
      let mut i = 0;
      while i < NAPI_MSVC_DRECTVE_BYTES.len() {
        buf[i] = NAPI_MSVC_DRECTVE_BYTES[i];
        i += 1;
      }
      buf
    };
  };
}

define_napi_exports!(
  // Error & exception
  napi_get_last_error_info,
  napi_create_error,
  napi_create_type_error,
  napi_create_range_error,
  node_api_create_syntax_error,
  napi_throw,
  napi_throw_error,
  napi_throw_type_error,
  napi_throw_range_error,
  node_api_throw_syntax_error,
  napi_is_error,
  napi_is_exception_pending,
  napi_get_and_clear_last_exception,
  napi_fatal_error,
  napi_fatal_exception,
  // Primitives, strings, symbols, dates, bigints, coercions
  napi_get_undefined,
  napi_get_null,
  napi_get_global,
  napi_get_boolean,
  napi_create_double,
  napi_create_int32,
  napi_create_uint32,
  napi_create_int64,
  napi_create_string_latin1,
  napi_create_string_utf8,
  napi_create_string_utf16,
  node_api_create_external_string_latin1,
  node_api_create_external_string_utf16,
  node_api_create_property_key_utf8,
  node_api_create_property_key_latin1,
  node_api_create_property_key_utf16,
  napi_create_symbol,
  node_api_symbol_for,
  napi_typeof,
  napi_get_value_double,
  napi_get_value_int32,
  napi_get_value_uint32,
  napi_get_value_int64,
  napi_get_value_bool,
  napi_get_value_string_latin1,
  napi_get_value_string_utf8,
  napi_get_value_string_utf16,
  napi_coerce_to_bool,
  napi_coerce_to_number,
  napi_coerce_to_object,
  napi_coerce_to_string,
  napi_strict_equals,
  napi_instanceof,
  napi_create_date,
  napi_is_date,
  napi_get_date_value,
  napi_create_bigint_int64,
  napi_create_bigint_uint64,
  napi_create_bigint_words,
  napi_get_value_bigint_int64,
  napi_get_value_bigint_uint64,
  napi_get_value_bigint_words,
  napi_run_script,
  // Objects, arrays, properties, freeze/seal, type tags
  napi_create_object,
  node_api_create_object_with_properties,
  napi_create_array,
  napi_create_array_with_length,
  napi_is_array,
  napi_get_array_length,
  napi_get_prototype,
  node_api_set_prototype,
  napi_get_property_names,
  napi_get_all_property_names,
  napi_set_property,
  napi_has_property,
  napi_get_property,
  napi_delete_property,
  napi_has_own_property,
  napi_set_named_property,
  napi_has_named_property,
  napi_get_named_property,
  napi_set_element,
  napi_has_element,
  napi_get_element,
  napi_delete_element,
  napi_define_properties,
  napi_object_freeze,
  napi_object_seal,
  napi_type_tag_object,
  napi_check_object_type_tag,
  // Functions, classes, callbacks
  napi_create_function,
  napi_define_class,
  napi_get_cb_info,
  napi_get_new_target,
  napi_call_function,
  napi_new_instance,
  napi_async_init,
  napi_async_destroy,
  napi_make_callback,
  napi_open_callback_scope,
  napi_close_callback_scope,
  // Wrap, external, references, handle scopes, finalizers
  napi_wrap,
  napi_unwrap,
  napi_remove_wrap,
  napi_add_finalizer,
  node_api_post_finalizer,
  napi_create_external,
  napi_get_value_external,
  napi_create_reference,
  napi_delete_reference,
  napi_reference_ref,
  napi_reference_unref,
  napi_get_reference_value,
  napi_open_handle_scope,
  napi_close_handle_scope,
  napi_open_escapable_handle_scope,
  napi_close_escapable_handle_scope,
  napi_escape_handle,
  // Buffers, ArrayBuffers, TypedArrays, DataViews
  napi_is_arraybuffer,
  node_api_is_sharedarraybuffer,
  node_api_create_sharedarraybuffer,
  node_api_create_external_sharedarraybuffer,
  napi_create_arraybuffer,
  napi_create_external_arraybuffer,
  napi_get_arraybuffer_info,
  napi_detach_arraybuffer,
  napi_is_detached_arraybuffer,
  napi_create_buffer,
  napi_create_buffer_copy,
  napi_create_external_buffer,
  node_api_create_buffer_from_arraybuffer,
  napi_is_buffer,
  napi_get_buffer_info,
  napi_is_typedarray,
  napi_create_typedarray,
  napi_get_typedarray_info,
  napi_is_dataview,
  napi_create_dataview,
  napi_get_dataview_info,
  // Promises, AsyncWork, ThreadsafeFunction, lifecycle, version
  napi_create_promise,
  napi_resolve_deferred,
  napi_reject_deferred,
  napi_is_promise,
  napi_create_async_work,
  napi_delete_async_work,
  napi_queue_async_work,
  napi_cancel_async_work,
  napi_create_threadsafe_function,
  napi_get_threadsafe_function_context,
  napi_call_threadsafe_function,
  napi_acquire_threadsafe_function,
  napi_release_threadsafe_function,
  napi_ref_threadsafe_function,
  napi_unref_threadsafe_function,
  napi_add_env_cleanup_hook,
  napi_remove_env_cleanup_hook,
  napi_add_async_cleanup_hook,
  napi_remove_async_cleanup_hook,
  napi_set_instance_data,
  napi_get_instance_data,
  napi_adjust_external_memory,
  napi_get_version,
  napi_get_node_version,
  node_api_get_module_file_name,
  napi_get_uv_event_loop,
  uv_run,
  napi_module_register,
);
