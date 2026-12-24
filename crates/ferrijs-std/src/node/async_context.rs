//! `node:async_hooks`, and the context it carries from a callback's
//! registration to its call.
//!
//! The engine reports nothing when an `await` resumes, so a store does not
//! last past one: it reads as unset there, and never as the store of whatever
//! ran before. Timers and microtasks keep it through [`Frame`], and `.then`
//! through a wrapper of its own.

use std::cell::{Cell, RefCell};

use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Array, Ctx, Function, JsLifetime, Object, Persistent, Result, Value};

use super::bundled::bundled_module;
use super::{coded, path::received, render::text_of};
use crate::utils::native::{Call, apply, class, finally, getter, methods, native};
use crate::web::timers::CallbackPolicy;

/// What a realm that loaded the module keeps.
struct Current<'js> {
  /// The frame in force: `undefined`, or an array of each storage followed by
  /// its store. Setting a store makes a new one, so that holding a frame is all
  /// it takes to come back to it. Only `disable` changes one, as in Node.
  frame: RefCell<Value<'js>>,
  /// Whether `then` carries frames yet.
  following: Cell<bool>,
  last_id: Cell<i32>,
  /// The resource whose scope is running, and the one that made it.
  running: RefCell<(Value<'js>, Value<'js>)>,
  keys: Keys<'js>,
}

/// Where instances keep what is theirs.
#[derive(Clone)]
struct Keys<'js> {
  frame: Value<'js>,
  id: Value<'js>,
  trigger: Value<'js>,
  name: Value<'js>,
  fallback: Value<'js>,
  dispose: Value<'js>,
  resource: Object<'js>,
}

// SAFETY: the values belong to the context the userdata is stored on;
// `Changed` only renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Current<'js> {
  type Changed<'to> = Current<'to>;
}

fn current<'js>(ctx: &Ctx<'js>) -> Value<'js> {
  ctx.userdata::<Current<'js>>().map_or_else(
    || Value::new_undefined(ctx.clone()),
    |current| current.frame.borrow().clone(),
  )
}

fn swap<'js>(ctx: &Ctx<'js>, frame: Value<'js>) -> Value<'js> {
  match ctx.userdata::<Current<'js>>() {
    Some(current) => current.frame.replace(frame),
    None => frame,
  }
}

fn keys<'js>(ctx: &Ctx<'js>) -> Result<Keys<'js>> {
  ctx
    .userdata::<Current<'js>>()
    .map(|current| current.keys.clone())
    .ok_or_else(|| rquickjs::Exception::throw_internal(ctx, "async_hooks is not loaded"))
}

/// The frame a callback was registered in.
#[derive(Clone)]
pub struct Frame(Persistent<Value<'static>>);

impl CallbackPolicy for Frame {
  #[inline]
  fn capture(ctx: &Ctx<'_>) -> Option<Self> {
    let current = ctx.userdata::<Current<'_>>()?;
    let frame = current.frame.borrow();
    (!frame.is_undefined()).then(|| Self(Persistent::save(ctx, frame.clone())))
  }

  fn enter<R>(ctx: &Ctx<'_>, policy: Option<&Self>, f: impl FnOnce() -> R) -> R {
    let Some(frame) = policy.and_then(|frame| frame.0.clone().restore(ctx).ok()) else {
      return f();
    };
    let outer = swap(ctx, frame);
    let answer = f();
    swap(ctx, outer);
    answer
  }
}

fn inside<'js>(
  ctx: &Ctx<'js>,
  frame: Value<'js>,
  run: &Value<'js>,
  this: &Value<'js>,
  args: &[Value<'js>],
) -> Result<Value<'js>> {
  let outer = swap(ctx, frame);
  let answer = apply(run, this, args);
  swap(ctx, outer);
  answer
}

/// Where in a frame the store of `storage` stands.
fn place<'js>(frame: &Value<'js>, storage: &Value<'js>) -> Result<Option<usize>> {
  let Some(frame) = frame.as_array() else {
    return Ok(None);
  };
  for at in (0..frame.len()).step_by(2) {
    if frame.get::<Value<'js>>(at)? == *storage {
      return Ok(Some(at + 1));
    }
  }
  Ok(None)
}

/// Make a frame that is the one in force but for `storage`, and enter it.
fn enter_with<'js>(ctx: &Ctx<'js>, storage: &Value<'js>, store: Value<'js>) -> Result<()> {
  follow(ctx)?;
  let outer = current(ctx);
  let frame = Array::new(ctx.clone())?;
  if let Some(outer) = outer.as_array() {
    for at in 0..outer.len() {
      frame.set(at, outer.get::<Value<'js>>(at)?)?;
    }
  }
  let at = match place(frame.as_value(), storage)? {
    Some(at) => at,
    None => frame.len() + 1,
  };
  frame.set(at - 1, storage.clone())?;
  frame.set(at, store)?;
  swap(ctx, frame.into_value());
  Ok(())
}

/// A callback that runs in the frame it was given to `then` in.
fn carry<'js>(ctx: &Ctx<'js>, callback: Value<'js>, frame: &Value<'js>) -> Result<Value<'js>> {
  if !callback.is_function() {
    return Ok(callback);
  }
  let carried = native(ctx, "", 1, &[callback, frame.clone()], |call| {
    inside(call.ctx(), call.held(1), &call.held(0), &call.this(), &[call.arg(0)])
  })?;
  Ok(carried.into_value())
}

/// Have `then` carry frames. Until a store is set there is nothing to carry,
/// and it is left alone.
fn follow(ctx: &Ctx<'_>) -> Result<()> {
  if ctx
    .userdata::<Current<'_>>()
    .is_none_or(|current| current.following.replace(true))
  {
    return Ok(());
  }
  let globals = ctx.globals();
  let prototype: Object<'_> = globals.get::<_, Object<'_>>("Promise")?.get("prototype")?;
  let object: Object<'_> = globals.get("Object")?;
  let describe: Function<'_> = object.get("getOwnPropertyDescriptor")?;
  let known: Option<Object<'_>> = describe.call((prototype.clone(), "then"))?;
  // A realm with frozen intrinsics keeps its own, and carries less.
  if !known.is_some_and(|known| known.get::<_, bool>("configurable").unwrap_or(false)) {
    return Ok(());
  }
  let then = native(ctx, "then", 2, &[prototype.get("then")?], |call| {
    let ctx = call.ctx();
    let (mut kept, mut refused) = (call.arg(0), call.arg(1));
    let frame = current(ctx);
    if !frame.is_undefined() {
      kept = carry(ctx, kept, &frame)?;
      refused = carry(ctx, refused, &frame)?;
    }
    apply(&call.held(0), &call.this(), &[kept, refused])
  })?;
  prototype.prop("then", Property::from(then).writable().configurable())
}

fn invalid(ctx: &Ctx<'_>, name: &str, expected: &str, value: &Value<'_>) -> rquickjs::Error {
  let message = format!(
    "The \"{name}\" argument must be {expected}. Received {}",
    received(ctx, value)
  );
  coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message)
}

fn instance<'js>(call: &Call<'_, 'js>) -> Result<Object<'js>> {
  let this = call.this();
  this
    .into_object()
    .ok_or_else(|| rquickjs::Exception::throw_type(call.ctx(), "not an object"))
}

fn plainly(ctx: &Ctx<'_>, name: &str) -> rquickjs::Error {
  rquickjs::Exception::throw_type(
    ctx,
    &format!("Class constructor {name} cannot be invoked without 'new'"),
  )
}

fn make_resource<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let Some(made) = call.made(&call.held_as(0)?)? else {
    return Err(plainly(ctx, "AsyncResource"));
  };
  let given = call.arg(0);
  if !given.is_string() {
    return Err(invalid(ctx, "type", "of type string", &given));
  }
  let mut trigger = call.arg(1);
  if !trigger.is_number() {
    trigger = match trigger.as_object() {
      Some(options) => options.get("triggerAsyncId")?,
      None if trigger.is_null() => return Err(rquickjs::Exception::throw_type(ctx, "options is null")),
      None => Value::new_undefined(ctx.clone()),
    };
  }
  if trigger.is_undefined() {
    trigger = Value::new_int(ctx.clone(), 1);
  }
  let whole = trigger
    .as_number()
    .is_some_and(|id| id.fract() == 0.0 && (-1.0..=9_007_199_254_740_991.0).contains(&id));
  if !whole {
    let shown = text_of(&trigger).unwrap_or_default();
    let message = format!("Invalid triggerAsyncId value: {shown}");
    return Err(coded(ctx, "RangeError", "ERR_INVALID_ASYNC_ID", &message));
  }
  let id = ctx.userdata::<Current<'js>>().map_or(0, |current| {
    let id = current.last_id.get().wrapping_add(1);
    current.last_id.set(id);
    id
  });
  let keys = keys(ctx)?;
  made.prop(keys.frame, Property::from(current(ctx)))?;
  made.set(keys.id, id)?;
  made.set(keys.trigger, trigger)?;
  call.answer(made)
}

fn scope<'js>(ctx: &Ctx<'js>, ids: (Value<'js>, Value<'js>)) -> Option<(Value<'js>, Value<'js>)> {
  Some(ctx.userdata::<Current<'js>>()?.running.replace(ids))
}

fn running<'js>(ctx: &Ctx<'js>) -> Result<(Value<'js>, Value<'js>)> {
  let current = ctx.userdata::<Current<'js>>();
  current
    .map(|current| current.running.borrow().clone())
    .ok_or(rquickjs::Error::Unknown)
}

fn bind_to<'js>(ctx: &Ctx<'js>, resource: &Object<'js>, run: &Value<'js>, this: Value<'js>) -> Result<Value<'js>> {
  let Some(function) = run.as_function() else {
    return Err(invalid(ctx, "fn", "of type function", run));
  };
  let length: Value<'js> = function.get("length")?;
  let bound = native(
    ctx,
    "bound",
    0,
    &[resource.clone().into_value(), run.clone(), this],
    |call| {
      let resource: Object<'_> = call.held_as(0)?;
      let mut args = vec![call.held(1), call.held(2)];
      if args[1].is_undefined() {
        args[1] = call.this();
      }
      args.extend(call.args(0));
      // Read off the resource, whose class may have one of its own.
      apply(&resource.get("runInAsyncScope")?, resource.as_value(), &args)
    },
  )?;
  bound.prop("length", Property::from(length).configurable())?;
  Ok(bound.into_value())
}

fn bind_new<'js>(ctx: &Ctx<'js>, run: &Value<'js>, kind: Value<'js>, this: Value<'js>) -> Result<Value<'js>> {
  let truthy = |value: &Value<'js>| value.get::<rquickjs::Coerced<bool>>().is_ok_and(|given| given.0);
  let mut kind = kind;
  if !truthy(&kind) {
    kind = match run.as_object() {
      Some(run) => run.get("name")?,
      None => return Err(invalid(ctx, "fn", "of type function", run)),
    };
  }
  let resource: Constructor<'js> = keys(ctx)?.resource.into_value().get()?;
  let resource: Object<'js> = if truthy(&kind) {
    resource.construct((kind,))?
  } else {
    resource.construct(("bound-anonymous-fn",))?
  };
  bind_to(ctx, &resource, run, this)
}

const RESOURCE: &[(&str, i32, crate::utils::native::Native)] = &[
  ("runInAsyncScope", 2, |call| {
    let (ctx, this) = (call.ctx(), instance(&call)?);
    let keys = keys(ctx)?;
    let outer = scope(ctx, (this.get(keys.id)?, this.get(keys.trigger)?));
    let answer = inside(ctx, this.get(keys.frame)?, &call.arg(0), &call.arg(1), &call.args(2));
    if let Some(outer) = outer {
      scope(ctx, outer);
    }
    answer
  }),
  ("emitDestroy", 0, |call| Ok(call.this())),
  ("asyncId", 0, |call| instance(&call)?.get(keys(call.ctx())?.id)),
  ("triggerAsyncId", 0, |call| {
    instance(&call)?.get(keys(call.ctx())?.trigger)
  }),
  ("bind", 2, |call| {
    bind_to(call.ctx(), &instance(&call)?, &call.arg(0), call.arg(1))
  }),
];

fn make_storage<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let Some(made) = call.made(&call.held_as(0)?)? else {
    return Err(plainly(ctx, "AsyncLocalStorage"));
  };
  let given = call.arg(0);
  let (mut name, mut fallback) = (String::new(), Value::new_undefined(ctx.clone()));
  match given.as_object().filter(|_| !given.is_array() && !given.is_function()) {
    Some(options) => {
      fallback = options.get("defaultValue")?;
      let asked: Value<'js> = options.get("name")?;
      if !asked.is_undefined() {
        name = text_of(&asked)?;
      }
    },
    None if given.is_undefined() => {},
    None => return Err(invalid(ctx, "options", "of type object", &given)),
  }
  let keys = keys(ctx)?;
  made.prop(keys.name, Property::from(name))?;
  made.prop(keys.fallback, Property::from(fallback))?;
  call.answer(made)
}

fn stored<'js>(ctx: &Ctx<'js>, storage: &Value<'js>) -> Result<Value<'js>> {
  let frame = current(ctx);
  match (place(&frame, storage)?, frame.as_array()) {
    (Some(at), Some(frame)) => frame.get(at),
    _ => match storage.as_object() {
      Some(storage) => storage.get(keys(ctx)?.fallback),
      None => Err(rquickjs::Exception::throw_type(ctx, "not an AsyncLocalStorage")),
    },
  }
}

/// `Object.is`.
#[allow(unsafe_code)]
fn same(ctx: &Ctx<'_>, one: &Value<'_>, other: &Value<'_>) -> bool {
  // SAFETY: two live values of this context, only looked at.
  unsafe { rquickjs::qjs::JS_IsSameValue(ctx.as_raw().as_ptr(), one.as_raw(), other.as_raw()) }
}

fn run<'js>(
  ctx: &Ctx<'js>,
  storage: &Value<'js>,
  store: Value<'js>,
  body: &Value<'js>,
  args: &[Value<'js>],
) -> Result<Value<'js>> {
  let null = Value::new_null(ctx.clone());
  let prior = stored(ctx, storage)?;
  if same(ctx, &prior, &store) {
    return apply(body, &null, args);
  }
  let outer = current(ctx);
  enter_with(ctx, storage, store)?;
  let frame = current(ctx);
  let size = |frame: &Value<'js>| frame.as_array().map_or(0, Array::len);
  let entered = size(&frame);
  let answer = apply(body, &null, args);
  finally(ctx, answer, || {
    // What the body changed for others is kept.
    if current(ctx) == frame && size(&frame) == entered {
      swap(ctx, outer);
      return Ok(());
    }
    enter_with(ctx, storage, prior)
  })
}

const STORAGE: &[(&str, i32, crate::utils::native::Native)] = &[
  ("run", 2, |call| {
    run(call.ctx(), &call.this(), call.arg(0), &call.arg(1), &call.args(2))
  }),
  ("exit", 1, |call| {
    let nothing = Value::new_undefined(call.ctx().clone());
    run(call.ctx(), &call.this(), nothing, &call.arg(0), &call.args(1))
  }),
  ("enterWith", 1, |call| {
    enter_with(call.ctx(), &call.this(), call.arg(0))?;
    call.undefined()
  }),
  ("getStore", 0, |call| stored(call.ctx(), &call.this())),
  ("disable", 0, |call| {
    let frame = current(call.ctx());
    if let (Some(at), Some(frame)) = (place(&frame, &call.this())?, frame.as_array()) {
      let end = frame.len();
      frame.set(at - 1, frame.get::<Value<'_>>(end - 2)?)?;
      frame.set(at, frame.get::<Value<'_>>(end - 1)?)?;
      frame.as_object().set("length", end - 2)?;
    }
    call.undefined()
  }),
  ("withScope", 1, |call| {
    let ctx = call.ctx();
    let storage = call.this();
    let prior = stored(ctx, &storage)?;
    enter_with(ctx, &storage, call.arg(0))?;
    let scope = Object::new(ctx.clone())?;
    let held = [storage, prior, Object::new(ctx.clone())?.into_value()];
    let dispose = native(ctx, "dispose", 0, &held, |call| {
      let state: Object<'_> = call.held_as(2)?;
      if !state.contains_key("over")? {
        state.set("over", true)?;
        enter_with(call.ctx(), &call.held(0), call.held(1))?;
      }
      call.undefined()
    })?;
    scope.prop("dispose", Property::from(dispose.clone()).configurable().writable())?;
    scope.prop(keys(ctx)?.dispose, Property::from(dispose).configurable().writable())?;
    call.answer(scope)
  }),
];

const HOOKS: &[&str] = &["init", "before", "after", "destroy", "promiseResolve"];

/// Nothing here reports a resource being made, so a hook is never called.
fn create_hook<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let given = call.arg(0);
  let Some(given) = given.as_object() else {
    return Err(rquickjs::Exception::throw_type(
      ctx,
      "createHook takes an object of callbacks",
    ));
  };
  for name in HOOKS {
    let callback: Value<'js> = given.get(*name)?;
    if !callback.is_undefined() && !callback.is_function() {
      let message = format!("hook.{name} must be a function");
      return Err(coded(ctx, "TypeError", "ERR_ASYNC_CALLBACK", &message));
    }
  }
  let hook = Object::new(ctx.clone())?;
  methods(
    &hook,
    false,
    &[
      ("enable", 0, |call| Ok(call.this())),
      ("disable", 0, |call| Ok(call.this())),
    ],
  )?;
  call.answer(hook)
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let symbol: Function<'js> = ctx.globals().get("Symbol")?;
  let key = |name: &str| symbol.call::<_, Value<'js>>((name,));

  let resource_prototype = Object::new(ctx.clone())?;
  methods(&resource_prototype, false, RESOURCE)?;
  let resource = class(ctx, "AsyncResource", 1, &resource_prototype, &[], make_resource)?;
  methods(
    &resource,
    false,
    &[("bind", 3, |call| {
      bind_new(call.ctx(), &call.arg(0), call.arg(1), call.arg(2))
    })],
  )?;

  let _ = ctx.store_userdata(Current {
    frame: RefCell::new(Value::new_undefined(ctx.clone())),
    following: Cell::new(false),
    last_id: Cell::new(1),
    running: RefCell::new((Value::new_int(ctx.clone(), 1), Value::new_int(ctx.clone(), 0))),
    keys: Keys {
      frame: key("context_frame")?,
      id: key("async_id_symbol")?,
      trigger: key("trigger_async_id_symbol")?,
      name: key("name")?,
      fallback: key("defaultValue")?,
      dispose: symbol.get("dispose")?,
      resource: resource.as_object().ok_or(rquickjs::Error::Unknown)?.clone(),
    },
  });

  let storage_prototype = Object::new(ctx.clone())?;
  methods(&storage_prototype, false, STORAGE)?;
  getter(&storage_prototype, false, "name", |call| {
    instance(&call)?.get(keys(call.ctx())?.name)
  })?;
  let storage = class(ctx, "AsyncLocalStorage", 0, &storage_prototype, &[], make_storage)?;
  methods(
    &storage,
    false,
    &[
      ("bind", 1, |call| {
        let nothing = call.undefined()?;
        bind_new(call.ctx(), &call.arg(0), nothing.clone(), nothing)
      }),
      ("snapshot", 0, |call| {
        let nothing = call.undefined()?;
        let through = native(call.ctx(), "", 1, &[], |call| {
          apply(&call.arg(0), &call.undefined()?, &call.args(1))
        })?;
        bind_new(call.ctx(), through.as_value(), nothing.clone(), nothing)
      }),
    ],
  )?;

  let exports = Object::new(ctx.clone())?;
  exports.set("AsyncLocalStorage", storage)?;
  exports.set("AsyncResource", resource)?;
  let providers = Object::new_proto(ctx.clone(), None)?;
  ctx
    .globals()
    .get::<_, Object<'js>>("Object")?
    .get::<_, Function<'js>>("freeze")?
    .call::<_, ()>((providers.clone(),))?;
  exports.set("asyncWrapProviders", providers)?;
  methods(
    &exports,
    true,
    &[
      ("createHook", 1, create_hook),
      ("executionAsyncId", 0, |call| Ok(running(call.ctx())?.0)),
      ("executionAsyncResource", 0, |call| {
        call.answer(Object::new(call.ctx().clone())?)
      }),
      ("triggerAsyncId", 0, |call| Ok(running(call.ctx())?.1)),
    ],
  )?;
  Ok(exports)
}

bundled_module!(
  /// `import { AsyncLocalStorage } from 'node:async_hooks'`.
  AsyncHooksModule,
  build,
  [
    "AsyncLocalStorage",
    "AsyncResource",
    "asyncWrapProviders",
    "createHook",
    "executionAsyncId",
    "executionAsyncResource",
    "triggerAsyncId"
  ]
);
