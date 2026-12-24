//! Node-API zero-copy ArrayBuffer, Buffer, TypedArray, and DataView operations.

#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_void};
use std::ptr;

use rquickjs::qjs;

use crate::env::{Attached, NapiEnv, check_arg, check_env, js_is_exception, preamble, read_val};
use crate::error::napi_throw_range_error;
use crate::sys::{
  Status, TypedarrayType, napi_env, napi_finalize, napi_status, napi_typedarray_type, napi_value,
  node_api_noenv_finalize,
};

/// QuickJS `JSReallocArrayBufferDataFunc` bridging external ArrayBuffer teardown to `napi_finalize`.
unsafe extern "C" fn external_ab_realloc(
  _rt: *mut qjs::JSRuntime,
  opaque: *mut c_void,
  _ptr: *mut c_void,
  size: qjs::size_t,
) -> *mut c_void {
  if size != 0 {
    // External buffers cannot be resized by QuickJS.
    return ptr::null_mut();
  }
  if !opaque.is_null() {
    unsafe { Box::from_raw(opaque.cast::<Attached>()) }.buffer_died();
  }
  ptr::null_mut()
}

/// Helper: allocate a new QuickJS-owned zeroed `ArrayBuffer` of `byte_length` bytes.
unsafe fn alloc_owned_arraybuffer(env: &mut NapiEnv, byte_length: usize) -> Result<qjs::JSValue, napi_status> {
  // Use `JS_NewArrayBufferCopy` for small/medium allocations or `new ArrayBuffer(n)` via QuickJS
  // so the memory is accounted for by QuickJS's allocator and supports `detach()`.
  if byte_length == 0 {
    let ab = unsafe { qjs::JS_NewArrayBufferCopy(env.ctx, ptr::null(), 0) };
    return env.check_js(ab);
  }
  if byte_length <= 4096 {
    let zeros = [0u8; 4096];
    let ab = unsafe { qjs::JS_NewArrayBufferCopy(env.ctx, zeros.as_ptr(), byte_length as qjs::size_t) };
    return env.check_js(ab);
  }
  let global = unsafe { qjs::JS_GetGlobalObject(env.ctx) };
  let ctor = unsafe { qjs::JS_GetPropertyStr(env.ctx, global, c"ArrayBuffer".as_ptr()) };
  unsafe { qjs::JS_FreeValue(env.ctx, global) };
  if js_is_exception(ctor) {
    return Err(env.set_last_error(Status::napi_pending_exception));
  }
  let len_val = size_value(byte_length);
  let mut args = [len_val];
  let ab = unsafe { qjs::JS_CallConstructor(env.ctx, ctor, 1, args.as_mut_ptr()) };
  unsafe { qjs::JS_FreeValue(env.ctx, ctor) };
  env.check_js(ab)
}

/// Helper: create a zero-copy `Buffer` view over `ab` at `(byte_offset, byte_length)`.
unsafe fn wrap_arraybuffer_as_buffer(
  env: &mut NapiEnv,
  ab: qjs::JSValue,
  byte_offset: usize,
  byte_length: usize,
) -> Result<qjs::JSValue, napi_status> {
  let (_, buffer_proto) = unsafe { env.ensure_buffer_builtin()? };
  let off_val = size_value(byte_offset);
  let len_val = size_value(byte_length);
  let mut args = [ab, off_val, len_val];
  let ta = unsafe {
    qjs::JS_NewTypedArray(
      env.ctx,
      3,
      args.as_mut_ptr(),
      qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8,
    )
  };
  if js_is_exception(ta) {
    return Err(env.set_last_error(Status::napi_pending_exception));
  }
  if unsafe { qjs::JS_VALUE_GET_NORM_TAG(buffer_proto) } == qjs::JS_TAG_OBJECT
    && unsafe { qjs::JS_SetPrototype(env.ctx, ta, buffer_proto) } < 0
  {
    unsafe { qjs::JS_FreeValue(env.ctx, ta) };
    return Err(env.set_last_error(Status::napi_pending_exception));
  }
  Ok(ta)
}

/// Whether `val` is a `SharedArrayBuffer`.
unsafe fn is_shared_buffer(env: &mut NapiEnv, val: qjs::JSValue) -> Result<bool, napi_status> {
  let class = if let Some(class) = env.shared_buffer_class_id {
    class
  } else {
    let sample = unsafe { new_shared_buffer(env, 0)? };
    let class = unsafe { qjs::JS_GetClassID(sample) };
    unsafe { qjs::JS_FreeValue(env.ctx, sample) };
    env.shared_buffer_class_id = Some(class);
    class
  };
  Ok(unsafe { qjs::JS_GetClassID(val) } == class)
}

unsafe fn new_shared_buffer(env: &mut NapiEnv, byte_length: usize) -> Result<qjs::JSValue, napi_status> {
  let ctor = unsafe { env.get_builtin_ctor(|b| &mut b.shared_buffer_ctor, c"SharedArrayBuffer")? };
  let mut args = [size_value(byte_length)];
  let buffer = unsafe { qjs::JS_CallConstructor(env.ctx, ctor, 1, args.as_mut_ptr()) };
  env.check_js(buffer)
}

/// Whether a typed array or a `DataView` can be made over `val`.
unsafe fn is_any_buffer(env: &mut NapiEnv, val: qjs::JSValue) -> Result<bool, napi_status> {
  Ok(unsafe { qjs::JS_IsArrayBuffer(val) || is_shared_buffer(env, val)? })
}

fn size_value(size: usize) -> qjs::JSValue {
  if let Ok(small) = i32::try_from(size) {
    qjs::JS_MKVAL(qjs::JS_TAG_INT, small)
  } else {
    #[allow(clippy::cast_precision_loss)] // Past 2^53 the engine refuses the length anyway.
    qjs::JS_NewFloat64(size as f64)
  }
}

/// Whether `length` bytes from `offset` lie within `buffer`.
unsafe fn fits(env: &NapiEnv, buffer: qjs::JSValue, offset: usize, length: Option<usize>) -> bool {
  let mut size: qjs::size_t = 0;
  let data = unsafe { qjs::JS_GetArrayBuffer(env.ctx, &raw mut size, buffer) };
  if data.is_null() && unsafe { qjs::JS_HasException(env.ctx) } {
    // Detached: there are no bytes, and that is not an error yet.
    unsafe { qjs::JS_FreeValue(env.ctx, qjs::JS_GetException(env.ctx)) };
    size = 0;
  }
  length
    .and_then(|length| length.checked_add(offset))
    .is_some_and(|end| end as u64 <= size as u64)
}

unsafe fn throw_range(env: &mut NapiEnv, code: &CStr, message: &str) -> napi_status {
  let Ok(message) = CString::new(message) else {
    return env.set_last_error(Status::napi_generic_failure);
  };
  let thrown = unsafe { napi_throw_range_error(env.as_napi_env(), code.as_ptr(), message.as_ptr()) };
  if thrown != Status::napi_ok {
    return thrown;
  }
  env.set_last_error(Status::napi_pending_exception)
}

fn napi_to_qjs_typedarray(ty: napi_typedarray_type) -> Option<(qjs::JSTypedArrayEnum, usize)> {
  match ty {
    TypedarrayType::int8_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_INT8, 1)),
    TypedarrayType::uint8_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8, 1)),
    TypedarrayType::uint8_clamped_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8C, 1)),
    TypedarrayType::int16_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_INT16, 2)),
    TypedarrayType::uint16_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT16, 2)),
    TypedarrayType::int32_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_INT32, 4)),
    TypedarrayType::uint32_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT32, 4)),
    TypedarrayType::float32_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_FLOAT32, 4)),
    TypedarrayType::float64_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_FLOAT64, 8)),
    TypedarrayType::bigint64_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_BIG_INT64, 8)),
    TypedarrayType::biguint64_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_BIG_UINT64, 8)),
    TypedarrayType::float16_array => Some((qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_FLOAT16, 2)),
    _ => None,
  }
}

fn qjs_to_napi_typedarray(ty: i32) -> Option<napi_typedarray_type> {
  if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_INT8 as i32 {
    Some(TypedarrayType::int8_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8 as i32 {
    Some(TypedarrayType::uint8_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8C as i32 {
    Some(TypedarrayType::uint8_clamped_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_INT16 as i32 {
    Some(TypedarrayType::int16_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT16 as i32 {
    Some(TypedarrayType::uint16_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_INT32 as i32 {
    Some(TypedarrayType::int32_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT32 as i32 {
    Some(TypedarrayType::uint32_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_FLOAT32 as i32 {
    Some(TypedarrayType::float32_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_FLOAT64 as i32 {
    Some(TypedarrayType::float64_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_BIG_INT64 as i32 {
    Some(TypedarrayType::bigint64_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_BIG_UINT64 as i32 {
    Some(TypedarrayType::biguint64_array)
  } else if ty == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_FLOAT16 as i32 {
    Some(TypedarrayType::float16_array)
  } else {
    None
  }
}

// --- ArrayBuffer ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_arraybuffer(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  unsafe { *result = qjs::JS_IsArrayBuffer(val) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_arraybuffer(
  env: napi_env,
  byte_length: usize,
  data: *mut *mut c_void,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let ab = match unsafe { alloc_owned_arraybuffer(env, byte_length) } {
    Ok(v) => v,
    Err(s) => return s,
  };
  if !data.is_null() {
    let mut size: qjs::size_t = 0;
    let ptr = unsafe { qjs::JS_GetArrayBuffer(env.ctx, &raw mut size, ab) };
    unsafe { *data = ptr.cast() };
  }
  unsafe { *result = env.push_value(ab) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_external_arraybuffer(
  env: napi_env,
  external_data: *mut c_void,
  byte_length: usize,
  finalize_cb: napi_finalize,
  finalize_hint: *mut c_void,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  if external_data.is_null() {
    // Memory that is not there makes a detached buffer, as in Node, and its
    // finalizer has nothing to wait for.
    let empty = match unsafe { alloc_owned_arraybuffer(env, 0) } {
      Ok(empty) => empty,
      Err(status) => return status,
    };
    unsafe { qjs::JS_DetachArrayBuffer(env.ctx, empty) };
    if let Some(id) = env.track_finalizer(external_data, finalize_cb, finalize_hint) {
      env.schedule_finalizer(id);
    }
    unsafe { *result = env.push_value(empty) };
    return Status::napi_ok;
  }
  let Some(env_arc) = env.arc() else {
    return env.set_last_error(Status::napi_generic_failure);
  };
  let (realloc_fn, opaque): (qjs::JSReallocArrayBufferDataFunc, *mut c_void) = if finalize_cb.is_some() {
    let fin = Box::into_raw(Box::new(Attached {
      env: env_arc,
      data: external_data,
      finalizer: env.track_finalizer(external_data, finalize_cb, finalize_hint),
    }));
    (Some(external_ab_realloc), fin.cast())
  } else {
    (None, ptr::null_mut())
  };
  let buf_ptr = external_data.cast::<u8>();
  let ab = unsafe {
    qjs::JS_NewArrayBuffer(
      env.ctx,
      buf_ptr,
      byte_length as qjs::size_t,
      0,
      realloc_fn,
      opaque,
      false,
    )
  };
  if js_is_exception(ab) {
    if !opaque.is_null() {
      let attached = unsafe { Box::from_raw(opaque.cast::<Attached>()) };
      if let Some(id) = attached.finalizer {
        env.cancel_finalizer(id);
      }
    }
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = env.push_value(ab) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_is_sharedarraybuffer(
  env: napi_env,
  value: napi_value,
  result: *mut bool,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  match unsafe { is_shared_buffer(env, val) } {
    Ok(shared) => {
      unsafe { *result = shared };
      Status::napi_ok
    },
    Err(status) => status,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_sharedarraybuffer(
  env: napi_env,
  byte_length: usize,
  data: *mut *mut c_void,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let buffer = match unsafe { new_shared_buffer(env, byte_length) } {
    Ok(buffer) => buffer,
    Err(status) => return status,
  };
  if !data.is_null() {
    let mut size: qjs::size_t = 0;
    unsafe { *data = qjs::JS_GetArrayBuffer(env.ctx, &raw mut size, buffer).cast() };
  }
  unsafe { *result = env.push_value(buffer) };
  Status::napi_ok
}

struct SharedMemory {
  data: *mut c_void,
  finalize_cb: node_api_noenv_finalize,
  finalize_hint: *mut c_void,
}

impl SharedMemory {
  /// The finalizer of shared memory is given no environment, so it can run
  /// wherever the buffer dies.
  unsafe fn release(self) {
    if let Some(cb) = self.finalize_cb {
      unsafe { cb(self.data, self.finalize_hint) };
    }
  }
}

unsafe extern "C" fn external_shared_realloc(
  _rt: *mut qjs::JSRuntime,
  opaque: *mut c_void,
  _ptr: *mut c_void,
  size: qjs::size_t,
) -> *mut c_void {
  if size == 0 && !opaque.is_null() {
    unsafe { Box::from_raw(opaque.cast::<SharedMemory>()).release() };
  }
  ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_external_sharedarraybuffer(
  env: napi_env,
  external_data: *mut c_void,
  byte_length: usize,
  finalize_cb: node_api_noenv_finalize,
  finalize_hint: *mut c_void,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, external_data);
  check_arg!(env, finalize_cb.map_or(ptr::null(), |cb| cb as *const ()));
  check_arg!(env, result);
  let memory = Box::into_raw(Box::new(SharedMemory {
    data: external_data,
    finalize_cb,
    finalize_hint,
  }));
  let buffer = unsafe {
    qjs::JS_NewArrayBuffer(
      env.ctx,
      external_data.cast(),
      byte_length as qjs::size_t,
      0,
      Some(external_shared_realloc),
      memory.cast(),
      true,
    )
  };
  if js_is_exception(buffer) {
    drop(unsafe { Box::from_raw(memory) });
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = env.push_value(buffer) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_arraybuffer_info(
  env: napi_env,
  arraybuffer: napi_value,
  data: *mut *mut c_void,
  byte_length: *mut usize,
) -> napi_status {
  let env = check_env!(env);
  let val = read_val!(env, arraybuffer);
  match unsafe { is_any_buffer(env, val) } {
    Ok(true) => {},
    Ok(false) => return env.set_last_error(Status::napi_invalid_arg),
    Err(status) => return status,
  }
  let mut size: qjs::size_t = 0;
  let ptr = unsafe { qjs::JS_GetArrayBuffer(env.ctx, &raw mut size, val) };
  if ptr.is_null() && unsafe { qjs::JS_HasException(env.ctx) } {
    // Detached ArrayBuffer: clear QuickJS's internal exception and report (NULL, 0) per N-API spec.
    let exc = unsafe { qjs::JS_GetException(env.ctx) };
    unsafe { qjs::JS_FreeValue(env.ctx, exc) };
    if !data.is_null() {
      unsafe { *data = ptr::null_mut() };
    }
    if !byte_length.is_null() {
      unsafe { *byte_length = 0 };
    }
    return Status::napi_ok;
  }
  if !data.is_null() {
    unsafe { *data = ptr.cast() };
  }
  if !byte_length.is_null() {
    unsafe { *byte_length = usize::try_from(size).unwrap_or(0) };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_detach_arraybuffer(env: napi_env, arraybuffer: napi_value) -> napi_status {
  let env = check_env!(env);
  let val = read_val!(env, arraybuffer);
  if !unsafe { qjs::JS_IsArrayBuffer(val) } {
    return env.set_last_error(Status::napi_arraybuffer_expected);
  }
  unsafe { qjs::JS_DetachArrayBuffer(env.ctx, val) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_detached_arraybuffer(
  env: napi_env,
  value: napi_value,
  result: *mut bool,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  if !unsafe { qjs::JS_IsArrayBuffer(val) } {
    unsafe { *result = false };
    return Status::napi_ok;
  }
  let mut size: qjs::size_t = 0;
  let ptr = unsafe { qjs::JS_GetArrayBuffer(env.ctx, &raw mut size, val) };
  if ptr.is_null() && unsafe { qjs::JS_HasException(env.ctx) } {
    let exc = unsafe { qjs::JS_GetException(env.ctx) };
    unsafe { qjs::JS_FreeValue(env.ctx, exc) };
    unsafe { *result = true };
  } else {
    unsafe { *result = false };
  }
  Status::napi_ok
}

// --- Node Buffer ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_buffer(
  env: napi_env,
  size: usize,
  data: *mut *mut c_void,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let ab = match unsafe { alloc_owned_arraybuffer(env, size) } {
    Ok(v) => v,
    Err(s) => return s,
  };
  let buf = match unsafe { wrap_arraybuffer_as_buffer(env, ab, 0, size) } {
    Ok(b) => b,
    Err(s) => {
      unsafe { qjs::JS_FreeValue(env.ctx, ab) };
      return s;
    },
  };
  if !data.is_null() {
    let mut ab_size: qjs::size_t = 0;
    let ptr = unsafe { qjs::JS_GetArrayBuffer(env.ctx, &raw mut ab_size, ab) };
    unsafe { *data = ptr.cast() };
  }
  unsafe { qjs::JS_FreeValue(env.ctx, ab) };
  unsafe { *result = env.push_value(buf) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_buffer_copy(
  env: napi_env,
  length: usize,
  data: *const c_void,
  result_data: *mut *mut c_void,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  if length > 0 && data.is_null() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let ab = unsafe { qjs::JS_NewArrayBufferCopy(env.ctx, data.cast::<u8>(), length as qjs::size_t) };
  if js_is_exception(ab) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let buf = match unsafe { wrap_arraybuffer_as_buffer(env, ab, 0, length) } {
    Ok(b) => b,
    Err(s) => {
      unsafe { qjs::JS_FreeValue(env.ctx, ab) };
      return s;
    },
  };
  if !result_data.is_null() {
    let mut ab_size: qjs::size_t = 0;
    let ptr = unsafe { qjs::JS_GetArrayBuffer(env.ctx, &raw mut ab_size, ab) };
    unsafe { *result_data = ptr.cast() };
  }
  unsafe { qjs::JS_FreeValue(env.ctx, ab) };
  unsafe { *result = env.push_value(buf) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_external_buffer(
  env: napi_env,
  length: usize,
  data: *mut c_void,
  finalize_cb: napi_finalize,
  finalize_hint: *mut c_void,
  result: *mut napi_value,
) -> napi_status {
  let env_ref = preamble!(env);
  check_arg!(env_ref, result);
  let mut ab_handle: napi_value = ptr::null_mut();
  let st =
    unsafe { napi_create_external_arraybuffer(env, data, length, finalize_cb, finalize_hint, &raw mut ab_handle) };
  if st != Status::napi_ok {
    return st;
  }
  let ab = read_val!(env_ref, ab_handle);
  let buf = match unsafe { wrap_arraybuffer_as_buffer(env_ref, ab, 0, length) } {
    Ok(b) => b,
    Err(s) => return s,
  };
  unsafe { *result = env_ref.push_value(buf) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_buffer_from_arraybuffer(
  env: napi_env,
  arraybuffer: napi_value,
  byte_offset: usize,
  byte_length: usize,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let ab = read_val!(env, arraybuffer);
  match unsafe { is_any_buffer(env, ab) } {
    Ok(true) => {},
    Ok(false) => return env.set_last_error(Status::napi_arraybuffer_expected),
    Err(status) => return status,
  }
  let buf = match unsafe { wrap_arraybuffer_as_buffer(env, ab, byte_offset, byte_length) } {
    Ok(b) => b,
    Err(s) => return s,
  };
  unsafe { *result = env.push_value(buf) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_buffer(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  // Matches Node.js: `Buffer` is a `Uint8Array` subclass, and `napi_is_buffer` accepts
  // both `Buffer` and `Uint8Array`.
  let is_u8 = unsafe { qjs::JS_GetTypedArrayType(val) } == qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8 as i32;
  unsafe { *result = is_u8 };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_buffer_info(
  env: napi_env,
  value: napi_value,
  data: *mut *mut c_void,
  length: *mut usize,
) -> napi_status {
  let env = check_env!(env);
  let val = read_val!(env, value);
  let mut byte_offset: qjs::size_t = 0;
  let mut byte_length: qjs::size_t = 0;
  let mut bpe: qjs::size_t = 0;
  let ab =
    unsafe { qjs::JS_GetTypedArrayBuffer(env.ctx, val, &raw mut byte_offset, &raw mut byte_length, &raw mut bpe) };
  if js_is_exception(ab) {
    let exc = unsafe { qjs::JS_GetException(env.ctx) };
    unsafe { qjs::JS_FreeValue(env.ctx, exc) };
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let mut ab_size: qjs::size_t = 0;
  let ab_ptr = unsafe { qjs::JS_GetArrayBuffer(env.ctx, &raw mut ab_size, ab) };
  unsafe { qjs::JS_FreeValue(env.ctx, ab) };
  if ab_ptr.is_null() && unsafe { qjs::JS_HasException(env.ctx) } {
    let exc = unsafe { qjs::JS_GetException(env.ctx) };
    unsafe { qjs::JS_FreeValue(env.ctx, exc) };
    if !data.is_null() {
      unsafe { *data = ptr::null_mut() };
    }
    if !length.is_null() {
      unsafe { *length = 0 };
    }
    return Status::napi_ok;
  }
  let offset = usize::try_from(byte_offset).unwrap_or(0);
  let len = usize::try_from(byte_length).unwrap_or(0);
  if !data.is_null() {
    let out_ptr = if ab_ptr.is_null() {
      ptr::null_mut()
    } else {
      unsafe { ab_ptr.add(offset).cast() }
    };
    unsafe { *data = out_ptr };
  }
  if !length.is_null() {
    unsafe { *length = len };
  }
  Status::napi_ok
}

// --- TypedArray ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_typedarray(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  unsafe { *result = qjs::JS_GetTypedArrayType(val) >= 0 };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_typedarray(
  env: napi_env,
  type_: napi_typedarray_type,
  length: usize,
  arraybuffer: napi_value,
  byte_offset: usize,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let ab = read_val!(env, arraybuffer);
  match unsafe { is_any_buffer(env, ab) } {
    Ok(true) => {},
    Ok(false) => return env.set_last_error(Status::napi_invalid_arg),
    Err(status) => return status,
  }
  let Some((qjs_type, element)) = napi_to_qjs_typedarray(type_) else {
    return env.set_last_error(Status::napi_invalid_arg);
  };
  if !byte_offset.is_multiple_of(element) {
    return unsafe {
      throw_range(
        env,
        c"ERR_NAPI_INVALID_TYPEDARRAY_ALIGNMENT",
        &format!("start offset of typed array should be a multiple of {element}"),
      )
    };
  }
  if !unsafe { fits(env, ab, byte_offset, length.checked_mul(element)) } {
    return unsafe { throw_range(env, c"ERR_NAPI_INVALID_TYPEDARRAY_LENGTH", "Invalid typed array length") };
  }
  let off_val = size_value(byte_offset);
  let len_val = size_value(length);
  let mut args = [ab, off_val, len_val];
  let ta = unsafe { qjs::JS_NewTypedArray(env.ctx, 3, args.as_mut_ptr(), qjs_type) };
  match env.check_js(ta) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_typedarray_info(
  env: napi_env,
  typedarray: napi_value,
  type_: *mut napi_typedarray_type,
  length: *mut usize,
  data: *mut *mut c_void,
  arraybuffer: *mut napi_value,
  byte_offset: *mut usize,
) -> napi_status {
  let env = check_env!(env);
  let val = read_val!(env, typedarray);
  let qjs_ty = unsafe { qjs::JS_GetTypedArrayType(val) };
  let Some(napi_ty) = qjs_to_napi_typedarray(qjs_ty) else {
    return env.set_last_error(Status::napi_invalid_arg);
  };
  let mut off: qjs::size_t = 0;
  let mut byte_len: qjs::size_t = 0;
  let mut bpe: qjs::size_t = 1;
  let ab = unsafe { qjs::JS_GetTypedArrayBuffer(env.ctx, val, &raw mut off, &raw mut byte_len, &raw mut bpe) };
  if js_is_exception(ab) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let offset = usize::try_from(off).unwrap_or(0);
  let blen = usize::try_from(byte_len).unwrap_or(0);
  let elem_size = usize::try_from(bpe).unwrap_or(1).max(1);
  if !type_.is_null() {
    unsafe { *type_ = napi_ty };
  }
  if !length.is_null() {
    unsafe { *length = blen / elem_size };
  }
  if !byte_offset.is_null() {
    unsafe { *byte_offset = offset };
  }
  if !data.is_null() {
    let mut ab_size: qjs::size_t = 0;
    let ab_ptr = unsafe { qjs::JS_GetArrayBuffer(env.ctx, &raw mut ab_size, ab) };
    if ab_ptr.is_null() && unsafe { qjs::JS_HasException(env.ctx) } {
      let exc = unsafe { qjs::JS_GetException(env.ctx) };
      unsafe { qjs::JS_FreeValue(env.ctx, exc) };
      unsafe { *data = ptr::null_mut() };
    } else if ab_ptr.is_null() {
      unsafe { *data = ptr::null_mut() };
    } else {
      unsafe { *data = ab_ptr.add(offset).cast() };
    }
  }
  if arraybuffer.is_null() {
    unsafe { qjs::JS_FreeValue(env.ctx, ab) };
  } else {
    unsafe { *arraybuffer = env.push_value(ab) };
  }
  Status::napi_ok
}

// --- DataView ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_dataview(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  unsafe { *result = qjs::JS_IsDataView(val) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_dataview(
  env: napi_env,
  byte_length: usize,
  arraybuffer: napi_value,
  byte_offset: usize,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let ab = read_val!(env, arraybuffer);
  match unsafe { is_any_buffer(env, ab) } {
    Ok(true) => {},
    Ok(false) => return env.set_last_error(Status::napi_invalid_arg),
    Err(status) => return status,
  }
  if !unsafe { fits(env, ab, byte_offset, Some(byte_length)) } {
    return unsafe {
      throw_range(
        env,
        c"ERR_NAPI_INVALID_DATAVIEW_ARGS",
        "byte_offset + byte_length should be less than or equal to the size in bytes of the array passed in",
      )
    };
  }
  let ctor = match unsafe { env.get_builtin_ctor(|b| &mut b.dataview_ctor, c"DataView") } {
    Ok(c) => c,
    Err(s) => return s,
  };
  let off_val = size_value(byte_offset);
  let len_val = size_value(byte_length);
  let mut args = [ab, off_val, len_val];
  let dv = unsafe { qjs::JS_CallConstructor(env.ctx, ctor, 3, args.as_mut_ptr()) };
  match env.check_js(dv) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_dataview_info(
  env: napi_env,
  dataview: napi_value,
  byte_length: *mut usize,
  data: *mut *mut c_void,
  arraybuffer: *mut napi_value,
  byte_offset: *mut usize,
) -> napi_status {
  let env = check_env!(env);
  let val = read_val!(env, dataview);
  if !unsafe { qjs::JS_IsDataView(val) } {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let ab = unsafe { qjs::JS_GetPropertyStr(env.ctx, val, c"buffer".as_ptr()) };
  if js_is_exception(ab) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let off_val = unsafe { qjs::JS_GetPropertyStr(env.ctx, val, c"byteOffset".as_ptr()) };
  let len_val = unsafe { qjs::JS_GetPropertyStr(env.ctx, val, c"byteLength".as_ptr()) };
  let mut off_i64: i64 = 0;
  let mut len_i64: i64 = 0;
  let r1 = unsafe { qjs::JS_ToInt64(env.ctx, &raw mut off_i64, off_val) };
  let r2 = unsafe { qjs::JS_ToInt64(env.ctx, &raw mut len_i64, len_val) };
  unsafe {
    qjs::JS_FreeValue(env.ctx, off_val);
    qjs::JS_FreeValue(env.ctx, len_val);
  }
  if r1 < 0 || r2 < 0 {
    unsafe { qjs::JS_FreeValue(env.ctx, ab) };
    return env.set_last_error(Status::napi_pending_exception);
  }
  let off = usize::try_from(off_i64).unwrap_or(0);
  let len = usize::try_from(len_i64).unwrap_or(0);
  if !byte_length.is_null() {
    unsafe { *byte_length = len };
  }
  if !byte_offset.is_null() {
    unsafe { *byte_offset = off };
  }
  if !data.is_null() {
    let mut ab_size: qjs::size_t = 0;
    let ab_ptr = unsafe { qjs::JS_GetArrayBuffer(env.ctx, &raw mut ab_size, ab) };
    if ab_ptr.is_null() && unsafe { qjs::JS_HasException(env.ctx) } {
      let exc = unsafe { qjs::JS_GetException(env.ctx) };
      unsafe { qjs::JS_FreeValue(env.ctx, exc) };
      unsafe { *data = ptr::null_mut() };
    } else if ab_ptr.is_null() {
      unsafe { *data = ptr::null_mut() };
    } else {
      unsafe { *data = ab_ptr.add(off).cast() };
    }
  }
  if arraybuffer.is_null() {
    unsafe { qjs::JS_FreeValue(env.ctx, ab) };
  } else {
    unsafe { *arraybuffer = env.push_value(ab) };
  }
  Status::napi_ok
}
