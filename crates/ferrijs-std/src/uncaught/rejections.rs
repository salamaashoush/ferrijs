//! Promises that were rejected and that nobody listens to, after Node 27's
//! `lib/internal/process/promises.js`.
//!
//! The engine says when a promise is rejected without a listener, and when it gets
//! one after all. In between the script may still be at what it was doing, so what
//! is left is looked at once its microtasks are done. `process` is told first, by
//! `unhandledRejection`; where nobody listens to that either, it is an exception
//! nothing caught, if the host wants to know of such.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rquickjs::atom::PredefinedAtom;
use rquickjs::{Ctx, Function, JsLifetime, Object, Value, qjs};

use crate::node::events::emitter;

struct Rejection<'js> {
  /// Which it is, counting from the first.
  number: u64,
  promise: Value<'js>,
  reason: Value<'js>,
  /// Whether it is that there was no memory left.
  is_spent: bool,
}

#[derive(Default)]
struct Rejections<'js> {
  /// Whether one that nobody listens to is an exception nothing caught.
  fail: bool,
  /// Those nobody was told of yet.
  new: RefCell<Vec<Rejection<'js>>>,
  /// How many there have been.
  count: Cell<u64>,
  /// Those that `process` was told of, while somebody waits for `rejectionHandled`.
  told: RefCell<Vec<Value<'js>>>,
  /// Those among them that got a listener.
  handled: RefCell<Vec<Value<'js>>>,
  is_due: Cell<bool>,
  /// Whether the memory ran out, which is passed on from promise to promise until one
  /// has nobody that listens. There may be some again by then.
  ran_out: Cell<bool>,
}

struct Kept<'js>(Rc<Rejections<'js>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
unsafe impl<'js> JsLifetime<'js> for Kept<'js> {
  type Changed<'to> = Kept<'to>;
}

/// Follow the realm's rejections. With `fail` one that nobody listens to is an
/// exception nothing caught, and without it only `process` hears of it.
pub fn track(ctx: &Ctx<'_>, fail: bool) {
  let rejections = Rejections {
    fail,
    ..Rejections::default()
  };
  crate::utils::userdata::keep(ctx, Kept(Rc::new(rejections)));
  // SAFETY: a live runtime; the function takes nothing but what it is given.
  unsafe {
    let runtime = qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
    qjs::JS_SetHostPromiseRejectionTracker(runtime, Some(changed), std::ptr::null_mut());
  }
}

/// Follow them no more: the realm ends.
pub(crate) fn stop<'js>(ctx: &Ctx<'js>) {
  // SAFETY: a live runtime.
  unsafe {
    let runtime = qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
    qjs::JS_SetHostPromiseRejectionTracker(runtime, None, std::ptr::null_mut());
  }
  let kept = ctx.userdata::<Kept<'js>>().map(|kept| Rc::clone(&kept.0));
  if let Some(kept) = kept {
    drop((kept.new.take(), kept.told.take(), kept.handled.take()));
  }
}

unsafe extern "C" fn changed(
  ctx: *mut qjs::JSContext,
  promise: qjs::JSValue,
  reason: qjs::JSValue,
  is_handled: bool,
  _: *mut std::ffi::c_void,
) {
  let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    let Some(raw) = std::ptr::NonNull::new(ctx) else {
      return;
    };
    // SAFETY: the engine calls with its live context and values it holds on to for
    // as long as the call takes.
    unsafe {
      let ctx = Ctx::from_raw(raw);
      let value = |value| Value::from_raw(ctx.clone(), qjs::JS_DupValue(raw.as_ptr(), value));
      note(&ctx, value(promise), value(reason), is_handled);
    }
  }));
  if done.is_err() {
    tracing::error!(target: "ferrijs::uncaught", "following a rejection panicked");
  }
}

fn note<'js>(ctx: &Ctx<'js>, promise: Value<'js>, reason: Value<'js>, is_handled: bool) {
  let kept = ctx.userdata::<Kept<'js>>().map(|kept| Rc::clone(&kept.0));
  let Some(kept) = kept else {
    return;
  };
  let is_spent = !is_handled && {
    let is_now = is_out_of_memory(&reason);
    kept.ran_out.set(kept.ran_out.get() || is_now);
    is_now || (reason.is_null() && kept.ran_out.get())
  };
  if is_handled {
    let mut new = kept.new.borrow_mut();
    // The last is by far the likeliest: that of an `await` just now.
    if let Some(at) = new.iter().rposition(|one| one.promise == promise) {
      let gone = new.remove(at);
      // What it was the last to hold on to may be rejected as it goes.
      drop(new);
      drop(gone);
      return;
    }
    drop(new);
    let mut told = kept.told.borrow_mut();
    let Some(at) = told.iter().position(|one| *one == promise) else {
      return;
    };
    let gone = told.remove(at);
    drop(told);
    drop(gone);
    kept.handled.borrow_mut().push(promise);
  } else if is_spent || kept.fail || emitter::loaded(ctx).is_some() {
    let number = kept.count.replace(kept.count.get() + 1);
    kept.new.borrow_mut().push(Rejection {
      number,
      promise,
      reason,
      is_spent,
    });
  } else {
    // Without the emitter nobody can be listening.
    return;
  }
  if !kept.is_due.replace(true) {
    let task = ctx.clone();
    ctx.spawn(async move {
      crate::background::turn(&task).await;
      // One that comes from here on is not among these, and has a round of its own.
      kept.is_due.set(false);
      let end = kept.count.get();
      // A binding that is an `async` function takes the promise it was given when
      // it is first polled, which for one called just now is in this round.
      once_more().await;
      crate::background::turn(&task).await;
      tell(&task, &kept, end);
    });
  }
}

/// Whether the engine had no memory left. Nobody waits on purpose for what that broke,
/// so it is an exception nothing caught whether the host asked for such or not.
fn is_out_of_memory(reason: &Value<'_>) -> bool {
  if let Some(error) = reason.as_object().filter(|_| reason.is_error()) {
    let part = |name: PredefinedAtom| error.get::<_, String>(name).unwrap_or_default();
    return part(PredefinedAtom::Message) == "out of memory" && part(PredefinedAtom::Name) == "InternalError";
  }
  // It throws `null` where there is no room for an error either. So may a script, but
  // not with next to nothing left.
  reason.is_null() && {
    let mut usage = std::mem::MaybeUninit::<qjs::JSMemoryUsage>::zeroed();
    // SAFETY: a live runtime, which fills in all of it.
    let usage = unsafe {
      let runtime = qjs::JS_GetRuntime(reason.ctx().as_raw().as_ptr());
      qjs::JS_ComputeMemoryUsage(runtime, usage.as_mut_ptr());
      usage.assume_init()
    };
    usage.malloc_limit > 0 && usage.malloc_limit - usage.malloc_size < usage.malloc_limit / 64
  }
}

/// Let the others that are ready be polled first.
async fn once_more() {
  let mut is_over = false;
  std::future::poll_fn(|cx| {
    if std::mem::replace(&mut is_over, true) {
      return std::task::Poll::Ready(());
    }
    cx.waker().wake_by_ref();
    std::task::Poll::Pending
  })
  .await;
}

fn tell<'js>(ctx: &Ctx<'js>, kept: &Rejections<'js>, end: u64) {
  for promise in kept.handled.take() {
    if let Err(error) = emit(ctx, "rejectionHandled", &[promise]) {
      super::report_error(ctx, &error);
    }
  }
  let due: Vec<_> = {
    let mut new = kept.new.borrow_mut();
    let later = new.iter().position(|one| one.number >= end).unwrap_or(new.len());
    new.drain(..later).collect()
  };
  for Rejection {
    promise,
    reason,
    is_spent,
    ..
  } in due
  {
    match emit(ctx, "unhandledRejection", &[reason.clone(), promise.clone()]) {
      Ok(true) => {},
      Ok(false) if kept.fail || is_spent => {
        let thrown = match crate::node::system_error::blank(ctx, "out of memory") {
          Ok(error) if is_spent => error.into_value(),
          _ => as_error(ctx, reason),
        };
        super::report_from(ctx, thrown, "unhandledRejection");
      },
      Ok(false) => {},
      Err(error) => super::report_error(ctx, &error),
    }
    if listens(ctx, "rejectionHandled").unwrap_or(false) {
      kept.told.borrow_mut().push(promise);
    }
  }
}

fn listens(ctx: &Ctx<'_>, event: &str) -> rquickjs::Result<bool> {
  match emitter::loaded(ctx) {
    Some(emitters) => emitters.listens(&crate::node::process::process_object(ctx)?, event),
    None => Ok(false),
  }
}

/// Tell `process`. Whether anybody listened.
fn emit<'js>(ctx: &Ctx<'js>, event: &str, args: &[Value<'js>]) -> rquickjs::Result<bool> {
  if !listens(ctx, event)? {
    return Ok(false);
  }
  let process = crate::node::process::process_object(ctx)?;
  let emit: Function<'js> = process.get("emit")?;
  let name = rquickjs::String::from_str(ctx.clone(), event)?.into_value();
  let args = [&[name], args].concat();
  crate::utils::native::apply(emit.as_value(), process.as_value(), &args)?;
  Ok(true)
}

/// Why a promise was rejected as something to throw: an error as it is, and one
/// that says so of anything else.
fn as_error<'js>(ctx: &Ctx<'js>, reason: Value<'js>) -> Value<'js> {
  let has_stack = |object: &Object<'js>| {
    object.contains_key("stack").unwrap_or_else(|_| {
      ctx.catch();
      false
    })
  };
  if reason.is_error() || reason.as_object().is_some_and(has_stack) {
    return reason;
  }
  let shown = if let Some(symbol) = reason.as_symbol() {
    let said = symbol
      .description()
      .and_then(|said| crate::node::render::text_of(&said));
    format!(
      "Symbol({})",
      said.ok().filter(|said| said != "undefined").unwrap_or_default()
    )
  } else if reason.is_object() {
    "#<Object>".to_owned()
  } else {
    crate::node::render::text_of(&reason).unwrap_or_default()
  };
  let message = format!(
    "This error originated either by throwing inside of an async function without a catch block, or by rejecting a \
     promise which was not handled with .catch(). The promise rejected with the reason \"{shown}\"."
  );
  let made = crate::node::make_error(ctx, "Error", Some("ERR_UNHANDLED_REJECTION"), &message);
  if let Some(error) = made.as_ref().ok().and_then(Value::as_object) {
    let _ = error.set("name", "UnhandledPromiseRejection");
  }
  made.unwrap_or(reason)
}
