//! Node-API object wrapping, externals, finalizers, strong/weak references, and handle scopes.

#![allow(unsafe_code)]

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;
use std::rc::Rc;

use rquickjs::qjs;

use crate::env::{
  FinalizerEntry, NapiEnv, NapiExternalData, NapiLoopEvent, ScopeMark, check_arg, check_env, js_is_exception, read_val,
};
use crate::object::is_object_like;
use crate::sys::{
  Status, napi_env, napi_escapable_handle_scope, napi_finalize, napi_handle_scope, napi_ref, napi_status, napi_value,
  node_api_basic_env, node_api_basic_finalize,
};

// --- Handle Scopes ---
// Pack `ScopeMark` directly into the opaque `napi_handle_scope` pointer
// (`(chunk_idx << 10) | (slot_idx << 1) | 1`, always non-null and odd) so
// `napi_open_handle_scope` / `napi_close_handle_scope` do zero heap allocation.
const SCOPE_SLOT_SHIFT: u32 = 1;
const SCOPE_CHUNK_SHIFT: u32 = 10;
const SCOPE_SLOT_MASK: usize = (1 << (SCOPE_CHUNK_SHIFT - SCOPE_SLOT_SHIFT)) - 1;

struct EscapableHandleScopeRecord {
  mark: ScopeMark,
  escape_slot: *mut qjs::JSValue,
  escaped: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_open_handle_scope(env: napi_env, result: *mut napi_handle_scope) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let mark = env.arena.mark();
  env.open_handle_scopes += 1;
  let packed = (mark.chunk_idx << SCOPE_CHUNK_SHIFT) | (mark.slot_idx << SCOPE_SLOT_SHIFT) | 1;
  unsafe { *result = std::ptr::without_provenance_mut(packed) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_close_handle_scope(env: napi_env, scope: napi_handle_scope) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, scope);
  if env.open_handle_scopes == 0 {
    return env.set_last_error(Status::napi_handle_scope_mismatch);
  }
  let packed = scope.addr();
  let mark = ScopeMark {
    chunk_idx: packed >> SCOPE_CHUNK_SHIFT,
    slot_idx: (packed >> SCOPE_SLOT_SHIFT) & SCOPE_SLOT_MASK,
  };
  env.open_handle_scopes -= 1;
  unsafe { env.arena.rewind(env.rt, mark) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_open_escapable_handle_scope(
  env: napi_env,
  result: *mut napi_escapable_handle_scope,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  // Reserve 1 slot in the parent scope BEFORE taking the inner scope's mark!
  let escape_slot = env.arena.reserve_escape_slot();
  let mark = env.arena.mark();
  env.open_handle_scopes += 1;
  let rec = Box::into_raw(Box::new(EscapableHandleScopeRecord {
    mark,
    escape_slot,
    escaped: false,
  }));
  unsafe { *result = rec.cast() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_close_escapable_handle_scope(
  env: napi_env,
  scope: napi_escapable_handle_scope,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, scope);
  if env.open_handle_scopes == 0 {
    return env.set_last_error(Status::napi_handle_scope_mismatch);
  }
  let rec = unsafe { Box::from_raw(scope.cast::<EscapableHandleScopeRecord>()) };
  env.open_handle_scopes -= 1;
  unsafe { env.arena.rewind(env.rt, rec.mark) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_escape_handle(
  env: napi_env,
  scope: napi_escapable_handle_scope,
  escapee: napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, scope);
  check_arg!(env, result);
  let val = read_val!(env, escapee);
  let rec = unsafe { &mut *scope.cast::<EscapableHandleScopeRecord>() };
  if rec.escaped {
    return env.set_last_error(Status::napi_escape_called_twice);
  }
  rec.escaped = true;
  unsafe {
    *rec.escape_slot = qjs::JS_DupValue(env.ctx, val);
    *result = rec.escape_slot.cast();
  }
  Status::napi_ok
}

// --- Strong & Weak References (`napi_ref`) ---

struct NapiRef {
  /// Raw `JSValue`. Owned (refcount incremented) iff `refcount > 0`;
  /// non-owning weak pointer while `refcount == 0` and `alive.get() == true`.
  value: qjs::JSValue,
  refcount: u32,
  /// Shared with the target object's `NapiObjectMeta::weak_refs` so GC marks
  /// this `false` when the target object is collected.
  alive: Option<Rc<Cell<bool>>>,
}

unsafe fn attach_weak_tracker(env: &mut NapiEnv, val: qjs::JSValue) -> Result<Option<Rc<Cell<bool>>>, napi_status> {
  if !is_object_like(val) {
    return Ok(None);
  }
  let meta_ptr = unsafe { env.get_or_create_object_meta(val)? };
  let alive = Rc::new(Cell::new(true));
  unsafe { (*meta_ptr).weak_refs.push(Rc::downgrade(&alive)) };
  Ok(Some(alive))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_reference(
  env: napi_env,
  value: napi_value,
  initial_refcount: u32,
  result: *mut napi_ref,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  let (stored, alive) = if initial_refcount > 0 {
    let dup = unsafe { qjs::JS_DupValue(env.ctx, val) };
    (dup, None)
  } else {
    let tracker = match unsafe { attach_weak_tracker(env, val) } {
      Ok(t) => t,
      Err(s) => return s,
    };
    (val, tracker)
  };
  let r = Box::into_raw(Box::new(NapiRef {
    value: stored,
    refcount: initial_refcount,
    alive,
  }));
  unsafe { *result = r.cast() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_reference(env: napi_env, ref_: napi_ref) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, ref_);
  let r = unsafe { Box::from_raw(ref_.cast::<NapiRef>()) };
  if r.refcount > 0 {
    unsafe { qjs::JS_FreeValueRT(env.rt, r.value) };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reference_ref(env: napi_env, ref_: napi_ref, result: *mut u32) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, ref_);
  let r = unsafe { &mut *ref_.cast::<NapiRef>() };
  if r.refcount == 0 {
    let still_alive = match &r.alive {
      Some(flag) => flag.get(),
      None => !is_object_like(r.value),
    };
    if still_alive {
      r.value = unsafe { qjs::JS_DupValue(env.ctx, r.value) };
    }
  }
  r.refcount = r.refcount.saturating_add(1);
  if !result.is_null() {
    unsafe { *result = r.refcount };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reference_unref(env: napi_env, ref_: napi_ref, result: *mut u32) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, ref_);
  let r = unsafe { &mut *ref_.cast::<NapiRef>() };
  if r.refcount == 0 {
    return env.set_last_error(Status::napi_generic_failure);
  }
  r.refcount -= 1;
  if r.refcount == 0 {
    if r.alive.is_none() && is_object_like(r.value) {
      match unsafe { attach_weak_tracker(env, r.value) } {
        Ok(t) => r.alive = t,
        Err(s) => {
          r.refcount = 1;
          return s;
        },
      }
    }
    unsafe { qjs::JS_FreeValueRT(env.rt, r.value) };
  }
  if !result.is_null() {
    unsafe { *result = r.refcount };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_reference_value(
  env: napi_env,
  ref_: napi_ref,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, ref_);
  check_arg!(env, result);
  let r = unsafe { &*ref_.cast::<NapiRef>() };
  if r.refcount == 0 {
    let alive = match &r.alive {
      Some(flag) => flag.get(),
      None => !is_object_like(r.value),
    };
    if !alive {
      unsafe { *result = ptr::null_mut() };
      return Status::napi_ok;
    }
  }
  let dup = unsafe { qjs::JS_DupValue(env.ctx, r.value) };
  unsafe { *result = env.push_value(dup) };
  Status::napi_ok
}

// --- Wrap / Unwrap / RemoveWrap / Finalizers ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_wrap(
  env: napi_env,
  js_object: napi_value,
  native_object: *mut c_void,
  finalize_cb: napi_finalize,
  finalize_hint: *mut c_void,
  result: *mut napi_ref,
) -> napi_status {
  let env = check_env!(env);
  let obj = read_val!(env, js_object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let meta_ptr = match unsafe { env.get_or_create_object_meta(obj) } {
    Ok(p) => p,
    Err(s) => return s,
  };
  let meta = unsafe { &mut *meta_ptr };
  if meta.wrap.is_some() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  meta.wrap = Some(FinalizerEntry {
    data: native_object,
    finalize_cb,
    finalize_hint,
  });
  if !result.is_null() {
    return unsafe { napi_create_reference(env.as_napi_env(), js_object, 0, result) };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_unwrap(env: napi_env, js_object: napi_value, result: *mut *mut c_void) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let obj = read_val!(env, js_object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  // Fast path: direct opaque pointer load on `napi_define_class` instances.
  let direct = unsafe { qjs::JS_GetOpaque(obj, env.wrapped_class_id) };
  if !direct.is_null() {
    let meta = unsafe { &*direct.cast::<crate::env::NapiObjectMeta>() };
    return match &meta.wrap {
      Some(entry) => {
        unsafe { *result = entry.data };
        Status::napi_ok
      },
      None => env.set_last_error(Status::napi_invalid_arg),
    };
  }
  match unsafe { env.get_object_meta(obj) } {
    Ok(Some(meta_ptr)) => match unsafe { &(*meta_ptr).wrap } {
      Some(entry) => {
        unsafe { *result = entry.data };
        Status::napi_ok
      },
      None => env.set_last_error(Status::napi_invalid_arg),
    },
    Ok(None) => env.set_last_error(Status::napi_invalid_arg),
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_remove_wrap(
  env: napi_env,
  js_object: napi_value,
  result: *mut *mut c_void,
) -> napi_status {
  let env = check_env!(env);
  let obj = read_val!(env, js_object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let meta_ptr = match unsafe { env.get_object_meta(obj) } {
    Ok(Some(p)) => p,
    Ok(None) => return env.set_last_error(Status::napi_invalid_arg),
    Err(s) => return s,
  };
  let Some(entry) = (unsafe { (*meta_ptr).wrap.take() }) else {
    return env.set_last_error(Status::napi_invalid_arg);
  };
  if !result.is_null() {
    unsafe { *result = entry.data };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_add_finalizer(
  env: napi_env,
  js_object: napi_value,
  finalize_data: *mut c_void,
  finalize_cb: napi_finalize,
  finalize_hint: *mut c_void,
  result: *mut napi_ref,
) -> napi_status {
  let env = check_env!(env);
  let obj = read_val!(env, js_object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let meta_ptr = match unsafe { env.get_or_create_object_meta(obj) } {
    Ok(p) => p,
    Err(s) => return s,
  };
  unsafe {
    (*meta_ptr).finalizers.push(FinalizerEntry {
      data: finalize_data,
      finalize_cb,
      finalize_hint,
    });
  }
  if !result.is_null() {
    return unsafe { napi_create_reference(env.as_napi_env(), js_object, 0, result) };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_post_finalizer(
  env: node_api_basic_env,
  finalize_cb: node_api_basic_finalize,
  finalize_data: *mut c_void,
  finalize_hint: *mut c_void,
) -> napi_status {
  let env = check_env!(env.cast::<crate::sys::napi_env__>());
  let Some(cb) = finalize_cb else {
    return env.set_last_error(Status::napi_invalid_arg);
  };
  if env.is_torn_down() {
    unsafe { cb(env.as_napi_env().cast(), finalize_data, finalize_hint) };
    return Status::napi_ok;
  }
  let _ = env.loop_tx.send(NapiLoopEvent::PostFinalizer {
    finalize_cb: Some(cb),
    data: finalize_data,
    hint: finalize_hint,
  });
  Status::napi_ok
}

// --- External ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_external(
  env: napi_env,
  data: *mut c_void,
  finalize_cb: napi_finalize,
  finalize_hint: *mut c_void,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let Some(env_arc) = env.arc() else {
    return env.set_last_error(Status::napi_generic_failure);
  };
  let obj = unsafe { qjs::JS_NewObjectClass(env.ctx, env.external_class_id) };
  if js_is_exception(obj) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let payload = Box::into_raw(Box::new(NapiExternalData {
    env: env_arc,
    data,
    finalize_cb,
    finalize_hint,
  }));
  unsafe { qjs::JS_SetOpaque(obj, payload.cast()) };
  unsafe { *result = env.push_value(obj) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_external(
  env: napi_env,
  value: napi_value,
  result: *mut *mut c_void,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  let ptr = unsafe { qjs::JS_GetOpaque(val, env.external_class_id) };
  if ptr.is_null() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  unsafe { *result = (*ptr.cast::<NapiExternalData>()).data };
  Status::napi_ok
}
