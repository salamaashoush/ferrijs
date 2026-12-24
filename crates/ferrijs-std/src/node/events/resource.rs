//! `EventEmitterAsyncResource`: an emitter whose listeners run in the context
//! it was made in.

use rquickjs::object::Property;
use rquickjs::{Ctx, Object, Result, Value};

use super::emitter::{emitters, invoke};
use crate::node::check;
use crate::utils::native::{Call, class, getter, methods};

/// Made when it is first read, since that takes `node:async_hooks`.
pub(super) fn define(exports: &Object<'_>) -> Result<()> {
  getter(exports, true, "EventEmitterAsyncResource", |call| {
    let made = build(call.ctx())?;
    if let Some(exports) = call.this().as_object() {
      exports.prop(
        "EventEmitterAsyncResource",
        Property::from(made.clone()).configurable().enumerable(),
      )?;
    }
    Ok(made)
  })
}

const RESOURCE: &str = "asyncResource";

fn resource<'js>(call: &Call<'_, 'js>) -> Result<Value<'js>> {
  match call.this().as_object() {
    Some(this) => this.get(key(call.ctx())?),
    None => Err(rquickjs::Exception::throw_type(call.ctx(), "not an EventEmitter")),
  }
}

fn key<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  let symbol: rquickjs::Function<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get("for")?;
  symbol.call(("ferrijs.emitterResource",))
}

fn make<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let prototype: Object<'js> = call.held_as(0)?;
  let asked = call.this();
  let Some(made) = call.made(&prototype)? else {
    return Err(rquickjs::Exception::throw_type(
      ctx,
      "Class constructor EventEmitterAsyncResource cannot be invoked without 'new'",
    ));
  };
  let (mut options, mut name) = (call.arg(0), call.arg(0));
  if options.is_string() {
    options = call.undefined()?;
  } else {
    name = match options.as_object() {
      Some(options) => options.get("name")?,
      None => call.undefined()?,
    };
    // Its own name serves a subclass.
    if made.get_prototype().as_ref() == Some(&prototype) {
      check::string(ctx, &name, "options.name")?;
    }
    if !check::truthy(&name)?
      && let Some(class) = asked.as_object()
    {
      name = class.get("name")?;
    }
  }
  emitters(ctx)?.init(&made, &options)?;
  let hooks = crate::node::async_context::namespace(ctx)?;
  let class: rquickjs::function::Constructor<'js> = hooks.get("AsyncResource")?;
  let resource: Object<'js> = if options.is_undefined() {
    class.construct((name,))?
  } else {
    class.construct((name, options))?
  };
  resource.prop("eventEmitter", Property::from(made.clone()).configurable())?;
  made.prop(key(ctx)?, Property::from(resource))?;
  call.answer(made)
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  let base = super::namespace(ctx)?;
  let prototype = Object::new_proto(ctx.clone(), Some(&emitters(ctx)?.prototype))?;
  let made = class(ctx, "EventEmitterAsyncResource", 0, &prototype, &[], make)?;
  made.set_prototype(Some(&base))?;
  methods(
    &prototype,
    false,
    &[
      ("emit", 1, |call| {
        let emit: Value<'_> = emitters(call.ctx())?.prototype.get("emit")?;
        let mut args = vec![emit, call.this()];
        args.extend(call.args(0));
        invoke(&resource(&call)?, "runInAsyncScope", &args)
      }),
      ("emitDestroy", 0, |call| {
        invoke(&resource(&call)?, "emitDestroy", &[])?;
        call.undefined()
      }),
    ],
  )?;
  getter(&prototype, false, "asyncId", |call| {
    invoke(&resource(&call)?, "asyncId", &[])
  })?;
  getter(&prototype, false, "triggerAsyncId", |call| {
    invoke(&resource(&call)?, "triggerAsyncId", &[])
  })?;
  getter(&prototype, false, RESOURCE, |call| resource(&call))?;
  Ok(made.into_value())
}
