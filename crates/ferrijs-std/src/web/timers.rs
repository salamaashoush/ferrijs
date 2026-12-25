//! `setTimeout` / `setInterval` / `clearTimeout` / `clearInterval` /
//! `setImmediate` / `clearImmediate` / `queueMicrotask` — native, `ctx.spawn`-backed (the
//! timer future lives on the host's VM executor, so callbacks fire
//! between executes and while a script is parked on a host await;
//! dropping the runtime aborts every armed timer).
//!
//! The timer handle is a [`Timeout`] class instance (not a numeric id):
//! it survives REPL-style across evaluations via `globalThis` and
//! `clearTimeout(handle)` cancels through what the two share. Holding the JS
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

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Poll, Waker};
use std::time::Duration;

use rquickjs::atom::PredefinedAtom;
use rquickjs::function::{Func, Rest, This};
use rquickjs::{Class, Ctx, Function, JsLifetime, Value, class::Trace};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::utils::weight::{Charge, SMALL};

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
  waiting: Waiting,
  /// The timers a script has turned into numbers, by that number.
  numbered: Arc<Mutex<BTreeMap<u32, Weak<Handle>>>>,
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

/// What a script's hold on a timer and the timer itself share.
struct Handle {
  told: Notify,
  /// What the script has asked for since the timer last looked.
  requests: AtomicU8,
  /// Whether the timer keeps the realm busy.
  kept: AtomicBool,
  /// Its number, once the script has asked for one.
  number: AtomicU32,
}

const CLEARED: u8 = 1;
const RESTARTED: u8 = 1 << 1;
/// `ref` or `unref`: the timer moves between the realm's two sets of futures.
const MOVED: u8 = 1 << 2;

impl Handle {
  fn new() -> Self {
    Self {
      told: Notify::new(),
      requests: AtomicU8::new(0),
      kept: AtomicBool::new(true),
      number: AtomicU32::new(0),
    }
  }

  fn ask(&self, request: u8) {
    self.requests.fetch_or(request, Ordering::Relaxed);
    self.told.notify_one();
  }

  async fn asked(&self) -> u8 {
    loop {
      self.told.notified().await;
      let requests = self.requests.swap(0, Ordering::Relaxed);
      if requests != 0 {
        return requests;
      }
    }
  }
}

/// The handle `setTimeout` / `setInterval` / `setImmediate` return.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct Timeout {
  #[qjs(skip_trace)]
  handle: Arc<Handle>,
}

#[rquickjs::methods]
impl Timeout {
  /// Keep the realm running until this timer fires, as a new timer does.
  #[qjs(rename = "ref")]
  fn keep(this: This<Class<'_, Self>>) -> Class<'_, Self> {
    this.0.borrow().keep_realm(true);
    this.0
  }

  /// Let the realm finish without waiting for this timer.
  fn unref(this: This<Class<'_, Self>>) -> Class<'_, Self> {
    this.0.borrow().keep_realm(false);
    this.0
  }

  #[qjs(rename = "hasRef")]
  fn has_ref(&self) -> bool {
    self.handle.kept.load(Ordering::Relaxed)
  }

  /// Start the delay again. One that has fired is over: its callback is no
  /// longer held, so unlike Node's it does not come back.
  fn refresh(this: This<Class<'_, Self>>) -> Class<'_, Self> {
    this.0.borrow().handle.ask(RESTARTED);
    this.0
  }

  fn close(this: This<Class<'_, Self>>) -> Class<'_, Self> {
    this.0.borrow().handle.ask(CLEARED);
    this.0
  }

  /// The timer as a number, which `clearTimeout` takes as well.
  #[qjs(rename = PredefinedAtom::SymbolToPrimitive)]
  fn number(&self, ctx: Ctx<'_>) -> u32 {
    let known = self.handle.number.load(Ordering::Relaxed);
    if known != 0 {
      return known;
    }
    let timers = timers_of(&ctx);
    let mut numbered = timers.numbered.lock().unwrap_or_else(PoisonError::into_inner);
    numbered.retain(|_, handle| handle.strong_count() > 0);
    let number = numbered.last_key_value().map_or(1, |(last, _)| last + 1);
    numbered.insert(number, Arc::downgrade(&self.handle));
    self.handle.number.store(number, Ordering::Relaxed);
    number
  }
}

impl Timeout {
  fn keep_realm(&self, keep: bool) {
    if self.handle.kept.swap(keep, Ordering::Relaxed) != keep {
      self.handle.ask(MOVED);
    }
  }
}

/// `clearTimeout(handle?)` / `clearInterval(handle?)` / `clearImmediate(handle?)`,
/// also by the number a handle converts to. Node ignores anything that is no
/// live timer, so the argument is taken as a raw `Value`.
fn clear_timeout(ctx: Ctx<'_>, value: Rest<Value<'_>>) {
  let Some(value) = value.0.first() else {
    return;
  };
  if let Ok(timeout) = Class::<Timeout>::from_value(value) {
    timeout.borrow().handle.ask(CLEARED);
    return;
  }
  let number = match value.as_string() {
    Some(text) => text.to_string().ok().and_then(|text| text.parse().ok()),
    None => value.as_number(),
  };
  let Some(number) = number else {
    return;
  };
  let timers = timers_of(&ctx);
  let numbered = timers.numbered.lock().unwrap_or_else(PoisonError::into_inner);
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // No number of ours is out of range.
  if let Some(handle) = numbered.get(&(number as u32)).and_then(Weak::upgrade) {
    handle.ask(CLEARED);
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

/// Wait for `deadline`. A zero delay is not a timer at all: yielding hands
/// the loop back so the microtask checkpoint runs first (a `setTimeout`
/// is a task, and a task never precedes a promise continuation already
/// queued), and the callback fires on the next pass. Going through
/// tokio's wheel instead would cost the millisecond this whole change
/// exists to remove.
async fn wait(delay: Duration, deadline: Instant) {
  if delay.is_zero() {
    tokio::task::yield_now().await;
  } else {
    tokio::time::sleep_until(deadline).await;
  }
}

/// What armed a timer, with the delay it asked for.
#[derive(Clone, Copy)]
enum Kind {
  Timeout(Option<f64>),
  Interval(Option<f64>),
  Immediate,
}

/// A timer that is waiting.
struct Armed<'js, P> {
  callback: Function<'js>,
  args: Vec<Value<'js>>,
  policy: Option<P>,
  repeats: bool,
  requested: u64,
  /// The nesting level its callback runs at.
  level: u32,
  deadline: Instant,
  handle: Arc<Handle>,
  _counted: Counted,
}

/// How many timers wait, for the memory they take. They are weighed a batch at a time.
#[derive(Clone, Default)]
struct Waiting(Rc<(Cell<usize>, RefCell<Charge>)>);

/// About what one takes beside its callback: its future, and its places in the line and
/// in the clock's wheel.
const WEIGHT: usize = SMALL;
const BATCH: usize = 64;

impl Waiting {
  fn count(&self, ctx: &Ctx<'_>) -> rquickjs::Result<Counted> {
    let (count, charge) = &*self.0;
    let next = count.get() + 1;
    if next.is_multiple_of(BATCH) && charge.borrow().bytes() < next * WEIGHT {
      let more = Charge::of(ctx, next * WEIGHT)?;
      drop(charge.replace(more));
    }
    count.set(next);
    Ok(Counted(self.clone()))
  }
}

struct Counted(Waiting);

impl Drop for Counted {
  fn drop(&mut self) {
    let (count, charge) = &*self.0.0;
    let left = count.get() - 1;
    count.set(left);
    if left.is_multiple_of(BATCH) {
      charge.borrow_mut().shrink(left * WEIGHT);
    }
  }
}

fn schedule<'js, P: CallbackPolicy>(
  ctx: Ctx<'js>,
  callback: Function<'js>,
  kind: Kind,
  args: Vec<Value<'js>>,
) -> rquickjs::Result<Class<'js, Timeout>> {
  let requested = match kind {
    Kind::Timeout(delay) | Kind::Interval(delay) => requested_ms(delay),
    Kind::Immediate => 0,
  };
  let timers = timers_of(&ctx);
  // A timer armed inside a callback is one level below it.
  let level = match kind {
    Kind::Immediate => 0,
    Kind::Timeout(_) | Kind::Interval(_) => timers.nesting.load(Ordering::Relaxed).saturating_add(1),
  };
  let handle = Arc::new(Handle::new());
  let armed = Armed {
    callback,
    args,
    policy: P::capture(&ctx),
    repeats: matches!(kind, Kind::Interval(_)),
    requested,
    level,
    deadline: Instant::now() + clamped(requested, level),
    handle: Arc::clone(&handle),
    _counted: timers.waiting.count(&ctx)?,
  };
  ctx.spawn(armed.run(timers));
  Class::instance(ctx, Timeout { handle })
}

impl<'js, P: CallbackPolicy> Armed<'js, P> {
  /// Wait and fire, until the timer is over or moves to the other set.
  async fn run(mut self, timers: Timers) {
    loop {
      let in_line = timers.turns.enter(self.deadline);
      let delay = clamped(self.requested, self.level);
      // Biased: a timer cleared by one that fired just before it must not
      // fire, however long both have been due.
      let requests = tokio::select! {
        biased;
        requests = self.handle.asked() => requests,
        () = async { wait(delay, self.deadline).await; in_line.first().await; } => 0,
      };
      if requests & CLEARED != 0 {
        return;
      }
      if requests & RESTARTED != 0 {
        self.deadline = Instant::now() + clamped(self.requested, self.level);
      }
      if requests & MOVED != 0 {
        drop(in_line);
        return self.settle(timers);
      }
      if requests != 0 {
        continue;
      }
      if !self.fire(&timers.nesting) || !self.repeats {
        return;
      }
      // An interval deepens a level per repeat, so its delay is recomputed
      // each time round rather than fixed at arm time. The deadline is
      // carried forward instead of restarted after the callback, so the
      // period does not drift by however long the callback took; a
      // callback that overruns its own period skips the ticks it missed
      // rather than firing them back to back.
      self.level = self.level.saturating_add(1);
      let period = clamped(self.requested, self.level);
      self.deadline += period;
      let now = Instant::now();
      if self.deadline <= now {
        self.deadline = now + period;
      }
    }
  }

  /// Go on in the set that `ref` and `unref` say.
  fn settle(self, timers: Timers) {
    let ctx = self.callback.ctx().clone();
    let kept = self.handle.kept.load(Ordering::Relaxed);
    let run: Pin<Box<dyn Future<Output = ()> + 'js>> = Box::pin(self.run(timers));
    if kept {
      ctx.spawn(run);
    } else {
      crate::background::spawn(&ctx, run);
    }
  }

  /// Node passes `setTimeout(cb, ms, ...args)` extras through to every
  /// invocation. Answers whether the timer should keep running. The
  /// nesting level is published for the duration of the call, so a
  /// timer the callback arms sees itself as one level deeper, and is
  /// restored afterwards even when the callback throws.
  fn fire(&self, nesting: &AtomicU32) -> bool {
    let ctx = self.callback.ctx();
    let mut args = rquickjs::function::Args::new(ctx.clone(), self.args.len());
    if args.push_args(self.args.iter().cloned()).is_err() {
      return false;
    }
    let outer = nesting.swap(self.level, Ordering::Relaxed);
    let called: rquickjs::Result<()> = P::enter(ctx, self.policy.as_ref(), || self.callback.call_arg(args));
    nesting.store(outer, Ordering::Relaxed);
    let keep_running = match called {
      Ok(()) => true,
      Err(error) => {
        crate::uncaught::report_error(ctx, &error);
        false
      },
    };
    // The microtask checkpoint after a task: what this callback queued
    // runs before the next timer. A job that throws has its own report.
    crate::uncaught::drain(ctx);
    keep_running
  }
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
  crate::utils::userdata::keep(ctx, Timers::default());
  globals.set("setTimeout", Func::from(set_timeout::<P>))?;
  globals.set("clearTimeout", Func::from(clear_timeout))?;
  globals.set("setInterval", Func::from(set_interval::<P>))?;
  globals.set("clearInterval", Func::from(clear_timeout))?;
  globals.set("setImmediate", Func::from(set_immediate::<P>))?;
  globals.set("clearImmediate", Func::from(clear_timeout))?;
  // The job queue drains outside whatever bracket the registrar ran in,
  // so a microtask it queued must carry the policy with it (same rule as
  // `setTimeout` / `setImmediate`).
  // Defined rather than set: the engine has one of its own, which is hidden.
  let queue = rquickjs::object::Property::from(Func::from(queue_microtask::<P>));
  globals.prop("queueMicrotask", queue.writable().enumerable().configurable())?;
  Ok(())
}
