//! Conversion helpers between Rust values and `rquickjs` values.

use rquickjs::object::Property;
use rquickjs::{Ctx, Function, Object, Value};
use serde::de::DeserializeOwned;

/// Throw a real JS `Error` with `name` set explicitly, so a binding-level
/// failure (a deadline, an assertion) satisfies `e.name === 'TimeoutError'`
/// style checks.
/// `Error::new_from_js_message` cannot do this: it surfaces in scripts
/// as a `TypeError` with a mangled "Error converting from js ..."
/// message and a fixed name.
pub use ferrijs::std::node::throw_named;

/// Throw a real `TypeError` carrying the whole message: the error for an
/// argument a binding cannot use.
///
/// `rquickjs::Error::new_from_js_message` is banned in `clippy.toml`:
/// rquickjs throws it through `QuickJS`'s 256-byte format buffer, so a longer
/// message was cut, and every one read "Error converting from js ...".
pub fn type_error(ctx: &Ctx<'_>, message: impl Into<String>) -> rquickjs::Error {
  let message = message.into();
  let built: rquickjs::Result<Value<'_>> = (|| {
    let ctor: rquickjs::function::Constructor<'_> = ctx.globals().get("TypeError")?;
    ctor.construct((message.as_str(),))
  })();
  match built {
    Ok(error) => ctx.throw(error),
    Err(_) => throw_named(ctx, "TypeError", message),
  }
}

/// [`throw_named`] with the `stack` the thrower decided on, rather than
/// the one the engine captured at the `Error` construction site.
///
/// A boxed `test.step` re-attributes its failure to the line that called
/// the step (`ferrijs_test_runner::step::boxed_error_stack`), and that
/// stack is what the user catches and what every report prints.
#[must_use]
pub fn throw_named_with_stack(ctx: &Ctx<'_>, name: &str, message: String, stack: Option<String>) -> rquickjs::Error {
  let Some(stack) = stack else {
    return throw_named(ctx, name, message);
  };
  let built: rquickjs::Result<Value<'_>> = (|| {
    let ctor: rquickjs::function::Constructor<'_> = ctx.globals().get("Error")?;
    let err: Object<'_> = ctor.construct((message.as_str(),))?;
    err.set("name", name)?;
    err.set("stack", stack)?;
    Ok(err.into_value())
  })();
  match built {
    Ok(v) => ctx.throw(v),
    Err(_) => throw_named(ctx, name, message),
  }
}

/// A JS number as a `u64`: the fraction truncated, a negative or NaN value
/// as `0`, a value past `u64::MAX` saturating.
#[expect(
  clippy::cast_possible_truncation,
  clippy::cast_sign_loss,
  reason = "a float-to-int `as` truncates toward zero, saturates at both bounds and maps NaN to 0, exactly the conversion wanted"
)]
#[must_use]
pub fn f64_to_u64(v: f64) -> u64 {
  v as u64
}

/// [`f64_to_u64`], saturating at `u32::MAX`.
#[must_use]
pub fn f64_to_u32(v: f64) -> u32 {
  u32::try_from(f64_to_u64(v)).unwrap_or(u32::MAX)
}

/// [`f64_to_u64`], saturating at `usize::MAX`.
#[must_use]
pub fn f64_to_usize(v: f64) -> usize {
  usize::try_from(f64_to_u64(v)).unwrap_or(usize::MAX)
}

/// A JS number as an `i64`: the fraction truncated, NaN as `0`, a value
/// past either bound saturating.
#[expect(
  clippy::cast_possible_truncation,
  reason = "a float-to-int `as` truncates toward zero, saturates at both bounds and maps NaN to 0, exactly the conversion wanted"
)]
#[must_use]
pub fn f64_to_i64(v: f64) -> i64 {
  v as i64
}

/// A count, id or millisecond value as the JS `number` it crosses as.
#[expect(
  clippy::cast_precision_loss,
  reason = "a JS number is an f64; a value past 2^53 rounds exactly as it would in JS"
)]
#[must_use]
pub fn u64_to_f64(v: u64) -> f64 {
  v as f64
}

/// [`u64_to_f64`] for a `usize` count.
#[must_use]
pub fn usize_to_f64(v: usize) -> f64 {
  u64_to_f64(u64::try_from(v).unwrap_or(u64::MAX))
}

/// A duration in whole milliseconds as the JS `number` it crosses as.
#[expect(
  clippy::cast_precision_loss,
  reason = "a JS number is an f64; a value past 2^53 rounds exactly as it would in JS"
)]
#[must_use]
pub fn duration_ms_to_f64(d: std::time::Duration) -> f64 {
  d.as_millis() as f64
}

/// A duration in whole milliseconds, saturating at `u64::MAX`.
#[must_use]
pub fn duration_ms_to_u64(d: std::time::Duration) -> u64 {
  u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Inverse of [`serde_to_js`] — deserialize a JS value into a Rust type
/// via `ferrijs-serde` (direct `Value` -> `T`). Integral-float ->
/// integer coercion, `undefined`/function-property drop, Proxy and
/// cycle handling all hold (covered by the ferrijs-serde test suite),
/// so the option-bag call sites keep their prior semantics without our
/// own hand-rolled walker.
///
/// # Errors
///
/// A `TypeError` (`invalid argument: ...`) when `value` does not have the shape of `T`.
pub fn serde_from_js<'js, T: DeserializeOwned>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<T> {
  ferrijs_serde::from_value(value).map_err(|e| type_error(ctx, format!("invalid argument: {e}")))
}

/// Define `key` as an own data property (writable/enumerable/
/// configurable, like a normal JS literal field) on `obj`.
///
/// Untrusted input — page-controlled `evaluate` results, script args —
/// can contain a `__proto__` (or other accessor) key. `Object::set`
/// routes through `[[Set]]`, so such a key would invoke the
/// `__proto__` setter (retargeting the object's prototype) or any
/// inherited setter. `Object::prop` lowers to `JS_DefineProperty`,
/// which always creates an own data property and never triggers a
/// setter — the value lands exactly where a JSON consumer expects.
fn define_own<'js, V: rquickjs::IntoJs<'js>>(obj: &Object<'js>, key: &str, value: V) -> rquickjs::Result<()> {
  obj.prop(key, Property::from(value).writable().enumerable().configurable())
}

pub(crate) fn json_to_js<'js>(ctx: &Ctx<'js>, v: &serde_json::Value) -> rquickjs::Result<Value<'js>> {
  // A transitive dep force-enables `serde_json/arbitrary_precision`
  // workspace-wide. Under that feature `serde_json::Value::Number`'s
  // `Serialize` emits a private one-key map, so routing through
  // `serde_to_js` (ferrijs-serde) would inject numbers into JS as
  // `{"$serde_json::private::Number": "..."}` objects. Walk the value
  // explicitly with the AP-safe `as_*` accessors instead.
  match v {
    serde_json::Value::Null => Ok(Value::new_null(ctx.clone())),
    serde_json::Value::Bool(b) => Ok(Value::new_bool(ctx.clone(), *b)),
    serde_json::Value::Number(n) => {
      let f = n.as_f64().unwrap_or(f64::NAN);
      if let Some(i) = f64_as_exact_i32(f) {
        Ok(Value::new_int(ctx.clone(), i))
      } else {
        Ok(Value::new_number(ctx.clone(), f))
      }
    },
    serde_json::Value::String(s) => Ok(rquickjs::String::from_str(ctx.clone(), s)?.into_value()),
    serde_json::Value::Array(items) => {
      let arr = rquickjs::Array::new(ctx.clone())?;
      for (i, item) in items.iter().enumerate() {
        arr.set(i, json_to_js(ctx, item)?)?;
      }
      Ok(arr.into_value())
    },
    serde_json::Value::Object(map) => {
      let obj = Object::new(ctx.clone())?;
      for (k, val) in map {
        define_own(&obj, k.as_str(), json_to_js(ctx, val)?)?;
      }
      Ok(obj.into_value())
    },
  }
}

fn f64_as_exact_i32(n: f64) -> Option<i32> {
  if n.is_finite() && n.fract() == 0.0 && n >= f64::from(i32::MIN) && n <= f64::from(i32::MAX) {
    i32::try_from(f64_to_i64(n)).ok()
  } else {
    None
  }
}

/// Up to `length` bytes of `buffer` from `offset`, the range clamped to the
/// buffer; `None` once the buffer is detached.
pub(crate) fn array_buffer_bytes(buffer: &rquickjs::ArrayBuffer<'_>, offset: usize, length: usize) -> Option<Vec<u8>> {
  copy_array_buffer(buffer, |bytes| {
    let start = offset.min(bytes.len());
    let end = offset.saturating_add(length).min(bytes.len());
    bytes.get(start..end)
  })
}

/// Copy the part of `buffer` that `select` picks out. `select` is a plain
/// function of the bytes, which is what keeps the borrow below sound.
#[expect(
  unsafe_code,
  reason = "rquickjs exposes an ArrayBuffer's bytes only through the unsafe `as_bytes`"
)]
fn copy_array_buffer(
  buffer: &rquickjs::ArrayBuffer<'_>,
  select: impl FnOnce(&[u8]) -> Option<&[u8]>,
) -> Option<Vec<u8>> {
  // SAFETY: `as_bytes` requires that no JS runs while the slice lives. The
  // only code that sees it is `select`, which every caller in this module
  // passes as a pure range computation, and the selection is copied into a
  // `Vec` before this function returns.
  let bytes = unsafe { buffer.as_bytes() }?;
  select(bytes).map(<[u8]>::to_vec)
}

/// Refuse a file the realm's `read` grant does not cover. These bindings
/// are a trusted extension of the realm, so every one that opens a file a
/// script named makes the check the standard library's `fs` makes.
pub(crate) fn readable(ctx: &Ctx<'_>, path: &std::path::Path) -> rquickjs::Result<()> {
  ferrijs_std::permissions::check_read(ctx, path)
}

/// Throw `e` as a JS `Error` carrying its name and message.
pub(crate) fn throw_script_error(ctx: &Ctx<'_>, e: &ferrijs::ScriptError) -> rquickjs::Error {
  throw_named(ctx, e.name.as_deref().unwrap_or("Error"), e.message.clone())
}

/// `v` as a function, when it is one.
pub(crate) fn as_function<'js>(v: &Value<'js>) -> Option<Function<'js>> {
  v.as_function().cloned()
}
