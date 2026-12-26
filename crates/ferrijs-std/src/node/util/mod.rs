//! `node:util`.
//!
//! Rendering (`format`, `formatWithOptions`, `inspect`) runs through the one
//! [`Inspector`](super::inspect) the `console` global uses, so a value prints
//! the same wherever it is printed.

mod debug;
pub(in crate::node) mod diff;
pub(crate) mod env;
mod mime;
mod parse_args;
mod style;
mod system;
#[doc(hidden)]
pub mod types;
mod wrap;

#[cfg(feature = "net")]
pub(crate) use wrap::warn_as;
pub(crate) use wrap::warn_once;

use rquickjs::function::{Func, Opt, Rest};
use rquickjs::{Ctx, Function, JsLifetime, Object, Result, Value};

use super::check;
use super::deep_equal::{Mode, deep_equal};
use super::inspect::Inspector;
use super::render::{Options, Printer, text_of};
use crate::events::event_target::follow_abort;
use crate::utils::native::{Call, Native, knowing_itself, native, native_raw};
use crate::utils::raw::Ref;

#[derive(JsLifetime)]
struct Instance<'js>(Object<'js>);

fn options_of<'js>(options: &Opt<Value<'js>>) -> Option<Object<'js>> {
  options.0.as_ref().and_then(|v| v.as_object().cloned())
}

fn colors_of(options: Option<&Object<'_>>) -> bool {
  options.and_then(|o| o.get::<_, bool>("colors").ok()).unwrap_or(false)
}

fn format_args(args: &[Value<'_>], colors: bool) -> Result<String> {
  let mut out = String::new();
  Inspector::verbatim(colors).args(&mut out, args)?;
  Ok(out)
}

/// `inspect(value, options)`, or the older `inspect(value, showHidden, depth,
/// colors)`.
fn inspect<'js>(ctx: Ctx<'js>, value: Value<'js>, options: Opt<Value<'js>>, rest: Rest<Value<'js>>) -> Result<String> {
  let options = if let Some(options) = options_of(&options) {
    Options::read(&options)?
  } else {
    let older = Object::new(ctx.clone())?;
    for (name, given) in ["showHidden", "depth", "colors"]
      .into_iter()
      .zip(options.0.into_iter().chain(rest.0))
    {
      older.set(name, given)?;
    }
    Options::read(&older)?
  };
  Printer::new(&ctx, options).print(&value, 0)
}

pub(crate) fn inspect_function<'js>(ctx: &Ctx<'js>) -> Result<Function<'js>> {
  Function::new(ctx.clone(), inspect)?.with_name("inspect")
}

/// `aborted(signal, resource)`: a promise for when it is.
fn aborted<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let engine = call.engine();
  let (promise, resolve, reject) = engine.promise()?;
  let undefined = engine.undefined();
  let started = (|| {
    let given = call.arg(0);
    let signal = check::abort_signal(ctx, &given, "signal")?
      .ok_or_else(|| check::invalid_type(ctx, "signal", "an instance of AbortSignal", &given))?;
    check::object(ctx, &call.arg(1), "resource")?;
    if check::is_aborted(Some(&signal))? {
      return resolve.by_ref().call(undefined.by_ref(), &[]).map(drop);
    }
    let done = native_raw(engine, c"", 0, &[resolve.by_ref()], |call| {
      let undefined = call.engine().undefined();
      call.held_ref(0).call(undefined.by_ref(), &[])?;
      call.undefined()
    })?;
    follow_abort(&signal, &done.into_value(ctx), true)
  })();
  if let Err(error) = started {
    // It is an `async` function: what is wrong with its arguments is a
    // rejection.
    let error = crate::utils::native::caught(ctx, error)?;
    reject.by_ref().call(undefined.by_ref(), &[Ref::of(&error)])?;
  }
  Ok(call.give(promise))
}

const FUNCTIONS: &[(&str, i32, Native)] = &[
  ("_errnoException", 0, system::errno_exception),
  ("_exceptionWithHostPort", 0, system::host_port_exception),
  ("aborted", 2, aborted),
  ("callbackify", 1, wrap::callbackify),
  ("convertProcessSignalToExitCode", 1, system::signal_exit_code),
  ("debug", 2, debug::debuglog),
  ("deprecate", 3, wrap::deprecate),
  ("diff", 2, diff::diff),
  ("getSystemErrorMap", 0, system::error_map),
  ("getSystemErrorMessage", 1, system::error_message),
  ("getSystemErrorName", 1, system::error_name),
  ("inherits", 2, wrap::inherits),
  ("isDeepStrictEqual", 2, |call| {
    let mode = if check::truthy(&call.arg(2))? {
      Mode::Structure
    } else {
      Mode::Strict
    };
    call.answer(deep_equal(&call.arg(0), &call.arg(1), mode)?)
  }),
  ("isPartialDeepStrictEqual", 2, |call| {
    call.answer(deep_equal(&call.arg(0), &call.arg(1), Mode::Partial)?)
  }),
  ("markPromiseAsHandled", 1, |call| {
    if !call.arg_ref(0).is_promise() {
      let expected = "an instance of Promise";
      return Err(check::invalid_type(call.ctx(), "promise", expected, &call.arg(0)));
    }
    call.arg_ref(0).mark_handled();
    call.undefined()
  }),
  ("parseArgs", 0, parse_args::parse_args),
  ("parseEnv", 1, env::parse_env),
  ("promisify", 1, wrap::promisify),
  ("stripVTControlCharacters", 1, style::strip_control),
  ("toUSVString", 1, |call| {
    // A surrogate with no partner is replaced as the text is read.
    let text = text_of(&call.arg(0))?;
    call.answer(text)
  }),
];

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
  let util = build(ctx)?;
  crate::utils::userdata::keep(ctx, Instance(util.clone()));
  Ok(util)
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let util = Object::new(ctx.clone())?;
  for (name, length, body) in FUNCTIONS {
    util.set(*name, native(ctx, name, *length, &[], *body)?)?;
  }
  util.set("debuglog", util.get::<_, Value<'js>>("debug")?)?;
  util.set(
    "getCallSites",
    knowing_itself(ctx, "getCallSites", 0, &[], system::call_sites)?,
  )?;
  let promisify: Object<'js> = util.get("promisify")?;
  promisify.set(
    "custom",
    rquickjs::Symbol::new_global(ctx.clone(), "nodejs.util.promisify.custom")?,
  )?;

  let old = |name: &str, length: i32, body: Native, message: &str, code: &str| -> Result<()> {
    let function = wrap::plain(ctx, name, length, body)?;
    let (message, code) = (wrap::text(ctx, message)?, wrap::text(ctx, code)?);
    util.set(name, wrap::deprecating(ctx, &function, message, code, true)?)
  };
  old(
    "_extend",
    2,
    wrap::extend,
    "The `util._extend` API is deprecated. Please use Object.assign() instead.",
    "DEP0060",
  )?;
  old(
    "isArray",
    1,
    |call| call.answer(call.arg_ref(0).is_array()),
    "The `util.isArray` API is deprecated. Please use `Array.isArray()` instead.",
    "DEP0044",
  )?;

  util.set(
    "format",
    Func::from(|args: Rest<Value<'_>>| -> Result<String> { format_args(&args.0, false) }),
  )?;
  util.set(
    "formatWithOptions",
    Func::from(
      |ctx: Ctx<'js>, options: Opt<Value<'js>>, args: Rest<Value<'js>>| -> Result<String> {
        let given = options.0.clone().unwrap_or_else(|| Value::new_undefined(ctx.clone()));
        if !given.is_object() {
          return Err(check::invalid_type(&ctx, "inspectOptions", "of type object", &given));
        }
        format_args(&args.0, colors_of(options_of(&options).as_ref()))
      },
    ),
  )?;

  let inspect = inspect_function(ctx)?;
  // The symbol a class implements to control how it renders.
  inspect.set(
    "custom",
    rquickjs::Symbol::new_global(ctx.clone(), "nodejs.util.inspect.custom")?,
  )?;
  style::install(ctx, &inspect)?;
  util.set(
    "styleText",
    native(ctx, "styleText", 3, &[inspect.clone().into_value()], style::style_text)?,
  )?;
  util.set("inspect", inspect)?;
  util.set("types", types::object(ctx)?)?;
  mime::install(ctx, &util)?;

  // The text codecs are the globals this runtime installs.
  for name in ["TextEncoder", "TextDecoder"] {
    let class: Value<'js> = ctx.globals().get(name)?;
    if !class.is_undefined() {
      util.set(name, class)?;
    }
  }
  Ok(util)
}

/// The names [`util_object`] sets, for a module's export list.
pub const UTIL_MEMBERS: &[&str] = &[
  "MIMEParams",
  "MIMEType",
  "TextDecoder",
  "TextEncoder",
  "_errnoException",
  "_exceptionWithHostPort",
  "_extend",
  "aborted",
  "callbackify",
  "convertProcessSignalToExitCode",
  "debug",
  "debuglog",
  "deprecate",
  "diff",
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
  "isPartialDeepStrictEqual",
  "markPromiseAsHandled",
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
