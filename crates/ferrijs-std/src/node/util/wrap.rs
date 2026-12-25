//! What `node:util` puts around a script's functions: `deprecate`,
//! `promisify`, `callbackify` and `inherits`.

use std::cell::RefCell;
use std::collections::HashSet;

use rquickjs::function::This;
use rquickjs::object::Property;
use rquickjs::{Ctx, Function, JsLifetime, Object, Result, Symbol, Value, qjs};

use crate::node::check;
use crate::uncaught;
use crate::utils::native::{Call, Native, apply, caught, constructible, knowing_itself, native, native_raw};
use crate::utils::raw::{Name, Ref};

/// The codes a realm has warned about: each is said once.
#[derive(JsLifetime, Default)]
struct Warned(RefCell<HashSet<String>>);

pub(crate) fn warn<'js>(ctx: &Ctx<'js>, args: &[Value<'js>]) -> Result<()> {
  let process = crate::node::process::process_object(ctx)?;
  let emit: Value<'js> = process.get("emitWarning")?;
  apply(&emit, process.as_value(), args).map(drop)
}

pub(super) fn text<'js>(ctx: &Ctx<'js>, text: &str) -> Result<Value<'js>> {
  rquickjs::String::from_str(ctx.clone(), text).map(rquickjs::String::into_value)
}

/// Copy every property `from` has of its own, as it is. `change` may alter a
/// value by its name.
#[allow(unsafe_code)]
fn copy_properties<'js>(
  to: &Object<'js>,
  from: &Object<'js>,
  change: impl Fn(&str, Value<'js>) -> Result<Value<'js>>,
) -> Result<()> {
  let ctx = to.ctx();
  let raw = ctx.as_raw().as_ptr();
  let names = from.own_keys::<rquickjs::Atom<'js>>(rquickjs::object::Filter::new().string().symbol());
  for name in names {
    let name = Name::of(&name?.to_value()?)?;
    let atom = name.id().raw();
    let mut found = std::mem::MaybeUninit::<qjs::JSPropertyDescriptor>::uninit();
    // SAFETY: a live object and name. What is found is owned here, and passed
    // on or let go of by the values made of it.
    let (flags, value, getter, setter) = unsafe {
      match qjs::JS_GetOwnProperty(raw, found.as_mut_ptr(), from.as_raw(), atom) {
        0 => continue,
        got if got < 0 => return Err(rquickjs::Error::Exception),
        _ => {},
      }
      let found = found.assume_init();
      let own = |value| Value::from_raw(ctx.clone(), value);
      (found.flags, own(found.value), own(found.getter), own(found.setter))
    };
    let flags = flags & (qjs::JS_PROP_CONFIGURABLE | qjs::JS_PROP_WRITABLE | qjs::JS_PROP_ENUMERABLE).cast_signed();
    let has = qjs::JS_PROP_HAS_CONFIGURABLE | qjs::JS_PROP_HAS_ENUMERABLE;
    let is_accessor = getter.is_function() || setter.is_function();
    let (value, has) = if is_accessor {
      (value, has | qjs::JS_PROP_HAS_GET | qjs::JS_PROP_HAS_SET)
    } else {
      let value = change(&name.atom().to_string()?, value)?;
      (value, has | qjs::JS_PROP_HAS_VALUE | qjs::JS_PROP_HAS_WRITABLE)
    };
    // SAFETY: as above; the engine takes references of its own to all it is
    // given, and throws where it cannot.
    let defined = unsafe {
      qjs::JS_DefineProperty(
        raw,
        to.as_raw(),
        atom,
        value.as_raw(),
        getter.as_raw(),
        setter.as_raw(),
        flags | (has | qjs::JS_PROP_THROW).cast_signed(),
      )
    };
    if defined < 0 {
      return Err(rquickjs::Error::Exception);
    }
  }
  Ok(())
}

// ---- deprecate

const FUNCTION: usize = 0;
const MESSAGE: usize = 1;
const CODE: usize = 2;
const SAID: usize = 3;
const ITSELF: usize = 4;

/// Whether `this` is the class asked for under `new`: the function itself, or
/// one that extends it.
fn is_new(this: Ref<'_, '_>, function: Ref<'_, '_>) -> Result<bool> {
  Ok(this.is_function() && (this.is(function) || this.inherits(function)?))
}

fn deprecated<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  if !call.held_ref(SAID).is_true() {
    say_deprecated(&call)?;
  }
  if is_new(call.this_ref(), call.held_ref(ITSELF))? {
    return call
      .construct(&call.held(FUNCTION), "deprecated")
      .map(Object::into_value);
  }
  let answer = call.pass_on(call.held_ref(FUNCTION), call.this_ref(), 0)?;
  Ok(call.give(answer))
}

fn is_first(ctx: &Ctx<'_>, code: String) -> bool {
  if ctx.userdata::<Warned>().is_none() {
    crate::utils::userdata::keep(ctx, Warned::default());
  }
  ctx
    .userdata::<Warned>()
    .is_none_or(|warned| warned.0.borrow_mut().insert(code))
}

/// `process.emitWarning(message, kind)`
#[cfg(feature = "net")]
pub(crate) fn warn_as(ctx: &Ctx<'_>, message: &str, kind: &str) -> Result<()> {
  warn(ctx, &[text(ctx, message)?, text(ctx, kind)?])
}

/// Say that something of ours is deprecated, the first time.
pub(crate) fn warn_once(ctx: &Ctx<'_>, code: &str, message: &str) -> Result<()> {
  if is_first(ctx, code.to_owned()) {
    warn(
      ctx,
      &[text(ctx, message)?, text(ctx, "DeprecationWarning")?, text(ctx, code)?],
    )?;
  }
  Ok(())
}

fn say_deprecated(call: &Call<'_, '_>) -> Result<()> {
  let ctx = call.ctx();
  let process = crate::node::process::process_object(ctx)?;
  if check::truthy(&process.get("noDeprecation")?)? {
    return Ok(());
  }
  call.hold(SAID, Value::new_bool(ctx.clone(), true));
  let kind = text(ctx, "DeprecationWarning")?;
  let code = call.held(CODE);
  if code.is_undefined() {
    return warn(ctx, &[call.held(MESSAGE), kind, call.held(ITSELF)]);
  }
  let first = is_first(ctx, crate::node::render::text_of(&code)?);
  if first {
    warn(ctx, &[call.held(MESSAGE), kind, code, call.held(ITSELF)])?;
  }
  Ok(())
}

/// `fn` with a warning before its first call.
pub(super) fn deprecating<'js>(
  ctx: &Ctx<'js>,
  function: &Value<'js>,
  message: Value<'js>,
  code: Value<'js>,
  like_it: bool,
) -> Result<Value<'js>> {
  let undefined = Value::new_undefined(ctx.clone());
  let made = knowing_itself(
    ctx,
    "deprecated",
    0,
    &[function.clone(), message, code, undefined],
    deprecated,
  )?;
  constructible(&made);
  if like_it && let Some(original) = function.as_object() {
    made.set_prototype(Some(original))?;
    let prototype: Value<'js> = original.get("prototype")?;
    if check::truthy(&prototype)? {
      made.prop("prototype", Property::from(prototype).writable())?;
    }
    let length: Value<'js> = original.get("length")?;
    made.prop("length", Property::from(length).configurable())?;
  }
  Ok(made.into_value())
}

pub(super) fn deprecate<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (function, code) = (call.arg(0), call.arg(2));
  if !code.is_undefined() {
    check::string(ctx, &code, "code")?;
  }
  check::function(ctx, &function, "fn")?;
  let like_it = match check::options(ctx, &call.arg(3), "options")? {
    Some(options) => match options.get::<_, Value<'js>>("modifyPrototype")? {
      given if given.is_undefined() => true,
      given => check::truthy(&given)?,
    },
    None => true,
  };
  deprecating(ctx, &function, call.arg(1), code, like_it)
}

// ---- promisify

fn custom<'js>(ctx: &Ctx<'js>) -> Result<Symbol<'js>> {
  Symbol::new_global(ctx.clone(), "nodejs.util.promisify.custom")
}

/// The callback a promisified function passes.
fn settled<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let error = call.arg(0);
  let undefined = call.engine().undefined();
  if check::truthy(&error)? {
    call.held_ref(1).call(undefined.by_ref(), &[call.arg_ref(0)])?;
  } else {
    call.held_ref(0).call(undefined.by_ref(), &[call.arg_ref(1)])?;
  }
  call.undefined()
}

fn promisified<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let engine = call.engine();
  let (promise, resolve, reject) = engine.promise()?;
  let callback = native_raw(engine, c"", 2, &[resolve.by_ref(), reject.by_ref()], settled)?;
  let mut args = call.refs(0);
  args.push(callback.by_ref());
  match call.held_ref(0).call(call.this_ref(), &args) {
    Ok(answer) if answer.by_ref().is_promise() => {
      let message = "Calling promisify on a function that returns a Promise is likely a mistake.";
      warn(
        ctx,
        &[
          text(ctx, message)?,
          text(ctx, "DeprecationWarning")?,
          text(ctx, "DEP0174")?,
        ],
      )?;
    },
    Ok(_) => {},
    Err(error) => {
      let error = caught(ctx, error)?;
      let undefined = engine.undefined();
      reject.by_ref().call(undefined.by_ref(), &[Ref::of(&error)])?;
    },
  }
  Ok(call.give(promise))
}

pub(super) fn promisify<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let original = call.arg(0);
  check::function(ctx, &original, "original")?;
  for name in ["setTimeout", "setImmediate"] {
    let timer: Value<'js> = ctx.globals().get(name)?;
    if Ref::of(&timer).is(call.arg_ref(0)) {
      return crate::node::timers::timers_promises_object(ctx)?.get(name);
    }
  }
  let custom = custom(ctx)?;
  let function: Object<'js> = original.get()?;
  let mut own: Value<'js> = function.get(custom.clone())?;
  if !check::truthy(&own)? {
    // The older spelling, which some libraries still set.
    own = function.get("__promisify__")?;
  }
  if check::truthy(&own)? {
    check::function(ctx, &own, "util.promisify.custom")?;
    let object: Object<'js> = own.get()?;
    object.prop(custom, Property::from(own.clone()).configurable())?;
    return Ok(own);
  }
  let made = native(ctx, "fn", 0, &[original], promisified)?;
  made.set_prototype(function.get_prototype().as_ref())?;
  made.prop(custom, Property::from(made.clone()).configurable())?;
  copy_properties(&made, &function, |_, value| Ok(value))?;
  Ok(made.into_value())
}

// ---- callbackify

/// Call back in a tick, so that a throw is nobody's rejection.
fn answer_with(call: &Call<'_, '_>, error: Ref<'_, '_>, value: Ref<'_, '_>, both: bool) -> Result<()> {
  let args = [call.held_ref(0), call.held_ref(1), error, value];
  uncaught::tick(
    call.ctx(),
    |_, args| args[0].call(args[1], &args[2..]).map(drop),
    &args[..if both { 4 } else { 3 }],
  )
}

fn kept<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let null = call.engine().null();
  answer_with(&call, null.by_ref(), call.arg_ref(0), true)?;
  call.undefined()
}

fn broken<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let reason = call.arg(0);
  if check::truthy(&reason)? {
    answer_with(&call, call.arg_ref(0), call.arg_ref(0), false)?;
    return call.undefined();
  }
  let message = "Promise was rejected with falsy value";
  let thrown = crate::node::coded(ctx, "Error", "ERR_FALSY_VALUE_REJECTION", message);
  let error = caught(ctx, thrown)?;
  if let Some(error) = error.as_object() {
    error.set("reason", reason)?;
  }
  answer_with(&call, Ref::of(&error), Ref::of(&error), false)?;
  call.undefined()
}

fn callbackified<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let engine = call.engine();
  let mut args = call.refs(0);
  let last = args.pop();
  let callback = last.map_or_else(|| Value::new_undefined(ctx.clone()), |last| last.to_value(ctx));
  check::function(ctx, &callback, "last argument")?;
  let promise = call.held_ref(0).call(call.this_ref(), &args)?;
  let held = [Ref::of(&callback), call.this_ref()];
  let kept = native_raw(engine, c"", 1, &held, kept)?.into_value(ctx);
  let broken = native_raw(engine, c"", 1, &held, broken)?.into_value(ctx);
  let promise: Object<'js> = promise.into_value(ctx).get()?;
  let then: Function<'js> = promise.get("then")?;
  then.call::<_, Value<'js>>((This(promise.clone()), kept, broken))?;
  call.undefined()
}

pub(super) fn callbackify<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let original = call.arg(0);
  check::function(ctx, &original, "original")?;
  let made = native(ctx, "callbackified", 0, std::slice::from_ref(&original), callbackified)?;
  let function: Object<'js> = original.get()?;
  copy_properties(&made, &function, |name, value| match name {
    "length" => Ok(match value.as_number() {
      Some(length) => Value::new_number(ctx.clone(), length + 1.0),
      None => value,
    }),
    "name" if value.is_string() => {
      let name = crate::node::render::text_of(&value)?;
      text(ctx, &(name + "Callbackified"))
    },
    _ => Ok(value),
  })?;
  Ok(made.into_value())
}

// ---- inherits

pub(super) fn inherits<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let class = |at: usize, name: &str| {
    let value = call.arg(at);
    match value.as_object() {
      Some(object) => Ok(object.clone()),
      None => Err(check::invalid_type(ctx, name, "of type function", &value)),
    }
  };
  let (own, base) = (class(0, "ctor")?, class(1, "superCtor")?);
  let prototype: Value<'js> = base.get("prototype")?;
  if prototype.is_undefined() {
    return Err(check::invalid_type(
      ctx,
      "superCtor.prototype",
      "of type object",
      &prototype,
    ));
  }
  own.prop("super_", Property::from(base).writable().configurable())?;
  let instance: Object<'js> = own.get("prototype")?;
  instance.set_prototype(prototype.as_object())?;
  call.undefined()
}

/// `util._extend`, from before `Object.assign`.
pub(super) fn extend<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let (target, source) = (call.arg(0), call.arg(1));
  if let (Some(to), Some(from)) = (target.as_object(), source.as_object()) {
    for name in from.keys::<rquickjs::Atom<'js>>() {
      let name = name?;
      to.set(name.clone(), from.get::<_, Value<'js>>(name)?)?;
    }
  }
  Ok(target)
}

/// A [`Native`] as a value, to put around.
pub(super) fn plain<'js>(ctx: &Ctx<'js>, name: &str, length: i32, body: Native) -> Result<Value<'js>> {
  native(ctx, name, length, &[], body).map(Function::into_value)
}
