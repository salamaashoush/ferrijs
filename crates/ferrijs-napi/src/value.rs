//! Node-API primitive values, strings, symbols, dates, BigInts, coercions, and eval.

#![allow(unsafe_code)]

use std::ffi::{c_char, c_void};
use std::fmt::Write as _;
use std::ptr;

use rquickjs::qjs;

use crate::env::{check_arg, check_env, js_is_exception, js_undefined, preamble, read_val};
use crate::sys::{
  NAPI_AUTO_LENGTH, Status, ValueType, napi_env, napi_finalize, napi_status, napi_value, napi_valuetype,
  node_api_basic_finalize,
};

/// The longest `BigInt` V8 makes, 2^30 bits. An addon's count is not to be
/// trusted with the size of an allocation either.
const MAX_BIGINT_WORDS: usize = 1 << 24;

/// Fast SWAR check whether all bytes in `bytes` are pure ASCII (< 0x80).
#[inline]
fn is_all_ascii(bytes: &[u8]) -> bool {
  let (chunks, rem) = bytes.as_chunks::<8>();
  for &chunk in chunks {
    if (u64::from_ne_bytes(chunk) & 0x8080_8080_8080_8080) != 0 {
      return false;
    }
  }
  rem.iter().all(|&b| b < 0x80)
}

#[inline]
unsafe fn resolve_c_len(ptr: *const c_char, length: usize) -> usize {
  if length == NAPI_AUTO_LENGTH {
    unsafe { libc::strlen(ptr) }
  } else {
    length
  }
}

#[inline]
unsafe fn resolve_u16_len(ptr: *const u16, length: usize) -> usize {
  if length == NAPI_AUTO_LENGTH {
    let mut n = 0usize;
    while unsafe { *ptr.add(n) } != 0 {
      n += 1;
    }
    n
  } else {
    length
  }
}

pub(crate) unsafe fn create_latin1_js_string(
  ctx: *mut qjs::JSContext,
  str_: *const c_char,
  length: usize,
) -> qjs::JSValue {
  let len = unsafe { resolve_c_len(str_, length) };
  if len == 0 {
    return unsafe { qjs::JS_NewStringLen(ctx, c"".as_ptr(), 0) };
  }
  let bytes = unsafe { std::slice::from_raw_parts(str_.cast::<u8>(), len) };
  if is_all_ascii(bytes) {
    return unsafe { qjs::JS_NewStringLen(ctx, str_, len as qjs::size_t) };
  }
  if len <= 256 {
    let mut buf = [0u16; 256];
    for (dst, &src) in buf.iter_mut().zip(bytes) {
      *dst = u16::from(src);
    }
    unsafe { qjs::JS_NewStringUTF16(ctx, buf.as_ptr(), len as qjs::size_t) }
  } else {
    let buf: Vec<u16> = bytes.iter().map(|&b| u16::from(b)).collect();
    unsafe { qjs::JS_NewStringUTF16(ctx, buf.as_ptr(), buf.len() as qjs::size_t) }
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_undefined(env: napi_env, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  unsafe { *result = ptr::from_ref(&env.v_undefined).cast_mut().cast() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_null(env: napi_env, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  unsafe { *result = ptr::from_ref(&env.v_null).cast_mut().cast() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_boolean(env: napi_env, value: bool, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let ptr = if value {
    ptr::from_ref(&env.v_true)
  } else {
    ptr::from_ref(&env.v_false)
  };
  unsafe { *result = ptr.cast_mut().cast() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_global(env: napi_env, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let global = unsafe { qjs::JS_GetGlobalObject(env.ctx) };
  match env.check_js(global) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_double(env: napi_env, value: f64, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = qjs::JS_NewFloat64(value);
  unsafe { *result = env.push_value(val) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_int32(env: napi_env, value: i32, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = qjs::JS_MKVAL(qjs::JS_TAG_INT, value);
  unsafe { *result = env.push_value(val) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_uint32(env: napi_env, value: u32, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = if let Ok(i) = i32::try_from(value) {
    qjs::JS_MKVAL(qjs::JS_TAG_INT, i)
  } else {
    qjs::JS_NewFloat64(f64::from(value))
  };
  unsafe { *result = env.push_value(val) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_int64(env: napi_env, value: i64, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = if let Ok(i) = i32::try_from(value) {
    qjs::JS_MKVAL(qjs::JS_TAG_INT, i)
  } else {
    #[allow(clippy::cast_precision_loss)]
    qjs::JS_NewFloat64(value as f64)
  };
  unsafe { *result = env.push_value(val) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_string_utf8(
  env: napi_env,
  str_: *const c_char,
  length: usize,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  if str_.is_null() && length != 0 {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let val = if length == 0 {
    unsafe { qjs::JS_NewStringLen(env.ctx, c"".as_ptr(), 0) }
  } else {
    let len = unsafe { resolve_c_len(str_, length) };
    unsafe { qjs::JS_NewStringLen(env.ctx, str_, len as qjs::size_t) }
  };
  match env.check_js(val) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_string_latin1(
  env: napi_env,
  str_: *const c_char,
  length: usize,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  if str_.is_null() && length != 0 {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let val = if length == 0 {
    unsafe { qjs::JS_NewStringLen(env.ctx, c"".as_ptr(), 0) }
  } else {
    unsafe { create_latin1_js_string(env.ctx, str_, length) }
  };
  match env.check_js(val) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_string_utf16(
  env: napi_env,
  str_: *const u16,
  length: usize,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  if str_.is_null() && length != 0 {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let val = if length == 0 {
    unsafe { qjs::JS_NewStringLen(env.ctx, c"".as_ptr(), 0) }
  } else {
    let len = unsafe { resolve_u16_len(str_, length) };
    unsafe { qjs::JS_NewStringUTF16(env.ctx, str_, len as qjs::size_t) }
  };
  match env.check_js(val) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_external_string_latin1(
  env: napi_env,
  str_: *const c_char,
  length: usize,
  finalize_callback: node_api_basic_finalize,
  finalize_hint: *mut c_void,
  result: *mut napi_value,
  copied: *mut bool,
) -> napi_status {
  let status = unsafe { napi_create_string_latin1(env, str_, length, result) };
  if status != Status::napi_ok {
    return status;
  }
  if !copied.is_null() {
    unsafe { *copied = true };
  }
  if let Some(cb) = finalize_callback {
    unsafe { cb(env.cast(), str_.cast_mut().cast(), finalize_hint) };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_external_string_utf16(
  env: napi_env,
  str_: *const u16,
  length: usize,
  finalize_callback: node_api_basic_finalize,
  finalize_hint: *mut c_void,
  result: *mut napi_value,
  copied: *mut bool,
) -> napi_status {
  let status = unsafe { napi_create_string_utf16(env, str_, length, result) };
  if status != Status::napi_ok {
    return status;
  }
  if !copied.is_null() {
    unsafe { *copied = true };
  }
  if let Some(cb) = finalize_callback {
    unsafe { cb(env.cast(), str_.cast_mut().cast(), finalize_hint) };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_utf8(
  env: napi_env,
  str_: *const c_char,
  length: usize,
  result: *mut napi_value,
) -> napi_status {
  unsafe { napi_create_string_utf8(env, str_, length, result) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_latin1(
  env: napi_env,
  str_: *const c_char,
  length: usize,
  result: *mut napi_value,
) -> napi_status {
  unsafe { napi_create_string_latin1(env, str_, length, result) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_utf16(
  env: napi_env,
  str_: *const u16,
  length: usize,
  result: *mut napi_value,
) -> napi_status {
  unsafe { napi_create_string_utf16(env, str_, length, result) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_symbol(
  env: napi_env,
  description: napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let sym = if description.is_null() {
    unsafe { qjs::JS_NewSymbol(env.ctx, ptr::null(), false) }
  } else {
    let desc = read_val!(env, description);
    if unsafe { qjs::JS_VALUE_GET_NORM_TAG(desc) } == qjs::JS_TAG_UNDEFINED {
      unsafe { qjs::JS_NewSymbol(env.ctx, ptr::null(), false) }
    } else {
      let cstr = unsafe { qjs::JS_ToCString(env.ctx, desc) };
      if cstr.is_null() {
        return env.set_last_error(Status::napi_pending_exception);
      }
      let s = unsafe { qjs::JS_NewSymbol(env.ctx, cstr, false) };
      unsafe { qjs::JS_FreeCString(env.ctx, cstr) };
      s
    }
  };
  match env.check_js(sym) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_symbol_for(
  env: napi_env,
  utf8description: *const c_char,
  length: usize,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  if utf8description.is_null() && length != 0 {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let sym = if length == 0 {
    unsafe { qjs::JS_NewSymbol(env.ctx, c"".as_ptr(), true) }
  } else if length == NAPI_AUTO_LENGTH {
    unsafe { qjs::JS_NewSymbol(env.ctx, utf8description, true) }
  } else {
    let slice = unsafe { std::slice::from_raw_parts(utf8description.cast::<u8>(), length) };
    if let Ok(cstr) = std::ffi::CString::new(slice) {
      unsafe { qjs::JS_NewSymbol(env.ctx, cstr.as_ptr(), true) }
    } else {
      // Fallback for strings containing embedded NUL bytes: call `Symbol.for(str)`.
      let js_str = unsafe { qjs::JS_NewStringLen(env.ctx, utf8description, length as qjs::size_t) };
      if js_is_exception(js_str) {
        return env.set_last_error(Status::napi_pending_exception);
      }
      let global = unsafe { qjs::JS_GetGlobalObject(env.ctx) };
      let sym_ctor = unsafe { qjs::JS_GetPropertyStr(env.ctx, global, c"Symbol".as_ptr()) };
      let for_fn = unsafe { qjs::JS_GetPropertyStr(env.ctx, sym_ctor, c"for".as_ptr()) };
      let mut args = [js_str];
      let out = unsafe { qjs::JS_Call(env.ctx, for_fn, sym_ctor, 1, args.as_mut_ptr()) };
      unsafe {
        qjs::JS_FreeValue(env.ctx, for_fn);
        qjs::JS_FreeValue(env.ctx, sym_ctor);
        qjs::JS_FreeValue(env.ctx, global);
        qjs::JS_FreeValue(env.ctx, js_str);
      }
      out
    }
  };
  match env.check_js(sym) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_typeof(env: napi_env, value: napi_value, result: *mut napi_valuetype) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  let tag = unsafe { qjs::JS_VALUE_GET_NORM_TAG(val) };
  let ty = match tag {
    qjs::JS_TAG_NULL => ValueType::napi_null,
    qjs::JS_TAG_BOOL => ValueType::napi_boolean,
    qjs::JS_TAG_INT | qjs::JS_TAG_FLOAT64 => ValueType::napi_number,
    qjs::JS_TAG_STRING | qjs::JS_TAG_STRING_ROPE => ValueType::napi_string,
    qjs::JS_TAG_SYMBOL => ValueType::napi_symbol,
    qjs::JS_TAG_BIG_INT | qjs::JS_TAG_SHORT_BIG_INT => ValueType::napi_bigint,
    qjs::JS_TAG_OBJECT => {
      if unsafe { qjs::JS_GetClassID(val) } == env.external_class_id {
        ValueType::napi_external
      } else if unsafe { qjs::JS_IsFunction(env.ctx, val) } {
        ValueType::napi_function
      } else {
        ValueType::napi_object
      }
    },
    _ => ValueType::napi_undefined,
  };
  unsafe { *result = ty };
  Status::napi_ok
}

#[inline]
fn is_number(val: qjs::JSValue) -> bool {
  let tag = unsafe { qjs::JS_VALUE_GET_NORM_TAG(val) };
  tag == qjs::JS_TAG_INT || tag == qjs::JS_TAG_FLOAT64
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_double(env: napi_env, value: napi_value, result: *mut f64) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  let tag = unsafe { qjs::JS_VALUE_GET_NORM_TAG(val) };
  if tag == qjs::JS_TAG_INT {
    unsafe { *result = f64::from(qjs::JS_VALUE_GET_INT(val)) };
    return Status::napi_ok;
  }
  if tag == qjs::JS_TAG_FLOAT64 {
    unsafe { *result = qjs::JS_VALUE_GET_FLOAT64(val) };
    return Status::napi_ok;
  }
  env.set_last_error(Status::napi_number_expected)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_int32(env: napi_env, value: napi_value, result: *mut i32) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  if unsafe { qjs::JS_VALUE_GET_TAG(val) } == qjs::JS_TAG_INT {
    unsafe { *result = qjs::JS_VALUE_GET_INT(val) };
    return Status::napi_ok;
  }
  if !is_number(val) {
    return env.set_last_error(Status::napi_number_expected);
  }
  let mut out: i32 = 0;
  if unsafe { qjs::JS_ToInt32(env.ctx, &raw mut out, val) } < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = out };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_uint32(env: napi_env, value: napi_value, result: *mut u32) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  if !is_number(val) {
    return env.set_last_error(Status::napi_number_expected);
  }
  let mut out: i32 = 0;
  if unsafe { qjs::JS_ToInt32(env.ctx, &raw mut out, val) } < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = out as u32 };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_int64(env: napi_env, value: napi_value, result: *mut i64) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  let tag = unsafe { qjs::JS_VALUE_GET_NORM_TAG(val) };
  if tag == qjs::JS_TAG_INT {
    unsafe { *result = i64::from(qjs::JS_VALUE_GET_INT(val)) };
    return Status::napi_ok;
  }
  if tag != qjs::JS_TAG_FLOAT64 {
    return env.set_last_error(Status::napi_number_expected);
  }
  let d = unsafe { qjs::JS_VALUE_GET_FLOAT64(val) };
  // Per Node-API spec: NaN/Infinity -> 0; finite values truncate towards zero
  // (clamped to i64::MIN / i64::MAX matching V8's `IntegerValue` / Node's `napi_get_value_int64`).
  let out = if !d.is_finite() {
    0i64
  } else if d >= 9_223_372_036_854_775_808.0 {
    i64::MAX
  } else if d < -9_223_372_036_854_775_808.0 {
    i64::MIN
  } else {
    #[allow(clippy::cast_possible_truncation)]
    {
      d.trunc() as i64
    }
  };
  unsafe { *result = out };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bool(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  if unsafe { qjs::JS_VALUE_GET_TAG(val) } != qjs::JS_TAG_BOOL {
    return env.set_last_error(Status::napi_boolean_expected);
  }
  unsafe { *result = qjs::JS_VALUE_GET_BOOL(val) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_string_utf8(
  env: napi_env,
  value: napi_value,
  buf: *mut c_char,
  bufsize: usize,
  result: *mut usize,
) -> napi_status {
  let env = check_env!(env);
  let val = read_val!(env, value);
  if !unsafe { qjs::JS_IsString(val) } {
    return env.set_last_error(Status::napi_string_expected);
  }
  if buf.is_null() {
    check_arg!(env, result);
  }
  let mut len: qjs::size_t = 0;
  let cstr = unsafe { qjs::JS_ToCStringLen2(env.ctx, &raw mut len, val, false) };
  if cstr.is_null() {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let total = usize::try_from(len).unwrap_or(0);
  if buf.is_null() {
    unsafe { qjs::JS_FreeCString(env.ctx, cstr) };
    if !result.is_null() {
      unsafe { *result = total };
    }
    return Status::napi_ok;
  }
  if bufsize == 0 {
    unsafe { qjs::JS_FreeCString(env.ctx, cstr) };
    if !result.is_null() {
      unsafe { *result = 0 };
    }
    return Status::napi_ok;
  }
  let src = unsafe { std::slice::from_raw_parts(cstr.cast::<u8>(), total) };
  let mut copy_len = total.min(bufsize - 1);
  // Never split a multi-byte UTF-8 sequence in the middle.
  if copy_len < total {
    while copy_len > 0 && (src[copy_len] & 0xC0) == 0x80 {
      copy_len -= 1;
    }
  }
  unsafe {
    ptr::copy_nonoverlapping(src.as_ptr(), buf.cast::<u8>(), copy_len);
    *buf.add(copy_len) = 0;
    qjs::JS_FreeCString(env.ctx, cstr);
    if !result.is_null() {
      *result = copy_len;
    }
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_string_utf16(
  env: napi_env,
  value: napi_value,
  buf: *mut u16,
  bufsize: usize,
  result: *mut usize,
) -> napi_status {
  let env = check_env!(env);
  let val = read_val!(env, value);
  if !unsafe { qjs::JS_IsString(val) } {
    return env.set_last_error(Status::napi_string_expected);
  }
  if buf.is_null() {
    check_arg!(env, result);
  }
  let mut len: qjs::size_t = 0;
  let ptr16 = unsafe { qjs::JS_ToCStringLenUTF16(env.ctx, &raw mut len, val) };
  if ptr16.is_null() {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let total = usize::try_from(len).unwrap_or(0);
  if buf.is_null() {
    unsafe { qjs::JS_FreeCStringUTF16(env.ctx, ptr16) };
    if !result.is_null() {
      unsafe { *result = total };
    }
    return Status::napi_ok;
  }
  if bufsize == 0 {
    unsafe { qjs::JS_FreeCStringUTF16(env.ctx, ptr16) };
    if !result.is_null() {
      unsafe { *result = 0 };
    }
    return Status::napi_ok;
  }
  let copy_len = total.min(bufsize - 1);
  unsafe {
    ptr::copy_nonoverlapping(ptr16, buf, copy_len);
    *buf.add(copy_len) = 0;
    qjs::JS_FreeCStringUTF16(env.ctx, ptr16);
    if !result.is_null() {
      *result = copy_len;
    }
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_string_latin1(
  env: napi_env,
  value: napi_value,
  buf: *mut c_char,
  bufsize: usize,
  result: *mut usize,
) -> napi_status {
  let env = check_env!(env);
  let val = read_val!(env, value);
  if !unsafe { qjs::JS_IsString(val) } {
    return env.set_last_error(Status::napi_string_expected);
  }
  if buf.is_null() {
    check_arg!(env, result);
  }
  let mut len: qjs::size_t = 0;
  let ptr16 = unsafe { qjs::JS_ToCStringLenUTF16(env.ctx, &raw mut len, val) };
  if ptr16.is_null() {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let total = usize::try_from(len).unwrap_or(0);
  if buf.is_null() {
    unsafe { qjs::JS_FreeCStringUTF16(env.ctx, ptr16) };
    if !result.is_null() {
      unsafe { *result = total };
    }
    return Status::napi_ok;
  }
  if bufsize == 0 {
    unsafe { qjs::JS_FreeCStringUTF16(env.ctx, ptr16) };
    if !result.is_null() {
      unsafe { *result = 0 };
    }
    return Status::napi_ok;
  }
  let copy_len = total.min(bufsize - 1);
  let src = unsafe { std::slice::from_raw_parts(ptr16, copy_len) };
  let dst = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), copy_len) };
  for (d, &s) in dst.iter_mut().zip(src) {
    #[allow(clippy::cast_possible_truncation)]
    {
      *d = s as u8;
    }
  }
  unsafe {
    *buf.add(copy_len) = 0;
    qjs::JS_FreeCStringUTF16(env.ctx, ptr16);
    if !result.is_null() {
      *result = copy_len;
    }
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_bool(env: napi_env, value: napi_value, result: *mut napi_value) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  let b = unsafe { qjs::JS_ToBool(env.ctx, val) };
  if b < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let ptr = if b != 0 {
    ptr::from_ref(&env.v_true)
  } else {
    ptr::from_ref(&env.v_false)
  };
  unsafe { *result = ptr.cast_mut().cast() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_number(
  env: napi_env,
  value: napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  let num = unsafe { qjs::JS_ToNumber(env.ctx, val) };
  match env.check_js(num) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_object(
  env: napi_env,
  value: napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  let obj = unsafe { qjs::JS_ToObject(env.ctx, val) };
  match env.check_js(obj) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_string(
  env: napi_env,
  value: napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  let s = unsafe { qjs::JS_ToString(env.ctx, val) };
  match env.check_js(s) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_strict_equals(
  env: napi_env,
  lhs: napi_value,
  rhs: napi_value,
  result: *mut bool,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let a = read_val!(env, lhs);
  let b = read_val!(env, rhs);
  unsafe { *result = qjs::JS_IsStrictEqual(env.ctx, a, b) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_instanceof(
  env: napi_env,
  object: napi_value,
  constructor: napi_value,
  result: *mut bool,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let obj = read_val!(env, object);
  let ctor = read_val!(env, constructor);
  let res = unsafe { qjs::JS_IsInstanceOf(env.ctx, obj, ctor) };
  if res < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = res != 0 };
  Status::napi_ok
}

// --- Date ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_date(env: napi_env, time: f64, result: *mut napi_value) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let d = unsafe { qjs::JS_NewDate(env.ctx, time) };
  match env.check_js(d) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_date(env: napi_env, value: napi_value, is_date: *mut bool) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, is_date);
  let val = read_val!(env, value);
  unsafe { *is_date = qjs::JS_IsDate(val) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_date_value(env: napi_env, value: napi_value, result: *mut f64) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  if !unsafe { qjs::JS_IsDate(val) } {
    return env.set_last_error(Status::napi_date_expected);
  }
  let get_time = unsafe { qjs::JS_GetPropertyStr(env.ctx, val, c"getTime".as_ptr()) };
  if js_is_exception(get_time) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let ms_val = unsafe { qjs::JS_Call(env.ctx, get_time, val, 0, ptr::null_mut()) };
  unsafe { qjs::JS_FreeValue(env.ctx, get_time) };
  if js_is_exception(ms_val) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let mut ms = 0.0f64;
  let r = unsafe { qjs::JS_ToFloat64(env.ctx, &raw mut ms, ms_val) };
  unsafe { qjs::JS_FreeValue(env.ctx, ms_val) };
  if r < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = ms };
  Status::napi_ok
}

// --- BigInt ---

#[inline]
fn is_bigint(val: qjs::JSValue) -> bool {
  let tag = unsafe { qjs::JS_VALUE_GET_NORM_TAG(val) };
  tag == qjs::JS_TAG_BIG_INT || tag == qjs::JS_TAG_SHORT_BIG_INT
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_bigint_int64(env: napi_env, value: i64, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let v = unsafe { qjs::JS_NewBigInt64(env.ctx, value) };
  match env.check_js(v) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_bigint_uint64(env: napi_env, value: u64, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let v = unsafe { qjs::JS_NewBigUint64(env.ctx, value) };
  match env.check_js(v) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_bigint_words(
  env: napi_env,
  sign_bit: i32,
  word_count: usize,
  words: *const u64,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  if (word_count > 0 && words.is_null()) || i32::try_from(word_count).is_err() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  if word_count > MAX_BIGINT_WORDS {
    let thrown = unsafe {
      crate::error::napi_throw_range_error(env.as_napi_env(), ptr::null(), c"Maximum BigInt size exceeded".as_ptr())
    };
    return if thrown == Status::napi_ok {
      env.set_last_error(Status::napi_pending_exception)
    } else {
      thrown
    };
  }
  let slice = if word_count == 0 {
    &[][..]
  } else {
    unsafe { std::slice::from_raw_parts(words, word_count) }
  };
  // Trim trailing zero words.
  let mut top = slice.len();
  while top > 0 && slice[top - 1] == 0 {
    top -= 1;
  }
  if top == 0 {
    let v = unsafe { qjs::JS_NewBigInt64(env.ctx, 0) };
    return match env.check_js(v) {
      Ok(v) => {
        unsafe { *result = env.push_value(v) };
        Status::napi_ok
      },
      Err(s) => s,
    };
  }
  if top == 1 && sign_bit == 0 {
    let v = unsafe { qjs::JS_NewBigUint64(env.ctx, slice[0]) };
    return match env.check_js(v) {
      Ok(v) => {
        unsafe { *result = env.push_value(v) };
        Status::napi_ok
      },
      Err(s) => s,
    };
  }
  if top == 1 && sign_bit != 0 && slice[0] <= (i64::MAX as u64) + 1 {
    let neg = if slice[0] == (i64::MAX as u64) + 1 {
      i64::MIN
    } else {
      -(slice[0] as i64)
    };
    let v = unsafe { qjs::JS_NewBigInt64(env.ctx, neg) };
    return match env.check_js(v) {
      Ok(v) => {
        unsafe { *result = env.push_value(v) };
        Status::napi_ok
      },
      Err(s) => s,
    };
  }
  // The engine makes no BigInt from words, but the constructor reads any
  // length of hex. That has no sign, so a negative goes in as the two's
  // complement a word wider and `BigInt.asIntN` reads it back.
  let mut words = slice[..top].to_vec();
  if sign_bit != 0 {
    words.push(0);
    let mut carry = true;
    for word in &mut words {
      (*word, carry) = (!*word).overflowing_add(u64::from(carry));
    }
  }
  let mut hex = String::with_capacity(words.len() * 16 + 2);
  hex.push_str("0x");
  for word in words.iter().rev() {
    let _ = write!(hex, "{word:016x}");
  }
  let ctor = match unsafe { env.get_builtin_ctor(|b| &mut b.bigint_ctor, c"BigInt") } {
    Ok(c) => c,
    Err(s) => return s,
  };
  let ctx = env.ctx;
  let text = unsafe { qjs::JS_NewStringLen(ctx, hex.as_ptr().cast(), hex.len() as qjs::size_t) };
  let mut args = [text];
  let mut big = unsafe { qjs::JS_Call(ctx, ctor, js_undefined(), 1, args.as_mut_ptr()) };
  unsafe { qjs::JS_FreeValue(ctx, text) };
  if sign_bit != 0 && !js_is_exception(big) {
    let bits = i32::try_from(words.len() * 64).unwrap_or(i32::MAX);
    let mut args = [qjs::JS_MKVAL(qjs::JS_TAG_INT, bits), big];
    let unsigned = big;
    unsafe {
      let as_int = qjs::JS_GetPropertyStr(ctx, ctor, c"asIntN".as_ptr());
      big = qjs::JS_Call(ctx, as_int, ctor, 2, args.as_mut_ptr());
      qjs::JS_FreeValue(ctx, as_int);
      qjs::JS_FreeValue(ctx, unsigned);
    }
  }
  match env.check_js(big) {
    Ok(big) => {
      unsafe { *result = env.push_value(big) };
      Status::napi_ok
    },
    Err(status) => status,
  }
}

/// Parse a QuickJS BigInt into `(negative, little_endian_u64_words)` via `.toString(16)`.
unsafe fn bigint_to_words(ctx: *mut qjs::JSContext, val: qjs::JSValue) -> Result<(bool, Vec<u64>), napi_status> {
  let to_str = unsafe { qjs::JS_GetPropertyStr(ctx, val, c"toString".as_ptr()) };
  if js_is_exception(to_str) {
    return Err(Status::napi_pending_exception);
  }
  let mut radix = [qjs::JS_MKVAL(qjs::JS_TAG_INT, 16)];
  let s = unsafe { qjs::JS_Call(ctx, to_str, val, 1, radix.as_mut_ptr()) };
  unsafe { qjs::JS_FreeValue(ctx, to_str) };
  if js_is_exception(s) {
    return Err(Status::napi_pending_exception);
  }
  let mut len: qjs::size_t = 0;
  let cstr = unsafe { qjs::JS_ToCStringLen2(ctx, &raw mut len, s, false) };
  unsafe { qjs::JS_FreeValue(ctx, s) };
  if cstr.is_null() {
    return Err(Status::napi_pending_exception);
  }
  let raw = unsafe { std::slice::from_raw_parts(cstr.cast::<u8>(), usize::try_from(len).unwrap_or(0)) };
  let text = std::str::from_utf8(raw).unwrap_or("0");
  let (neg, hex) = match text.strip_prefix('-') {
    Some(rest) => (true, rest),
    None => (false, text),
  };
  let mut words = Vec::with_capacity(hex.len().div_ceil(16));
  if hex != "0" {
    let mut end = hex.len();
    while end > 0 {
      let start = end.saturating_sub(16);
      let w = u64::from_str_radix(&hex[start..end], 16).unwrap_or(0);
      words.push(w);
      end = start;
    }
  }
  unsafe { qjs::JS_FreeCString(ctx, cstr) };
  Ok((neg, words))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bigint_int64(
  env: napi_env,
  value: napi_value,
  result: *mut i64,
  lossless: *mut bool,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  check_arg!(env, lossless);
  let val = read_val!(env, value);
  if !is_bigint(val) {
    return env.set_last_error(Status::napi_bigint_expected);
  }
  // Fast path: QuickJS short bigint always fits in i64 losslessly!
  if unsafe { qjs::JS_VALUE_GET_TAG(val) } == qjs::JS_TAG_SHORT_BIG_INT {
    let mut out: i64 = 0;
    if unsafe { qjs::JS_ToBigInt64(env.ctx, &raw mut out, val) } < 0 {
      return env.set_last_error(Status::napi_pending_exception);
    }
    unsafe {
      *result = out;
      *lossless = true;
    }
    return Status::napi_ok;
  }
  let (neg, words) = match unsafe { bigint_to_words(env.ctx, val) } {
    Ok(x) => x,
    Err(s) => return env.set_last_error(s),
  };
  let low = words.first().copied().unwrap_or(0);
  let (val_i64, is_lossless) = if words.is_empty() {
    (0i64, true)
  } else if !neg {
    (low as i64, words.len() == 1 && i64::try_from(low).is_ok())
  } else {
    let signed = (low.wrapping_neg()) as i64;
    let fits = words.len() == 1 && low <= (i64::MAX as u64) + 1;
    (signed, fits)
  };
  unsafe {
    *result = val_i64;
    *lossless = is_lossless;
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bigint_uint64(
  env: napi_env,
  value: napi_value,
  result: *mut u64,
  lossless: *mut bool,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  check_arg!(env, lossless);
  let val = read_val!(env, value);
  if !is_bigint(val) {
    return env.set_last_error(Status::napi_bigint_expected);
  }
  if unsafe { qjs::JS_VALUE_GET_TAG(val) } == qjs::JS_TAG_SHORT_BIG_INT {
    let mut signed: i64 = 0;
    if unsafe { qjs::JS_ToBigInt64(env.ctx, &raw mut signed, val) } < 0 {
      return env.set_last_error(Status::napi_pending_exception);
    }
    unsafe {
      *result = signed as u64;
      *lossless = signed >= 0;
    }
    return Status::napi_ok;
  }
  let (neg, words) = match unsafe { bigint_to_words(env.ctx, val) } {
    Ok(x) => x,
    Err(s) => return env.set_last_error(s),
  };
  let low = words.first().copied().unwrap_or(0);
  let (val_u64, is_lossless) = if words.is_empty() {
    (0u64, true)
  } else if !neg {
    (low, words.len() == 1)
  } else {
    (low.wrapping_neg(), false)
  };
  unsafe {
    *result = val_u64;
    *lossless = is_lossless;
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bigint_words(
  env: napi_env,
  value: napi_value,
  sign_bit: *mut i32,
  word_count: *mut usize,
  words: *mut u64,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, word_count);
  let val = read_val!(env, value);
  if !is_bigint(val) {
    return env.set_last_error(Status::napi_bigint_expected);
  }
  let (neg, all_words) = match unsafe { bigint_to_words(env.ctx, val) } {
    Ok(x) => x,
    Err(s) => return env.set_last_error(s),
  };
  if !sign_bit.is_null() {
    unsafe { *sign_bit = i32::from(neg && !all_words.is_empty()) };
  }
  if words.is_null() {
    unsafe { *word_count = all_words.len() };
    return Status::napi_ok;
  }
  let cap = unsafe { *word_count };
  let copy_len = cap.min(all_words.len());
  if copy_len > 0 {
    unsafe { ptr::copy_nonoverlapping(all_words.as_ptr(), words, copy_len) };
  }
  unsafe { *word_count = copy_len };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_run_script(env: napi_env, script: napi_value, result: *mut napi_value) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let val = read_val!(env, script);
  if !unsafe { qjs::JS_IsString(val) } {
    return env.set_last_error(Status::napi_string_expected);
  }
  let mut len: qjs::size_t = 0;
  let cstr = unsafe { qjs::JS_ToCStringLen2(env.ctx, &raw mut len, val, false) };
  if cstr.is_null() {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let out = unsafe {
    qjs::JS_Eval(
      env.ctx,
      cstr,
      len,
      c"<napi_run_script>".as_ptr(),
      qjs::JS_EVAL_TYPE_GLOBAL as i32,
    )
  };
  unsafe { qjs::JS_FreeCString(env.ctx, cstr) };
  match env.check_js(out) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

// Keep unused import warning away if napi_finalize isn't referenced directly here.
const _: Option<napi_finalize> = None;
