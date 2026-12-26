//! `node:worker_threads`, as the main thread of a program without workers sees it.
//!
//! Libraries ask it which thread they are on, and keep objects of theirs from being
//! cloned or transferred. A realm is one thread with one policy, so making a `Worker`
//! is refused: `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`.

use rquickjs::atom::PredefinedAtom;
use rquickjs::function::{Constructor, This};
use rquickjs::{Ctx, Function, JsLifetime, Object, Result, Value};

use super::bundled::bundled_module;
use super::{check, coded, unavailable};
use crate::utils::native::{Call, Native, class, methods, native};
use crate::web::messaging;

/// What was marked, weakly.
#[derive(JsLifetime)]
struct Marks<'js> {
  uncloneable: Object<'js>,
  untransferable: Object<'js>,
  add: Function<'js>,
  has: Function<'js>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
  Uncloneable,
  Untransferable,
}

type Set<'js> = (Object<'js>, Function<'js>, Function<'js>);

fn marks<'js>(ctx: &Ctx<'js>, mark: Mark) -> Option<Set<'js>> {
  let marks = ctx.userdata::<Marks<'js>>()?;
  let set = match mark {
    Mark::Uncloneable => &marks.uncloneable,
    Mark::Untransferable => &marks.untransferable,
  };
  Some((set.clone(), marks.add.clone(), marks.has.clone()))
}

/// Tells whether an object was marked, in a realm where any was.
pub(crate) struct Marked<'js>(Object<'js>, Function<'js>);

impl<'js> Marked<'js> {
  pub(crate) fn of(ctx: &Ctx<'js>, mark: Mark) -> Option<Self> {
    marks(ctx, mark).map(|(set, _, has)| Self(set, has))
  }

  pub(crate) fn has(&self, value: &Value<'js>) -> Result<bool> {
    self.1.call((This(self.0.clone()), value.clone()))
  }
}

fn put<'js>(call: &Call<'_, 'js>, mark: Mark) -> Result<Value<'js>> {
  let (ctx, given) = (call.ctx(), call.arg(0));
  if !given.is_object() {
    return call.undefined();
  }
  if ctx.userdata::<Marks<'js>>().is_none() {
    let class: Constructor<'js> = ctx.globals().get("WeakSet")?;
    let prototype: Object<'js> = class.get(PredefinedAtom::Prototype)?;
    let made = Marks {
      uncloneable: class.construct(())?,
      untransferable: class.construct(())?,
      add: prototype.get("add")?,
      has: prototype.get("has")?,
    };
    crate::utils::userdata::keep(ctx, made);
  }
  if let Some((set, add, _)) = marks(ctx, mark) {
    add.call::<_, ()>((This(set), given))?;
  }
  call.undefined()
}

const MEMBERS: &[(&str, i32, Native)] = &[
  // An array, a buffer and a view of one are cloned all the same, as in Node.
  ("markAsUncloneable", 1, |call| put(&call, Mark::Uncloneable)),
  ("markAsUntransferable", 1, |call| put(&call, Mark::Untransferable)),
  ("isMarkedAsUntransferable", 1, |call| {
    let marked = match Marked::of(call.ctx(), Mark::Untransferable) {
      Some(marked) => marked.has(&call.arg(0))?,
      None => false,
    };
    call.answer(marked)
  }),
  ("moveMessagePortToContext", 0, |call| {
    Err(unavailable(call.ctx(), "moveMessagePortToContext"))
  }),
  ("receiveMessageOnPort", 1, |call| {
    let Some(message) = messaging::take(&call.arg(0))? else {
      return call.undefined();
    };
    let answer = Object::new(call.ctx().clone())?;
    answer.set("message", message)?;
    call.answer(answer)
  }),
  ("postMessageToThread", 4, |call| {
    let same = call.arg(0).as_number() == Some(0.0);
    let (code, message) = if same {
      (
        "ERR_WORKER_MESSAGING_SAME_THREAD",
        "Cannot sent a message to the same thread",
      )
    } else {
      (
        "ERR_WORKER_MESSAGING_FAILED",
        "Cannot find the destination thread or listener",
      )
    };
    let (promise, _, reject) = call.ctx().promise()?;
    reject.call::<_, ()>((super::make_error(call.ctx(), "Error", Some(code), message)?,))?;
    call.answer(promise)
  }),
];

fn make_worker<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  call.needs_new("Worker")?;
  let (ctx, file) = (call.ctx(), call.arg(0));
  if !file.is_string() && !file.is_object() {
    let expected = "of type string or an instance of URL";
    return Err(check::invalid_type(ctx, "filename", expected, &file));
  }
  Err(unavailable(ctx, "Worker"))
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let (globals, exports) = (ctx.globals(), Object::new(ctx.clone())?);
  let null = || Value::new_null(ctx.clone());
  exports.set("isInternalThread", false)?;
  exports.set("isMainThread", true)?;
  for name in ["MessagePort", "MessageChannel"] {
    exports.set(name, globals.get::<_, Value<'js>>(name)?)?;
  }
  methods(&exports, true, MEMBERS)?;
  exports.set("resourceLimits", Object::new(ctx.clone())?)?;
  let symbol: Object<'js> = globals.get("Symbol")?;
  let shared: Function<'js> = symbol.get("for")?;
  exports.set(
    "SHARE_ENV",
    shared.call::<_, Value<'js>>(("nodejs.worker_threads.SHARE_ENV",))?,
  )?;
  exports.set("threadId", 0)?;
  exports.set("threadName", "")?;
  let events = super::events::namespace(ctx)?;
  let emitter: Object<'js> = events.get("EventEmitter")?;
  let base: Object<'js> = emitter.get(PredefinedAtom::Prototype)?;
  let prototype = Object::new_proto(ctx.clone(), Some(&base))?;
  let worker = class(ctx, "Worker", 1, &prototype, &[], make_worker)?;
  worker.set_prototype(Some(&emitter))?;
  exports.set("Worker", worker)?;
  exports.set("parentPort", null())?;
  exports.set("workerData", null())?;
  let map: Object<'js> = globals.get::<_, Constructor<'js>>("Map")?.construct(())?;
  for (name, length, body) in ENVIRONMENT {
    exports.set(*name, native(ctx, name, *length, &[map.clone().into_value()], *body)?)?;
  }
  Ok(exports)
}

/// What a program shares with the workers it makes, which here is with itself.
const ENVIRONMENT: &[(&str, i32, Native)] = &[
  ("setEnvironmentData", 2, |call| {
    let (map, value): (Object<'_>, _) = (call.held_as(0)?, call.arg(1));
    if value.is_undefined() {
      let delete: Function<'_> = map.get("delete")?;
      delete.call::<_, ()>((This(map), call.arg(0)))?;
    } else {
      let set: Function<'_> = map.get("set")?;
      set.call::<_, ()>((This(map), call.arg(0), value))?;
    }
    call.undefined()
  }),
  ("getEnvironmentData", 1, |call| {
    let map: Object<'_> = call.held_as(0)?;
    let get: Function<'_> = map.get("get")?;
    get.call((This(map), call.arg(0)))
  }),
];

pub(crate) fn not_a_port(ctx: &Ctx<'_>) -> rquickjs::Error {
  let message = "The \"port\" argument must be a MessagePort instance";
  coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", message)
}

bundled_module!(
  /// `import { isMainThread } from 'node:worker_threads'`.
  WorkerThreadsModule,
  build,
  [
    "isInternalThread",
    "isMainThread",
    "MessagePort",
    "MessageChannel",
    "markAsUncloneable",
    "markAsUntransferable",
    "isMarkedAsUntransferable",
    "moveMessagePortToContext",
    "receiveMessageOnPort",
    "resourceLimits",
    "postMessageToThread",
    "threadId",
    "threadName",
    "SHARE_ENV",
    "Worker",
    "parentPort",
    "workerData",
    "setEnvironmentData",
    "getEnvironmentData"
  ]
);
