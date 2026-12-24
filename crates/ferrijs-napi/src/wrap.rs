//! Node-API object wrapping, externals, finalizers, strong/weak references, and handle scopes.

#![allow(unsafe_code)]

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;
use std::rc::Rc;

use rquickjs::qjs;

use crate::env::{
  Attached, FinalizerId, NapiEnv, ScopeMark, check_arg, check_env, js_is_exception, preamble, read_val,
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

pub(crate) struct NapiRef {
  value: qjs::JSValue,
  /// Whether `value` holds a count of its own. A weak reference to an object
  /// does not, and reads `value` only while `alive` is set.
  owned: bool,
  refcount: u32,
  alive: Option<Rc<Cell<bool>>>,
  /// The finalizer this reference came with, which deleting it cancels.
  finalizer: Option<FinalizerId>,
  prev: *mut NapiRef,
  next: *mut NapiRef,
}

impl NapiRef {
  /// The value, unless nothing kept it alive.
  fn get(&self) -> Option<qjs::JSValue> {
    let live = self.owned || self.alive.as_ref().is_some_and(|alive| alive.get());
    live.then_some(self.value)
  }

  /// Give up the count held on the value. An object or a symbol is then
  /// tracked until it dies, bar a symbol from `Symbol.for`, which never does.
  /// Any other primitive is gone, as in Node.
  unsafe fn weaken(&mut self, env: &mut NapiEnv) -> Result<(), napi_status> {
    let is_symbol = unsafe { qjs::JS_VALUE_GET_NORM_TAG(self.value) } == qjs::JS_TAG_SYMBOL;
    if (is_object_like(self.value) || is_symbol) && self.alive.is_none() {
      match unsafe { env.get_or_create_object_meta(self.value) } {
        Ok(meta) => self.alive = Some(Rc::clone(unsafe { &(*meta).alive })),
        Err(_) if is_symbol => {
          // The engine throws at a registered symbol for a `WeakMap` key.
          unsafe { qjs::JS_FreeValue(env.ctx, qjs::JS_GetException(env.ctx)) };
          env.clear_last_error();
          return Ok(());
        },
        Err(status) => return Err(status),
      }
    }
    self.owned = false;
    unsafe { qjs::JS_FreeValueRT(env.rt, self.value) };
    Ok(())
  }
}

unsafe fn new_reference(
  env: &mut NapiEnv,
  value: qjs::JSValue,
  refcount: u32,
  finalizer: Option<FinalizerId>,
) -> Result<napi_ref, napi_status> {
  let mut reference = Box::new(NapiRef {
    value: unsafe { qjs::JS_DupValue(env.ctx, value) },
    owned: true,
    refcount,
    alive: None,
    finalizer,
    prev: ptr::null_mut(),
    next: env.references,
  });
  if refcount == 0
    && let Err(status) = unsafe { reference.weaken(env) }
  {
    unsafe { qjs::JS_FreeValueRT(env.rt, reference.value) };
    return Err(status);
  }
  let raw = Box::into_raw(reference);
  if let Some(next) = unsafe { env.references.as_mut() } {
    next.prev = raw;
  }
  env.references = raw;
  Ok(raw.cast())
}

/// Drop what the references the addon never deleted still hold, leaving the
/// references themselves for it to delete.
pub(crate) unsafe fn release_references(env: &mut NapiEnv) {
  let mut at = env.references;
  while let Some(reference) = unsafe { at.as_mut() } {
    at = reference.next;
    reference.alive = None;
    if std::mem::take(&mut reference.owned) {
      unsafe { qjs::JS_FreeValueRT(env.rt, reference.value) };
    }
  }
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
  let tag = unsafe { qjs::JS_VALUE_GET_NORM_TAG(val) };
  if env.api_version < 10 && tag != qjs::JS_TAG_OBJECT && tag != qjs::JS_TAG_SYMBOL {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  match unsafe { new_reference(env, val, initial_refcount, None) } {
    Ok(reference) => {
      unsafe { *result = reference };
      Status::napi_ok
    },
    Err(status) => status,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_reference(env: napi_env, ref_: napi_ref) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, ref_);
  let reference = unsafe { Box::from_raw(ref_.cast::<NapiRef>()) };
  match unsafe { reference.prev.as_mut() } {
    Some(prev) => prev.next = reference.next,
    None => env.references = reference.next,
  }
  if let Some(next) = unsafe { reference.next.as_mut() } {
    next.prev = reference.prev;
  }
  if let Some(finalizer) = reference.finalizer {
    env.cancel_finalizer(finalizer);
  }
  if reference.owned {
    unsafe { qjs::JS_FreeValueRT(env.rt, reference.value) };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reference_ref(env: napi_env, ref_: napi_ref, result: *mut u32) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, ref_);
  let reference = unsafe { &mut *ref_.cast::<NapiRef>() };
  // Nothing brings a dead value back: the count stays at zero.
  if let Some(value) = reference.get() {
    if !reference.owned {
      reference.value = unsafe { qjs::JS_DupValue(env.ctx, value) };
      reference.owned = true;
    }
    reference.refcount = reference.refcount.saturating_add(1);
  }
  if !result.is_null() {
    unsafe { *result = reference.refcount };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reference_unref(env: napi_env, ref_: napi_ref, result: *mut u32) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, ref_);
  let reference = unsafe { &mut *ref_.cast::<NapiRef>() };
  if reference.refcount == 0 {
    return env.set_last_error(Status::napi_generic_failure);
  }
  if reference.refcount == 1
    && reference.owned
    && let Err(status) = unsafe { reference.weaken(env) }
  {
    return status;
  }
  reference.refcount -= 1;
  if !result.is_null() {
    unsafe { *result = reference.refcount };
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
  let reference = unsafe { &*ref_.cast::<NapiRef>() };
  unsafe {
    *result = match reference.get() {
      Some(value) => {
        let dup = qjs::JS_DupValue(env.ctx, value);
        env.push_value(dup)
      },
      None => ptr::null_mut(),
    };
  }
  Status::napi_ok
}

// --- Wrap / Unwrap / RemoveWrap / Finalizers ---

/// Tie `data` to `obj` with its finalizer, and hand back a weak reference
/// when the addon asked for one.
unsafe fn attach(
  env: &mut NapiEnv,
  obj: qjs::JSValue,
  data: *mut c_void,
  finalize_cb: napi_finalize,
  finalize_hint: *mut c_void,
  result: *mut napi_ref,
) -> Result<Attached, napi_status> {
  let Some(env_arc) = env.arc() else {
    return Err(env.set_last_error(Status::napi_generic_failure));
  };
  let finalizer = env.track_finalizer(data, finalize_cb, finalize_hint);
  if !result.is_null() {
    match unsafe { new_reference(env, obj, 0, finalizer) } {
      Ok(reference) => unsafe { *result = reference },
      Err(status) => {
        if let Some(id) = finalizer {
          env.cancel_finalizer(id);
        }
        return Err(status);
      },
    }
  }
  Ok(Attached {
    env: env_arc,
    data,
    finalizer,
  })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_wrap(
  env: napi_env,
  js_object: napi_value,
  native_object: *mut c_void,
  finalize_cb: napi_finalize,
  finalize_hint: *mut c_void,
  result: *mut napi_ref,
) -> napi_status {
  let env = preamble!(env);
  let obj = read_val!(env, js_object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let meta = match unsafe { env.get_or_create_object_meta(obj) } {
    Ok(p) => p,
    Err(s) => return s,
  };
  if unsafe { (*meta).wrap.is_some() } {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  match unsafe { attach(env, obj, native_object, finalize_cb, finalize_hint, result) } {
    Ok(attached) => {
      unsafe { (*meta).wrap = Some(attached) };
      Status::napi_ok
    },
    Err(status) => status,
  }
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
  if let Some(id) = entry.finalizer {
    unsafe { entry.env.get_mut() }.cancel_finalizer(id);
  }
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
  if finalize_cb.is_none() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let meta = match unsafe { env.get_or_create_object_meta(obj) } {
    Ok(p) => p,
    Err(s) => return s,
  };
  match unsafe { attach(env, obj, finalize_data, finalize_cb, finalize_hint, result) } {
    Ok(attached) => {
      unsafe { (*meta).finalizers.push(attached) };
      Status::napi_ok
    },
    Err(status) => status,
  }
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
  // The two finalizer types differ only in the name of the same pointer.
  let finalize_cb: napi_finalize = unsafe { std::mem::transmute(finalize_cb) };
  if let Some(id) = env.track_finalizer(finalize_data, finalize_cb, finalize_hint) {
    env.schedule_finalizer(id);
  }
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
  let payload = Box::into_raw(Box::new(Attached {
    env: env_arc,
    data,
    finalizer: env.track_finalizer(data, finalize_cb, finalize_hint),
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
  unsafe { *result = (*ptr.cast::<Attached>()).data };
  Status::napi_ok
}
