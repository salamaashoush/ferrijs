//! Node-API object, array, property, freeze/seal, and type-tag operations.

#![allow(unsafe_code)]

use std::ffi::c_char;
use std::ptr;

use rquickjs::atom::PredefinedAtom;
use rquickjs::qjs;
use rustc_hash::FxHashSet;

use crate::env::{NapiEnv, check_arg, check_env, js_is_exception, js_undefined, preamble, read_val};
use crate::function::{create_napi_function, give_prototype};
use crate::sys::{
  KeyCollectionMode, KeyConversion, KeyFilter, PropertyAttributes, Status, napi_env, napi_key_collection_mode,
  napi_key_conversion, napi_key_filter, napi_property_descriptor, napi_status, napi_type_tag, napi_value,
};

#[inline]
pub(crate) fn is_object_like(val: qjs::JSValue) -> bool {
  unsafe { qjs::JS_VALUE_GET_NORM_TAG(val) == qjs::JS_TAG_OBJECT }
}

/// Convert a `napi_value` key into a `JSAtom` (caller must `JS_FreeAtom`).
#[inline]
unsafe fn value_to_atom(ctx: *mut qjs::JSContext, key: qjs::JSValue) -> Option<qjs::JSAtom> {
  let atom = unsafe { qjs::JS_ValueToAtom(ctx, key) };
  if atom == qjs::JS_ATOM_NULL { None } else { Some(atom) }
}

/// Helper: define a list of `napi_property_descriptor`s onto `target`, optionally filtering by `static_only`.
pub(crate) unsafe fn define_properties_impl(
  env: &mut NapiEnv,
  target: qjs::JSValue,
  properties: &[napi_property_descriptor],
  filter_static: Option<bool>,
) -> napi_status {
  let ctx = env.ctx;
  for desc in properties {
    let is_static = (desc.attributes & PropertyAttributes::static_) != 0;
    if let Some(want_static) = filter_static
      && is_static != want_static
    {
      continue;
    }

    let atom = if !desc.utf8name.is_null() {
      let a = unsafe { qjs::JS_NewAtom(ctx, desc.utf8name) };
      if a == qjs::JS_ATOM_NULL {
        return env.set_last_error(Status::napi_pending_exception);
      }
      a
    } else if !desc.name.is_null() {
      let key_val = read_val!(env, desc.name);
      let Some(a) = (unsafe { value_to_atom(ctx, key_val) }) else {
        return env.set_last_error(Status::napi_pending_exception);
      };
      a
    } else {
      return env.set_last_error(Status::napi_invalid_arg);
    };

    let mut flags: i32 = qjs::JS_PROP_THROW as i32;
    if (desc.attributes & PropertyAttributes::enumerable) != 0 {
      flags |= qjs::JS_PROP_ENUMERABLE as i32;
    }
    if (desc.attributes & PropertyAttributes::configurable) != 0 {
      flags |= qjs::JS_PROP_CONFIGURABLE as i32;
    }

    let res = if let Some(method) = desc.method {
      if (desc.attributes & PropertyAttributes::writable) != 0 {
        flags |= qjs::JS_PROP_WRITABLE as i32;
      }
      let fn_val = match unsafe {
        create_napi_function(
          env,
          desc.utf8name,
          crate::sys::NAPI_AUTO_LENGTH,
          method,
          desc.data,
          false,
        )
      } {
        Ok(v) => v,
        Err(s) => {
          unsafe { qjs::JS_FreeAtom(ctx, atom) };
          return s;
        },
      };
      // A class's own methods are not constructors anyone extends.
      if filter_static.is_none() {
        unsafe { give_prototype(ctx, fn_val) };
      }
      unsafe { qjs::JS_DefinePropertyValue(ctx, target, atom, fn_val, flags) }
    } else if desc.getter.is_some() || desc.setter.is_some() {
      let getter = if let Some(g) = desc.getter {
        match unsafe { create_napi_function(env, ptr::null(), 0, g, desc.data, false) } {
          Ok(v) => v,
          Err(s) => {
            unsafe { qjs::JS_FreeAtom(ctx, atom) };
            return s;
          },
        }
      } else {
        js_undefined()
      };
      let setter = if let Some(s_cb) = desc.setter {
        match unsafe { create_napi_function(env, ptr::null(), 0, s_cb, desc.data, false) } {
          Ok(v) => v,
          Err(s) => {
            unsafe {
              qjs::JS_FreeValue(ctx, getter);
              qjs::JS_FreeAtom(ctx, atom);
            }
            return s;
          },
        }
      } else {
        js_undefined()
      };
      flags |=
        (qjs::JS_PROP_HAS_GET | qjs::JS_PROP_HAS_SET | qjs::JS_PROP_HAS_ENUMERABLE | qjs::JS_PROP_HAS_CONFIGURABLE)
          as i32;
      unsafe { qjs::JS_DefinePropertyGetSet(ctx, target, atom, getter, setter, flags) }
    } else {
      if (desc.attributes & PropertyAttributes::writable) != 0 {
        flags |= qjs::JS_PROP_WRITABLE as i32;
      }
      let val = if desc.value.is_null() {
        js_undefined()
      } else {
        let v = read_val!(env, desc.value);
        unsafe { qjs::JS_DupValue(ctx, v) }
      };
      unsafe { qjs::JS_DefinePropertyValue(ctx, target, atom, val, flags) }
    };

    unsafe { qjs::JS_FreeAtom(ctx, atom) };
    if res < 0 {
      return env.set_last_error(Status::napi_pending_exception);
    }
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_object(env: napi_env, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let obj = unsafe { qjs::JS_NewObject(env.ctx) };
  match env.check_js(obj) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_object_with_properties(
  env: napi_env,
  prototype_or_null: napi_value,
  property_names: *const napi_value,
  property_values: *const napi_value,
  property_count: usize,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  if property_count > 0 && (property_names.is_null() || property_values.is_null()) {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let ctx = env.ctx;
  let obj = if prototype_or_null.is_null() {
    unsafe { qjs::JS_NewObject(ctx) }
  } else {
    let proto = read_val!(env, prototype_or_null);
    let tag = unsafe { qjs::JS_VALUE_GET_NORM_TAG(proto) };
    if tag != qjs::JS_TAG_OBJECT && tag != qjs::JS_TAG_NULL {
      return env.set_last_error(Status::napi_object_expected);
    }
    unsafe { qjs::JS_NewObjectProto(ctx, proto) }
  };
  if js_is_exception(obj) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let flags = (qjs::JS_PROP_C_W_E | qjs::JS_PROP_THROW) as i32;
  for i in 0..property_count {
    let k_h = unsafe { *property_names.add(i) };
    let v_h = unsafe { *property_values.add(i) };
    let k = read_val!(env, k_h);
    let v = read_val!(env, v_h);
    let Some(atom) = (unsafe { value_to_atom(ctx, k) }) else {
      unsafe { qjs::JS_FreeValue(ctx, obj) };
      return env.set_last_error(Status::napi_pending_exception);
    };
    let dup_v = unsafe { qjs::JS_DupValue(ctx, v) };
    let r = unsafe { qjs::JS_DefinePropertyValue(ctx, obj, atom, dup_v, flags) };
    unsafe { qjs::JS_FreeAtom(ctx, atom) };
    if r < 0 {
      unsafe { qjs::JS_FreeValue(ctx, obj) };
      return env.set_last_error(Status::napi_pending_exception);
    }
  }
  unsafe { *result = env.push_value(obj) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_array(env: napi_env, result: *mut napi_value) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let arr = unsafe { qjs::JS_NewArray(env.ctx) };
  match env.check_js(arr) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_array_with_length(
  env: napi_env,
  length: usize,
  result: *mut napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let arr = unsafe { qjs::JS_NewArray(env.ctx) };
  if js_is_exception(arr) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  // Node narrows the length to an `int` and takes a negative one for zero.
  #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
  let length = length as i32;
  if length > 0 {
    let len_val = qjs::JS_MKVAL(qjs::JS_TAG_INT, length);
    if unsafe { qjs::JS_SetProperty(env.ctx, arr, PredefinedAtom::Length as qjs::JSAtom, len_val) } < 0 {
      unsafe { qjs::JS_FreeValue(env.ctx, arr) };
      return env.set_last_error(Status::napi_pending_exception);
    }
  }
  unsafe { *result = env.push_value(arr) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_array(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  unsafe { *result = qjs::JS_IsArray(val) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_array_length(env: napi_env, value: napi_value, result: *mut u32) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let val = read_val!(env, value);
  if !unsafe { qjs::JS_IsArray(val) } {
    return env.set_last_error(Status::napi_array_expected);
  }
  let len_val = unsafe { qjs::JS_GetProperty(env.ctx, val, PredefinedAtom::Length as qjs::JSAtom) };
  if js_is_exception(len_val) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let mut out: i32 = 0;
  let r = unsafe { qjs::JS_ToInt32(env.ctx, &raw mut out, len_val) };
  unsafe { qjs::JS_FreeValue(env.ctx, len_val) };
  if r < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = out as u32 };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_prototype(env: napi_env, object: napi_value, result: *mut napi_value) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let proto = unsafe { qjs::JS_GetPrototype(env.ctx, obj) };
  match env.check_js(proto) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_set_prototype(env: napi_env, object: napi_value, value: napi_value) -> napi_status {
  let env = preamble!(env);
  let proto = read_val!(env, value);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  if unsafe { qjs::JS_SetPrototype(env.ctx, obj, proto) } < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_property_names(
  env: napi_env,
  object: napi_value,
  result: *mut napi_value,
) -> napi_status {
  unsafe {
    napi_get_all_property_names(
      env,
      object,
      KeyCollectionMode::include_prototypes,
      KeyFilter::enumerable | KeyFilter::skip_symbols,
      KeyConversion::numbers_to_strings,
      result,
    )
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_all_property_names(
  env: napi_env,
  object: napi_value,
  key_mode: napi_key_collection_mode,
  key_filter: napi_key_filter,
  key_conversion: napi_key_conversion,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let ctx = env.ctx;

  let mut gpn_flags: i32 = 0;
  if (key_filter & KeyFilter::skip_strings) == 0 {
    gpn_flags |= qjs::JS_GPN_STRING_MASK as i32;
  }
  if (key_filter & KeyFilter::skip_symbols) == 0 {
    gpn_flags |= qjs::JS_GPN_SYMBOL_MASK as i32;
  }
  let need_desc = (key_filter & (KeyFilter::writable | KeyFilter::configurable)) != 0;
  if (key_filter & KeyFilter::enumerable) != 0 && !need_desc {
    gpn_flags |= qjs::JS_GPN_ENUM_ONLY as i32;
  }

  let arr = unsafe { qjs::JS_NewArray(ctx) };
  if js_is_exception(arr) {
    return env.set_last_error(Status::napi_pending_exception);
  }

  let mut seen: FxHashSet<qjs::JSAtom> = FxHashSet::default();
  let mut idx: u32 = 0;
  let mut current = unsafe { qjs::JS_DupValue(ctx, obj) };

  loop {
    let mut tab: *mut qjs::JSPropertyEnum = ptr::null_mut();
    let mut count: u32 = 0;
    if unsafe { qjs::JS_GetOwnPropertyNames(ctx, &raw mut tab, &raw mut count, current, gpn_flags) } < 0 {
      unsafe {
        qjs::JS_FreeValue(ctx, current);
        qjs::JS_FreeValue(ctx, arr);
      }
      return env.set_last_error(Status::napi_pending_exception);
    }

    for i in 0..count as usize {
      let prop = unsafe { *tab.add(i) };
      if !seen.insert(prop.atom) {
        continue;
      }
      if need_desc || (key_filter & KeyFilter::enumerable) != 0 {
        let mut desc = qjs::JSPropertyDescriptor {
          flags: 0,
          value: js_undefined(),
          getter: js_undefined(),
          setter: js_undefined(),
        };
        let has = unsafe { qjs::JS_GetOwnProperty(ctx, &raw mut desc, current, prop.atom) };
        if has > 0 {
          unsafe {
            qjs::JS_FreeValue(ctx, desc.value);
            qjs::JS_FreeValue(ctx, desc.getter);
            qjs::JS_FreeValue(ctx, desc.setter);
          }
          if (key_filter & KeyFilter::enumerable) != 0 && (desc.flags & qjs::JS_PROP_ENUMERABLE as i32) == 0 {
            continue;
          }
          if (key_filter & KeyFilter::writable) != 0 && (desc.flags & qjs::JS_PROP_WRITABLE as i32) == 0 {
            continue;
          }
          if (key_filter & KeyFilter::configurable) != 0 && (desc.flags & qjs::JS_PROP_CONFIGURABLE as i32) == 0 {
            continue;
          }
        }
      }

      let mut key_val = unsafe { qjs::JS_AtomToValue(ctx, prop.atom) };
      if js_is_exception(key_val) {
        unsafe {
          qjs::JS_FreePropertyEnum(ctx, tab, count);
          qjs::JS_FreeValue(ctx, current);
          qjs::JS_FreeValue(ctx, arr);
        }
        return env.set_last_error(Status::napi_pending_exception);
      }
      if key_conversion == KeyConversion::keep_numbers && unsafe { qjs::JS_IsString(key_val) } {
        let mut len: qjs::size_t = 0;
        let ptr = unsafe { qjs::JS_ToCStringLen2(ctx, &raw mut len, key_val, false) };
        if !ptr.is_null() {
          let s = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), usize::try_from(len).unwrap_or(0)) };
          if let Ok(text) = std::str::from_utf8(s)
            && let Ok(n) = text.parse::<u32>()
            && (n == 0 || !text.starts_with('0'))
          {
            unsafe { qjs::JS_FreeValue(ctx, key_val) };
            key_val = if let Ok(i) = i32::try_from(n) {
              qjs::JS_MKVAL(qjs::JS_TAG_INT, i)
            } else {
              qjs::JS_NewFloat64(f64::from(n))
            };
          }
          unsafe { qjs::JS_FreeCString(ctx, ptr) };
        }
      }
      if unsafe { qjs::JS_SetPropertyUint32(ctx, arr, idx, key_val) } < 0 {
        unsafe {
          qjs::JS_FreePropertyEnum(ctx, tab, count);
          qjs::JS_FreeValue(ctx, current);
          qjs::JS_FreeValue(ctx, arr);
        }
        return env.set_last_error(Status::napi_pending_exception);
      }
      idx += 1;
    }

    unsafe { qjs::JS_FreePropertyEnum(ctx, tab, count) };

    if key_mode == KeyCollectionMode::own_only {
      break;
    }
    let next = unsafe { qjs::JS_GetPrototype(ctx, current) };
    unsafe { qjs::JS_FreeValue(ctx, current) };
    if js_is_exception(next) {
      unsafe { qjs::JS_FreeValue(ctx, arr) };
      return env.set_last_error(Status::napi_pending_exception);
    }
    if !is_object_like(next) {
      unsafe { qjs::JS_FreeValue(ctx, next) };
      break;
    }
    current = next;
  }

  unsafe { qjs::JS_FreeValue(ctx, current) };
  unsafe { *result = env.push_value(arr) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_property(
  env: napi_env,
  object: napi_value,
  key: napi_value,
  value: napi_value,
) -> napi_status {
  let env = preamble!(env);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let k = read_val!(env, key);
  let v = read_val!(env, value);
  let Some(atom) = (unsafe { value_to_atom(env.ctx, k) }) else {
    return env.set_last_error(Status::napi_pending_exception);
  };
  let dup = unsafe { qjs::JS_DupValue(env.ctx, v) };
  let r = unsafe { qjs::JS_SetProperty(env.ctx, obj, atom, dup) };
  unsafe { qjs::JS_FreeAtom(env.ctx, atom) };
  if r < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_property(
  env: napi_env,
  object: napi_value,
  key: napi_value,
  result: *mut bool,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let k = read_val!(env, key);
  let Some(atom) = (unsafe { value_to_atom(env.ctx, k) }) else {
    return env.set_last_error(Status::napi_pending_exception);
  };
  let r = unsafe { qjs::JS_HasProperty(env.ctx, obj, atom) };
  unsafe { qjs::JS_FreeAtom(env.ctx, atom) };
  if r < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = r != 0 };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_property(
  env: napi_env,
  object: napi_value,
  key: napi_value,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let k = read_val!(env, key);
  let Some(atom) = (unsafe { value_to_atom(env.ctx, k) }) else {
    return env.set_last_error(Status::napi_pending_exception);
  };
  let val = unsafe { qjs::JS_GetProperty(env.ctx, obj, atom) };
  unsafe { qjs::JS_FreeAtom(env.ctx, atom) };
  match env.check_js(val) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_property(
  env: napi_env,
  object: napi_value,
  key: napi_value,
  result: *mut bool,
) -> napi_status {
  let env = preamble!(env);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let k = read_val!(env, key);
  let Some(atom) = (unsafe { value_to_atom(env.ctx, k) }) else {
    return env.set_last_error(Status::napi_pending_exception);
  };
  let r = unsafe { qjs::JS_DeleteProperty(env.ctx, obj, atom, 0) };
  unsafe { qjs::JS_FreeAtom(env.ctx, atom) };
  if r < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  if !result.is_null() {
    unsafe { *result = r != 0 };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_own_property(
  env: napi_env,
  object: napi_value,
  key: napi_value,
  result: *mut bool,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let k = read_val!(env, key);
  let tag = unsafe { qjs::JS_VALUE_GET_NORM_TAG(k) };
  if tag != qjs::JS_TAG_STRING && tag != qjs::JS_TAG_STRING_ROPE && tag != qjs::JS_TAG_SYMBOL {
    return env.set_last_error(Status::napi_name_expected);
  }
  let Some(atom) = (unsafe { value_to_atom(env.ctx, k) }) else {
    return env.set_last_error(Status::napi_pending_exception);
  };
  let r = unsafe { qjs::JS_GetOwnProperty(env.ctx, ptr::null_mut(), obj, atom) };
  unsafe { qjs::JS_FreeAtom(env.ctx, atom) };
  if r < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = r != 0 };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_named_property(
  env: napi_env,
  object: napi_value,
  utf8name: *const c_char,
  value: napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, utf8name);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let v = read_val!(env, value);
  let dup = unsafe { qjs::JS_DupValue(env.ctx, v) };
  if unsafe { qjs::JS_SetPropertyStr(env.ctx, obj, utf8name, dup) } < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_named_property(
  env: napi_env,
  object: napi_value,
  utf8name: *const c_char,
  result: *mut bool,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, utf8name);
  check_arg!(env, result);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let atom = unsafe { qjs::JS_NewAtom(env.ctx, utf8name) };
  if atom == qjs::JS_ATOM_NULL {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let r = unsafe { qjs::JS_HasProperty(env.ctx, obj, atom) };
  unsafe { qjs::JS_FreeAtom(env.ctx, atom) };
  if r < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = r != 0 };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_named_property(
  env: napi_env,
  object: napi_value,
  utf8name: *const c_char,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, utf8name);
  check_arg!(env, result);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let val = unsafe { qjs::JS_GetPropertyStr(env.ctx, obj, utf8name) };
  match env.check_js(val) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_element(
  env: napi_env,
  object: napi_value,
  index: u32,
  value: napi_value,
) -> napi_status {
  let env = preamble!(env);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let v = read_val!(env, value);
  let dup = unsafe { qjs::JS_DupValue(env.ctx, v) };
  if unsafe { qjs::JS_SetPropertyUint32(env.ctx, obj, index, dup) } < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_element(
  env: napi_env,
  object: napi_value,
  index: u32,
  result: *mut bool,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let atom = unsafe { qjs::JS_NewAtomUInt32(env.ctx, index) };
  if atom == qjs::JS_ATOM_NULL {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let r = unsafe { qjs::JS_HasProperty(env.ctx, obj, atom) };
  unsafe { qjs::JS_FreeAtom(env.ctx, atom) };
  if r < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { *result = r != 0 };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_element(
  env: napi_env,
  object: napi_value,
  index: u32,
  result: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, result);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let val = unsafe { qjs::JS_GetPropertyUint32(env.ctx, obj, index) };
  match env.check_js(val) {
    Ok(v) => {
      unsafe { *result = env.push_value(v) };
      Status::napi_ok
    },
    Err(s) => s,
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_element(
  env: napi_env,
  object: napi_value,
  index: u32,
  result: *mut bool,
) -> napi_status {
  let env = preamble!(env);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let atom = unsafe { qjs::JS_NewAtomUInt32(env.ctx, index) };
  if atom == qjs::JS_ATOM_NULL {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let r = unsafe { qjs::JS_DeleteProperty(env.ctx, obj, atom, 0) };
  unsafe { qjs::JS_FreeAtom(env.ctx, atom) };
  if r < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  if !result.is_null() {
    unsafe { *result = r != 0 };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_define_properties(
  env: napi_env,
  object: napi_value,
  property_count: usize,
  properties: *const napi_property_descriptor,
) -> napi_status {
  let env = preamble!(env);
  if property_count == 0 {
    return Status::napi_ok;
  }
  check_arg!(env, properties);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let slice = unsafe { std::slice::from_raw_parts(properties, property_count) };
  unsafe { define_properties_impl(env, obj, slice, None) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_object_freeze(env: napi_env, object: napi_value) -> napi_status {
  let env = preamble!(env);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  if unsafe { qjs::JS_FreezeObject(env.ctx, obj) } < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_object_seal(env: napi_env, object: napi_value) -> napi_status {
  let env = preamble!(env);
  let obj = read_val!(env, object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  if unsafe { qjs::JS_SealObject(env.ctx, obj) } < 0 {
    return env.set_last_error(Status::napi_pending_exception);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_type_tag_object(
  env: napi_env,
  js_object: napi_value,
  type_tag: *const napi_type_tag,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, type_tag);
  let obj = read_val!(env, js_object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let meta_ptr = match unsafe { env.get_or_create_object_meta(obj) } {
    Ok(p) => p,
    Err(s) => return s,
  };
  let meta = unsafe { &mut *meta_ptr };
  if meta.type_tag.is_some() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  meta.type_tag = Some(unsafe { *type_tag });
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_check_object_type_tag(
  env: napi_env,
  js_object: napi_value,
  type_tag: *const napi_type_tag,
  result: *mut bool,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, type_tag);
  check_arg!(env, result);
  let obj = read_val!(env, js_object);
  if !is_object_like(obj) {
    return env.set_last_error(Status::napi_object_expected);
  }
  let matched = match unsafe { env.get_object_meta(obj) } {
    Ok(Some(meta_ptr)) => unsafe { (*meta_ptr).type_tag == Some(*type_tag) },
    Ok(None) => false,
    Err(s) => return s,
  };
  unsafe { *result = matched };
  Status::napi_ok
}
