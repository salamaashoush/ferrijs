//! Node-API functions, classes, callbacks, and async callback scopes.
//!
//! Uses a custom QuickJS class with a direct `JSClassDef::call` trampoline so
//! every JS -> N-API call dispatches straight into the addon's `napi_callback`
//! with zero heap allocations, zero rquickjs wrapper boxing, and zero argument
//! refcount churn.

#![allow(unsafe_code)]

use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::Arc;

use rquickjs::atom::PredefinedAtom;
use rquickjs::qjs;

use crate::env::{
  NapiEnv, NapiEnvBox, check_arg, check_env, js_exception, js_is_exception, js_undefined, preamble, read_val,
};
use crate::object::define_properties_impl;
use crate::sys::{
  NAPI_AUTO_LENGTH, Status, napi_async_context, napi_callback, napi_callback_info, napi_callback_scope, napi_env,
  napi_property_descriptor, napi_status, napi_value,
};

/// Opaque payload attached to every `NapiFunction` QuickJS object.
pub(crate) struct NapiCallableData {
  pub(crate) env: Arc<NapiEnvBox>,
  pub(crate) cb: unsafe extern "C" fn(napi_env, napi_callback_info) -> napi_value,
  pub(crate) data: *mut c_void,
  /// True for classes created by `napi_define_class` (allocates `NapiWrappedObject`
  /// instances so `napi_wrap` / `napi_unwrap` hit the 1-deref fast path).
  pub(crate) is_class: bool,
}

/// Stack-allocated callback context handed as `napi_callback_info`.
pub(crate) struct CallbackInfo {
  pub(crate) this_val: qjs::JSValue,
  pub(crate) new_target: qjs::JSValue,
  pub(crate) argv: *mut qjs::JSValue,
  pub(crate) argc: usize,
  pub(crate) data: *mut c_void,
}

pub(crate) unsafe extern "C" fn napi_callable_finalizer(_rt: *mut qjs::JSRuntime, val: qjs::JSValue) {
  let class_id = unsafe { qjs::JS_GetClassID(val) };
  let ptr = unsafe { qjs::JS_GetOpaque(val, class_id) };
  if !ptr.is_null() {
    unsafe { qjs::JS_SetOpaque(val, ptr::null_mut()) };
    drop(unsafe { Box::from_raw(ptr.cast::<NapiCallableData>()) });
  }
}

/// Direct QuickJS `JSClassCall` -> N-API `napi_callback` trampoline.
pub(crate) unsafe extern "C" fn napi_callable_call(
  ctx: *mut qjs::JSContext,
  func_obj: qjs::JSValue,
  this_val: qjs::JSValue,
  argc: c_int,
  argv: *mut qjs::JSValue,
  flags: c_int,
) -> qjs::JSValue {
  let class_id = unsafe { qjs::JS_GetClassID(func_obj) };
  let raw_data = unsafe { qjs::JS_GetOpaque(func_obj, class_id) };
  if raw_data.is_null() {
    return js_undefined();
  }
  let callable = unsafe { &*raw_data.cast::<NapiCallableData>() };
  let env = unsafe { callable.env.get_mut() };
  let is_ctor = (flags & qjs::JS_CALL_FLAG_CONSTRUCTOR as c_int) != 0;

  let mut constructed_instance = js_undefined();
  let (effective_this, new_target) = if is_ctor {
    // Under QuickJS `JS_CallConstructorInternal`, `this_val` is `new_target`.
    let mut proto = unsafe { qjs::JS_GetProperty(ctx, this_val, PredefinedAtom::Prototype as qjs::JSAtom) };
    if js_is_exception(proto) {
      return js_exception();
    }
    if unsafe { qjs::JS_VALUE_GET_NORM_TAG(proto) } != qjs::JS_TAG_OBJECT {
      unsafe { qjs::JS_FreeValue(ctx, proto) };
      proto = unsafe { qjs::JS_GetProperty(ctx, func_obj, PredefinedAtom::Prototype as qjs::JSAtom) };
      if js_is_exception(proto) {
        return js_exception();
      }
    }
    let inst = if unsafe { qjs::JS_VALUE_GET_NORM_TAG(proto) } == qjs::JS_TAG_OBJECT {
      if callable.is_class {
        unsafe { qjs::JS_NewObjectProtoClass(ctx, proto, env.wrapped_class_id) }
      } else {
        unsafe { qjs::JS_NewObjectProto(ctx, proto) }
      }
    } else if callable.is_class {
      unsafe { qjs::JS_NewObjectClass(ctx, env.wrapped_class_id) }
    } else {
      unsafe { qjs::JS_NewObject(ctx) }
    };
    unsafe { qjs::JS_FreeValue(ctx, proto) };
    if js_is_exception(inst) {
      return js_exception();
    }
    constructed_instance = inst;
    (inst, this_val)
  } else {
    (this_val, js_undefined())
  };

  let mut cb_info = CallbackInfo {
    this_val: effective_this,
    new_target,
    argv,
    argc: usize::try_from(argc).unwrap_or(0),
    data: callable.data,
  };

  env.clear_last_error();
  let mark = env.arena.mark();
  env.open_handle_scopes += 1;
  let env_ptr = env.as_napi_env();
  let ret_handle = unsafe { (callable.cb)(env_ptr, (&raw mut cb_info).cast()) };

  let has_exc = unsafe { qjs::JS_HasException(ctx) };
  let js_ret = if has_exc {
    js_exception()
  } else if ret_handle.is_null() {
    if is_ctor {
      unsafe { qjs::JS_DupValue(ctx, constructed_instance) }
    } else {
      js_undefined()
    }
  } else {
    let ret_val = unsafe { *ret_handle.cast::<qjs::JSValue>() };
    if is_ctor {
      if unsafe { qjs::JS_VALUE_GET_NORM_TAG(ret_val) } == qjs::JS_TAG_OBJECT {
        unsafe { qjs::JS_DupValue(ctx, ret_val) }
      } else {
        unsafe { qjs::JS_DupValue(ctx, constructed_instance) }
      }
    } else if unsafe { qjs::JS_VALUE_HAS_REF_COUNT(ret_val) } {
      unsafe { qjs::JS_DupValue(ctx, ret_val) }
    } else {
      ret_val
    }
  };

  env.open_handle_scopes = env.open_handle_scopes.saturating_sub(1);
  unsafe { env.arena.rewind(env.rt, mark) };
  if is_ctor {
    unsafe { qjs::JS_FreeValue(ctx, constructed_instance) };
  }
  // Out of every native frame and with nothing being thrown, JS may run.
  if env.has_finalizer_backlog() && env.open_handle_scopes == 0 && !has_exc {
    unsafe { env.run_due_finalizers() };
  }
  js_ret
}

pub(crate) unsafe fn create_napi_function(
  env: &mut NapiEnv,
  utf8name: *const c_char,
  length: usize,
  cb: unsafe extern "C" fn(napi_env, napi_callback_info) -> napi_value,
  data: *mut c_void,
  is_class: bool,
) -> Result<qjs::JSValue, napi_status> {
  let Some(env_arc) = env.arc() else {
    return Err(env.set_last_error(Status::napi_generic_failure));
  };
  let ctx = env.ctx;
  let func = unsafe { qjs::JS_NewObjectClass(ctx, env.callable_class_id) };
  if js_is_exception(func) {
    return Err(env.set_last_error(Status::napi_pending_exception));
  }
  let payload = Box::into_raw(Box::new(NapiCallableData {
    env: env_arc,
    cb,
    data,
    is_class,
  }));
  unsafe {
    qjs::JS_SetOpaque(func, payload.cast());
    qjs::JS_SetConstructorBit(ctx, func, true);
  }
  if !utf8name.is_null() {
    let name_len = if length == NAPI_AUTO_LENGTH {
      unsafe { libc::strlen(utf8name) }
    } else {
      length
    };
    let name_val = unsafe { qjs::JS_NewStringLen(ctx, utf8name, name_len as qjs::size_t) };
    if !js_is_exception(name_val) {
      unsafe {
        qjs::JS_DefinePropertyValue(
          ctx,
          func,
          PredefinedAtom::Name as qjs::JSAtom,
          name_val,
          qjs::JS_PROP_CONFIGURABLE as i32,
        );
      }
    }
  }
  Ok(func)
}

/// Give `func` the `prototype` object a JS function has, so that `new` and
/// `extends` take it.
pub(crate) unsafe fn give_prototype(ctx: *mut qjs::JSContext, func: qjs::JSValue) {
  let proto = unsafe { qjs::JS_NewObject(ctx) };
  if !js_is_exception(proto) {
    unsafe {
      qjs::JS_SetConstructor(ctx, func, proto);
      qjs::JS_FreeValue(ctx, proto);
    }
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_function(
  env: napi_env,
  utf8name: *const c_char,
  length: usize,
  cb: napi_callback,
  data: *mut c_void,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let Some(cb) = cb else {
    return env.set_last_error(Status::napi_invalid_arg);
  };
  let func = match unsafe { create_napi_function(env, utf8name, length, cb, data, false) } {
    Ok(f) => f,
    Err(s) => return s,
  };
  unsafe { give_prototype(env.ctx, func) };
  unsafe { *result = env.push_value(func) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_define_class(
  env: napi_env,
  utf8name: *const c_char,
  length: usize,
  constructor: napi_callback,
  data: *mut c_void,
  property_count: usize,
  properties: *const napi_property_descriptor,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  check_arg!(env, utf8name);
  let Some(ctor_cb) = constructor else {
    return env.set_last_error(Status::napi_invalid_arg);
  };
  if property_count > 0 && properties.is_null() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let ctx = env.ctx;
  let ctor = match unsafe { create_napi_function(env, utf8name, length, ctor_cb, data, true) } {
    Ok(f) => f,
    Err(s) => return s,
  };
  let proto = unsafe { qjs::JS_NewObject(ctx) };
  if js_is_exception(proto) {
    unsafe { qjs::JS_FreeValue(ctx, ctor) };
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { qjs::JS_SetConstructor(ctx, ctor, proto) };

  if property_count > 0 {
    let props = unsafe { std::slice::from_raw_parts(properties, property_count) };
    let st_static = unsafe { define_properties_impl(env, ctor, props, Some(true)) };
    if st_static != Status::napi_ok {
      unsafe {
        qjs::JS_FreeValue(ctx, proto);
        qjs::JS_FreeValue(ctx, ctor);
      }
      return st_static;
    }
    let st_inst = unsafe { define_properties_impl(env, proto, props, Some(false)) };
    if st_inst != Status::napi_ok {
      unsafe {
        qjs::JS_FreeValue(ctx, proto);
        qjs::JS_FreeValue(ctx, ctor);
      }
      return st_inst;
    }
  }
  unsafe { qjs::JS_FreeValue(ctx, proto) };
  unsafe { *result = env.push_value(ctor) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_cb_info(
  env: napi_env,
  cbinfo: napi_callback_info,
  argc: *mut usize,
  argv: *mut napi_value,
  this_arg: *mut napi_value,
  data: *mut *mut c_void,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, cbinfo);
  let info = unsafe { &*cbinfo.cast::<CallbackInfo>() };
  if !argv.is_null() {
    check_arg!(env, argc);
    let requested = unsafe { *argc };
    let available = info.argc;
    let copy_n = requested.min(available);
    for i in 0..copy_n {
      unsafe { *argv.add(i) = info.argv.add(i).cast() };
    }
    let undef: napi_value = ptr::from_ref(&env.v_undefined).cast_mut().cast();
    for i in copy_n..requested {
      unsafe { *argv.add(i) = undef };
    }
  }
  if !argc.is_null() {
    unsafe { *argc = info.argc };
  }
  if !this_arg.is_null() {
    unsafe { *this_arg = ptr::from_ref(&info.this_val).cast_mut().cast() };
  }
  if !data.is_null() {
    unsafe { *data = info.data };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_new_target(
  env: napi_env,
  cbinfo: napi_callback_info,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, cbinfo);
  check_arg!(env, result);
  let info = unsafe { &*cbinfo.cast::<CallbackInfo>() };
  if unsafe { qjs::JS_VALUE_GET_NORM_TAG(info.new_target) } == qjs::JS_TAG_UNDEFINED {
    unsafe { *result = ptr::null_mut() };
  } else {
    unsafe { *result = ptr::from_ref(&info.new_target).cast_mut().cast() };
  }
  Status::napi_ok
}

/// Helper to gather N-API `argv: *const napi_value` into a stack buffer (up to 16 args)
/// or heap `Vec` without allocating for the common case.
unsafe fn call_with_args<R>(
  argc: usize,
  argv: *const napi_value,
  f: impl FnOnce(*mut qjs::JSValue, c_int) -> R,
) -> Result<R, napi_status> {
  if argc == 0 {
    return Ok(f(ptr::null_mut(), 0));
  }
  if argv.is_null() {
    return Err(Status::napi_invalid_arg);
  }
  let count = c_int::try_from(argc).unwrap_or(c_int::MAX);
  if argc <= 16 {
    let mut stack = [js_undefined(); 16];
    for (i, slot) in stack[..argc].iter_mut().enumerate() {
      let h = unsafe { *argv.add(i) };
      if h.is_null() {
        return Err(Status::napi_invalid_arg);
      }
      *slot = unsafe { *h.cast::<qjs::JSValue>() };
    }
    Ok(f(stack.as_mut_ptr(), count))
  } else {
    let mut heap = Vec::with_capacity(argc);
    for i in 0..argc {
      let h = unsafe { *argv.add(i) };
      if h.is_null() {
        return Err(Status::napi_invalid_arg);
      }
      heap.push(unsafe { *h.cast::<qjs::JSValue>() });
    }
    Ok(f(heap.as_mut_ptr(), count))
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_call_function(
  env: napi_env,
  recv: napi_value,
  func: napi_value,
  argc: usize,
  argv: *const napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  let f = read_val!(env, func);
  if !unsafe { qjs::JS_IsFunction(env.ctx, f) } {
    return env.set_last_error(Status::napi_function_expected);
  }
  let this_val = if recv.is_null() {
    js_undefined()
  } else {
    read_val!(env, recv)
  };
  let ctx = env.ctx;
  let ret = match unsafe { call_with_args(argc, argv, |ptr, n| qjs::JS_Call(ctx, f, this_val, n, ptr)) } {
    Ok(v) => v,
    Err(s) => return env.set_last_error(s),
  };
  if js_is_exception(ret) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  if result.is_null() {
    unsafe { qjs::JS_FreeValue(ctx, ret) };
  } else {
    unsafe { *result = env.push_value(ret) };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_new_instance(
  env: napi_env,
  constructor: napi_value,
  argc: usize,
  argv: *const napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let ctor = read_val!(env, constructor);
  if !unsafe { qjs::JS_IsConstructor(env.ctx, ctor) } {
    return env.set_last_error(Status::napi_function_expected);
  }
  let ctx = env.ctx;
  let ret = match unsafe { call_with_args(argc, argv, |ptr, n| qjs::JS_CallConstructor(ctx, ctor, n, ptr)) } {
    Ok(v) => v,
    Err(s) => return env.set_last_error(s),
  };
  match env.check_js(ret) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

// --- AsyncContext / CallbackScope / MakeCallback ---

struct NapiAsyncContext {
  resource: Option<qjs::JSValue>,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_async_init(
  env: napi_env,
  async_resource: napi_value,
  _async_resource_name: napi_value,
  result: *mut napi_async_context,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let res = if async_resource.is_null() {
    None
  } else {
    let v = read_val!(env, async_resource);
    Some(unsafe { qjs::JS_DupValue(env.ctx, v) })
  };
  let boxed = Box::into_raw(Box::new(NapiAsyncContext { resource: res }));
  unsafe { *result = boxed.cast() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_async_destroy(env: napi_env, async_context: napi_async_context) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, async_context);
  let ctx_obj = unsafe { Box::from_raw(async_context.cast::<NapiAsyncContext>()) };
  if let Some(res) = ctx_obj.resource {
    unsafe { qjs::JS_FreeValueRT(env.rt, res) };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_make_callback(
  env: napi_env,
  _async_context: napi_async_context,
  recv: napi_value,
  func: napi_value,
  argc: usize,
  argv: *const napi_value,
  result: *mut napi_value,
) -> napi_status {
  unsafe { napi_call_function(env, recv, func, argc, argv, result) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_open_callback_scope(
  env: napi_env,
  _resource_object: napi_value,
  _context: napi_async_context,
  result: *mut napi_callback_scope,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  // A scope is only counted: the loop drains microtasks after each event.
  env.open_callback_scopes += 1;
  unsafe { *result = std::ptr::dangling_mut() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_close_callback_scope(env: napi_env, scope: napi_callback_scope) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, scope);
  if env.open_callback_scopes == 0 {
    return Status::napi_callback_scope_mismatch;
  }
  env.open_callback_scopes -= 1;
  Status::napi_ok
}
