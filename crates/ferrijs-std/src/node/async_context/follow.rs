//! How a frame gets past an `await`.
//!
//! The engine has no word for a function that goes on after one. But just before it
//! puts that function on the list of what waits for a promise, it reads the promise's
//! `constructor`. A getter there puts a [`Marker`] on the list first, so that the two
//! are always run one after the other, and the marker runs the other itself, in the
//! frame of the `await`. A promise that the engine makes for an `await` of something
//! else is only seen by its hook.
//!
//! Nothing of this is there before a script sets a store.

#![allow(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::ffi::c_int;
use std::ptr::{NonNull, null_mut};

use rquickjs::object::Property;
use rquickjs::{Array, Ctx, Error, Function, JsLifetime, Object, Result, Value, qjs};

use super::{current, inside, swap};
use crate::utils::native::{Native, accessor, apply, native};

struct Following<'js> {
  /// The marker of a frame, made once for as long as that is in force.
  marker: RefCell<Option<(Value<'js>, Value<'js>)>>,
  /// The frame each promise was made in, in a list of its own once somebody's `then` is
  /// to settle it. A `WeakMap`, and its two methods.
  made: Object<'js>,
  get: Value<'js>,
  set: Value<'js>,
  /// What `then` was called in the frame of, for when it is over.
  outer: RefCell<Vec<Value<'js>>>,
  /// The promise that was made last, to be told from others and nothing else.
  last: Cell<*mut std::ffi::c_void>,
  /// How many are settled by somebody's own `then`.
  foreign: Cell<usize>,
  /// Whether the engine is at something that is no `await`.
  is_busy: Cell<bool>,
  getter: RefCell<Option<Value<'js>>>,
  /// Whether a marker runs the job, and the frame of the marker that this was.
  runs: Cell<bool>,
  next: RefCell<Option<Value<'js>>>,
}

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
unsafe impl<'js> JsLifetime<'js> for Following<'js> {
  type Changed<'to> = Following<'to>;
}

fn with<'js, R>(ctx: &Ctx<'js>, body: impl FnOnce(&Following<'js>) -> R) -> Option<R> {
  ctx.userdata::<Following<'js>>().map(|following| body(&following))
}

/// Run the next job in a frame. Where that is a marker too, it is the frame of the job
/// after it that counts.
fn run_next<'js>(ctx: &Ctx<'js>, frame: Value<'js>) -> Result<()> {
  if with(ctx, |following| following.runs.get()) == Some(true) {
    with(ctx, |following| following.next.replace(Some(frame)));
    return Ok(());
  }
  let mut frame = frame;
  loop {
    with(ctx, |following| following.runs.set(true));
    let outer = swap(ctx, frame);
    let mut of = null_mut();
    // SAFETY: a live runtime, on its thread. The job that called this is off the list.
    let done = unsafe { qjs::JS_ExecutePendingJob(qjs::JS_GetRuntime(ctx.as_raw().as_ptr()), &raw mut of) };
    swap(ctx, outer);
    let next = with(ctx, |following| {
      following.runs.set(false);
      following.next.take()
    });
    if done < 0 {
      return Err(Error::Exception);
    }
    match next.flatten() {
      Some(next) => frame = next,
      None => return Ok(()),
    }
  }
}

const MARKER: Native = |call| {
  run_next(call.ctx(), call.held(0))?;
  call.undefined()
};

/// [`run_next`] as a job of its own.
unsafe extern "C" fn job(raw: *mut qjs::JSContext, _: c_int, args: *mut qjs::JSValue) -> qjs::JSValue {
  let Some(live) = NonNull::new(raw) else {
    return qjs::JS_UNDEFINED;
  };
  // SAFETY: the engine passes a live context and the one argument the job was given.
  let (ctx, frame) = unsafe {
    let ctx = Ctx::from_raw(live);
    let frame = Value::from_raw(ctx.clone(), qjs::JS_DupValue(raw, *args));
    (ctx, frame)
  };
  match run_next(&ctx, frame) {
    Ok(()) => qjs::JS_UNDEFINED,
    Err(_) => qjs::JS_EXCEPTION,
  }
}

fn marker<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  let frame = current(ctx);
  let known = with(ctx, |following| following.marker.borrow().clone()).flatten();
  if let Some((of, marker)) = known
    && of == frame
  {
    return Ok(marker);
  }
  let marker = native(ctx, "", 1, std::slice::from_ref(&frame), MARKER)?.into_value();
  with(ctx, |following| following.marker.replace(Some((frame, marker.clone()))));
  Ok(marker)
}

/// `promise.constructor`
const CONSTRUCTOR: Native = |call| {
  let ctx = call.ctx();
  let promise = call.this();
  let is_awaited = call.this_ref().is_promise() && with(ctx, |following| following.is_busy.get()) == Some(false);
  if is_awaited {
    let marker = marker(ctx)?;
    unwatched(ctx, || {
      // SAFETY: live values, which the engine takes references of its own to.
      let told = unsafe {
        let raw = ctx.as_raw().as_ptr();
        let told = qjs::JS_PromiseThen(raw, promise.as_raw(), marker.as_raw(), marker.as_raw());
        Value::from_raw(ctx.clone(), told)
      };
      // SAFETY: only looked at.
      if unsafe { qjs::JS_IsException(told.as_raw()) } {
        return Err(Error::Exception);
      }
      Ok(())
    })?;
  }
  Ok(call.held(0))
};

/// As a data property would take it: the object gets one of its own.
const SET_CONSTRUCTOR: Native = |call| {
  if let Some(object) = call.this().as_object() {
    let given = Property::from(call.arg(0)).writable().enumerable().configurable();
    object.prop("constructor", given)?;
  }
  call.undefined()
};

/// What an object says made it. Whatever reads it to show or compare a promise asks
/// here, since a read by any other way counts as waiting for it.
pub(crate) fn constructor_of<'js>(object: &Object<'js>) -> Result<Value<'js>> {
  unwatched(object.ctx(), || object.get(rquickjs::atom::PredefinedAtom::Constructor))
}

/// What stands behind the getter that is there for the `constructor` of promises.
pub(crate) fn behind<'js>(getter: &Value<'js>) -> Option<Value<'js>> {
  let ctx = getter.ctx();
  let is_ours = with(ctx, |following| following.getter.borrow().as_ref() == Some(getter)) == Some(true);
  if !is_ours {
    return None;
  }
  ctx
    .globals()
    .get::<_, Object<'js>>("Promise")
    .ok()
    .map(Object::into_value)
}

/// Have what the engine does in `body` taken for no `await`.
pub(crate) fn unwatched<R>(ctx: &Ctx<'_>, body: impl FnOnce() -> R) -> R {
  let before = with(ctx, |following| following.is_busy.replace(true)).unwrap_or(false);
  let answer = body();
  with(ctx, |following| following.is_busy.set(before));
  answer
}

fn known<'js>(ctx: &Ctx<'js>, promise: &Value<'js>) -> Option<Value<'js>> {
  let (made, get) = with(ctx, |following| (following.made.clone(), following.get.clone()))?;
  apply(&get, made.as_value(), std::slice::from_ref(promise)).ok()
}

fn remember<'js>(ctx: &Ctx<'js>, promise: &Value<'js>, what: Value<'js>) {
  let made = with(ctx, |following| (following.made.clone(), following.set.clone()));
  if let Some((made, set)) = made
    && apply(&set, made.as_value(), &[promise.clone(), what]).is_err()
  {
    // Out of memory, which the script hears of where it asks for some itself.
    ctx.catch();
  }
}

fn heard<'js>(ctx: &Ctx<'js>, event: qjs::JSPromiseHookType, promise: &Value<'js>) -> Result<()> {
  // SAFETY: a live object, whose address is all that is wanted.
  let address = unsafe { qjs::JS_VALUE_GET_PTR(promise.as_raw()) };
  match event {
    qjs::JSPromiseHookType_JS_PROMISE_HOOK_INIT => {
      with(ctx, |following| following.last.set(address));
      let frame = current(ctx);
      if !frame.is_undefined() {
        remember(ctx, promise, frame);
      }
    },
    qjs::JSPromiseHookType_JS_PROMISE_HOOK_BEFORE => {
      let frame = known(ctx, promise).filter(|known| foreign(known).is_none());
      let outer = match frame.filter(rquickjs::Value::is_array) {
        Some(frame) => {
          let list = Array::new(ctx.clone())?;
          list.set(0, frame.clone())?;
          remember(ctx, promise, list.into_value());
          with(ctx, |following| following.foreign.update(|count| count + 1));
          swap(ctx, frame)
        },
        None => current(ctx),
      };
      with(ctx, |following| following.outer.borrow_mut().push(outer));
    },
    qjs::JSPromiseHookType_JS_PROMISE_HOOK_AFTER => {
      if let Some(outer) = with(ctx, |following| following.outer.borrow_mut().pop()).flatten() {
        swap(ctx, outer);
      }
    },
    // What waits for it is put on the list of jobs right after this.
    _ => {
      let (is_last, count) = with(ctx, |following| {
        let is_last = following.last.replace(null_mut()) == address;
        (is_last, following.foreign.get())
      })
      .unwrap_or((false, 0));
      let frame = if is_last {
        Some(current(ctx))
      } else if count > 0 {
        known(ctx, promise).as_ref().and_then(foreign)
      } else {
        None
      };
      let Some(frame) = frame else { return Ok(()) };
      if !is_last {
        with(ctx, |following| following.foreign.set(count - 1));
      }
      // SAFETY: a live context and value, which the engine takes a reference to.
      let mut raw = frame.as_raw();
      unsafe { qjs::JS_EnqueueJob(ctx.as_raw().as_ptr(), Some(job), 1, &raw mut raw) };
    },
  }
  Ok(())
}

/// The frame of a promise that somebody's own `then` settles.
fn foreign<'js>(known: &Value<'js>) -> Option<Value<'js>> {
  let list = known.as_array()?;
  // A frame holds pairs.
  if list.len() == 1 { list.get(0).ok() } else { None }
}

unsafe extern "C" fn hook(
  raw: *mut qjs::JSContext,
  event: qjs::JSPromiseHookType,
  promise: qjs::JSValue,
  _parent: qjs::JSValue,
  _: *mut std::ffi::c_void,
) {
  let Some(live) = NonNull::new(raw) else { return };
  // SAFETY: the engine passes a live context and promise.
  let (ctx, promise) = unsafe {
    let ctx = Ctx::from_raw(live);
    let promise = Value::from_raw(ctx.clone(), qjs::JS_DupValue(raw, promise));
    (ctx, promise)
  };
  if with(&ctx, |following| following.is_busy.get()) != Some(false) {
    return;
  }
  if unwatched(&ctx, || heard(&ctx, event, &promise)).is_err() {
    // As above: out of memory.
    ctx.catch();
  }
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

const THEN: Native = |call| {
  let ctx = call.ctx();
  let (mut kept, mut refused) = (call.arg(0), call.arg(1));
  let frame = current(ctx);
  if !frame.is_undefined() {
    kept = carry(ctx, kept, &frame)?;
    refused = carry(ctx, refused, &frame)?;
  }
  unwatched(ctx, || apply(&call.held(0), &call.this(), &[kept, refused]))
};

const RESOLVE: Native = |call| {
  let given = [call.arg(0)];
  unwatched(call.ctx(), || apply(&call.held(0), &call.this(), &given))
};

/// Have promises carry frames from here on.
pub(super) fn follow<'js>(ctx: &Ctx<'js>) -> Result<()> {
  if with(ctx, |_| ()).is_some() {
    return Ok(());
  }
  let globals = ctx.globals();
  let class: Object<'js> = globals.get("Promise")?;
  let map: Object<'js> = globals.get("WeakMap")?;
  let methods: Object<'js> = map.get("prototype")?;
  let made: Object<'js> = map
    .into_value()
    .get::<rquickjs::function::Constructor<'js>>()?
    .construct(())?;
  crate::utils::userdata::keep(
    ctx,
    Following {
      marker: RefCell::default(),
      get: methods.get("get")?,
      set: methods.get("set")?,
      made,
      outer: RefCell::default(),
      last: Cell::new(null_mut()),
      foreign: Cell::new(0),
      is_busy: Cell::new(false),
      getter: RefCell::default(),
      runs: Cell::new(false),
      next: RefCell::default(),
    },
  );
  // SAFETY: a live runtime. The hook finds what it needs by the context, and does
  // nothing in one that keeps none of it.
  unsafe {
    let runtime = qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
    qjs::JS_SetPromiseHook(runtime, Some(hook), null_mut());
  }
  let prototype: Object<'js> = class.get("prototype")?;
  let object: Object<'js> = globals.get("Object")?;
  let describe: Function<'js> = object.get("getOwnPropertyDescriptor")?;
  let can_change = |of: &Object<'js>, name: &str| -> Result<bool> {
    let known: Option<Object<'js>> = describe.call((of.clone(), name))?;
    Ok(known.is_some_and(|known| known.get::<_, bool>("configurable").unwrap_or(false)))
  };
  // A realm with frozen intrinsics keeps its own, and carries less.
  if !can_change(&prototype, "then")? || !can_change(&prototype, "constructor")? || !can_change(&class, "resolve")? {
    return Ok(());
  }
  let then = native(ctx, "then", 2, &[prototype.get("then")?], THEN)?;
  prototype.prop("then", Property::from(then).writable().configurable())?;
  let resolve = native(ctx, "resolve", 1, &[class.get("resolve")?], RESOLVE)?;
  class.prop("resolve", Property::from(resolve).writable().configurable())?;
  let held = [class.into_value()];
  let write = Some(SET_CONSTRUCTOR);
  accessor(&prototype, false, "constructor", &held, CONSTRUCTOR, write)?;
  let known: Object<'js> = describe.call((prototype, "constructor"))?;
  let getter = known.get("get")?;
  with(ctx, |following| following.getter.replace(Some(getter)));
  Ok(())
}
