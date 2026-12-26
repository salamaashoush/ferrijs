//! An ES module over a value: its `default`, with the value's properties by name.
//!
//! What a native addon or a `CommonJS` file exports is known only once it has run, and
//! `rquickjs`'s `ModuleDef` wants the names of a type.

#![allow(unsafe_code)] // The engine's interface for modules made outside of JavaScript.

use std::ffi::{CStr, c_char, c_int};
use std::ptr;

use rquickjs::qjs;

/// `module.exports`, which is what an ES module gets by that name of a `CommonJS` one.
pub const COMMONJS: &CStr = c"module.exports";

/// Call `each` with every property of `value` that is its own, enumerable and named by
/// a string other than `default`.
unsafe fn each_name(ctx: *mut qjs::JSContext, value: qjs::JSValue, mut each: impl FnMut(qjs::JSAtom, *const c_char)) {
  // SAFETY: the caller's live context and value. The list and every name in it are
  // given back to the engine here.
  unsafe {
    if qjs::JS_VALUE_GET_NORM_TAG(value) != qjs::JS_TAG_OBJECT {
      return;
    }
    let (mut list, mut count) = (ptr::null_mut(), 0);
    let flags = (qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_ENUM_ONLY).cast_signed();
    if qjs::JS_GetOwnPropertyNames(ctx, &raw mut list, &raw mut count, value, flags) != 0 {
      forget_error(ctx);
      return;
    }
    for at in 0..count as usize {
      let atom = (*list.add(at)).atom;
      let name = qjs::JS_AtomToCStringLen(ctx, ptr::null_mut(), atom);
      if name.is_null() {
        forget_error(ctx);
        continue;
      }
      if CStr::from_ptr(name) != c"default" && CStr::from_ptr(name) != COMMONJS {
        each(atom, name);
      }
      qjs::JS_FreeCString(ctx, name);
    }
    qjs::JS_FreePropertyEnum(ctx, list, count);
  }
}

unsafe fn forget_error(ctx: *mut qjs::JSContext) {
  // SAFETY: the caller's live context, whose pending exception is dropped.
  unsafe { qjs::JS_FreeValue(ctx, qjs::JS_GetException(ctx)) };
}

unsafe extern "C" fn fill(ctx: *mut qjs::JSContext, module: *mut qjs::JSModuleDef) -> c_int {
  // SAFETY: the engine passes a live context and the module it evaluates. Setting an
  // export takes the reference it is given, whether or not there is such an export.
  unsafe {
    let value = qjs::JS_GetModulePrivateValue(ctx, module);
    for name in [c"default", COMMONJS] {
      qjs::JS_SetModuleExport(ctx, module, name.as_ptr(), qjs::JS_DupValue(ctx, value));
    }
    each_name(ctx, value, |atom, name| {
      let property = qjs::JS_GetProperty(ctx, value, atom);
      if qjs::JS_VALUE_GET_NORM_TAG(property) == qjs::JS_TAG_EXCEPTION {
        forget_error(ctx);
      } else {
        qjs::JS_SetModuleExport(ctx, module, name, property);
      }
    });
    qjs::JS_FreeValue(ctx, value);
  }
  0
}

/// A module that so far has a `default` alone. Null, with an exception pending, when
/// the engine could not make it.
///
/// # Safety
///
/// `ctx` is live and `name` a C string.
pub unsafe fn declare(ctx: *mut qjs::JSContext, name: *const c_char) -> *mut qjs::JSModuleDef {
  // SAFETY: as the caller promises.
  unsafe {
    let module = qjs::JS_NewCModule(ctx, name, Some(fill));
    if !module.is_null() && qjs::JS_AddModuleExport(ctx, module, c"default".as_ptr()) < 0 {
      return ptr::null_mut();
    }
    module
  }
}

/// What the module is over: `value`, a reference to which it takes. `named` also gives
/// it an export for each property, and `extra` one for the whole.
///
/// # Safety
///
/// `ctx` and `value` are live, and `module` is one that [`declare`] made there and
/// nothing has linked yet.
pub unsafe fn give(
  ctx: *mut qjs::JSContext,
  module: *mut qjs::JSModuleDef,
  value: qjs::JSValue,
  named: bool,
  extra: Option<&CStr>,
) {
  // SAFETY: as the caller promises.
  unsafe {
    if let Some(name) = extra {
      qjs::JS_AddModuleExport(ctx, module, name.as_ptr());
    }
    if named {
      each_name(ctx, value, |_, name| {
        qjs::JS_AddModuleExport(ctx, module, name);
      });
    }
    qjs::JS_SetModulePrivateValue(ctx, module, value);
  }
}
