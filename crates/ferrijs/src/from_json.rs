//! A `serde_json::Value` built into the engine directly.
//!
//! It makes exactly what `value::json_to_js` made through rquickjs: ints
//! for exact `i32`s and floats otherwise, own enumerable, writable,
//! configurable data properties in map order, and array elements stored
//! with an ordinary indexed set. The difference is cost: each key is
//! interned once per conversion rather than hashed again for every object
//! that carries it, and no value re-counts its context on the way.

#![allow(unsafe_code)]

use std::ffi::c_char;

use rquickjs::{Ctx, Value, qjs};
use rustc_hash::FxHashMap;

use ferrijs_std::utils::layout::Layouts;

/// The value for `json`, or the error the engine raised building it.
pub(crate) fn convert<'js>(ctx: &Ctx<'js>, json: &serde_json::Value) -> rquickjs::Result<Value<'js>> {
  let mut builder = Builder {
    ctx: ctx.as_raw().as_ptr(),
    atoms: FxHashMap::default(),
    objects: 0,
    layouts: unsafe { Layouts::new(ctx.as_raw().as_ptr()) },
  };
  // SAFETY: the build runs on the thread holding `ctx`, and the value it
  // answers is a fresh reference handed to rquickjs to own.
  match unsafe { builder.value(json) } {
    Some(value) => Ok(unsafe { Value::from_raw(ctx.clone(), value) }),
    None => Err(rquickjs::Error::Exception),
  }
}

/// Build a JS array directly from a slice of `serde_json::Value`, sharing one
/// atom cache across all elements and allocating the fast array in one shot.
pub(crate) fn convert_slice(ctx: &Ctx<'_>, items: &[serde_json::Value]) -> rquickjs::Result<qjs::JSValue> {
  if items.is_empty() {
    let arr = unsafe { qjs::JS_NewArray(ctx.as_raw().as_ptr()) };
    return if exception(arr) {
      Err(rquickjs::Error::Exception)
    } else {
      Ok(arr)
    };
  }
  let mut builder = Builder {
    ctx: ctx.as_raw().as_ptr(),
    atoms: FxHashMap::default(),
    objects: 0,
    layouts: unsafe { Layouts::new(ctx.as_raw().as_ptr()) },
  };
  unsafe { builder.array(items) }.ok_or(rquickjs::Error::Exception)
}

struct Builder<'a> {
  ctx: *mut qjs::JSContext,
  /// Each key interned once per conversion; freed with the builder.
  /// Filled from the second object on: a payload with one object has no
  /// key to repeat, and the map would cost it more than it saves.
  atoms: FxHashMap<&'a str, qjs::JSAtom>,
  objects: usize,
  layouts: Layouts,
}

impl Drop for Builder<'_> {
  fn drop(&mut self) {
    for atom in self.atoms.values() {
      // SAFETY: each atom here was created by this builder.
      unsafe { qjs::JS_FreeAtom(self.ctx, *atom) }
    }
  }
}

fn exception(value: qjs::JSValue) -> bool {
  // SAFETY: a tag read.
  unsafe { qjs::JS_VALUE_GET_NORM_TAG(value) == qjs::JS_TAG_EXCEPTION }
}

impl<'a> Builder<'a> {
  unsafe fn array(&mut self, items: &'a [serde_json::Value]) -> Option<qjs::JSValue> {
    const STACK_CAP: usize = 32;
    let len = items.len();
    if len == 0 {
      let arr = unsafe { qjs::JS_NewArray(self.ctx) };
      return (!exception(arr)).then_some(arr);
    }
    let Ok(count) = std::ffi::c_int::try_from(len) else {
      return None;
    };
    if len <= STACK_CAP {
      unsafe { self.hold_layout(items) };
      let mut buf = [qjs::JS_UNDEFINED; STACK_CAP];
      for (i, item) in items.iter().enumerate() {
        let Some(el) = (unsafe { self.value(item) }) else {
          for v in &buf[..i] {
            if unsafe { qjs::JS_VALUE_HAS_REF_COUNT(*v) } {
              unsafe { qjs::JS_FreeValue(self.ctx, *v) };
            }
          }
          return None;
        };
        buf[i] = el;
      }
      // `JS_NewArrayFrom` takes ownership of all `count` values (freeing them on OOM).
      let arr = unsafe { qjs::JS_NewArrayFrom(self.ctx, count, buf.as_ptr()) };
      return (!exception(arr)).then_some(arr);
    }
    unsafe { self.hold_layout(items) };
    let mut buf = Vec::with_capacity(len);
    for item in items {
      let Some(el) = (unsafe { self.value(item) }) else {
        for v in buf {
          if unsafe { qjs::JS_VALUE_HAS_REF_COUNT(v) } {
            unsafe { qjs::JS_FreeValue(self.ctx, v) };
          }
        }
        return None;
      };
      buf.push(el);
    }
    let arr = unsafe { qjs::JS_NewArrayFrom(self.ctx, count, buf.as_ptr()) };
    (!exception(arr)).then_some(arr)
  }

  /// Hold the layout of the first of `items`, which those after it mostly share.
  unsafe fn hold_layout(&mut self, items: &'a [serde_json::Value]) {
    let Some(first) = items.first().and_then(|item| item.as_object()) else {
      return;
    };
    if !self.layouts.pays(first.len(), items.len()) {
      return;
    }
    let mut names = Vec::with_capacity(first.len());
    for key in first.keys() {
      let name = if let Some(name) = self.atoms.get(key.as_str()) {
        *name
      } else {
        let name = unsafe { qjs::JS_NewAtomLen(self.ctx, key.as_ptr().cast::<c_char>(), key.len() as _) };
        if name == qjs::JS_ATOM_NULL {
          unsafe { qjs::JS_FreeValue(self.ctx, qjs::JS_GetException(self.ctx)) };
          return;
        }
        self.atoms.insert(key.as_str(), name);
        name
      };
      names.push(name);
    }
    // The first object finds its names already there as well.
    self.objects += 1;
    unsafe { self.layouts.hold(&names) };
  }

  /// A new reference to the value for `json`; `None` with an exception
  /// pending when the engine could not allocate.
  unsafe fn value(&mut self, json: &'a serde_json::Value) -> Option<qjs::JSValue> {
    let value = match json {
      serde_json::Value::Null => qjs::JS_MKVAL(qjs::JS_TAG_NULL, 0),
      serde_json::Value::Bool(b) => qjs::JS_MKVAL(qjs::JS_TAG_BOOL, i32::from(*b)),
      serde_json::Value::Number(n) => {
        if let Some(i) = n.as_i64()
          && let Ok(i) = i32::try_from(i)
        {
          qjs::JS_MKVAL(qjs::JS_TAG_INT, i)
        } else {
          let f = n.as_f64().unwrap_or(f64::NAN);
          match crate::value::f64_as_exact_i32(f) {
            Some(i) => qjs::JS_MKVAL(qjs::JS_TAG_INT, i),
            None => qjs::JS_NewFloat64(f),
          }
        }
      },
      serde_json::Value::String(s) => unsafe {
        qjs::JS_NewStringLen(self.ctx, s.as_ptr().cast::<c_char>(), s.len() as _)
      },
      serde_json::Value::Array(items) => return unsafe { self.array(items) },
      serde_json::Value::Object(map) => {
        let object = unsafe { qjs::JS_NewObject(self.ctx) };
        if exception(object) {
          return None;
        }
        self.objects += 1;
        let cache = self.objects > 1;
        for (key, item) in map {
          let cached = if cache {
            self.atoms.get(key.as_str()).copied()
          } else {
            None
          };
          let atom = if let Some(atom) = cached {
            atom
          } else {
            let atom = unsafe { qjs::JS_NewAtomLen(self.ctx, key.as_ptr().cast::<c_char>(), key.len() as _) };
            if atom == qjs::JS_ATOM_NULL {
              unsafe { qjs::JS_FreeValue(self.ctx, object) };
              return None;
            }
            if cache {
              self.atoms.insert(key.as_str(), atom);
            }
            atom
          };
          let field = unsafe { self.value(item) };
          let defined = field.is_some_and(|field| {
            let flags = (qjs::JS_PROP_C_W_E | qjs::JS_PROP_THROW).cast_signed();
            unsafe { qjs::JS_DefinePropertyValue(self.ctx, object, atom, field, flags) >= 0 }
          });
          if !cache {
            unsafe { qjs::JS_FreeAtom(self.ctx, atom) };
          }
          if !defined {
            unsafe { qjs::JS_FreeValue(self.ctx, object) };
            return None;
          }
        }
        object
      },
    };
    (!exception(value)).then_some(value)
  }
}

#[cfg(test)]
mod tests {
  use rquickjs::{Context, Runtime};

  /// What a script can observe of a built value: its JSON, its own key
  /// order and every property's attributes, walked recursively.
  const OBSERVE: &str = r"(v) => {
    const seen = [];
    const walk = (x) => {
      if (x === null || typeof x !== 'object') { seen.push([typeof x, Object.is(x, -0) ? '-0' : String(x)]); return; }
      seen.push([Array.isArray(x) ? 'array' : 'object', Object.getPrototypeOf(x) === (Array.isArray(x) ? Array.prototype : Object.prototype)]);
      for (const k of Reflect.ownKeys(x)) {
        const d = Object.getOwnPropertyDescriptor(x, k);
        seen.push([String(k), d.writable, d.enumerable, d.configurable, 'value' in d]);
        if ('value' in d) walk(d.value);
      }
    };
    walk(v);
    return JSON.stringify(seen);
  }";

  #[test]
  fn the_direct_build_makes_what_rquickjs_made() {
    let docs = [
      serde_json::json!(null),
      serde_json::json!(true),
      serde_json::json!(0),
      serde_json::json!(-1),
      serde_json::json!(2_147_483_647),
      serde_json::json!(2_147_483_648_u64),
      serde_json::json!(-2_147_483_649_i64),
      serde_json::json!(1.5),
      serde_json::json!(-0.0),
      serde_json::json!(9_007_199_254_740_993_u64),
      serde_json::json!(1e300),
      serde_json::json!("plain"),
      serde_json::json!("é中😀\u{0}"),
      serde_json::json!([]),
      serde_json::json!({}),
      serde_json::json!([1, [2, [3, { "a": [] }]], null, "x"]),
      serde_json::json!({ "b": 1, "a": 2, "2": "two", "1": "one", "": "empty" }),
      serde_json::json!({ "__proto__": { "polluted": true }, "constructor": 1, "toString": "s" }),
      serde_json::json!({ "rows": [{ "id": 1, "name": "x" }, { "id": 2, "name": "y" }, { "name": "z", "id": 3 }] }),
      serde_json::json!({ "length": 3, "0": "a" }),
      (0..40)
        .map(
          |i| serde_json::json!({ "id": i, "7": "index", "__proto__": null, "in": [{ "a": i, "b": 1 }, { "a": 2 }] }),
        )
        .collect(),
      (0..40)
        .map(|i| {
          if i % 3 == 0 {
            serde_json::json!({ "b": i, "a": 1 })
          } else {
            serde_json::json!({ "a": i, "b": 1, "c": 2 })
          }
        })
        .collect(),
      (0..12)
        .map(|_| {
          (0..12)
            .map(|i| serde_json::json!({ "x": i, "y": -0.0 }))
            .collect::<serde_json::Value>()
        })
        .collect(),
    ];
    let runtime = Runtime::new().unwrap();
    let context = Context::full(&runtime).unwrap();
    context.with(|ctx| {
      let observe: rquickjs::Function<'_> = ctx.eval(OBSERVE).unwrap();
      for doc in &docs {
        let fast = super::convert(&ctx, doc).unwrap();
        let reference = crate::value::json_to_js_via_rquickjs(&ctx, doc).unwrap();
        let fast: String = observe.call((fast,)).unwrap();
        let reference: String = observe.call((reference,)).unwrap();
        assert_eq!(fast, reference, "{doc}");
      }
    });
  }
}
