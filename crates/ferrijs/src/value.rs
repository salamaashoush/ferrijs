//! Conversions between Rust values and `rquickjs` values.

use ferrijs_std::utils::weight;
#[cfg(test)]
use rquickjs::Object;
#[cfg(test)]
use rquickjs::object::Property;
use rquickjs::{ArrayBuffer, Ctx, TypedArray, Value};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// The bytes behind a script value, copied out: a `BufferSource` (an
/// `ArrayBuffer` or any view over one, `Buffer` included) with
/// [`buffer_source_bytes`], and also a string in a `Buffer` encoding or
/// an array of byte values with [`value_to_bytes`]. A copy, so script
/// may run while the host holds the result, which a borrowed view does
/// not allow.
pub use ferrijs_std::node::bytes::{buffer_source_bytes, value_to_bytes};

/// Transfer ownership of a `Vec<u8>` into a JS `ArrayBuffer` with zero copy.
///
/// The backing allocation is freed automatically when QuickJS collects or
/// detaches the `ArrayBuffer`.
///
/// # Errors
///
/// When `QuickJS` cannot allocate the `ArrayBuffer` wrapper or `bytes.len()`
/// exceeds `QuickJS`'s 2 GiB `ArrayBuffer` limit.
pub fn vec_to_arraybuffer<'js>(ctx: &Ctx<'js>, bytes: Vec<u8>) -> rquickjs::Result<ArrayBuffer<'js>> {
  weight::buffer(ctx, bytes)
}

/// Transfer ownership of a `Vec<u8>` into a JS `Uint8Array` with zero copy.
///
/// # Errors
///
/// Propagates `ArrayBuffer` or `Uint8Array` creation errors.
pub fn vec_to_uint8array<'js>(ctx: &Ctx<'js>, bytes: Vec<u8>) -> rquickjs::Result<TypedArray<'js, u8>> {
  weight::view(ctx, bytes)
}

/// Transfer ownership of a [`bytes::BytesMut`] into a JS `ArrayBuffer` with
/// zero copy.
///
/// # Errors
///
/// When `QuickJS` cannot allocate the `ArrayBuffer` wrapper or `bytes.len()`
/// exceeds `QuickJS`'s 2 GiB `ArrayBuffer` limit.
#[cfg(feature = "bytes")]
pub fn bytes_mut_to_arraybuffer<'js>(ctx: &Ctx<'js>, bytes: bytes::BytesMut) -> rquickjs::Result<ArrayBuffer<'js>> {
  weight::buffer(ctx, bytes)
}

/// Transfer ownership of a [`bytes::BytesMut`] into a JS `Uint8Array` with
/// zero copy.
///
/// # Errors
///
/// Propagates `ArrayBuffer` or `Uint8Array` creation errors.
#[cfg(feature = "bytes")]
pub fn bytes_mut_to_uint8array<'js>(ctx: &Ctx<'js>, bytes: bytes::BytesMut) -> rquickjs::Result<TypedArray<'js, u8>> {
  weight::view(ctx, bytes)
}

/// Convert [`bytes::Bytes`] into a JS `ArrayBuffer`: zero-copy when the
/// `Bytes` buffer is uniquely owned (`try_into_mut()` succeeds), falling back
/// to a copy when shared so JS mutation can never alias another Rust holder.
///
/// # Errors
///
/// Propagates `ArrayBuffer` creation errors.
#[cfg(feature = "bytes")]
pub fn bytes_to_arraybuffer<'js>(ctx: &Ctx<'js>, bytes: bytes::Bytes) -> rquickjs::Result<ArrayBuffer<'js>> {
  if bytes.is_empty() {
    return ArrayBuffer::new_copy(ctx.clone(), [0u8; 0]);
  }
  match bytes.try_into_mut() {
    Ok(owned) => bytes_mut_to_arraybuffer(ctx, owned),
    Err(shared) => ArrayBuffer::new_copy(ctx.clone(), shared.as_ref()),
  }
}

/// Convert [`bytes::Bytes`] into a JS `Uint8Array`, zero-copy when uniquely
/// owned.
///
/// # Errors
///
/// Propagates `ArrayBuffer` or `Uint8Array` creation errors.
#[cfg(feature = "bytes")]
pub fn bytes_to_uint8array<'js>(ctx: &Ctx<'js>, bytes: bytes::Bytes) -> rquickjs::Result<TypedArray<'js, u8>> {
  TypedArray::from_arraybuffer(bytes_to_arraybuffer(ctx, bytes)?)
}

/// Bridge a WHATWG `ReadableStream` to a bounded Rust channel, streaming
/// chunks incrementally on the realm's event loop instead of buffering the
/// whole stream in memory.
///
/// It is locked before this returns, so one that is locked already fails at once. Each read yields a `Result<Vec<u8>, String>` into
/// the channel; when the Rust receiver is dropped early (for example, an HTTP
/// client disconnected), the stream is cancelled.
///
/// # Errors
///
/// When `stream` is no `ReadableStream`, or somebody reads it already.
pub fn stream_to_channel<'js>(
  ctx: &Ctx<'js>,
  stream: Value<'js>,
  capacity: usize,
) -> rquickjs::Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>, String>>> {
  let stream = ferrijs_std::stream_web::ReadableStream::of(&stream)
    .ok_or_else(|| type_error(ctx, "expected a ReadableStream object"))?;
  let reader = stream.reader()?;
  let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, String>>(capacity.max(1));
  let pump_ctx = ctx.clone();
  ctx.spawn(async move {
    loop {
      let read = async {
        let chunk = reader.next().await?;
        let bytes = |chunk| ferrijs_std::stream_web::chunk_bytes(&pump_ctx, &chunk);
        chunk.map(bytes).transpose()
      };
      let chunk = match read.await {
        Ok(None) => return,
        Ok(Some(chunk)) => Ok(chunk),
        Err(error) => {
          let caught = rquickjs::CaughtError::from_error(&pump_ctx, error);
          Err(crate::ScriptError::from_caught(&pump_ctx, caught, "").message)
        },
      };
      let failed = chunk.is_err();
      // Whoever read it has gone, and its source is to know.
      if tx.send(chunk).await.is_err() || failed {
        let _ = reader.cancel(&Value::new_undefined(pump_ctx.clone()));
        return;
      }
    }
  });

  Ok(rx)
}

pub use ferrijs_std::node::named_error::{error as named_error, error_class};
/// Throw a real JS `Error` with `name` set explicitly, so a script's
/// `e.name === 'TimeoutError'` holds. `Error::new_from_js_message`
/// cannot do this: it surfaces in scripts as a `TypeError` with a
/// mangled "Error converting from js ..." message and a fixed name.
pub use ferrijs_std::node::throw_named;

/// The bytes in what Node takes for them: a string, in `encoding` or UTF-8, an array
/// of numbers, a `Buffer`, an `ArrayBuffer` or a view of one.
pub use ferrijs_std::node::bytes::value_to_bytes as bytes_of;

/// Throw a real error of a built-in class (`TypeError`, `RangeError`,
/// ...) carrying the whole message, with a Node-style `code` when there
/// is one. See [`type_error`] for why not `new_from_js_message`.
pub use ferrijs_std::node::throw_error;

/// Throw a real `TypeError` carrying the whole message: the error for an
/// argument a binding cannot use.
///
/// `rquickjs::Error::new_from_js_message` formats through `QuickJS`'s
/// 256-byte buffer, so a longer message is cut, and every message reads
/// "Error converting from js ...".
pub fn type_error(ctx: &Ctx<'_>, message: impl AsRef<str>) -> rquickjs::Error {
  throw_error(ctx, "TypeError", None, message.as_ref())
}

/// Throw a real `RangeError` carrying the whole message.
pub fn range_error(ctx: &Ctx<'_>, message: impl AsRef<str>) -> rquickjs::Error {
  throw_error(ctx, "RangeError", None, message.as_ref())
}

/// Freeze `value` and everything it leads to, prototypes included: for an object of
/// the host's that several scripts share. In a realm whose
/// [intrinsics](crate::RealmOptions::freeze_intrinsics) are not frozen this freezes
/// those too, since every object leads to them.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn freeze<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<()> {
  ferrijs_std::utils::harden::harden(ctx, [value])
}

/// Throw an `Error` carrying the whole message.
pub fn error(ctx: &Ctx<'_>, message: impl AsRef<str>) -> rquickjs::Error {
  throw_error(ctx, "Error", None, message.as_ref())
}

/// A failure of the host's own, as what a script catches.
///
/// ```
/// use ferrijs::js::{Ctx, OrThrow, Result};
///
/// fn port(ctx: Ctx<'_>, text: String) -> Result<u16> {
///   text.parse().or_type_error(&ctx)
/// }
/// ```
///
/// An error of the engine stays the one it is: what a script threw goes on as it was
/// thrown.
pub trait OrThrow<T> {
  /// Throw it as an `Error`.
  ///
  /// # Errors
  ///
  /// The failure, thrown.
  fn or_throw(self, ctx: &Ctx<'_>) -> rquickjs::Result<T>;

  /// Throw it as a `TypeError`: what was passed is of the wrong kind.
  ///
  /// # Errors
  ///
  /// The failure, thrown.
  fn or_type_error(self, ctx: &Ctx<'_>) -> rquickjs::Result<T>;

  /// Throw it as a `RangeError`: what was passed is of the right kind, and too much
  /// or too little.
  ///
  /// # Errors
  ///
  /// The failure, thrown.
  fn or_range_error(self, ctx: &Ctx<'_>) -> rquickjs::Result<T>;
}

fn thrown<E: std::fmt::Display + 'static>(ctx: &Ctx<'_>, class: &str, failure: E) -> rquickjs::Error {
  let mut failure = Some(failure);
  let engines = (&mut failure as &mut dyn std::any::Any).downcast_mut::<Option<rquickjs::Error>>();
  if let Some(error) = engines.and_then(Option::take) {
    return error;
  }
  let message = failure.map_or_default(|failure| failure.to_string());
  throw_error(ctx, class, None, &message)
}

impl<T, E: std::fmt::Display + 'static> OrThrow<T> for Result<T, E> {
  fn or_throw(self, ctx: &Ctx<'_>) -> rquickjs::Result<T> {
    self.map_err(|failure| thrown(ctx, "Error", failure))
  }

  fn or_type_error(self, ctx: &Ctx<'_>) -> rquickjs::Result<T> {
    self.map_err(|failure| thrown(ctx, "TypeError", failure))
  }

  fn or_range_error(self, ctx: &Ctx<'_>) -> rquickjs::Result<T> {
    self.map_err(|failure| thrown(ctx, "RangeError", failure))
  }
}

/// `value`, awaited when it is a promise; any other value as it is. For a
/// host calling back into script: `settle(&ctx, func.call(args)?).await?`.
///
/// # Errors
///
/// The rejection, as [`crate::JsResultExt::or_script_error`] makes it.
pub async fn settle<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Value<'js>, crate::ScriptError> {
  use crate::error::JsResultExt as _;
  await_value(ctx, value).await.or_script_error(ctx)
}

/// [`settle`] for code that stays in rquickjs's `Result`: a binding
/// awaiting a callback it was handed.
///
/// A rejection read here is marked handled first. rquickjs reads a
/// settled promise without attaching a handler, so without this an
/// already-rejected promise the host consumed would still count as
/// unhandled.
///
/// # Errors
///
/// What the promise rejected with, thrown.
pub async fn await_value<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Value<'js>> {
  let Some(promise) = value.as_promise().cloned() else {
    return Ok(value);
  };
  if promise.state() == rquickjs::promise::PromiseState::Rejected {
    let ignore = rquickjs::Function::new(ctx.clone(), || {})?;
    let then: rquickjs::Function<'js> = promise.get("then")?;
    then.call::<_, Value<'js>>((
      rquickjs::function::This(promise.clone()),
      Value::new_undefined(ctx.clone()),
      ignore,
    ))?;
  }
  promise.into_future::<Value<'js>>().await
}

/// [`throw_named`] with the `stack` the thrower decided on, rather than
/// the one the engine captured at the `Error` construction site: for a
/// host that re-attributes a failure to the frame that asked for the
/// work.
pub fn throw_named_with_stack(ctx: &Ctx<'_>, name: &str, message: String, stack: Option<String>) -> rquickjs::Error {
  match named_error(ctx, name, &message, stack.as_deref()) {
    Ok(error) => ctx.throw(error),
    Err(_) => throw_named(ctx, name, message),
  }
}

/// Convert a JS millisecond value (`f64`) into a `u64`, clamping
/// negatives to `0`. Single home for the otherwise-repeated f64->u64
/// timeout cast so call sites stay lint-clean.
#[must_use]
pub fn ms_f64_to_u64(ms: f64) -> u64 {
  if ms <= 0.0 {
    return 0;
  }
  // `ms` is now strictly positive and finite-or-inf; `f64::min` against
  // `u64::MAX` keeps the cast in range, and the fractional part is
  // truncated (sub-millisecond precision is irrelevant for timeouts).
  #[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
  )]
  {
    ms.min(u64::MAX as f64) as u64
  }
}

/// Parse a trailing timeout argument: a bare millisecond number or a
/// `{ timeout }` options bag. Returns `None` when omitted so callers
/// apply their own default.
pub fn parse_timeout_number_or_bag<'js>(
  ctx: &Ctx<'js>,
  options: rquickjs::function::Opt<rquickjs::Value<'js>>,
) -> rquickjs::Result<Option<u64>> {
  match options.0 {
    Some(v) if v.is_number() => Ok(v.as_number().map(ms_f64_to_u64)),
    Some(v) if v.is_object() => {
      #[derive(serde::Deserialize, Default)]
      #[serde(rename_all = "camelCase", default)]
      struct JsTimeoutBag {
        timeout: Option<f64>,
      }
      let parsed: JsTimeoutBag = serde_from_js(ctx, v)?;
      Ok(parsed.timeout.map(ms_f64_to_u64))
    },
    _ => Ok(None),
  }
}

/// Convert any `serde::Serialize` value into a JS value via
/// `ferrijs-serde` — direct `T` -> `rquickjs::Value`, no JSON string
/// and no `serde_json::Value` middle allocation. Used for binding
/// returns (cookies, storage state, parsed JSON bodies).
///
/// An integer past `Number.MAX_SAFE_INTEGER` lands as a `BigInt` and
/// bytes as a `Uint8Array`; see [`ferrijs_serde::to_value`].
///
/// # Errors
///
/// A `TypeError` (`cannot convert the value: ...`) when `value` does not serialize, and an
/// `InternalError` (`out of memory`) when it does not fit into the realm's memory.
pub fn serde_to_js<'js, T: Serialize>(ctx: &Ctx<'js>, value: &T) -> rquickjs::Result<Value<'js>> {
  ferrijs_serde::to_value(ctx.clone(), value).map_err(|error| {
    let error = not_converted(ctx, "cannot convert the value", error);
    if !error.is_exception() {
      return error;
    }
    let thrown = ctx.catch();
    let message = thrown.as_exception().and_then(rquickjs::Exception::message);
    // No script runs in this, so a bare `null` is the engine without the memory for an error.
    // An `InternalError` of its own cannot be caught, since it can come from the middle of
    // anything. Here all that was made is let go of again, and the script may go on.
    if thrown.is_null() || message.as_deref() == Some("out of memory") {
      ctx.reset_uncatchable_error();
      return throw_named(ctx, "InternalError", "out of memory");
    }
    ctx.throw(thrown)
  })
}

/// Build a JS `Array<{ name, value }>` straight from name/value pairs
/// via `ferrijs-serde` — no `serde_json::json!` / `serde_json::Value`
/// middle allocation. Used by `request`/`response`/`apiResponse`
/// `headersArray()`.
pub fn name_value_array_to_js<'js, S: AsRef<str>>(ctx: &Ctx<'js>, pairs: &[(S, S)]) -> rquickjs::Result<Value<'js>> {
  #[derive(Serialize)]
  struct NameValue<'a> {
    name: &'a str,
    value: &'a str,
  }
  let view: Vec<NameValue<'_>> = pairs
    .iter()
    .map(|(n, v)| NameValue {
      name: n.as_ref(),
      value: v.as_ref(),
    })
    .collect();
  serde_to_js(ctx, &view)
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
/// A `TypeError` (`invalid argument: ...`) when `value` does not have the shape of `T`. What a
/// getter or a proxy of the script threw goes on as it was thrown.
pub fn serde_from_js<'js, T: DeserializeOwned>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<T> {
  serde_from_js_as(ctx, value, "invalid argument")
}

/// [`serde_from_js`] whose `TypeError` begins with `what` was read: `the option \`retries\``.
///
/// # Errors
///
/// As [`serde_from_js`].
pub fn serde_from_js_as<'js, T: DeserializeOwned>(
  ctx: &Ctx<'js>,
  value: Value<'js>,
  what: &str,
) -> rquickjs::Result<T> {
  ferrijs_serde::from_value(value).map_err(|error| not_converted(ctx, what, error))
}

/// What a conversion failed with, thrown. An exception of the engine or of the script stays
/// the one it is: the error of the conversion says only that there is one.
fn not_converted(ctx: &Ctx<'_>, what: &str, error: ferrijs_serde::Error) -> rquickjs::Error {
  use ferrijs_serde::err::CaughtError;
  match error.catch(ctx) {
    CaughtError::Exception(thrown) => ctx.throw(thrown.into_value()),
    CaughtError::Value(thrown) => ctx.throw(thrown),
    CaughtError::Message(message) => type_error(ctx, format!("{what}: {message}")),
    CaughtError::Error(error) => type_error(ctx, format!("{what}: {error}")),
  }
}

/// Deserialize an optional JS option bag straight into an options
/// struct — `None` / `undefined` / `null` → `Ok(None)`. The struct
/// carries the wire shape itself (serde camelCase + defaults), so there
/// is no binding-side mirror to drift.
pub fn parse_opt_bag<'js, T: DeserializeOwned>(
  ctx: &Ctx<'js>,
  value: rquickjs::function::Opt<Value<'js>>,
) -> rquickjs::Result<Option<T>> {
  match value.0 {
    Some(v) if !v.is_undefined() && !v.is_null() => Ok(Some(serde_from_js(ctx, v)?)),
    _ => Ok(None),
  }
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
#[cfg(test)]
fn define_own<'js, V: rquickjs::IntoJs<'js>>(obj: &Object<'js>, key: &str, value: V) -> rquickjs::Result<()> {
  obj.prop(key, Property::from(value).writable().enumerable().configurable())
}

/// An absent value as a TS declaration spells it: `T | null`.
///
/// rquickjs lowers a bare `Option::None` to `undefined`, which is a
/// different value in JS — `=== null` and `toBeNull()` both fail on it,
/// while a signature that can answer "nothing" usually says `null`. A
/// binding whose declaration is `T | null` returns `Null<T>` instead of
/// `Option<T>`.
pub struct Null<T>(pub Option<T>);

impl<'js, T: rquickjs::IntoJs<'js>> rquickjs::IntoJs<'js> for Null<T> {
  fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    match self.0 {
      Some(v) => v.into_js(ctx),
      None => Ok(Value::new_null(ctx.clone())),
    }
  }
}

/// Build an `rquickjs::Value` from a `serde_json::Value`.
///
/// Walked explicitly rather than through [`serde_to_js`]: a host that
/// enables `serde_json/arbitrary_precision` (rolldown does, workspace-
/// wide) makes `Number`'s `Serialize` emit a private one-key map, which
/// would land in JS as `{"$serde_json::private::Number": "..."}`. The
/// `as_*` accessors are immune. Object keys are defined as own data
/// properties, so a `__proto__` key in untrusted input cannot retarget
/// the prototype.
pub fn json_to_js<'js>(ctx: &Ctx<'js>, v: &serde_json::Value) -> rquickjs::Result<Value<'js>> {
  crate::from_json::convert(ctx, v)
}

/// The rquickjs build [`json_to_js`] answers for, kept as the reference
/// its tests hold the direct build to.
#[cfg(test)]
pub(crate) fn json_to_js_via_rquickjs<'js>(ctx: &Ctx<'js>, v: &serde_json::Value) -> rquickjs::Result<Value<'js>> {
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
        arr.set(i, json_to_js_via_rquickjs(ctx, item)?)?;
      }
      Ok(arr.into_value())
    },
    serde_json::Value::Object(map) => {
      let obj = Object::new(ctx.clone())?;
      for (k, val) in map {
        define_own(&obj, k.as_str(), json_to_js_via_rquickjs(ctx, val)?)?;
      }
      Ok(obj.into_value())
    },
  }
}

pub(crate) fn f64_as_exact_i32(n: f64) -> Option<i32> {
  if n.is_finite() && n.fract() == 0.0 && n >= f64::from(i32::MIN) && n <= f64::from(i32::MAX) {
    // SAFETY: bounds-checked above. Direct cast preserves value for integers in i32 range.
    let trunc = n.trunc();
    i32::try_from(trunc as i64).ok()
  } else {
    None
  }
}

/// Convert a script's value to `serde_json::Value`.
///
/// The rules are `ferrijs-serde`'s: it invokes `toJSON()` / `valueOf()`
/// (a returned `Date` still serialises as its ISO string), coerces whole
/// f64 in the safe-integer range to `i64`, drops `undefined` / function /
/// symbol, and renders non-finite as null. The walk itself is this
/// crate's own, which answers what that deserializer would without its
/// per-value overhead.
#[must_use]
pub fn value_to_json<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Option<serde_json::Value> {
  crate::to_json::convert(ctx, &value)
}

/// The `ferrijs-serde` walk [`value_to_json`] answers for, kept as the
/// reference its tests hold the faster walk to.
#[cfg(test)]
pub(crate) fn value_to_json_via_serde(value: Value<'_>) -> Option<serde_json::Value> {
  ferrijs_serde::from_value::<JsonValue>(value).ok().map(|v| v.0)
}

/// A `serde_json::Value` built through explicit constructors.
///
/// `serde_json::Value`'s own `Deserialize` cannot be used: under
/// `serde_json/arbitrary_precision` (which a host's bundler may enable
/// workspace-wide -- rolldown does) it demands a private number
/// representation that a non-`serde_json` deserializer cannot provide,
/// and every numeric or array result would collapse to `null`. So the
/// visitor below builds the same value out of `Number::from` and
/// `Map`, which are immune.
///
/// It builds the final value directly rather than an intermediate
/// mirror: filling a `Vec<(String, _)>` per object and a `Vec<_>` per
/// array only to walk them again cost an allocation and a move per
/// container for no gain.
#[cfg(test)]
struct JsonValue(serde_json::Value);

#[cfg(test)]
impl<'de> serde::Deserialize<'de> for JsonValue {
  fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
      type Value = JsonValue;
      fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any JSON value")
      }
      fn visit_unit<E>(self) -> Result<JsonValue, E> {
        Ok(JsonValue(serde_json::Value::Null))
      }
      fn visit_none<E>(self) -> Result<JsonValue, E> {
        Ok(JsonValue(serde_json::Value::Null))
      }
      fn visit_bool<E>(self, v: bool) -> Result<JsonValue, E> {
        Ok(JsonValue(serde_json::Value::Bool(v)))
      }
      fn visit_i64<E>(self, v: i64) -> Result<JsonValue, E> {
        Ok(JsonValue(serde_json::Value::Number(v.into())))
      }
      fn visit_u64<E>(self, v: u64) -> Result<JsonValue, E> {
        Ok(JsonValue(serde_json::Value::Number(v.into())))
      }
      fn visit_f64<E>(self, v: f64) -> Result<JsonValue, E> {
        Ok(JsonValue(
          serde_json::Number::from_f64(v).map_or(serde_json::Value::Null, serde_json::Value::Number),
        ))
      }
      fn visit_str<E>(self, v: &str) -> Result<JsonValue, E> {
        Ok(JsonValue(serde_json::Value::String(v.to_owned())))
      }
      fn visit_string<E>(self, v: String) -> Result<JsonValue, E> {
        Ok(JsonValue(serde_json::Value::String(v)))
      }
      fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut a: A) -> Result<JsonValue, A::Error> {
        let mut out = Vec::with_capacity(a.size_hint().unwrap_or(0));
        while let Some(JsonValue(e)) = a.next_element()? {
          out.push(e);
        }
        Ok(JsonValue(serde_json::Value::Array(out)))
      }
      fn visit_map<A: serde::de::MapAccess<'de>>(self, mut m: A) -> Result<JsonValue, A::Error> {
        // Collected then built in bulk, not inserted one at a time:
        // `serde_json::Map` is a `BTreeMap`, and building one from an
        // iterator sorts once and fills the nodes directly, where N
        // inserts each pay a tree descent.
        let mut pairs: Vec<(String, serde_json::Value)> = Vec::with_capacity(m.size_hint().unwrap_or(0));
        while let Some((k, JsonValue(v))) = m.next_entry::<String, JsonValue>()? {
          pairs.push((k, v));
        }
        Ok(JsonValue(serde_json::Value::Object(pairs.into_iter().collect())))
      }
    }
    d.deserialize_any(V)
  }
}
