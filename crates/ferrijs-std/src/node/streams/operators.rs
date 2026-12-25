//! Node's `internal/streams/operators`: `map`, `filter` and the rest.
//!
//! Each is a block that iterates the stream it is called on. Those that answer
//! with a stream are generators read through `Readable.from`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use rquickjs::{Array, Class, Ctx, Function, Object, Result, Value};

use super::{K, from};
use crate::abort::AbortSignal;
use crate::node::{check, coded};
use crate::utils::iterate::Iterated;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, apply, caught, native, native_raw};
use crate::utils::raw::Ref;
use crate::utils::routine::{self, Bell, settle};

/// The signal of the options, checked.
fn signal_of<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<Option<Object<'js>>> {
  let Some(options) = options_of(ctx, given)? else {
    return Ok(None);
  };
  let signal: Value<'js> = options.read("signal")?;
  if signal.is_null() {
    return Ok(None);
  }
  check::abort_signal(ctx, &signal, "options.signal")
}

fn options_of<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<Option<Object<'js>>> {
  if given.is_undefined() || given.is_null() {
    return Ok(None);
  }
  check::object(ctx, given, "options").map(Some)
}

fn stop_if_aborted<'js>(ctx: &Ctx<'js>, signal: Option<&Object<'js>>, with_reason: bool) -> Result<()> {
  if check::is_aborted(signal)? {
    let signal = if with_reason { signal } else { None };
    return Err(ctx.throw(check::abort_error(ctx, signal)?));
  }
  Ok(())
}

fn call_function<'js>(function: &Value<'js>, args: &[Value<'js>]) -> Result<Value<'js>> {
  apply(function, &Value::new_undefined(function.ctx().clone()), args)
}

/// End a stream nothing more is wanted of.
fn let_go<'js>(ctx: &Ctx<'js>, stream: &Value<'js>) -> Result<()> {
  let streams = super::streams(ctx)?;
  let k = K { ctx, s: &streams };
  super::destroy::destroyer(k, Ref::of(stream), k.engine().null().by_ref())
}

enum Mapped<'js> {
  Value(Value<'js>),
  /// The stream itself failed with this.
  Failed(Value<'js>),
}

/// What the two halves of `map` share: one reads the stream and calls the
/// function, the other gives the results on in order.
struct Mapping<'js> {
  queue: RefCell<VecDeque<Mapped<'js>>>,
  /// Told when there is a result, or no more.
  arrived: Bell,
  /// Told when there is room.
  room: Bell,
  running: Cell<usize>,
  concurrency: usize,
  most: usize,
  done: Cell<bool>,
  ended: Cell<bool>,
}

/// Whether a result is wanted; `false` leaves it out.
type Keep = Rc<dyn for<'a> Fn(&'a Value<'_>) -> bool>;

/// Read the stream, and start the function on each chunk.
async fn read_all<'js>(
  ctx: Ctx<'js>,
  stream: Value<'js>,
  function: Value<'js>,
  signal: Object<'js>,
  shared: Rc<Mapping<'js>>,
) {
  let given = Object::new(ctx.clone()).and_then(|given| {
    given.write("signal", signal.clone())?;
    Ok(given.into_value())
  });
  let read = async || -> Result<()> {
    let given = given?;
    let mut chunks = Iterated::of(&ctx, &stream)?;
    while let Some(chunk) = chunks.next().await? {
      if shared.done.get() {
        return Ok(());
      }
      stop_if_aborted(&ctx, Some(&signal), false)?;
      let promise = match call_function(&function, &[chunk, given.clone()]) {
        Ok(value) => promise_for(&ctx, value, true)?,
        Err(error) => promise_for(&ctx, caught(&ctx, error)?, false)?,
      };
      shared.running.set(shared.running.get() + 1);
      follow(&ctx, &promise, &shared);
      shared.queue.borrow_mut().push_back(Mapped::Value(promise));
      shared.arrived.ring(&ctx)?;
      while !shared.done.get()
        && (shared.queue.borrow().len() >= shared.most || shared.running.get() >= shared.concurrency)
      {
        shared.room.wait(&ctx).await;
      }
    }
    Ok(())
  };
  if let Err(error) = read().await
    && let Ok(error) = caught(&ctx, error)
  {
    shared.queue.borrow_mut().push_back(Mapped::Failed(error));
  }
  shared.ended.set(true);
  let _ = shared.arrived.ring(&ctx);
}

fn promise_for<'js>(ctx: &Ctx<'js>, value: Value<'js>, kept: bool) -> Result<Value<'js>> {
  let engine = crate::utils::raw::Engine::new(ctx);
  if kept && Ref::of(&value).is_promise() {
    return Ok(value);
  }
  Ok(engine.settled(Ref::of(&value), kept)?.into_value(ctx))
}

/// Make room as a result is there, and stop as one fails.
fn follow<'js>(ctx: &Ctx<'js>, promise: &Value<'js>, shared: &Rc<Mapping<'js>>) {
  let (own, promise, shared) = (ctx.clone(), promise.clone(), Rc::clone(shared));
  routine::start(ctx, async move {
    if settle(promise).await.is_err() {
      let _ = own.catch();
      shared.done.set(true);
    }
    shared.running.set(shared.running.get() - 1);
    let _ = shared.room.ring(&own);
  });
}

struct Limits {
  concurrency: usize,
  most: usize,
}

fn limits<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<Limits> {
  let options = options_of(ctx, given)?;
  let whole = |name: &str| -> Result<Option<Value<'js>>> {
    let Some(options) = &options else {
      return Ok(None);
    };
    let value: Value<'js> = options.get(name)?;
    if value.is_undefined() || value.is_null() {
      return Ok(None);
    }
    let number = value.get::<rquickjs::Coerced<f64>>()?.0.floor();
    Ok(Some(Value::new_number(ctx.clone(), number)))
  };
  let concurrency = match whole("concurrency")? {
    Some(value) => check::integer(ctx, &value, "options.concurrency", 1.0)?,
    None => 1.0,
  };
  let mark = match whole("highWaterMark")? {
    Some(value) => check::integer(ctx, &value, "options.highWaterMark", 0.0)?,
    None => concurrency - 1.0,
  };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole and not negative.
  Ok(Limits {
    concurrency: concurrency as usize,
    most: (mark + concurrency) as usize,
  })
}

/// `map`, as a generator. `keep` says which results are given on.
fn map<'js>(
  ctx: &Ctx<'js>,
  stream: Value<'js>,
  function: Value<'js>,
  given: &Value<'js>,
  keep: Keep,
) -> Result<Value<'js>> {
  check::function(ctx, &function, "fn")?;
  let own = signal_of(ctx, given)?;
  let Limits { concurrency, most } = limits(ctx, given)?;
  let sources = Array::new(ctx.clone())?;
  if let Some(own) = own {
    sources.set(0, own)?;
  }
  let signal: Object<'js> = Class::into_value(AbortSignal::any(ctx.clone(), sources)?).get()?;
  let within = ctx.clone();
  routine::generator(ctx, move |give| async move {
    let ctx = within;
    let shared = Rc::new(Mapping {
      queue: RefCell::default(),
      arrived: Bell::default(),
      room: Bell::default(),
      running: Cell::new(0),
      concurrency,
      most,
      done: Cell::new(false),
      ended: Cell::new(false),
    });
    routine::start(
      &ctx,
      read_all(
        ctx.clone(),
        stream.clone(),
        function,
        signal.clone(),
        Rc::clone(&shared),
      ),
    );
    let run = async || -> Result<()> {
      stop_if_aborted(&ctx, Some(&signal), false)?;
      loop {
        let next = match shared.queue.borrow().front() {
          Some(Mapped::Value(promise)) => Some(Ok(promise.clone())),
          Some(Mapped::Failed(error)) => Some(Err(error.clone())),
          None => None,
        };
        let Some(next) = next else {
          if shared.ended.get() {
            return Ok(());
          }
          shared.arrived.wait(&ctx).await;
          continue;
        };
        let value = settle(next.map_err(|error| ctx.throw(error))?).await?;
        stop_if_aborted(&ctx, Some(&signal), false)?;
        if keep(&value) && give.give(&ctx, value).await.is_err() {
          return Ok(());
        }
        shared.queue.borrow_mut().pop_front();
        shared.room.ring(&ctx)?;
      }
    };
    let ran = run().await;
    shared.done.set(true);
    let _ = shared.room.ring(&ctx);
    crate::utils::native::finally(&ctx, ran, || let_go(&ctx, &stream))
  })
}

/// `filter`, as a generator: the function's answer picks its own argument.
fn filter<'js>(ctx: &Ctx<'js>, stream: Value<'js>, function: Value<'js>, given: &Value<'js>) -> Result<Value<'js>> {
  check::function(ctx, &function, "fn")?;
  let empty = nothing(ctx)?;
  let held = [function, empty.clone()];
  let picks = native(ctx, "filterFn", 2, &held, |call| {
    let (ctx, function, empty, value, options) =
      (call.ctx().clone(), call.held(0), call.held(1), call.arg(0), call.arg(1));
    routine::promise(call.ctx(), async move {
      let answer = settle(call_function(&function, &[value.clone(), options])?).await?;
      let _ = &ctx;
      Ok(if check::truthy(&answer)? { value } else { empty })
    })
  })?;
  map(ctx, stream, picks.into_value(), given, skip_nothing())
}

/// A symbol of ours that stands for no value.
fn nothing<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  let symbol: Function<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get("for")?;
  symbol.call(("ferrijs.stream.nothing",))
}

fn skip_nothing() -> Keep {
  Rc::new(|value| {
    value
      .as_symbol()
      .and_then(|symbol| symbol.description().ok())
      .and_then(|description| description.as_string().and_then(|text| text.to_string().ok()))
      .is_none_or(|text| text != "ferrijs.stream.nothing")
  })
}

fn everything() -> Keep {
  Rc::new(|_| true)
}

/// Read a generator to its end, for as long as `each` says to go on.
async fn walk<'js>(
  ctx: &Ctx<'js>,
  source: &Value<'js>,
  mut each: impl FnMut(Value<'js>) -> Result<bool>,
) -> Result<()> {
  let mut values = Iterated::of(ctx, source)?;
  while let Some(value) = values.next().await? {
    if !each(value)? {
      return Ok(());
    }
  }
  Ok(())
}

fn some<'js>(ctx: &Ctx<'js>, stream: Value<'js>, function: Value<'js>, given: &Value<'js>) -> Result<Value<'js>> {
  let source = filter(ctx, stream, function, given)?;
  let within = ctx.clone();
  routine::promise(ctx, async move {
    let mut found = false;
    walk(&within, &source, |_| {
      found = true;
      Ok(false)
    })
    .await?;
    Ok(Value::new_bool(within, found))
  })
}

fn every<'js>(ctx: &Ctx<'js>, stream: Value<'js>, function: Value<'js>, given: &Value<'js>) -> Result<Value<'js>> {
  check::function(ctx, &function, "fn")?;
  let fails = native(ctx, "", 2, &[function], |call| {
    let (ctx, function, args) = (call.ctx().clone(), call.held(0), call.args(0));
    routine::promise(call.ctx(), async move {
      let answer = settle(call_function(&function, &args)?).await?;
      Ok(Value::new_bool(ctx, !check::truthy(&answer)?))
    })
  })?;
  let any = some(ctx, stream, fails.into_value(), given)?;
  let within = ctx.clone();
  routine::promise(ctx, async move {
    let any = settle(any).await?;
    Ok(Value::new_bool(within, any.as_bool() != Some(true)))
  })
}

fn find<'js>(ctx: &Ctx<'js>, stream: Value<'js>, function: Value<'js>, given: &Value<'js>) -> Result<Value<'js>> {
  let source = filter(ctx, stream, function, given)?;
  let within = ctx.clone();
  routine::promise(ctx, async move {
    let mut found = Value::new_undefined(within.clone());
    walk(&within, &source, |value| {
      found = value;
      Ok(false)
    })
    .await?;
    Ok(found)
  })
}

fn for_each<'js>(ctx: &Ctx<'js>, stream: Value<'js>, function: Value<'js>, given: &Value<'js>) -> Result<Value<'js>> {
  let source = map(ctx, stream, function, given, Rc::new(|_| false))?;
  let within = ctx.clone();
  routine::promise(ctx, async move {
    walk(&within, &source, |_| Ok(true)).await?;
    Ok(Value::new_undefined(within))
  })
}

/// End a stream whose signal had aborted before anything was read of it.
async fn give_up<'js>(ctx: &Ctx<'js>, stream: &Value<'js>, signal: &Object<'js>) -> Result<Value<'js>> {
  let error = check::abort_error(ctx, Some(signal))?;
  let waits = {
    let streams = super::streams(ctx)?;
    let k = K { ctx, s: &streams };
    // The error is told of by the promise.
    let ignore = native_raw(k.engine(), c"", 0, &[], |call| call.undefined())?;
    k.once(Ref::of(stream), &k.s.n.error, ignore.by_ref())?;
    k.here(Ref::of(stream)).invoke(k.s.n.destroy.id(), &[Ref::of(&error)])?;
    let (promise, resolve, _) = k.engine().promise()?;
    super::finished::eos(k, Ref::of(stream), None, resolve.by_ref())?;
    promise.into_value(ctx)
  };
  settle(waits).await?;
  Err(ctx.throw(error))
}

fn to_array<'js>(ctx: &Ctx<'js>, stream: Value<'js>, given: &Value<'js>) -> Result<Value<'js>> {
  let signal = signal_of(ctx, given)?;
  let within = ctx.clone();
  routine::promise(ctx, async move {
    if let Some(signal) = &signal
      && check::is_aborted(Some(signal))?
    {
      return give_up(&within, &stream, signal).await;
    }
    let all = Array::new(within.clone())?;
    walk(&within, &stream, |value| {
      stop_if_aborted(&within, signal.as_ref(), true)?;
      all.set(all.len(), value)?;
      Ok(true)
    })
    .await?;
    Ok(all.into_value())
  })
}

fn reduce<'js>(call: &Call<'_, 'js>) -> Result<Value<'js>> {
  let (ctx, stream, function, given) = (call.ctx().clone(), call.this(), call.arg(0), call.arg(2));
  check::function(&ctx, &function, "reducer")?;
  let signal = signal_of(&ctx, &given)?;
  let mut so_far = (call.count() > 1).then(|| call.arg(1));
  routine::promise(call.ctx(), async move {
    if let Some(signal) = &signal
      && check::is_aborted(Some(signal))?
    {
      return give_up(&ctx, &stream, signal).await;
    }
    let class: rquickjs::function::Constructor<'js> = ctx.globals().get("AbortController")?;
    let controller: Object<'js> = class.construct(())?;
    let options = Object::new(ctx.clone())?;
    options.write("signal", controller.read::<Value<'js>>("signal")?)?;
    let abort = controller.read::<Value<'js>>("abort")?;
    let stop = native(&ctx, "", 0, &[controller.clone().into_value(), abort], |call| {
      apply(&call.held(1), &call.held(0), &[])
    })?
    .into_value();
    if let Some(signal) = &signal {
      crate::events::event_target::follow_abort(signal, &stop, true)?;
    }
    let run = async || -> Result<Value<'js>> {
      let mut values = Iterated::of(&ctx, &stream)?;
      while let Some(value) = values.next().await? {
        stop_if_aborted(&ctx, signal.as_ref(), false)?;
        so_far = Some(match so_far.take() {
          None => value,
          Some(so_far) => {
            let next = call_function(&function, &[so_far, value, options.clone().into_value()])?;
            settle(next).await?
          },
        });
      }
      so_far.ok_or_else(|| {
        coded(
          &ctx,
          "TypeError",
          "ERR_MISSING_ARGS",
          "Reduce of an empty stream requires an initial value",
        )
      })
    };
    let ran = run().await;
    crate::utils::native::finally(&ctx, ran, || call_function(&stop, &[]).map(|_| ()))
  })
}

fn flat_map<'js>(ctx: &Ctx<'js>, stream: Value<'js>, function: Value<'js>, given: &Value<'js>) -> Result<Value<'js>> {
  let source = map(ctx, stream, function, given, everything())?;
  let within = ctx.clone();
  routine::generator(ctx, move |give| async move {
    let mut outer = Iterated::of(&within, &source)?;
    while let Some(value) = outer.next().await? {
      let mut inner = Iterated::of(&within, &value)?;
      while let Some(value) = inner.next().await? {
        if give.give(&within, value).await.is_err() {
          return Ok(());
        }
      }
    }
    Ok(())
  })
}

/// How many to `drop` or `take`.
fn count<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<f64> {
  let number = given.get::<rquickjs::Coerced<f64>>()?.0;
  if number.is_nan() {
    return Ok(0.0);
  }
  if number < 0.0 {
    let shown = Value::new_number(ctx.clone(), number);
    return Err(check::out_of_range(ctx, "number", ">= 0", &shown));
  }
  Ok(number)
}

/// `drop` and `take`: the chunks after, or up to, a number of them.
fn part<'js>(call: &Call<'_, 'js>, takes: bool) -> Result<Value<'js>> {
  let (ctx, stream) = (call.ctx().clone(), call.this());
  let signal = signal_of(&ctx, &call.arg(1))?;
  let mut left = count(&ctx, &call.arg(0))?;
  routine::generator(call.ctx(), move |give| async move {
    stop_if_aborted(&ctx, signal.as_ref(), false)?;
    let mut chunks = Iterated::of(&ctx, &stream)?;
    while let Some(chunk) = chunks.next().await? {
      stop_if_aborted(&ctx, signal.as_ref(), false)?;
      let given = (left > 0.0) == takes;
      left -= 1.0;
      if given && give.give(&ctx, chunk).await.is_err() {
        return Ok(());
      }
      if takes && left <= 0.0 {
        return Ok(());
      }
    }
    Ok(())
  })
}

/// A generator as a stream.
fn stream_of<'js>(call: &Call<'_, 'js>, source: Value<'js>) -> Result<Value<'js>> {
  let streams = super::streams(call.ctx())?;
  let k = K {
    ctx: call.ctx(),
    s: &streams,
  };
  let made = from::from(k, &k.s.readable, Ref::of(&source), None)?;
  Ok(call.give(made))
}

/// What goes wrong before anything is read breaks the promise all the same.
fn promise_of<'js>(ctx: &Ctx<'js>, made: Result<Value<'js>>) -> Result<Value<'js>> {
  match made {
    Ok(promise) => Ok(promise),
    Err(error) => {
      let error = caught(ctx, error)?;
      promise_for(ctx, error, false)
    },
  }
}

type Operator = for<'js> fn(&Ctx<'js>, Value<'js>, Value<'js>, &Value<'js>) -> Result<Value<'js>>;

fn as_stream<'js>(call: &Call<'_, 'js>, operator: Operator) -> Result<Value<'js>> {
  let source = operator(call.ctx(), call.this(), call.arg(0), &call.arg(1))?;
  stream_of(call, source)
}

fn as_promise<'js>(call: &Call<'_, 'js>, operator: Operator) -> Result<Value<'js>> {
  promise_of(call.ctx(), operator(call.ctx(), call.this(), call.arg(0), &call.arg(1)))
}

const OPERATORS: &[(&str, i32, Native)] = &[
  ("drop", 1, |call| stream_of(&call, part(&call, false)?)),
  ("filter", 2, |call| as_stream(&call, filter)),
  ("flatMap", 2, |call| as_stream(&call, flat_map)),
  ("map", 2, |call| {
    as_stream(&call, |ctx, stream, function, given| {
      map(ctx, stream, function, given, everything())
    })
  }),
  ("take", 1, |call| stream_of(&call, part(&call, true)?)),
  ("every", 1, |call| as_promise(&call, every)),
  ("forEach", 2, |call| as_promise(&call, for_each)),
  ("reduce", 3, |call| promise_of(call.ctx(), reduce(&call))),
  ("toArray", 1, |call| {
    promise_of(call.ctx(), to_array(call.ctx(), call.this(), &call.arg(0)))
  }),
  ("some", 1, |call| as_promise(&call, some)),
  ("find", 2, |call| as_promise(&call, find)),
];

pub(super) fn define(prototype: &Object<'_>) -> Result<()> {
  crate::utils::native::methods(prototype, false, OPERATORS)
}
