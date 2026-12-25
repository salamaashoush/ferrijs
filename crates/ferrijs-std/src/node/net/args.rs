//! `(options | port[, host] | path[, callback])`, and the like.

use rquickjs::function::This;
use rquickjs::{Ctx, Function, IntoJs, Object, Result, Value};

use crate::node::check;
use crate::node::render::text_of;
use crate::utils::literal::{Literal as _, literal};
pub(crate) use crate::utils::native::spread;
use crate::utils::native::{Call, apply};
use crate::utils::raw::Ref;

/// What was asked for, and who is to be called back.
pub(crate) struct Asked<'js> {
  pub options: Object<'js>,
  pub callback: Option<Value<'js>>,
}

/// The number a string spells, where it is one that a port could be.
pub(crate) fn whole(value: &Value<'_>) -> Option<f64> {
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
          options.write("path", first.clone())?;
        } else {
          if !first.is_function() {
            options.write("port", first.clone())?;
          }
          if let Some(host) = args.get(1).filter(|host| host.is_string()) {
            options.write("host", host.clone())?;
          }
        }
        options
      },
      None => Object::new(ctx.clone())?,
    };
    Ok(Self { options, callback })
  }
}

/// A property as a script would test it.
pub(crate) fn is(object: &Object<'_>, name: &'static str) -> Result<bool> {
  check::truthy(&object.read(name)?)
}

/// The object a class is to fill in, unless it was called as a function or as
/// some other object's method.
pub(crate) fn made<'js>(call: &Call<'_, 'js>, prototype: &Object<'js>) -> Result<Option<Object<'js>>> {
  let this = call.this_ref();
  if this.is_function() || (this.is_object() && this.inherits(Ref::of(prototype.as_value()))?) {
    return call.made(prototype);
  }
  Ok(None)
}

/// Do `body(object, detail)` once the loop has been round: what is closed is
/// heard of after whatever else had already come.
pub(crate) fn after_a_turn<'js>(
  object: &Object<'js>,
  detail: Value<'js>,
  body: for<'a> fn(&'a Object<'js>, Value<'js>) -> Result<()>,
) {
  let object = object.clone();
  let ctx = object.ctx().clone();
  crate::background::start(&ctx.clone(), async move {
    crate::background::turn(&ctx).await;
    if let Err(error) = body(&object, detail) {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
}

pub(crate) fn this<'js>(call: &Call<'_, 'js>) -> Result<Object<'js>> {
  call
    .this()
    .into_object()
    .ok_or_else(|| rquickjs::Exception::throw_type(call.ctx(), "Illegal invocation"))
}

/// `object[name](...args)`
pub(crate) fn invoke<'js>(object: &Object<'js>, name: &'static str, args: &[Value<'js>]) -> Result<Value<'js>> {
  const FEW: usize = 6;
  let ctx = object.ctx();
  let of = Ref::of(object.as_value());
  let engine = of.engine();
  let method = of.get(literal(ctx, name)?)?;
  if args.len() > FEW {
    return apply(&method.into_value(ctx), object.as_value(), args);
  }
  let undefined = engine.undefined();
  let mut all = [undefined.by_ref(); FEW];
  for (place, arg) in all.iter_mut().zip(args) {
    *place = Ref::of(arg);
  }
  Ok(method.by_ref().call(of, &all[..args.len()])?.into_value(ctx))
}

pub(crate) fn emit<'js>(object: &Object<'js>, args: impl rquickjs::function::IntoArgs<'js>) -> Result<()> {
  let send: Function<'js> = object.read("emit")?;
  let mut all = rquickjs::function::Args::new(object.ctx().clone(), args.num_args());
  all.this(object.clone())?;
  args.into_args(&mut all)?;
  send.call_arg::<Value<'js>>(all).map(drop)
}

/// `object.once(event, listener)`
pub(crate) fn once<'js>(object: &Object<'js>, event: &str, listener: impl IntoJs<'js>) -> Result<()> {
  let once: Function<'js> = object.read("once")?;
  once
    .call::<_, Value<'js>>((This(object.clone()), event, listener))
    .map(drop)
}

pub(crate) fn flag<'js>(ctx: &Ctx<'js>, on: bool) -> Value<'js> {
  Value::new_bool(ctx.clone(), on)
}

pub(crate) fn number<'js>(ctx: &Ctx<'js>, number: f64) -> Value<'js> {
  Value::new_number(ctx.clone(), number)
}
