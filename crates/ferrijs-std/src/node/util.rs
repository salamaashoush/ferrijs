//! `node:util`.
//!
//! Rendering (`format`, `formatWithOptions`, `inspect`) runs through the
//! one [`Inspector`](super::inspect) the `console` global uses,
//! so a value prints the same wherever it is printed.
//!
//! The rest is `util.js`, handed the native half: wrappers that hold a script's
//! function are JavaScript because a native closure over one forms a cycle the
//! collector cannot see, which aborts at teardown.

use rquickjs::function::{Func, Opt, Rest, This};
use rquickjs::{Ctx, Function, Object, Result, Value};

use super::bundled::Bundled;
use super::deep_equal::{Mode, deep_equal};
use super::inspect::{Inspector, MAX_DIR_DEPTH};
use super::system_error;

static UTIL: Bundled = Bundled::new("ferrijs:util", include_str!("util.js"));

#[derive(rquickjs::JsLifetime)]
struct Instance<'js>(Object<'js>);

fn options_of<'js>(options: &Opt<Value<'js>>) -> Option<Object<'js>> {
  options.0.as_ref().and_then(|v| v.as_object().cloned())
}

/// `depth` from an options bag, with Node's `null` meaning "as deep as it
/// goes" (bounded, so a huge graph cannot wedge the renderer).
fn depth_of(options: Option<&Object<'_>>) -> usize {
  let Some(options) = options else {
    return 2;
  };
  match options.get::<_, Value<'_>>("depth") {
    Ok(v) if v.is_null() => MAX_DIR_DEPTH,
    Ok(v) => v.as_number().map_or(2, |n| n.max(0.0) as usize),
    Err(_) => 2,
  }
}

fn colors_of(options: Option<&Object<'_>>) -> bool {
  options.and_then(|o| o.get::<_, bool>("colors").ok()).unwrap_or(false)
}

fn format_args(args: &[Value<'_>], colors: bool) -> Result<String> {
  let mut out = String::new();
  Inspector::new(colors).args(&mut out, args)?;
  Ok(out)
}

fn inspect<'js>(value: Value<'js>, options: Opt<Value<'js>>) -> Result<String> {
  let options = options_of(&options);
  let mut out = String::new();
  Inspector::new(colors_of(options.as_ref()))
    .with_depth(depth_of(options.as_ref()))
    .quoted()
    .value(&mut out, &value, 0)?;
  Ok(out)
}

fn is_deep_strict_equal<'js>(a: Value<'js>, b: Value<'js>) -> Result<bool> {
  deep_equal(&a, &b, Mode::Strict)
}

/// `Object.prototype.toString.call(value)`, the tag every `util.types`
/// predicate is defined in terms of.
fn tag_of(value: &Value<'_>) -> Result<String> {
  let object: Object<'_> = value.ctx().globals().get("Object")?;
  let proto: Object<'_> = object.get("prototype")?;
  let to_string: Function<'_> = proto.get("toString")?;
  to_string.call((This(value.clone()),))
}

const TYPED_ARRAYS: &[(&str, &str)] = &[
  ("isInt8Array", "[object Int8Array]"),
  ("isUint8Array", "[object Uint8Array]"),
  ("isUint8ClampedArray", "[object Uint8ClampedArray]"),
  ("isInt16Array", "[object Int16Array]"),
  ("isUint16Array", "[object Uint16Array]"),
  ("isInt32Array", "[object Int32Array]"),
  ("isUint32Array", "[object Uint32Array]"),
  ("isFloat16Array", "[object Float16Array]"),
  ("isFloat32Array", "[object Float32Array]"),
  ("isFloat64Array", "[object Float64Array]"),
  ("isBigInt64Array", "[object BigInt64Array]"),
  ("isBigUint64Array", "[object BigUint64Array]"),
];

fn is_typed_array_tag(tag: &str) -> bool {
  TYPED_ARRAYS.iter().any(|(_, known)| *known == tag)
}

fn types_object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let types = Object::new(ctx.clone())?;
  let tagged = |tag: &'static str| Func::from(move |value: Value<'_>| -> Result<bool> { Ok(tag_of(&value)? == tag) });
  let boxed = |tag: &'static str| {
    Func::from(move |value: Value<'_>| -> Result<bool> { Ok(value.is_object() && tag_of(&value)? == tag) })
  };
  types.set("isDate", tagged("[object Date]"))?;
  types.set("isRegExp", tagged("[object RegExp]"))?;
  types.set("isMap", tagged("[object Map]"))?;
  types.set("isSet", tagged("[object Set]"))?;
  types.set("isWeakMap", tagged("[object WeakMap]"))?;
  types.set("isWeakSet", tagged("[object WeakSet]"))?;
  types.set("isPromise", tagged("[object Promise]"))?;
  types.set("isArrayBuffer", tagged("[object ArrayBuffer]"))?;
  types.set("isSharedArrayBuffer", tagged("[object SharedArrayBuffer]"))?;
  types.set("isDataView", tagged("[object DataView]"))?;
  types.set("isNativeError", tagged("[object Error]"))?;
  types.set("isAsyncFunction", tagged("[object AsyncFunction]"))?;
  types.set("isGeneratorFunction", tagged("[object GeneratorFunction]"))?;
  types.set("isGeneratorObject", tagged("[object Generator]"))?;
  types.set("isArgumentsObject", tagged("[object Arguments]"))?;
  for (name, tag) in TYPED_ARRAYS {
    types.set(*name, tagged(tag))?;
  }
  types.set("isBigIntObject", boxed("[object BigInt]"))?;
  types.set("isBooleanObject", boxed("[object Boolean]"))?;
  types.set("isNumberObject", boxed("[object Number]"))?;
  types.set("isStringObject", boxed("[object String]"))?;
  types.set("isSymbolObject", boxed("[object Symbol]"))?;
  types.set("isMapIterator", tagged("[object Map Iterator]"))?;
  types.set("isSetIterator", tagged("[object Set Iterator]"))?;
  types.set("isModuleNamespaceObject", tagged("[object Module]"))?;
  types.set(
    "isProxy",
    // SAFETY: only reads the class of a live value.
    #[allow(unsafe_code)]
    Func::from(|value: Value<'_>| unsafe { rquickjs::qjs::JS_IsProxy(value.as_raw()) }),
  )?;
  types.set(
    "isAnyArrayBuffer",
    Func::from(|value: Value<'_>| -> Result<bool> {
      Ok(matches!(
        tag_of(&value)?.as_str(),
        "[object ArrayBuffer]" | "[object SharedArrayBuffer]"
      ))
    }),
  )?;
  types.set(
    "isArrayBufferView",
    Func::from(|value: Value<'_>| -> Result<bool> {
      let tag = tag_of(&value)?;
      Ok(tag == "[object DataView]" || is_typed_array_tag(&tag))
    }),
  )?;
  types.set(
    "isTypedArray",
    Func::from(|value: Value<'_>| -> Result<bool> { Ok(is_typed_array_tag(&tag_of(&value)?)) }),
  )?;
  types.set(
    "isBoxedPrimitive",
    Func::from(|value: Value<'_>| -> Result<bool> {
      if !value.is_object() {
        return Ok(false);
      }
      let tag = tag_of(&value)?;
      Ok(matches!(
        tag.as_str(),
        "[object String]" | "[object Number]" | "[object Boolean]" | "[object Symbol]" | "[object BigInt]"
      ))
    }),
  )?;
  Ok(types)
}

pub(crate) fn inspect_function<'js>(ctx: &Ctx<'js>) -> Result<Function<'js>> {
  Function::new(ctx.clone(), inspect)?.with_name("inspect")
}

/// Every `util` export on one object, for both the ES module and the
/// `require` namespace.
///
/// # Errors
///
/// Propagates the property writes and the global reads it makes.
pub fn util_object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  if let Some(instance) = ctx.userdata::<Instance<'js>>() {
    return Ok(instance.0.clone());
  }
  let natives = natives(ctx)?;
  let deps = Object::new(ctx.clone())?;
  deps.set(
    "timers",
    Func::from(|ctx: Ctx<'js>| super::timers::timers_promises_object(&ctx)),
  )?;
  deps.set("errorNames", system_error::names(ctx)?)?;
  let extend: Function<'js> = UTIL.evaluate(ctx)?.get()?;
  let util: Object<'js> = extend.call((natives, deps))?;
  let _ = ctx.store_userdata(Instance(util.clone()));
  Ok(util)
}

fn natives<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let util = Object::new(ctx.clone())?;

  util.set(
    "format",
    Func::from(|args: Rest<Value<'_>>| -> Result<String> { format_args(&args.0, false) }),
  )?;
  util.set(
    "formatWithOptions",
    Func::from(|options: Opt<Value<'_>>, args: Rest<Value<'_>>| -> Result<String> {
      format_args(&args.0, colors_of(options_of(&options).as_ref()))
    }),
  )?;

  let inspect_fn = inspect_function(ctx)?;
  // `util.inspect.custom` — the symbol a class implements to control how it
  // renders. Exposed so third-party code can read it; the renderer does not
  // call it yet.
  let symbol: Object<'js> = ctx.globals().get("Symbol")?;
  let symbol_for: Function<'js> = symbol.get("for")?;
  let custom: Value<'js> = symbol_for.call(("nodejs.util.inspect.custom",))?;
  inspect_fn.set("custom", custom)?;
  util.set("inspect", inspect_fn)?;

  util.set("types", types_object(ctx)?)?;
  util.set("isDeepStrictEqual", Func::from(is_deep_strict_equal))?;

  // The text codecs are web-platform globals this runtime already installs;
  // `util` re-exports the same objects rather than defining its own.
  for name in ["TextEncoder", "TextDecoder"] {
    if let Ok(class) = ctx.globals().get::<_, Value<'js>>(name)
      && !class.is_undefined()
    {
      util.set(name, class)?;
    }
  }

  Ok(util)
}

/// The names [`util_object`] sets, for a module's export list.
pub const UTIL_MEMBERS: &[&str] = &[
  "TextDecoder",
  "TextEncoder",
  "aborted",
  "callbackify",
  "debug",
  "debuglog",
  "deprecate",
  "format",
  "formatWithOptions",
  "getCallSites",
  "getSystemErrorMap",
  "getSystemErrorMessage",
  "getSystemErrorName",
  "inherits",
  "inspect",
  "isArray",
  "isDeepStrictEqual",
  "parseArgs",
  "parseEnv",
  "promisify",
  "stripVTControlCharacters",
  "styleText",
  "toUSVString",
  "types",
];

/// The names `util.types` carries, for `node:util/types`.
pub const TYPES_MEMBERS: &[&str] = &[
  "isAnyArrayBuffer",
  "isArgumentsObject",
  "isArrayBuffer",
  "isArrayBufferView",
  "isAsyncFunction",
  "isBigInt64Array",
  "isBigIntObject",
  "isBigUint64Array",
  "isBooleanObject",
  "isBoxedPrimitive",
  "isDataView",
  "isCryptoKey",
  "isDate",
  "isExternal",
  "isFloat16Array",
  "isFloat32Array",
  "isFloat64Array",
  "isGeneratorFunction",
  "isGeneratorObject",
  "isInt16Array",
  "isInt32Array",
  "isInt8Array",
  "isMap",
  "isMapIterator",
  "isModuleNamespaceObject",
  "isNativeError",
  "isNumberObject",
  "isPromise",
  "isProxy",
  "isRegExp",
  "isSet",
  "isSetIterator",
  "isSharedArrayBuffer",
  "isStringObject",
  "isSymbolObject",
  "isTypedArray",
  "isUint16Array",
  "isUint32Array",
  "isUint8Array",
  "isUint8ClampedArray",
  "isWeakMap",
  "isWeakSet",
];
