//! Dynamic `.node` addon loading, symbol table retention, process-wide library cache,
//! `process.dlopen`, and native QuickJS ES module bridging.

#![allow(unsafe_code)]

use std::cell::Cell;
use std::ffi::{CStr, CString, c_char, c_int};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};

use rquickjs::module::Declared;
use rquickjs::{Ctx, Exception, Module, Object, Value, qjs};
use rustc_hash::FxHashMap;

use crate::env::{NapiEnv, get_or_init_env, js_is_exception, with_handle_scope};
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
}

// SAFETY: `libloading::Library` handles and function pointers are immutable process-wide
// symbols safe to share across threads.
unsafe impl Send for LoadedAddon {}
unsafe impl Sync for LoadedAddon {}

static LOADED_ADDONS: OnceLock<Mutex<FxHashMap<PathBuf, Arc<LoadedAddon>>>> = OnceLock::new();
static DLOPEN_MUTEX: Mutex<()> = Mutex::new(());

fn addon_cache() -> &'static Mutex<FxHashMap<PathBuf, Arc<LoadedAddon>>> {
  LOADED_ADDONS.get_or_init(|| Mutex::new(FxHashMap::default()))
}

fn open_addon_library(canonical: &Path) -> Result<Arc<LoadedAddon>, String> {
  ensure_symbols_exported();
  {
    let cache = addon_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(found) = cache.get(canonical) {
      return Ok(Arc::clone(found));
    }
  }

  let _dlopen_guard = DLOPEN_MUTEX.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

  // Double-check after acquiring the dlopen lock.
  {
    let cache = addon_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(found) = cache.get(canonical) {
      return Ok(Arc::clone(found));
    }
  }

  PENDING_REGISTER.with(|slot| slot.set(None));
  let library = unsafe { libloading::Library::new(canonical) }
    .map_err(|e| format!("failed to load native addon {}: {e}", canonical.display()))?;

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

  let loaded = Arc::new(LoadedAddon {
    _library: library,
    register,
  });
  addon_cache()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .insert(canonical.to_path_buf(), Arc::clone(&loaded));
  Ok(loaded)
}

unsafe fn run_addon_init(
  env: &mut NapiEnv,
  canonical: &Path,
  addon: &LoadedAddon,
  initial_exports: qjs::JSValue,
) -> Result<qjs::JSValue, String> {
  let fname = canonical.to_string_lossy();
  env.module_filename = CString::new(fname.as_bytes()).ok();

  let raw_ctx = env.ctx;
  let result = unsafe {
    with_handle_scope(env, |env| {
      let dup_exports = qjs::JS_DupValue(raw_ctx, initial_exports);
      let exports_handle = env.push_value(dup_exports);
      let env_ptr = env.as_napi_env();
      let ret = (addon.register)(env_ptr, exports_handle);
      if qjs::JS_HasException(raw_ctx) {
        return Err(());
      }
      if ret.is_null() {
        Ok(qjs::JS_DupValue(raw_ctx, initial_exports))
      } else {
        let ret_val = *ret.cast::<qjs::JSValue>();
        Ok(qjs::JS_DupValue(raw_ctx, ret_val))
      }
    })
  };

  result.map_err(|()| String::new())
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
  let canonical = std::fs::canonicalize(path)
    .map_err(|e| Exception::throw_message(ctx, &format!("cannot resolve native addon {}: {e}", path.display())))?;

  let env_box = get_or_init_env(ctx);
  let env = unsafe { env_box.get_mut() };

  if let Some(&cached) = env.loaded_addons.get(&canonical) {
    let dup = unsafe { qjs::JS_DupValue(env.ctx, cached) };
    return Ok(unsafe { Value::from_raw(ctx.clone(), dup) });
  }

  let addon = open_addon_library(&canonical).map_err(|msg| Exception::throw_message(ctx, &msg))?;
  let initial_exports = unsafe { qjs::JS_NewObject(env.ctx) };
  if js_is_exception(initial_exports) {
    return Err(rquickjs::Error::Exception);
  }
  let res = unsafe { run_addon_init(env, &canonical, &addon, initial_exports) };
  unsafe { qjs::JS_FreeValue(env.ctx, initial_exports) };
  match res {
    Ok(exports_val) => {
      let cached = unsafe { qjs::JS_DupValue(env.ctx, exports_val) };
      env.loaded_addons.insert(canonical, cached);
      Ok(unsafe { Value::from_raw(ctx.clone(), exports_val) })
    },
    Err(msg) if msg.is_empty() => Err(rquickjs::Error::Exception),
    Err(msg) => Err(Exception::throw_message(ctx, &msg)),
  }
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
  let canonical = std::fs::canonicalize(path)
    .map_err(|e| Exception::throw_message(ctx, &format!("cannot resolve native addon {}: {e}", path.display())))?;

  let env_box = get_or_init_env(ctx);
  let env = unsafe { env_box.get_mut() };
  let addon = open_addon_library(&canonical).map_err(|msg| Exception::throw_message(ctx, &msg))?;

  let exports_prop: Value<'js> = module
    .get("exports")
    .unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
  let initial_exports = if exports_prop.is_object() {
    unsafe { qjs::JS_DupValue(env.ctx, exports_prop.as_raw()) }
  } else {
    unsafe { qjs::JS_NewObject(env.ctx) }
  };
  if js_is_exception(initial_exports) {
    return Err(rquickjs::Error::Exception);
  }

  let res = unsafe { run_addon_init(env, &canonical, &addon, initial_exports) };
  unsafe { qjs::JS_FreeValue(env.ctx, initial_exports) };
  match res {
    Ok(exports_val) => {
      let val = unsafe { Value::from_raw(ctx.clone(), exports_val) };
      module.set("exports", val)?;
      Ok(())
    },
    Err(msg) if msg.is_empty() => Err(rquickjs::Error::Exception),
    Err(msg) => Err(Exception::throw_message(ctx, &msg)),
  }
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

/// Table referencing every exported `napi_*` / `node_api_*` / `uv_*` symbol so
/// LTO and dead-stripping never remove symbols that `.node` addons resolve dynamically
/// via `dlopen` (`-undefined dynamic_lookup` / `-rdynamic` / `GetProcAddress`).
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
    // Error & exception
    napi_get_last_error_info as *const (),
    napi_create_error as *const (),
    napi_create_type_error as *const (),
    napi_create_range_error as *const (),
    node_api_create_syntax_error as *const (),
    napi_throw as *const (),
    napi_throw_error as *const (),
    napi_throw_type_error as *const (),
    napi_throw_range_error as *const (),
    node_api_throw_syntax_error as *const (),
    napi_is_error as *const (),
    napi_is_exception_pending as *const (),
    napi_get_and_clear_last_exception as *const (),
    napi_fatal_error as *const (),
    napi_fatal_exception as *const (),
    // Primitives, strings, symbols, dates, bigints, coercions
    napi_get_undefined as *const (),
    napi_get_null as *const (),
    napi_get_global as *const (),
    napi_get_boolean as *const (),
    napi_create_double as *const (),
    napi_create_int32 as *const (),
    napi_create_uint32 as *const (),
    napi_create_int64 as *const (),
    napi_create_string_latin1 as *const (),
    napi_create_string_utf8 as *const (),
    napi_create_string_utf16 as *const (),
    node_api_create_external_string_latin1 as *const (),
    node_api_create_external_string_utf16 as *const (),
    node_api_create_property_key_utf8 as *const (),
    node_api_create_property_key_latin1 as *const (),
    node_api_create_property_key_utf16 as *const (),
    napi_create_symbol as *const (),
    node_api_symbol_for as *const (),
    napi_typeof as *const (),
    napi_get_value_double as *const (),
    napi_get_value_int32 as *const (),
    napi_get_value_uint32 as *const (),
    napi_get_value_int64 as *const (),
    napi_get_value_bool as *const (),
    napi_get_value_string_latin1 as *const (),
    napi_get_value_string_utf8 as *const (),
    napi_get_value_string_utf16 as *const (),
    napi_coerce_to_bool as *const (),
    napi_coerce_to_number as *const (),
    napi_coerce_to_object as *const (),
    napi_coerce_to_string as *const (),
    napi_strict_equals as *const (),
    napi_instanceof as *const (),
    napi_create_date as *const (),
    napi_is_date as *const (),
    napi_get_date_value as *const (),
    napi_create_bigint_int64 as *const (),
    napi_create_bigint_uint64 as *const (),
    napi_create_bigint_words as *const (),
    napi_get_value_bigint_int64 as *const (),
    napi_get_value_bigint_uint64 as *const (),
    napi_get_value_bigint_words as *const (),
    napi_run_script as *const (),
    // Objects, arrays, properties, freeze/seal, type tags
    napi_create_object as *const (),
    node_api_create_object_with_properties as *const (),
    napi_create_array as *const (),
    napi_create_array_with_length as *const (),
    napi_is_array as *const (),
    napi_get_array_length as *const (),
    napi_get_prototype as *const (),
    napi_get_property_names as *const (),
    napi_get_all_property_names as *const (),
    napi_set_property as *const (),
    napi_has_property as *const (),
    napi_get_property as *const (),
    napi_delete_property as *const (),
    napi_has_own_property as *const (),
    napi_set_named_property as *const (),
    napi_has_named_property as *const (),
    napi_get_named_property as *const (),
    napi_set_element as *const (),
    napi_has_element as *const (),
    napi_get_element as *const (),
    napi_delete_element as *const (),
    napi_define_properties as *const (),
    napi_object_freeze as *const (),
    napi_object_seal as *const (),
    napi_type_tag_object as *const (),
    napi_check_object_type_tag as *const (),
    // Functions, classes, callbacks
    napi_create_function as *const (),
    napi_define_class as *const (),
    napi_get_cb_info as *const (),
    napi_get_new_target as *const (),
    napi_call_function as *const (),
    napi_new_instance as *const (),
    napi_async_init as *const (),
    napi_async_destroy as *const (),
    napi_make_callback as *const (),
    napi_open_callback_scope as *const (),
    napi_close_callback_scope as *const (),
    // Wrap, external, references, handle scopes, finalizers
    napi_wrap as *const (),
    napi_unwrap as *const (),
    napi_remove_wrap as *const (),
    napi_add_finalizer as *const (),
    node_api_post_finalizer as *const (),
    napi_create_external as *const (),
    napi_get_value_external as *const (),
    napi_create_reference as *const (),
    napi_delete_reference as *const (),
    napi_reference_ref as *const (),
    napi_reference_unref as *const (),
    napi_get_reference_value as *const (),
    napi_open_handle_scope as *const (),
    napi_close_handle_scope as *const (),
    napi_open_escapable_handle_scope as *const (),
    napi_close_escapable_handle_scope as *const (),
    napi_escape_handle as *const (),
    // Buffers, ArrayBuffers, TypedArrays, DataViews
    napi_is_arraybuffer as *const (),
    napi_create_arraybuffer as *const (),
    napi_create_external_arraybuffer as *const (),
    napi_get_arraybuffer_info as *const (),
    napi_detach_arraybuffer as *const (),
    napi_is_detached_arraybuffer as *const (),
    napi_create_buffer as *const (),
    napi_create_buffer_copy as *const (),
    napi_create_external_buffer as *const (),
    node_api_create_buffer_from_arraybuffer as *const (),
    napi_is_buffer as *const (),
    napi_get_buffer_info as *const (),
    napi_is_typedarray as *const (),
    napi_create_typedarray as *const (),
    napi_get_typedarray_info as *const (),
    napi_is_dataview as *const (),
    napi_create_dataview as *const (),
    napi_get_dataview_info as *const (),
    // Promises, AsyncWork, ThreadsafeFunction, lifecycle, version
    napi_create_promise as *const (),
    napi_resolve_deferred as *const (),
    napi_reject_deferred as *const (),
    napi_is_promise as *const (),
    napi_create_async_work as *const (),
    napi_delete_async_work as *const (),
    napi_queue_async_work as *const (),
    napi_cancel_async_work as *const (),
    napi_create_threadsafe_function as *const (),
    napi_get_threadsafe_function_context as *const (),
    napi_call_threadsafe_function as *const (),
    napi_acquire_threadsafe_function as *const (),
    napi_release_threadsafe_function as *const (),
    napi_ref_threadsafe_function as *const (),
    napi_unref_threadsafe_function as *const (),
    napi_add_env_cleanup_hook as *const (),
    napi_remove_env_cleanup_hook as *const (),
    napi_add_async_cleanup_hook as *const (),
    napi_remove_async_cleanup_hook as *const (),
    napi_set_instance_data as *const (),
    napi_get_instance_data as *const (),
    napi_adjust_external_memory as *const (),
    napi_get_version as *const (),
    napi_get_node_version as *const (),
    node_api_get_module_file_name as *const (),
    napi_get_uv_event_loop as *const (),
    uv_run as *const (),
    napi_module_register as *const (),
  ];
  std::hint::black_box(symbols);
}
