//! Exceptions nothing caught: a throw from a timer callback or from a
//! queued one (`queueMicrotask`, `process.nextTick`).
//!
//! The engine drops both: a timer's throw ends in the timer's own future
//! and a failed job is discarded by the job loop. Each is reported here
//! to the handler the host set for the realm; without one it is logged.
//!
//! Queued callbacks go through `QuickJS`'s own job queue with a C job
//! function rather than through a JS or rquickjs function, so a
//! microtask costs what `Function::defer` did.
//!
//! A promise that is rejected with nobody listening is another; see
//! [`rejections`].

#![allow(unsafe_code)]

pub mod rejections;

use std::ptr::NonNull;
use std::rc::Rc;

use rquickjs::{Ctx, Function, JsLifetime, Value, qjs};

use crate::utils::raw::{Engine, Ref};

/// What a realm does with an exception nothing caught.
pub type Handler = Box<dyn for<'js> Fn(&Ctx<'js>, Value<'js>)>;

struct HandlerUd(Rc<Handler>);

// SAFETY: holds a boxed closure and no JS value, so the unused `'js`
// lifetime can be restated freely.
unsafe impl JsLifetime<'_> for HandlerUd {
  type Changed<'to> = HandlerUd;
}

/// Set the realm's handler, replacing any earlier one.
pub fn set_handler(ctx: &Ctx<'_>, handler: Handler) {
  crate::utils::userdata::keep(ctx, HandlerUd(Rc::new(handler)));
}

/// Whether the script took an exception itself, as Node lets
/// `process.on('uncaughtException')` do. One that its listener throws is not
/// given to it again.
fn heard_by_script<'js>(ctx: &Ctx<'js>, value: &Value<'js>, origin: &str) -> bool {
  // Without the emitter nothing can be listening, and `process` need not be
  // made to find that out.
  let Some(emitters) = crate::node::events::emitter::loaded(ctx) else {
    return false;
  };
  let told = (|| {
    let process = crate::node::process::process_object(ctx)?;
    let emit: Function<'js> = process.get("emit")?;
    let this = || rquickjs::function::This(process.clone());
    let kind = "uncaughtException";
    emit.call::<_, Value<'js>>((this(), "uncaughtExceptionMonitor", value.clone(), origin))?;
    if crate::node::process::is_captured(ctx, value)? {
      return Ok(true);
    }
    if process.get::<_, bool>(HANDLING).unwrap_or(false) || !emitters.listens(&process, kind)? {
      return Ok(false);
    }
    let handling = |on: bool| process.prop(HANDLING, rquickjs::object::Property::from(on).configurable());
    handling(true)?;
    let heard = emit.call::<_, Value<'js>>((this(), kind, value.clone(), origin));
    handling(false)?;
    heard.map(|_| true)
  })();
  told.unwrap_or_else(|error: rquickjs::Error| {
    if let Ok(thrown) = crate::utils::native::caught(ctx, error) {
      tell_host(ctx, thrown);
    }
    true
  })
}

const HANDLING: &str = "_handlingUncaught";

/// Report `value` as uncaught.
pub fn report<'js>(ctx: &Ctx<'js>, value: Value<'js>) {
  report_from(ctx, value, "uncaughtException");
}

/// The same, with where it came from, which a listener is told.
fn report_from<'js>(ctx: &Ctx<'js>, value: Value<'js>, origin: &str) {
  if !heard_by_script(ctx, &value, origin) {
    tell_host(ctx, value);
  }
}

fn tell_host<'js>(ctx: &Ctx<'js>, value: Value<'js>) {
  // Cloned out of the userdata guard first: the handler may run script,
  // and no userdata can be stored while a guard is held.
  let handler = ctx.userdata::<HandlerUd>().map(|handler| Rc::clone(&handler.0));
  if let Some(handler) = handler {
    handler(ctx, value);
  } else {
    tracing::warn!(target: "ferrijs::uncaught", "uncaught exception: {value:?}");
  }
}

/// Report the exception a failed call left pending. Any other failure
/// is not a script's throw and is only logged.
pub fn report_error(ctx: &Ctx<'_>, error: &rquickjs::Error) {
  if error.is_exception() {
    report(ctx, ctx.catch());
  } else {
    tracing::warn!(target: "ferrijs::uncaught", "queued callback failed: {error}");
  }
}

/// A job of the engine's own that failed, for the realm's loop to look at.
#[derive(Clone, Default)]
pub struct FailedJob(std::rc::Rc<(std::cell::Cell<bool>, std::cell::Cell<Option<rquickjs::JobError>>)>);

impl FailedJob {
  /// Take it, if one did since.
  #[inline]
  #[must_use]
  pub fn take(&self) -> Option<rquickjs::JobError> {
    if self.0.0.get() { self.0.1.take() } else { None }
  }
}

struct Failed(FailedJob);

// SAFETY: a job's error is a number, not a value.
#[allow(unsafe_code)]
unsafe impl rquickjs::JsLifetime<'_> for Failed {
  type Changed<'to> = Failed;
}

/// Where [`drain`] puts the job that failed.
#[must_use]
pub fn failed_job(ctx: &Ctx<'_>) -> FailedJob {
  let failed = FailedJob::default();
  crate::utils::userdata::keep(ctx, Failed(failed.clone()));
  failed
}

/// Run what is queued, as after each task.
///
/// What a script throws there has its own report. A job that fails all the same was
/// halted or had no memory left, and whatever awaits it would wait for ever: the
/// realm's loop is told, and ends.
pub fn drain(ctx: &Ctx<'_>) {
  if let Err(failure) = ctx.drain_jobs()
    && !crate::node::process::is_exiting(ctx)
    && let Some(failed) = ctx.userdata::<Failed>()
  {
    let (is_there, job) = &*failed.0.0;
    job.set(Some(failure));
    is_there.set(true);
  }
}

/// Report the exception pending on `ctx`, unless it is the interpreter
/// being halted, which must keep unwinding. Answers the job's result.
///
/// # Safety
///
/// `ctx` is the live context running the job, with an exception pending.
unsafe fn report_pending(ctx: *mut qjs::JSContext) -> qjs::JSValue {
  unsafe {
    let exception = qjs::JS_GetException(ctx);
    if qjs::JS_IsUncatchableError(exception) {
      return qjs::JS_Throw(ctx, exception);
    }
    let reported = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      let ctx = Ctx::from_raw(NonNull::new_unchecked(ctx));
      let value = Value::from_raw(ctx.clone(), exception);
      report(&ctx, value);
    }));
    if reported.is_err() {
      tracing::error!(target: "ferrijs::uncaught", "the uncaught handler panicked");
    }
    qjs::JS_UNDEFINED
  }
}

/// `argv[0](...argv[1..])`, reporting a throw.
unsafe extern "C" fn call_job(ctx: *mut qjs::JSContext, argc: qjs::c_int, argv: *mut qjs::JSValue) -> qjs::JSValue {
  unsafe {
    let result = qjs::JS_Call(ctx, *argv, qjs::JS_UNDEFINED, argc - 1, argv.add(1));
    if qjs::JS_IsException(result) {
      return report_pending(ctx);
    }
    qjs::JS_FreeValue(ctx, result);
    qjs::JS_UNDEFINED
  }
}

/// Queue `callback(...args)` as a microtask whose throw is reported.
///
/// # Errors
///
/// When the engine cannot allocate the job.
pub fn queue<'js>(ctx: &Ctx<'js>, callback: &Function<'js>, args: &[Value<'js>]) -> rquickjs::Result<()> {
  let mut argv = Vec::with_capacity(args.len() + 1);
  argv.push(callback.as_raw());
  argv.extend(args.iter().map(Value::as_raw));
  let count = qjs::c_int::try_from(argv.len()).map_err(|_| rquickjs::Error::Unknown)?;
  // SAFETY: the job queue duplicates every argument it is handed, so the
  // borrowed values outlive nothing here.
  if unsafe { qjs::JS_EnqueueJob(ctx.as_raw().as_ptr(), Some(call_job), count, argv.as_mut_ptr()) } < 0 {
    return Err(rquickjs::Error::Exception);
  }
  Ok(())
}

/// What a [`tick`] runs.
pub(crate) type Tick = for<'a, 'js> fn(&'a Ctx<'js>, &[Ref<'a, 'a>]) -> rquickjs::Result<()>;

/// `body(args)` as a microtask, in the asynchronous context of now, with its
/// throw reported: `process.nextTick` with no function made for it.
pub(crate) fn tick(ctx: &Ctx<'_>, body: Tick, args: &[Ref<'_, '_>]) -> rquickjs::Result<()> {
  const MOST: usize = 6;
  assert!(args.len() <= MOST, "a tick with too many arguments");
  let engine = Engine::new(ctx);
  let frame = crate::node::async_context::frame(ctx);
  #[allow(clippy::cast_precision_loss)] // No address is past 2^53.
  let address = engine.number(body as usize as f64);
  let mut argv = [qjs::JS_UNDEFINED; MOST + 2];
  argv[0] = address.by_ref().raw();
  argv[1] = frame.as_raw();
  for (place, arg) in argv[2..].iter_mut().zip(args) {
    *place = arg.raw();
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // A handful.
  let count = (args.len() + 2) as qjs::c_int;
  // SAFETY: the job queue takes references of its own to every argument.
  if unsafe { qjs::JS_EnqueueJob(engine.raw(), Some(tick_job), count, argv.as_mut_ptr()) } < 0 {
    return Err(rquickjs::Error::Exception);
  }
  Ok(())
}

unsafe extern "C" fn tick_job(raw: *mut qjs::JSContext, argc: qjs::c_int, argv: *mut qjs::JSValue) -> qjs::JSValue {
  let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    // SAFETY: the arguments `tick` queued: the body's address, the frame, and
    // what the body takes. They are alive for the length of the job.
    let (ctx, body, args) = unsafe {
      let ctx = Ctx::from_raw(NonNull::new_unchecked(raw));
      let values = std::slice::from_raw_parts(argv, usize::try_from(argc).unwrap_or(0));
      let mut address = 0.0;
      qjs::JS_ToFloat64(raw, &raw mut address, values[0]);
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // An address, put there whole.
      let body = std::mem::transmute::<usize, Tick>(address as usize);
      (ctx, body, &values[1..])
    };
    let engine = Engine::new(&ctx);
    // SAFETY: as above.
    let borrow = |value: &qjs::JSValue| unsafe { Ref::from_raw(engine, *value) };
    let mut few = [borrow(&qjs::JS_UNDEFINED); 6];
    for (place, value) in few.iter_mut().zip(&args[1..]) {
      *place = borrow(value);
    }
    let frame = borrow(&args[0]);
    let run = || body(&ctx, &few[..args.len() - 1]);
    let done = if frame.is_undefined() {
      run()
    } else {
      crate::node::async_context::within(&ctx, frame.to_value(&ctx), run)
    };
    if let Err(error) = done {
      if !error.is_exception() {
        let _ = rquickjs::CaughtError::from_error(&ctx, error).throw(&ctx);
      }
      return false;
    }
    true
  }));
  match ran {
    Ok(true) => qjs::JS_UNDEFINED,
    // SAFETY: the live context, with the body's exception pending.
    Ok(false) => unsafe { report_pending(raw) },
    Err(_) => {
      tracing::error!(target: "ferrijs::uncaught", "a queued task panicked");
      qjs::JS_UNDEFINED
    },
  }
}
