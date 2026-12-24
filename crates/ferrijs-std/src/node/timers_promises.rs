//! `node:timers/promises`, over the realm's own timers.

use std::collections::VecDeque;

use rquickjs::atom::PredefinedAtom;
use rquickjs::class::Trace;
use rquickjs::{Array, Class, Ctx, Function, JsLifetime, Object, Promise, Result, Value};

use super::check;
use crate::events::event_target::follow_abort;
use crate::utils::native::{Call, Native, apply, caught, class, methods, native};

/// The options all three take: what may cut the wait short, and whether it
/// keeps the realm.
struct Wait<'js> {
  signal: Option<Object<'js>>,
  keeps: bool,
}

fn wait<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<Wait<'js>> {
  let mut wait = Wait {
    signal: None,
    keeps: true,
  };
  if let Some(options) = check::options(ctx, given, "options")? {
    wait.signal = check::abort_signal(ctx, &options.get("signal")?, "options.signal")?;
    let keeps: Value<'js> = options.get("ref")?;
    if !keeps.is_undefined() {
      wait.keeps = check::boolean(ctx, &keeps, "options.ref")?;
    }
  }
  if check::is_aborted(wait.signal.as_ref())? {
    return Err(ctx.throw(check::abort_error(ctx, wait.signal.as_ref())?));
  }
  Ok(wait)
}

fn delay<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<()> {
  if given.is_undefined() || given.is_number() {
    return Ok(());
  }
  Err(check::invalid_type(ctx, "delay", "of type number", given))
}

fn global<'js>(ctx: &Ctx<'js>, name: &str, args: &[Value<'js>]) -> Result<Value<'js>> {
  let nothing = Value::new_undefined(ctx.clone());
  apply(&ctx.globals().get(name)?, &nothing, args)
}

fn call_method<'js>(object: &Object<'js>, name: &str, args: &[Value<'js>]) -> Result<Value<'js>> {
  apply(&object.get(name)?, object.as_value(), args)
}

/// A promise for whatever `body` gives, or for what it throws.
fn promised<'js>(ctx: &Ctx<'js>, body: impl FnOnce(Function<'js>, Function<'js>) -> Result<()>) -> Result<Value<'js>> {
  let (promise, resolve, reject) = Promise::new(ctx)?;
  if let Err(error) = body(resolve, reject.clone()) {
    reject.call::<_, ()>((caught(ctx, error)?,))?;
  }
  Ok(promise.into_value())
}

/// One wait: `arm` and `clear` name the timer's functions, and `delay` is what
/// goes between the callback and its value.
fn once<'js>(
  ctx: &Ctx<'js>,
  arm: &str,
  clear: &'static str,
  delay: Option<Value<'js>>,
  value: Value<'js>,
  options: &Value<'js>,
) -> Result<Value<'js>> {
  let after = delay;
  promised(ctx, |resolve, reject| {
    if let Some(after) = &after {
      self::delay(ctx, after)?;
    }
    let wait = wait(ctx, options)?;
    // The timer, and what listens for the abort: whichever comes first ends
    // the other.
    let state = Array::new(ctx.clone())?;
    let mut callback = resolve.clone().into_value();
    if let Some(signal) = &wait.signal {
      let signal = signal.clone().into_value();
      let held = [state.clone().into_value(), signal.clone(), resolve.into_value()];
      callback = native(ctx, "", 1, &held, |call| {
        let state: Array<'_> = call.held_as(0)?;
        follow_abort(&call.held_as(1)?, &state.get(1)?, false)?;
        call.held_as::<Function<'_>>(2)?.call((call.arg(0),))
      })?
      .into_value();
      let clear = rquickjs::String::from_str(ctx.clone(), clear)?.into_value();
      let held = [state.clone().into_value(), signal, reject.into_value(), clear];
      let stop = native(ctx, "", 0, &held, |call| {
        let (state, signal): (Array<'_>, Object<'_>) = (call.held_as(0)?, call.held_as(1)?);
        global(call.ctx(), &call.held_as::<String>(3)?, &[state.get(0)?])?;
        follow_abort(&signal, &state.get(1)?, false)?;
        let reject: Function<'_> = call.held_as(2)?;
        reject.call((check::abort_error(call.ctx(), Some(&signal))?,))
      })?;
      state.set(1, stop)?;
    }
    let mut args = vec![callback];
    args.extend(after);
    args.push(value);
    let timer = global(ctx, arm, &args)?;
    state.set(0, timer.clone())?;
    if !wait.keeps
      && let Some(timer) = timer.as_object()
    {
      call_method(timer, "unref", &[])?;
    }
    if let Some(signal) = &wait.signal {
      follow_abort(signal, &state.get(1)?, true)?;
    }
    Ok(())
  })
}

/// The state of a `setInterval` iterator.
#[rquickjs::class]
#[derive(Trace)]
struct Ticks<'js> {
  /// The delay, the value and the options, until the first `next` starts it.
  given: Option<(Value<'js>, Value<'js>, Value<'js>)>,
  value: Value<'js>,
  timer: Option<Value<'js>>,
  signal: Option<Object<'js>>,
  stop: Option<Value<'js>>,
  /// Ticks nobody has taken yet, so that a slow consumer misses none.
  due: u32,
  waiting: VecDeque<(Function<'js>, Function<'js>)>,
  over: bool,
}

// SAFETY: every value in it belongs to the context of the class it is in;
// `Changed` only renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Ticks<'js> {
  type Changed<'to> = Ticks<'to>;
}

fn result<'js>(ctx: &Ctx<'js>, value: Value<'js>, done: bool) -> Result<Value<'js>> {
  let result = Object::new(ctx.clone())?;
  result.set("value", value)?;
  result.set("done", done)?;
  Ok(result.into_value())
}

/// Stop the timer, and tell whoever waits that there is no more.
fn end<'js>(ctx: &Ctx<'js>, ticks: &Class<'js, Ticks<'js>>, error: Option<Value<'js>>) -> Result<()> {
  let (timer, signal, stop, waiting) = {
    let mut ticks = ticks.borrow_mut();
    ticks.over = true;
    ticks.given = None;
    (
      ticks.timer.take(),
      ticks.signal.take(),
      ticks.stop.take(),
      std::mem::take(&mut ticks.waiting),
    )
  };
  if let Some(timer) = timer {
    global(ctx, "clearInterval", &[timer])?;
  }
  if let (Some(signal), Some(stop)) = (signal, stop) {
    follow_abort(&signal, &stop, false)?;
  }
  let mut error = error;
  for (resolve, reject) in waiting {
    match error.take() {
      Some(error) => reject.call::<_, ()>((error,))?,
      None => resolve.call::<_, ()>((result(ctx, Value::new_undefined(ctx.clone()), true)?,))?,
    }
  }
  Ok(())
}

fn begin<'js>(ctx: &Ctx<'js>, ticks: &Class<'js, Ticks<'js>>) -> Result<()> {
  let given = ticks.borrow_mut().given.take();
  let Some((after, value, options)) = given else {
    return Ok(());
  };
  delay(ctx, &after)?;
  let wait = wait(ctx, &options)?;
  let held = [ticks.clone().into_value()];
  let tick = native(ctx, "", 0, &held, |call| {
    let ticks: Class<'_, Ticks<'_>> = call.held_as(0)?;
    let next = {
      let mut ticks = ticks.borrow_mut();
      let next = ticks.waiting.pop_front();
      ticks.due += u32::from(next.is_none());
      next.map(|(resolve, _)| (resolve, ticks.value.clone()))
    };
    if let Some((resolve, value)) = next {
      resolve.call::<_, ()>((result(call.ctx(), value, false)?,))?;
    }
    call.undefined()
  })?;
  let timer = global(ctx, "setInterval", &[tick.into_value(), after])?;
  if !wait.keeps
    && let Some(timer) = timer.as_object()
  {
    call_method(timer, "unref", &[])?;
  }
  let stop = native(ctx, "", 0, &held, |call| {
    let ticks: Class<'_, Ticks<'_>> = call.held_as(0)?;
    // One that is not waited for hears of it at its next `next`.
    if !ticks.borrow().waiting.is_empty() {
      let signal = ticks.borrow().signal.clone();
      let error = check::abort_error(call.ctx(), signal.as_ref())?;
      end(call.ctx(), &ticks, Some(error))?;
    }
    call.undefined()
  })?
  .into_value();
  if let Some(signal) = &wait.signal {
    follow_abort(signal, &stop, true)?;
  }
  let mut ticks = ticks.borrow_mut();
  ticks.value = value;
  ticks.timer = Some(timer);
  ticks.signal = wait.signal;
  ticks.stop = Some(stop);
  Ok(())
}

fn next<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let ticks: Class<'js, Ticks<'js>> = call.held_as(0)?;
  promised(ctx, |resolve, reject| {
    if let Err(error) = begin(ctx, &ticks) {
      ticks.borrow_mut().over = true;
      return Err(error);
    }
    if ticks.borrow().due > 0 {
      ticks.borrow_mut().due -= 1;
      let value = ticks.borrow().value.clone();
      return resolve.call((result(ctx, value, false)?,));
    }
    if ticks.borrow().over {
      return resolve.call((result(ctx, Value::new_undefined(ctx.clone()), true)?,));
    }
    ticks.borrow_mut().waiting.push_back((resolve, reject));
    let signal = ticks.borrow().signal.clone();
    if check::is_aborted(signal.as_ref())? {
      let error = check::abort_error(ctx, signal.as_ref())?;
      end(ctx, &ticks, Some(error))?;
    }
    Ok(())
  })
}

const ITERATOR: &[(&str, i32, Native)] = &[
  ("next", 1, next),
  ("return", 1, |call| {
    promised(call.ctx(), |resolve, _| {
      end(call.ctx(), &call.held_as(0)?, None)?;
      resolve.call((result(call.ctx(), call.arg(0), true)?,))
    })
  }),
  ("throw", 1, |call| {
    promised(call.ctx(), |_, reject| {
      end(call.ctx(), &call.held_as(0)?, None)?;
      reject.call((call.arg(0),))
    })
  }),
];

fn set_interval<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let ticks = Class::instance(
    ctx.clone(),
    Ticks {
      given: Some((call.arg(0), call.arg(1), call.arg(2))),
      value: call.undefined()?,
      timer: None,
      signal: None,
      stop: None,
      due: 0,
      waiting: VecDeque::new(),
      over: false,
    },
  )?;
  let iterator = Object::new(ctx.clone())?;
  for (name, length, body) in ITERATOR {
    iterator.set(*name, native(ctx, name, *length, &[ticks.clone().into_value()], *body)?)?;
  }
  let itself = native(ctx, "[Symbol.asyncIterator]", 0, &[], |call| Ok(call.this()))?;
  iterator.set(PredefinedAtom::SymbolAsyncIterator, itself)?;
  call.answer(iterator)
}

fn set_immediate<'js>(ctx: &Ctx<'js>, value: Value<'js>, options: &Value<'js>) -> Result<Value<'js>> {
  once(ctx, "setImmediate", "clearImmediate", None, value, options)
}

fn set_timeout<'js>(ctx: &Ctx<'js>, after: Value<'js>, value: Value<'js>, options: &Value<'js>) -> Result<Value<'js>> {
  once(ctx, "setTimeout", "clearTimeout", Some(after), value, options)
}

pub(super) fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let promises = Object::new(ctx.clone())?;
  methods(
    &promises,
    true,
    &[
      ("setTimeout", 2, |call| {
        set_timeout(call.ctx(), call.arg(0), call.arg(1), &call.arg(2))
      }),
      ("setImmediate", 1, |call| {
        set_immediate(call.ctx(), call.arg(0), &call.arg(1))
      }),
      ("setInterval", 2, set_interval),
    ],
  )?;
  let prototype = Object::new(ctx.clone())?;
  class(ctx, "Scheduler", 0, &prototype, &[], |call| {
    Err(super::coded(
      call.ctx(),
      "TypeError",
      "ERR_ILLEGAL_CONSTRUCTOR",
      "Illegal constructor",
    ))
  })?;
  methods(
    &prototype,
    false,
    &[
      ("yield", 0, |call| {
        let nothing = call.undefined()?;
        set_immediate(call.ctx(), nothing.clone(), &nothing)
      }),
      ("wait", 2, |call| {
        set_timeout(call.ctx(), call.arg(0), call.undefined()?, &call.arg(1))
      }),
    ],
  )?;
  promises.set("scheduler", Object::new_proto(ctx.clone(), Some(&prototype))?)?;
  Ok(promises)
}
