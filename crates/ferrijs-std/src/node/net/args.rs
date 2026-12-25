//! `(options | port[, host] | path[, callback])`, and the like.

use rquickjs::function::This;
use rquickjs::{Ctx, Function, IntoJs, Object, Result, Value};

use crate::node::check;
use crate::node::render::text_of;
use crate::utils::native::{Call, apply};
use crate::utils::raw::Ref;

/// What was asked for, and who is to be called back.
pub(in crate::node) struct Asked<'js> {
  pub options: Object<'js>,
  pub callback: Option<Value<'js>>,
}

/// The number a string spells, where it is one that a port could be.
pub(in crate::node) fn whole(value: &Value<'_>) -> Option<f64> {
  if let Some(number) = value.as_number() {
    return Some(number).filter(|number| *number >= 0.0);
  }
  let text = value.is_string().then(|| text_of(value).ok()).flatten()?;
  let text = text.trim();
  if text.is_empty() {
    return Some(0.0);
  }
  text.parse().ok().filter(|number| *number >= 0.0)
}

impl<'js> Asked<'js> {
  /// Of what a function was passed, or of the one array of it.
  pub fn read(ctx: &Ctx<'js>, args: &[Value<'js>]) -> Result<Self> {
    let inside: Vec<Value<'js>>;
    let args = match args {
      [only] if only.is_array() => {
        let list = only
          .as_array()
          .map(rquickjs::Array::iter::<Value<'js>>)
          .into_iter()
          .flatten();
        inside = list.collect::<Result<_>>()?;
        &inside
      },
      args => args,
    };
    let callback = args.last().filter(|last| last.is_function()).cloned();
    let options = match args.first() {
      Some(first) if first.is_object() && !first.is_function() => first.get()?,
      Some(first) => {
        let options = Object::new(ctx.clone())?;
        if first.is_string() && whole(first).is_none() {
          options.set("path", first.clone())?;
        } else {
          if !first.is_function() {
            options.set("port", first.clone())?;
          }
          if let Some(host) = args.get(1).filter(|host| host.is_string()) {
            options.set("host", host.clone())?;
          }
        }
        options
      },
      None => Object::new(ctx.clone())?,
    };
    Ok(Self { options, callback })
  }
}

/// `{ ...value }`
pub(in crate::node) fn spread<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Object<'js>> {
  let copy = Object::new(ctx.clone())?;
  if let Some(from) = value.as_object() {
    for name in from.keys::<rquickjs::Atom<'js>>() {
      let name = name?;
      copy.set(name.clone(), from.get::<_, Value<'js>>(name)?)?;
    }
  }
  Ok(copy)
}

/// A property as a script would test it.
pub(in crate::node) fn is(object: &Object<'_>, name: &str) -> Result<bool> {
  check::truthy(&object.get(name)?)
}

/// The object a class is to fill in, unless it was called as a function or as
/// some other object's method.
pub(in crate::node) fn made<'js>(call: &Call<'_, 'js>, prototype: &Object<'js>) -> Result<Option<Object<'js>>> {
  let this = call.this_ref();
  if this.is_function() || (this.is_object() && this.inherits(Ref::of(prototype.as_value()))?) {
    return call.made(prototype);
  }
  Ok(None)
}

/// Do `body(object, detail)` once the loop has been round: what is closed is
/// heard of after whatever else had already come.
pub(in crate::node) fn after_a_turn<'js>(
  object: &Object<'js>,
  detail: Value<'js>,
  body: for<'a> fn(&'a Object<'js>, Value<'js>) -> Result<()>,
) {
  let object = object.clone();
  let ctx = object.ctx().clone();
  ctx.clone().spawn(async move {
    crate::background::turn(&ctx).await;
    if let Err(error) = body(&object, detail) {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
}

pub(in crate::node) fn this<'js>(call: &Call<'_, 'js>) -> Result<Object<'js>> {
  call
    .this()
    .into_object()
    .ok_or_else(|| rquickjs::Exception::throw_type(call.ctx(), "Illegal invocation"))
}

/// `object[name](...args)`
pub(in crate::node) fn invoke<'js>(object: &Object<'js>, name: &str, args: &[Value<'js>]) -> Result<Value<'js>> {
  apply(&object.get(name)?, object.as_value(), args)
}

pub(in crate::node) fn emit<'js>(object: &Object<'js>, args: impl rquickjs::function::IntoArgs<'js>) -> Result<()> {
  let send: Function<'js> = object.get("emit")?;
  let mut all = rquickjs::function::Args::new(object.ctx().clone(), args.num_args());
  all.this(object.clone())?;
  args.into_args(&mut all)?;
  send.call_arg::<Value<'js>>(all).map(drop)
}

/// `object.once(event, listener)`
pub(in crate::node) fn once<'js>(object: &Object<'js>, event: &str, listener: impl IntoJs<'js>) -> Result<()> {
  let once: Function<'js> = object.get("once")?;
  once
    .call::<_, Value<'js>>((This(object.clone()), event, listener))
    .map(drop)
}

pub(in crate::node) fn flag<'js>(ctx: &Ctx<'js>, on: bool) -> Value<'js> {
  Value::new_bool(ctx.clone(), on)
}

pub(in crate::node) fn number<'js>(ctx: &Ctx<'js>, number: f64) -> Value<'js> {
  Value::new_number(ctx.clone(), number)
}
