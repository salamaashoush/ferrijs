//! Node-API error creation, throwing, exception queries, and fatal errors.

#![allow(unsafe_code)]

use std::ffi::{CStr, c_char};
use std::ptr;

use rquickjs::qjs;

use crate::env::{CachedBuiltins, NapiEnv, check_arg, check_env, js_is_exception, preamble, read_val};
use crate::sys::{Status, napi_env, napi_extended_error_info, napi_status, napi_value};

unsafe fn create_error_with_ctor(
  env: &mut NapiEnv,
  slot: fn(&mut CachedBuiltins) -> &mut qjs::JSValue,
  ctor_name: &CStr,
  code: napi_value,
  msg: napi_value,
  result: *mut napi_value,
) -> napi_status {
  check_arg!(env, msg);
  check_arg!(env, result);
  let msg_val = read_val!(env, msg);
  if !unsafe { qjs::JS_IsString(msg_val) } {
    return env.set_last_error(Status::napi_string_expected);
  }
  let code_val = if code.is_null() {
    None
  } else {
    let cv = read_val!(env, code);
    if !unsafe { qjs::JS_IsString(cv) } {
      return env.set_last_error(Status::napi_string_expected);
    }
    Some(cv)
  };
  let ctor = match unsafe { env.get_builtin_ctor(slot, ctor_name) } {
    Ok(c) => c,
    Err(s) => return s,
  };
  let mut args = [msg_val];
  let err_obj = unsafe { qjs::JS_CallConstructor(env.ctx, ctor, 1, args.as_mut_ptr()) };
  if js_is_exception(err_obj) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  if let Some(cv) = code_val {
    let dup = unsafe { qjs::JS_DupValue(env.ctx, cv) };
    let r = unsafe { qjs::JS_SetPropertyStr(env.ctx, err_obj, c"code".as_ptr(), dup) };
    if r < 0 {
      unsafe { qjs::JS_FreeValue(env.ctx, err_obj) };
      return env.set_last_error(Status::napi_pending_exception);
    }
  }
  unsafe { *result = env.push_value(err_obj) };
  Status::napi_ok
}

unsafe fn throw_error_with_ctor(
  env: &mut NapiEnv,
  slot: fn(&mut CachedBuiltins) -> &mut qjs::JSValue,
  ctor_name: &CStr,
  code: *const c_char,
  msg: *const c_char,
) -> napi_status {
  check_arg!(env, msg);
  let msg_val = unsafe { qjs::JS_NewStringLen(env.ctx, msg, libc::strlen(msg) as qjs::size_t) };
  if js_is_exception(msg_val) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let ctor = match unsafe { env.get_builtin_ctor(slot, ctor_name) } {
    Ok(c) => c,
    Err(s) => {
      unsafe { qjs::JS_FreeValue(env.ctx, msg_val) };
      return s;
    },
  };
  let mut args = [msg_val];
  let err_obj = unsafe { qjs::JS_CallConstructor(env.ctx, ctor, 1, args.as_mut_ptr()) };
  unsafe { qjs::JS_FreeValue(env.ctx, msg_val) };
  if js_is_exception(err_obj) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  if !code.is_null() {
    let code_val = unsafe { qjs::JS_NewStringLen(env.ctx, code, libc::strlen(code) as qjs::size_t) };
    if js_is_exception(code_val) {
      unsafe { qjs::JS_FreeValue(env.ctx, err_obj) };
      return env.set_last_error(Status::napi_pending_exception);
    }
    if unsafe { qjs::JS_SetPropertyStr(env.ctx, err_obj, c"code".as_ptr(), code_val) } < 0 {
      unsafe { qjs::JS_FreeValue(env.ctx, err_obj) };
      return env.set_last_error(Status::napi_pending_exception);
    }
  }
  unsafe { qjs::JS_Throw(env.ctx, err_obj) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_last_error_info(
  env: napi_env,
  result: *mut *const napi_extended_error_info,
) -> napi_status {
  let Some(e) = (unsafe { NapiEnv::from_raw(env) }) else {
    return Status::napi_invalid_arg;
  };
  if result.is_null() {
    return Status::napi_invalid_arg;
  }
  unsafe { *result = &raw const e.last_error };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_error(
  env: napi_env,
  code: napi_value,
  msg: napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  unsafe { create_error_with_ctor(env, |b| &mut b.error_ctor, c"Error", code, msg, result) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_type_error(
  env: napi_env,
  code: napi_value,
  msg: napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  unsafe { create_error_with_ctor(env, |b| &mut b.type_error_ctor, c"TypeError", code, msg, result) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_range_error(
  env: napi_env,
  code: napi_value,
  msg: napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  unsafe { create_error_with_ctor(env, |b| &mut b.range_error_ctor, c"RangeError", code, msg, result) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_syntax_error(
  env: napi_env,
  code: napi_value,
  msg: napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  unsafe { create_error_with_ctor(env, |b| &mut b.syntax_error_ctor, c"SyntaxError", code, msg, result) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw(env: napi_env, error: napi_value) -> napi_status {
  let env = preamble!(env);
  let val = read_val!(env, error);
  unsafe { qjs::JS_Throw(env.ctx, qjs::JS_DupValue(env.ctx, val)) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw_error(env: napi_env, code: *const c_char, msg: *const c_char) -> napi_status {
  let env = preamble!(env);
  unsafe { throw_error_with_ctor(env, |b| &mut b.error_ctor, c"Error", code, msg) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw_type_error(env: napi_env, code: *const c_char, msg: *const c_char) -> napi_status {
  let env = preamble!(env);
  unsafe { throw_error_with_ctor(env, |b| &mut b.type_error_ctor, c"TypeError", code, msg) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw_range_error(env: napi_env, code: *const c_char, msg: *const c_char) -> napi_status {
  let env = preamble!(env);
  unsafe { throw_error_with_ctor(env, |b| &mut b.range_error_ctor, c"RangeError", code, msg) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_throw_syntax_error(
  env: napi_env,
  code: *const c_char,
  msg: *const c_char,
) -> napi_status {
  let env = preamble!(env);
  unsafe { throw_error_with_ctor(env, |b| &mut b.syntax_error_ctor, c"SyntaxError", code, msg) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_error(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  let is_err = unsafe { qjs::JS_IsError(val) };
  unsafe { *result = is_err };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_exception_pending(env: napi_env, result: *mut bool) -> napi_status {
  let Some(env) = (unsafe { NapiEnv::from_raw(env) }) else {
    return Status::napi_invalid_arg;
  };
  if result.is_null() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  unsafe { *result = qjs::JS_HasException(env.ctx) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_and_clear_last_exception(env: napi_env, result: *mut napi_value) -> napi_status {
  let Some(env) = (unsafe { NapiEnv::from_raw(env) }) else {
    return Status::napi_invalid_arg;
  };
  if result.is_null() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  if unsafe { qjs::JS_HasException(env.ctx) } {
    let exc = unsafe { qjs::JS_GetException(env.ctx) };
    unsafe { *result = env.push_value(exc) };
  } else {
    unsafe { *result = ptr::from_ref(&env.v_undefined).cast_mut().cast() };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_fatal_exception(env: napi_env, err: napi_value) -> napi_status {
  let env = preamble!(env);
  let val = read_val!(env, err);
  if let Some(non_null) = ptr::NonNull::new(env.ctx) {
    let ctx = unsafe { rquickjs::Ctx::from_raw(non_null) };
    let owned = unsafe { qjs::JS_DupValue(env.ctx, val) };
    let rval = unsafe { rquickjs::Value::from_raw(ctx.clone(), owned) };
    ferrijs_std::uncaught::report(&ctx, rval);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_fatal_error(
  location: *const c_char,
  location_len: usize,
  message: *const c_char,
  message_len: usize,
) -> ! {
  let loc = if location.is_null() {
    "<unknown>"
  } else if location_len == crate::sys::NAPI_AUTO_LENGTH {
    unsafe { CStr::from_ptr(location) }.to_str().unwrap_or("<invalid utf8>")
  } else {
    let slice = unsafe { std::slice::from_raw_parts(location.cast::<u8>(), location_len) };
    std::str::from_utf8(slice).unwrap_or("<invalid utf8>")
  };
  let msg = if message.is_null() {
    "<no message>"
  } else if message_len == crate::sys::NAPI_AUTO_LENGTH {
    unsafe { CStr::from_ptr(message) }.to_str().unwrap_or("<invalid utf8>")
  } else {
    let slice = unsafe { std::slice::from_raw_parts(message.cast::<u8>(), message_len) };
    std::str::from_utf8(slice).unwrap_or("<invalid utf8>")
  };
  eprintln!("FATAL ERROR in {loc}: {msg}");
  std::process::abort()
}
