//! What `util.inspect` says of the classes, as Node has it.

use rquickjs::object::Property;
use rquickjs::{Class, Ctx, Function, IntoJs as _, Object, Result, Value};

use super::readable::Status;
use super::writable::Status as Writing;
use super::{CLASSES, P, W, within};
use crate::utils::native::{Call, Native, native};
use crate::utils::raw::Ref;

/// `Symbol.for('nodejs.util.inspect.custom')`
fn custom<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  let symbol: Object<'js> = ctx.globals().get("Symbol")?;
  let shared: Function<'js> = symbol.get("for")?;
  shared.call(("nodejs.util.inspect.custom",))
}

/// Have `prototype` shown as `name`, with what `parts` finds by reading it.
pub(super) fn define(prototype: &Object<'_>, of: usize) -> Result<()> {
  let ctx = prototype.ctx();
  let of = Value::new_int(ctx.clone(), i32::try_from(of).unwrap_or(0));
  let show = native(ctx, "[nodejs.util.inspect.custom]", 2, &[of], show)?;
  prototype.prop(custom(ctx)?, Property::from(show).configurable().writable())
}

fn show<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let of = usize::try_from(call.held_ref(0).int()).unwrap_or(0);
  let shown = Object::new(ctx.clone())?;
  within(ctx, |w| parts(w, of, call.this_ref(), &shown))?;
  render(&call, CLASSES[of].name, shown)
}

/// `${name} ${inspect(shown, { ...options, depth: options.depth - 1 })}`
pub(crate) fn render<'js>(call: &Call<'_, 'js>, name: &str, shown: Object<'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  if call.arg_ref(0).as_number().is_some_and(|depth| depth < 0.0) {
    return Ok(call.this());
  }
  let options = Object::new(ctx.clone())?;
  if let Some(given) = call.arg(1).as_object() {
    for entry in given.props::<Value<'js>, Value<'js>>() {
      let (key, value) = entry?;
      options.set(key, value)?;
    }
    let depth: Value<'js> = given.get("depth")?;
    let depth = match depth.as_number() {
      Some(depth) => (depth - 1.0).into_js(ctx)?,
      None => Value::new_null(ctx.clone()),
    };
    options.set("depth", depth)?;
  }
  let text: String = crate::node::util::inspect_function(ctx)?.call((shown, options))?;
  format!("{name} {text}").into_js(ctx)
}

fn parts<'js>(w: W<'_, 'js>, of: usize, this: Ref<'_, '_>, shown: &Object<'js>) -> Result<()> {
  let is = |class: P| of == class as usize;
  let read = |name: &str| -> Result<()> {
    let this: Object<'js> = this.to_value(w.ctx).get()?;
    shown.set(name, this.get::<_, Value<'js>>(name)?)
  };
  // Reading a member checks what `this` is.
  if !this.is_object() {
    return Err(w.invalid_this(CLASSES[of].name));
  }
  if is(P::Readable) {
    let stream = w.this_readable(this)?;
    let state = match stream.status.get() {
      Status::Readable => "readable",
      Status::Closed => "closed",
      Status::Errored => "errored",
    };
    read("locked")?;
    shown.set("state", state)?;
    shown.set("supportsBYOB", stream.is_bytes())?;
  } else if is(P::Writable) {
    let stream = w.writable(this).ok_or_else(|| w.invalid_this("WritableStream"))?;
    let state = match stream.status.get() {
      Writing::Writable => "writable",
      Writing::Erroring => "erroring",
      Writing::Errored => "errored",
      Writing::Closed => "closed",
    };
    read("locked")?;
    shown.set("state", state)?;
  } else if is(P::Transform) {
    read("readable")?;
    read("writable")?;
    shown.set("backpressure", super::transform::is_full(w, this)?)?;
  } else if is(P::DefaultReader) || is(P::ByobReader) {
    let reader = w
      .s
      .readers
      .of(w.own(this))
      .ok_or_else(|| w.invalid_this(CLASSES[of].name))?;
    shown.set("stream", reader.stream.get(w.engine()).into_value(w.ctx))?;
    let requests = if reader.byob {
      "readIntoRequests"
    } else {
      "readRequests"
    };
    shown.set(requests, reader.waiting())?;
    shown.set("close", reader.closed.get(w)?.into_value(w.ctx))?;
  } else if is(P::Writer) {
    let writer = w
      .s
      .writers
      .of(w.own(this))
      .ok_or_else(|| w.invalid_this(CLASSES[of].name))?;
    shown.set("stream", writer.stream.get(w.engine()).into_value(w.ctx))?;
    shown.set("close", writer.closed.get(w)?.into_value(w.ctx))?;
    shown.set("ready", writer.ready.get(w)?.into_value(w.ctx))?;
    let room = w
      .writable(writer.stream.get(w.engine()).by_ref())
      .and_then(|stream| stream.room());
    shown.set("desiredSize", super::readable::room(w, room).into_value(w.ctx))?;
  } else if is(P::ByobRequest) {
    read("view")?;
  } else if is(P::ByteLength) || is(P::Count) {
    read("highWaterMark")?;
  }
  Ok(())
}

/// The same for a class that wraps the two sides of a transform.
pub(crate) fn wrapper<'js, C: rquickjs::class::JsClass<'js>>(ctx: &Ctx<'js>, body: Native) -> Result<()> {
  let Some(prototype) = Class::<C>::prototype(ctx)? else {
    return Ok(());
  };
  let show = native(ctx, "[nodejs.util.inspect.custom]", 2, &[], body)?;
  prototype.prop(custom(ctx)?, Property::from(show).configurable().writable())
}

/// Show the members `names` of a class of ours, whose getters check `this`.
pub(crate) fn members<'js>(call: &Call<'_, 'js>, class: &str, names: &[&str]) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let wrong = || {
    let message = format!("Value of \"this\" must be of type {class}");
    crate::node::coded(ctx, "TypeError", "ERR_INVALID_THIS", &message)
  };
  let this = call.this();
  let this = this.as_object().ok_or_else(wrong)?;
  let shown = Object::new(ctx.clone())?;
  for name in names {
    let get: Value<'js> = this.get(*name).map_err(|_| {
      ctx.catch();
      wrong()
    })?;
    shown.set(*name, get)?;
  }
  render(call, class, shown)
}
