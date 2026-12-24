//! `setTimeout` / `setInterval` / `clearTimeout` / `clearInterval` /
//! `setImmediate` / `clearImmediate` / `queueMicrotask` — native, `ctx.spawn`-backed (the
//! timer future lives on the host's VM executor, so callbacks fire
//! between executes and while a script is parked on a host await;
//! dropping the runtime aborts every armed timer).
//!
//! The timer handle is a [`Timeout`] class instance (not a numeric id):
//! it survives REPL-style across evaluations via `globalThis` and
//! `clearTimeout(handle)` cancels through its `Notify`. Holding the JS
//! callback inside the spawned future is the sanctioned
//! executor-owned-future shape (same as `AbortSignal.timeout`) — the
//! future is dropped with the runtime, never stored in a traced JS field.
//!
//! The delay follows the HTML spec rather than Node. A `setTimeout(fn,
//! 0)` runs on the next turn of the event loop, after the microtask
//! checkpoint, instead of waiting out Node's unconditional one
//! millisecond -- for a script that polls with `await sleep(0)` that is
//! the difference between microseconds and milliseconds per turn. What
//! keeps that from starving the loop is the spec's own guard, the timer
//! NESTING LEVEL: a timeout armed from inside a timer callback is one
//! level deeper than the callback's own, and past level five a delay
//! under 4ms is raised to 4ms. `setInterval` deepens a level per
//! repeat, so a zero-delay interval free-runs a few times and then
//! settles at 4ms, which is what a browser does.
//!
//! A host with ambient per-callback state (a capability grant, a request
//! scope) supplies it as a [`CallbackPolicy`]: it is captured when the
//! timer is armed and re-entered when the callback fires, so a callback
//! registered under a restriction keeps it instead of falling back to
//! whatever the resting state happens to be. Hosts without such state
//! install [`NoPolicy`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::time::Duration;

use rquickjs::function::{Func, Rest};
use rquickjs::{Class, Ctx, Function, JsLifetime, Value, class::Trace};
use tokio::sync::Notify;
use tokio::time::Instant;

/// Past this nesting depth the HTML spec raises a sub-4ms delay to 4ms.
/// It is what stops `setTimeout(f, 0)` recursion from spinning the loop
/// now that the first level really does fire on the next turn.
const MAX_FREE_NESTING: u32 = 5;

/// What the realm's timers share: the HTML nesting level currently in force
/// (zero outside any timer callback, and the firing timer's own level inside
/// one) and the order they fire in.
///
/// Kept as realm userdata rather than captured by the arming closures,
/// because `setTimeout` has to be a named generic function: an inline
/// closure gives `Ctx`, the callback and the returned handle three
/// separate `'js` lifetimes, and the handle is invariant over its own.
#[derive(Clone, Default)]
struct Timers {
  nesting: Arc<AtomicU32>,
  turns: Turns,
}

// SAFETY: owns only counters and wakers; no borrowed JS values, so
// restating the unused `'js` lifetime is sound.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Timers {
  type Changed<'to> = Timers;
}

/// The realm's timers, or a detached set for a realm whose host installed
/// the functions without it.
fn timers_of(ctx: &Ctx<'_>) -> Timers {
  ctx
    .userdata::<Timers>()
    .map_or_else(Timers::default, |timers| timers.clone())
}

type Turn = (Instant, u64);

/// The order timers fire in: by deadline, then by when they were set.
///
/// Each timer is a future of its own and the executor promises no order
/// between futures that are ready together (it polls the newest first), so
/// one that is due waits here for every timer due before it.
#[derive(Clone, Default)]
struct Turns {
  waiting: Arc<Mutex<BTreeMap<Turn, Option<Waker>>>>,
  armed: Arc<AtomicU64>,
}

impl Turns {
  fn lock(&self) -> MutexGuard<'_, BTreeMap<Turn, Option<Waker>>> {
    self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
  }

  fn enter(&self, deadline: Instant) -> InLine<'_> {
    let turn = (deadline, self.armed.fetch_add(1, Ordering::Relaxed));
    self.lock().insert(turn, None);
    InLine { turns: self, turn }
  }
}

/// A timer's place among the others, given up when it has fired or was
/// cleared.
struct InLine<'a> {
  turns: &'a Turns,
  turn: Turn,
}

impl InLine<'_> {
  /// Wait for every timer due before this one, which is itself due.
  async fn first(&self) {
    std::future::poll_fn(|cx| {
      let mut waiting = self.turns.lock();
      if waiting.first_key_value().is_none_or(|(turn, _)| *turn == self.turn) {
        return Poll::Ready(());
      }
      waiting.insert(self.turn, Some(cx.waker().clone()));
      Poll::Pending
    })
    .await;
  }
}

impl Drop for InLine<'_> {
  fn drop(&mut self) {
    let next = {
      let mut waiting = self.turns.lock();
      waiting.remove(&self.turn);
      waiting.first_entry().and_then(|mut next| next.get_mut().take())
    };
    if let Some(next) = next {
      next.wake();
    }
  }
}

/// Ambient host state that a scheduled callback must run under.
pub trait CallbackPolicy: Clone + 'static {
  /// The state in force right now, if any.
  fn capture(ctx: &Ctx<'_>) -> Option<Self>
  where
    Self: Sized;

  /// Run `f` with `policy` in force, restoring the caller's state after.
  fn enter<R>(ctx: &Ctx<'_>, policy: Option<&Self>, f: impl FnOnce() -> R) -> R
  where
    Self: Sized;
}

/// For hosts with no ambient callback state: callbacks run as they are.
#[derive(Clone, Copy)]
pub struct NoPolicy;

impl CallbackPolicy for NoPolicy {
  fn capture(_ctx: &Ctx<'_>) -> Option<Self> {
    None
  }

  fn enter<R>(_ctx: &Ctx<'_>, _policy: Option<&Self>, f: impl FnOnce() -> R) -> R {
    f()
  }
}

/// Opaque timer handle returned by `setTimeout` / `setInterval`.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct Timeout {
  #[qjs(skip_trace)]
  abort: Arc<Notify>,
}

/// `clearTimeout(handle?)` / `clearInterval(handle?)` / `clearImmediate(handle?)`. Node ignores
/// `undefined`, `null`, numbers, foreign objects — anything that is not
/// a live timer handle — so the argument is taken as a raw `Value` and
/// only acted on when it is actually a [`Timeout`].
fn clear_timeout(value: Rest<Value<'_>>) {
  if let Some(v) = value.0.first()
    && let Ok(timeout) = Class::<Timeout>::from_value(v)
  {
    timeout.borrow().abort.notify_one();
  }
}

/// The delay a script asked for, in whole milliseconds. A negative,
/// NaN or out-of-range value is zero, which the spec treats as "as soon
/// as the loop gets to it".
fn requested_ms(msec: Option<f64>) -> u64 {
  match msec {
    Some(ms) if ms.is_finite() && ms >= 1.0 && ms < f64::from(i32::MAX) => ms as u64,
    _ => 0,
  }
}

/// The spec's clamp: past [`MAX_FREE_NESTING`], anything under 4ms
/// becomes 4ms.
fn clamped(requested: u64, level: u32) -> Duration {
  if level > MAX_FREE_NESTING && requested < 4 {
    Duration::from_millis(4)
  } else {
    Duration::from_millis(requested)
  }
}

/// Wait out `delay`. A zero delay is not a timer at all: yielding hands
/// the loop back so the microtask checkpoint runs first (a `setTimeout`
/// is a task, and a task never precedes a promise continuation already
/// queued), and the callback fires on the next pass. Going through
/// tokio's wheel instead would cost the millisecond this whole change
/// exists to remove.
async fn wait(delay: Duration) {
  if delay.is_zero() {
    tokio::task::yield_now().await;
  } else {
    tokio::time::sleep(delay).await;
  }
}

/// What armed a timer, with the delay it asked for.
#[derive(Clone, Copy)]
enum Kind {
  Timeout(Option<f64>),
  Interval(Option<f64>),
  Immediate,
}

fn schedule<'js, P: CallbackPolicy>(
  ctx: Ctx<'js>,
  cb: Function<'js>,
  kind: Kind,
  args: Vec<Value<'js>>,
) -> rquickjs::Result<Class<'js, Timeout>> {
  let requested = match kind {
    Kind::Timeout(delay) | Kind::Interval(delay) => requested_ms(delay),
    Kind::Immediate => 0,
  };
  let Timers { nesting, turns } = timers_of(&ctx);
  // A timer armed inside a callback is one level below it.
  let level = match kind {
    Kind::Immediate => 0,
    Kind::Timeout(_) | Kind::Interval(_) => nesting.load(Ordering::Relaxed).saturating_add(1),
  };

  let abort = Arc::new(Notify::new());
  let abort_ref = abort.clone();
  let policy = P::capture(&ctx);
  let armed_at = Instant::now();

  ctx.spawn(async move {
    // Node passes `setTimeout(cb, ms, ...args)` extras through to every
    // invocation. Answers whether the timer should keep running. The
    // nesting level is published for the duration of the call, so a
    // timer the callback arms sees itself as one level deeper, and is
    // restored afterwards even when the callback throws.
    let fire = |level: u32| {
      let mut call_args = rquickjs::function::Args::new(cb.ctx().clone(), args.len());
      if call_args.push_args(args.iter().cloned()).is_err() {
        return false;
      }
      let outer = nesting.swap(level, Ordering::Relaxed);
      let res: rquickjs::Result<()> = P::enter(cb.ctx(), policy.as_ref(), || cb.call_arg(call_args));
      nesting.store(outer, Ordering::Relaxed);
      let keep_running = match res {
        Ok(()) => true,
        Err(error) => {
          crate::uncaught::report_error(cb.ctx(), &error);
          false
        },
      };
      // The microtask checkpoint after a task: what this callback queued
      // runs before the next timer. A job that throws has its own report.
      let _ = cb.ctx().drain_jobs();
      keep_running
    };

    // Biased: a timer cleared by one that fired just before it must not
    // fire, however long both have been due.
    if !matches!(kind, Kind::Interval(_)) {
      let delay = clamped(requested, level);
      let in_line = turns.enter(armed_at + delay);
      tokio::select! {
        biased;
        () = abort_ref.notified() => {},
        () = async { wait(delay).await; in_line.first().await; } => { fire(level); },
      }
      return;
    }

    // An interval deepens a level per repeat, so its delay is recomputed
    // each time round rather than fixed at arm time. The deadline is
    // carried forward instead of restarted after the callback, so the
    // period does not drift by however long the callback took; a
    // callback that overruns its own period skips the ticks it missed
    // rather than firing them back to back.
    let mut level = level;
    let mut next = armed_at + clamped(requested, level);
    loop {
      let in_line = turns.enter(next);
      let delay = next.saturating_duration_since(Instant::now());
      let aborted = tokio::select! {
        biased;
        () = abort_ref.notified() => true,
        () = async { wait(delay).await; in_line.first().await; } => false,
      };
      if aborted || !fire(level) {
        break;
      }
      drop(in_line);
      level = level.saturating_add(1);
      let period = clamped(requested, level);
      next += period;
      let now = Instant::now();
      if next <= now {
        next = now + period;
      }
    }
  });

  Class::instance(ctx, Timeout { abort })
}

fn set_timeout<'js, P: CallbackPolicy>(
  ctx: Ctx<'js>,
  cb: Function<'js>,
  rest: Rest<Value<'js>>,
) -> rquickjs::Result<Class<'js, Timeout>> {
  let (msec, args) = split_delay_args(rest.0);
  schedule::<P>(ctx, cb, Kind::Timeout(msec), args)
}

fn set_interval<'js, P: CallbackPolicy>(
  ctx: Ctx<'js>,
  cb: Function<'js>,
  rest: Rest<Value<'js>>,
) -> rquickjs::Result<Class<'js, Timeout>> {
  let (msec, args) = split_delay_args(rest.0);
  schedule::<P>(ctx, cb, Kind::Interval(msec), args)
}

/// Split `(delay?, ...args)` off the rest parameters, coercing the
/// delay to a number the way JS timers do (`undefined`/non-numeric ⇒ 0).
fn split_delay_args(mut rest: Vec<Value<'_>>) -> (Option<f64>, Vec<Value<'_>>) {
  if rest.is_empty() {
    return (None, rest);
  }
  let delay = rest.remove(0);
  (delay.as_number(), rest)
}

/// `setImmediate(cb, ...args)`: the loop's next turn, after the microtasks
/// and with timers and I/O able to come between two of them. The nesting
/// clamp is not for it, since yielding is what a script calls it to do.
fn set_immediate<'js, P: CallbackPolicy>(
  ctx: Ctx<'js>,
  cb: Function<'js>,
  rest: Rest<Value<'js>>,
) -> rquickjs::Result<Class<'js, Timeout>> {
  schedule::<P>(ctx, cb, Kind::Immediate, rest.0)
}

/// Call the deferred callback (args[0]) with the rest of the args, under
/// `policy`, reporting a throw.
fn deferred_call<P: CallbackPolicy>(policy: Option<&P>, args: &[Value<'_>]) {
  let Some(inner) = args.first().and_then(|v| v.as_function().cloned()) else {
    return;
  };
  let ctx = inner.ctx().clone();
  let mut call_args = rquickjs::function::Args::new(ctx.clone(), args.len().saturating_sub(1));
  let called = call_args
    .push_args(args.iter().skip(1).cloned())
    .and_then(|()| P::enter(&ctx, policy, || inner.call_arg::<()>(call_args)));
  if let Err(error) = called {
    crate::uncaught::report_error(&ctx, &error);
  }
}

/// WHATWG `queueMicrotask(cb)`. A named generic fn so `Ctx`, the
/// callback, and the wrapper share one `'js` (an inline closure would
/// give each its own lifetime).
fn queue_microtask<'js, P: CallbackPolicy>(ctx: Ctx<'js>, cb: Function<'js>) -> rquickjs::Result<()> {
  match P::capture(&ctx) {
    None => crate::uncaught::queue(&ctx, &cb, &[]),
    Some(policy) => {
      let policy = Some(policy);
      let wrapper = Function::new(ctx.clone(), move |args: Rest<Value<'_>>| {
        deferred_call::<P>(policy.as_ref(), &args.0);
      })?;
      wrapper.defer((cb,))
    },
  }
}

/// Install the timer globals, carrying `P` from registration to callback.
///
/// # Errors
///
/// Propagates the global writes.
pub fn install<P: CallbackPolicy>(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  let globals = ctx.globals();
  // One set per realm, shared by both arming functions: a `setInterval`
  // armed inside a `setTimeout` callback is nested too, and takes its turn
  // among the timeouts.
  let _ = ctx.store_userdata(Timers::default());
  globals.set("setTimeout", Func::from(set_timeout::<P>))?;
  globals.set("clearTimeout", Func::from(clear_timeout))?;
  globals.set("setInterval", Func::from(set_interval::<P>))?;
  globals.set("clearInterval", Func::from(clear_timeout))?;
  globals.set("setImmediate", Func::from(set_immediate::<P>))?;
  globals.set("clearImmediate", Func::from(clear_timeout))?;
  // The job queue drains outside whatever bracket the registrar ran in,
  // so a microtask it queued must carry the policy with it (same rule as
  // `setTimeout` / `setImmediate`).
  globals.set("queueMicrotask", Func::from(queue_microtask::<P>))?;
  Ok(())
}
