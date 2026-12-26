//! `util.types`, by the class the engine made a value of, which no
//! `Symbol.toStringTag` can put on.

use std::sync::OnceLock;

use rquickjs::{Ctx, Object, Result, Value, qjs};

use crate::exceptions::DOMException;
use crate::utils::native::{Call, native};
use crate::utils::raw::Ref;

/// The engine's own classes that somebody asks about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Class {
  Other,
  /// A plain object, whatever its prototype.
  Object,
  Date,
  RegExp,
  Map,
  Set,
  WeakMap,
  WeakSet,
  Promise,
  ArrayBuffer,
  SharedArrayBuffer,
  DataView,
  Error,
  AsyncFunction,
  AsyncGeneratorFunction,
  GeneratorFunction,
  AsyncGenerator,
  Generator,
  Arguments,
  BigInt,
  Boolean,
  Number,
  String,
  Symbol,
  MapIterator,
  SetIterator,
  Namespace,
  Proxy,
  Int8Array,
  Uint8Array,
  Uint8ClampedArray,
  Int16Array,
  Uint16Array,
  Int32Array,
  Uint32Array,
  Float16Array,
  Float32Array,
  Float64Array,
  BigInt64Array,
  BigUint64Array,
  /// Another of the language's own that nobody asks about by name.
  Language,
}

impl Class {
  /// The name of the constructor, for a view of a buffer.
  #[must_use]
  pub fn view(self) -> Option<&'static str> {
    if self != Self::DataView && !TYPED.contains(&self) {
      return None;
    }
    NAMED.iter().find(|(_, class)| *class == self).map(|(name, _)| *name)
  }
}

use Class as C;

const NAMED: &[(&str, Class)] = &[
  ("Date", C::Date),
  ("RegExp", C::RegExp),
  ("Map", C::Map),
  ("Set", C::Set),
  ("WeakMap", C::WeakMap),
  ("WeakSet", C::WeakSet),
  ("Promise", C::Promise),
  ("ArrayBuffer", C::ArrayBuffer),
  ("SharedArrayBuffer", C::SharedArrayBuffer),
  ("DataView", C::DataView),
  ("Error", C::Error),
  ("AsyncFunction", C::AsyncFunction),
  ("AsyncGeneratorFunction", C::AsyncGeneratorFunction),
  ("GeneratorFunction", C::GeneratorFunction),
  ("AsyncGenerator", C::AsyncGenerator),
  ("Generator", C::Generator),
  ("Arguments", C::Arguments),
  ("BigInt", C::BigInt),
  ("Boolean", C::Boolean),
  ("Number", C::Number),
  ("String", C::String),
  ("Symbol", C::Symbol),
  ("Map Iterator", C::MapIterator),
  ("Set Iterator", C::SetIterator),
  ("Int8Array", C::Int8Array),
  ("Uint8Array", C::Uint8Array),
  ("Uint8ClampedArray", C::Uint8ClampedArray),
  ("Int16Array", C::Int16Array),
  ("Uint16Array", C::Uint16Array),
  ("Int32Array", C::Int32Array),
  ("Uint32Array", C::Uint32Array),
  ("Float16Array", C::Float16Array),
  ("Float32Array", C::Float32Array),
  ("Float64Array", C::Float64Array),
  ("BigInt64Array", C::BigInt64Array),
  ("BigUint64Array", C::BigUint64Array),
  ("ForInIterator", C::Language),
  ("Iterator", C::Language),
  ("Iterator Concat", C::Language),
  ("Iterator Helper", C::Language),
  ("Iterator Wrap", C::Language),
  ("Array Iterator", C::Language),
  ("String Iterator", C::Language),
  ("RegExp String Iterator", C::Language),
  ("WeakRef", C::Language),
  ("FinalizationRegistry", C::Language),
  ("DisposableStack", C::Language),
  ("AsyncDisposableStack", C::Language),
  ("CallSite", C::Language),
];

const TYPED: &[Class] = &[
  C::Int8Array,
  C::Uint8Array,
  C::Uint8ClampedArray,
  C::Int16Array,
  C::Uint16Array,
  C::Int32Array,
  C::Uint32Array,
  C::Float16Array,
  C::Float32Array,
  C::Float64Array,
  C::BigInt64Array,
  C::BigUint64Array,
];

/// How far the engine's own classes may go; a host's come after them.
const OWN: usize = 96;

/// What each class id is. The ids are private to the engine, so they are found
/// by the names it gives them, once: they are the same in every runtime.
#[allow(unsafe_code)]
fn learn(ctx: &Ctx<'_>) -> [Class; OWN] {
  let mut known = [C::Other; OWN];
  // SAFETY: a live context. Each name is let go of again, and none is kept.
  unsafe {
    let raw = ctx.as_raw().as_ptr();
    let runtime = qjs::JS_GetRuntime(raw);
    let mut objects = 0;
    for (id, class) in (0_u32..).zip(known.iter_mut()).skip(1) {
      let atom = qjs::JS_GetClassName(runtime, id);
      if atom == 0 {
        continue;
      }
      let mut length = 0;
      let text = qjs::JS_AtomToCStringLen(raw, &raw mut length, atom);
      if !text.is_null() {
        let name = std::ffi::CStr::from_ptr(text).to_str().unwrap_or_default();
        if name == "Object" {
          // The second is a module's namespace.
          objects += 1;
          *class = match objects {
            1 => C::Object,
            2 => C::Namespace,
            _ => C::Other,
          };
        } else if let Some((_, named)) = NAMED.iter().find(|(known, _)| *known == name) {
          *class = *named;
        }
        qjs::JS_FreeCString(raw, text);
      }
      qjs::JS_FreeAtom(raw, atom);
    }
  }
  known
}

/// What class the engine made a value of, for the crates beside this one.
#[must_use]
pub fn kind(ctx: &Ctx<'_>, value: Ref<'_, '_>) -> Class {
  class_of(ctx, value.raw())
}

#[allow(unsafe_code)]
pub(crate) fn class_of(ctx: &Ctx<'_>, value: qjs::JSValue) -> Class {
  static KNOWN: OnceLock<[Class; OWN]> = OnceLock::new();
  // SAFETY: reads the class of a live value, or that it has none.
  let id = unsafe {
    if qjs::JS_IsProxy(value) {
      return C::Proxy;
    }
    qjs::JS_GetClassID(value)
  };
  let known = KNOWN.get_or_init(|| learn(ctx));
  known.get(id as usize).copied().unwrap_or(C::Other)
}

const fn set(classes: &[Class]) -> u64 {
  let mut bits = 0;
  let mut at = 0;
  while at < classes.len() {
    bits |= 1 << classes[at] as u8;
    at += 1;
  }
  bits
}

/// Each predicate, and the classes it is true of.
const PREDICATES: &[(&str, u64)] = &[
  ("isExternal", 0),
  ("isDate", set(&[C::Date])),
  ("isArgumentsObject", set(&[C::Arguments])),
  ("isBigIntObject", set(&[C::BigInt])),
  ("isBooleanObject", set(&[C::Boolean])),
  ("isNumberObject", set(&[C::Number])),
  ("isStringObject", set(&[C::String])),
  ("isSymbolObject", set(&[C::Symbol])),
  (
    "isBoxedPrimitive",
    set(&[C::BigInt, C::Boolean, C::Number, C::String, C::Symbol]),
  ),
  ("isRegExp", set(&[C::RegExp])),
  ("isAsyncFunction", set(&[C::AsyncFunction, C::AsyncGeneratorFunction])),
  (
    "isGeneratorFunction",
    set(&[C::GeneratorFunction, C::AsyncGeneratorFunction]),
  ),
  ("isGeneratorObject", set(&[C::Generator, C::AsyncGenerator])),
  ("isPromise", set(&[C::Promise])),
  ("isMap", set(&[C::Map])),
  ("isSet", set(&[C::Set])),
  ("isMapIterator", set(&[C::MapIterator])),
  ("isSetIterator", set(&[C::SetIterator])),
  ("isWeakMap", set(&[C::WeakMap])),
  ("isWeakSet", set(&[C::WeakSet])),
  ("isArrayBuffer", set(&[C::ArrayBuffer])),
  ("isDataView", set(&[C::DataView])),
  ("isSharedArrayBuffer", set(&[C::SharedArrayBuffer])),
  ("isProxy", set(&[C::Proxy])),
  ("isModuleNamespaceObject", set(&[C::Namespace])),
  ("isAnyArrayBuffer", set(&[C::ArrayBuffer, C::SharedArrayBuffer])),
  ("isArrayBufferView", set(TYPED) | set(&[C::DataView])),
  ("isTypedArray", set(TYPED)),
  ("isUint8Array", set(&[C::Uint8Array])),
  ("isUint8ClampedArray", set(&[C::Uint8ClampedArray])),
  ("isUint16Array", set(&[C::Uint16Array])),
  ("isUint32Array", set(&[C::Uint32Array])),
  ("isInt8Array", set(&[C::Int8Array])),
  ("isInt16Array", set(&[C::Int16Array])),
  ("isInt32Array", set(&[C::Int32Array])),
  ("isFloat16Array", set(&[C::Float16Array])),
  ("isFloat32Array", set(&[C::Float32Array])),
  ("isFloat64Array", set(&[C::Float64Array])),
  ("isBigInt64Array", set(&[C::BigInt64Array])),
  ("isBigUint64Array", set(&[C::BigUint64Array])),
];

/// Every predicate is this, over its set as a number, which a double holds
/// exactly.
fn is_one<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Fewer than 53 bits, put there whole.
  let classes = call.held_ref(0).as_number().unwrap_or(0.0) as u64;
  let class = class_of(call.ctx(), call.arg_ref(0).raw());
  call.answer(classes & (1 << class as u8) != 0)
}

fn is_native_error<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  if class_of(call.ctx(), call.arg_ref(0).raw()) == C::Error {
    return call.answer(true);
  }
  let value = call.arg(0);
  call.answer(value.as_object().is_some_and(Object::instance_of::<DOMException>))
}

fn is_crypto_key<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  if !call.arg_ref(0).is_object() {
    return call.answer(false);
  }
  let class: Value<'js> = call.ctx().globals().get("CryptoKey")?;
  let is = match (class.as_object(), call.arg(0).as_object()) {
    (Some(class), Some(value)) if class.is_function() => value.is_instance_of(class),
    _ => false,
  };
  call.answer(is)
}

pub(super) fn object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let types = Object::new(ctx.clone())?;
  for (name, classes) in PREDICATES {
    #[allow(clippy::cast_precision_loss)] // As in `is_one`.
    let classes = Value::new_float(ctx.clone(), *classes as f64);
    types.set(*name, native(ctx, name, 1, &[classes], is_one)?)?;
  }
  types.set("isNativeError", native(ctx, "isNativeError", 1, &[], is_native_error)?)?;
  types.set("isCryptoKey", native(ctx, "isCryptoKey", 1, &[], is_crypto_key)?)?;
  Ok(types)
}
