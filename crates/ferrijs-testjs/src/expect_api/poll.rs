use ferrijs_std::utils::native::{apply, caught, native};
use rquickjs::IntoJs as _;
use rquickjs::function::Constructor;

use super::steps::step_of;
use super::{
  AssertionFailure, Class, Ctx, Duration, Function, JsLifetime, JsonValue, Object, Opt, POLL_INTERVALS, Persistent,
  PromiseMode, Trace, Value, assertion_to_rq, capture_stack, custom_message, default_timeout, define_accessor,
  json_to_js, opts_obj, serde_from_js, u64_array_field, u64_field,
};

// ── ExpectPollJs ─────────────────────────────────────────────────────

#[derive(JsLifetime, Trace)]
#[rquickjs::class(rename = "ExpectPoll")]
pub struct ExpectPollJs {
  #[qjs(skip_trace)]
  generator: Persistent<Function<'static>>,
  #[qjs(skip_trace)]
  timeout: Duration,
  #[qjs(skip_trace)]
  intervals: Vec<u64>,
  pub(super) is_not: bool,
  pub(super) message: Option<String>,
  /// As [`ExpectJs`]'s: where `expect.poll(...)` was called.
  stack: Option<String>,
}

#[rquickjs::methods]
impl ExpectPollJs {
  #[qjs(rename = "withTimeout")]
  #[must_use]
  pub fn with_timeout(&self, timeout_ms: u32) -> ExpectPollJs {
    ExpectPollJs {
      generator: self.generator.clone(),
      timeout: Duration::from_millis(u64::from(timeout_ms)),
      intervals: self.intervals.clone(),
      is_not: self.is_not,
      message: self.message.clone(),
      stack: self.stack.clone(),
    }
  }

  #[qjs(rename = "_notInner")]
  #[must_use]
  pub fn not_inner(&self) -> ExpectPollJs {
    ExpectPollJs {
      generator: self.generator.clone(),
      timeout: self.timeout,
      intervals: self.intervals.clone(),
      is_not: !self.is_not,
      message: self.message.clone(),
      stack: self.stack.clone(),
    }
  }

  /// Playwright: `toSatisfy`.
  ///
  /// # Errors
  ///
  /// Rejects with an `AssertionError` when `predicate` still fails at the
  /// timeout, or with whatever the generator or `predicate` throws.
  #[qjs(rename = "toSatisfy")]
  pub async fn to_satisfy<'js>(&self, ctx: Ctx<'js>, predicate: Function<'js>) -> rquickjs::Result<()> {
    (async move {
      let saved_pred = Persistent::save(&ctx, predicate);
      let generator_fn = self.generator.clone();
      let deadline = tokio::time::Instant::now() + self.timeout;
      let mut interval_idx = 0;
      let is_not = self.is_not;
      let final_dbg: String = loop {
        let actual: rquickjs::Result<JsonValue> = call_generator(&ctx, &generator_fn).await;
        let actual = actual?;
        let dbg = ferrijs_expect::asymmetric::json_short(&actual);
        let pred = saved_pred.clone().restore(&ctx)?;
        let actual_js = json_to_js(&ctx, &actual)?;
        let result: rquickjs::Value<'_> = pred.call((actual_js,))?;
        let passes = result.as_bool().unwrap_or(false);
        let passes = if is_not { !passes } else { passes };
        if passes {
          return Ok(());
        }
        let interval_ms = self
          .intervals
          .get(interval_idx)
          .copied()
          .unwrap_or_else(|| self.intervals.last().copied().unwrap_or(1000));
        interval_idx += 1;
        // Clamp the interval to the remaining budget so the final
        // attempt lands AT the deadline instead of bailing early.
        let now = tokio::time::Instant::now();
        if now >= deadline {
          break dbg;
        }
        let sleep_dur = Duration::from_millis(interval_ms).min(deadline - now);
        tokio::time::sleep(sleep_dur).await;
      };
      let last = final_dbg.as_str();
      Err(assertion_to_rq(
        &ctx,
        AssertionFailure::new(
          format!(
            "expect.poll().toSatisfy() timed out after {}ms; last value was {last}",
            self.timeout.as_millis()
          ),
          None,
        ),
        self.stack.as_deref(),
      ))
    })
    .await
  }
}

async fn call_generator(ctx: &Ctx<'_>, generator_fn: &Persistent<Function<'static>>) -> rquickjs::Result<JsonValue> {
  serde_from_js(ctx, call_generator_live(ctx, generator_fn).await?)
}

/// One round of the poll generator, awaited, with the result left as the
/// live JS value the identity matchers need.
async fn call_generator_live<'js>(
  ctx: &Ctx<'js>,
  generator_fn: &Persistent<Function<'static>>,
) -> rquickjs::Result<Value<'js>> {
  let f = generator_fn.clone().restore(ctx)?;
  let result: rquickjs::Value<'js> = f.call(())?;
  // Await the result if it's a thenable.
  if let Some(promise) = result.as_promise() {
    promise.clone().into_future::<rquickjs::Value<'js>>().await
  } else {
    Ok(result)
  }
}

/// Playwright: `expect.poll(actual, messageOrOptions?: string |
/// { message?, timeout?, intervals? })`.
pub(super) fn make_poll_fn<'js>(
  ctx: &Ctx<'js>,
  meta: &ferrijs_expect::ExpectMeta<()>,
) -> rquickjs::Result<Function<'js>> {
  let poll_meta = meta.clone();
  Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, generator: Function<'js>, opts: Opt<Value<'js>>| -> rquickjs::Result<Value<'js>> {
      let o = opts_obj(&opts);
      let default_timeout =
        crate::convert::duration_ms_to_u64(poll_meta.timeout.unwrap_or_else(|| default_timeout(&ctx)));
      let timeout_ms = u64_field(o.as_ref(), "timeout").unwrap_or(default_timeout);
      let intervals = u64_array_field(o.as_ref(), "intervals").unwrap_or_else(|| POLL_INTERVALS.to_vec());
      let saved = Persistent::save(&ctx, generator);
      let inst = ExpectPollJs {
        generator: saved,
        timeout: Duration::from_millis(timeout_ms),
        intervals,
        is_not: false,
        message: custom_message(opts.0.as_ref())?.or_else(|| poll_meta.message.clone()),
        stack: capture_stack(&ctx),
      };
      let class = Class::instance(ctx.clone(), inst)?;
      {
        let val = class.into_value();
        install_poll_not_getter(&ctx, &val)?;
        install_poll_settled_refusal(&ctx, &val)?;
        with_generic_poll_matchers(&ctx, val)
      }
    },
  )
}

/// The asymmetric matcher factories (`expect.any`, `expect.closeTo`, ...) on `target`.
/// Playwright refuses `expect.poll(...).resolves` outright rather than
/// polling a promise (`matchers/expect.ts:433`), and says so.
fn install_poll_settled_refusal<'js>(ctx: &Ctx<'js>, instance: &Value<'js>) -> rquickjs::Result<()> {
  for mode in [PromiseMode::Resolves, PromiseMode::Rejects] {
    let getter = Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
      Err(crate::convert::throw_named(
        &ctx,
        "Error",
        format!("`expect.poll()` does not support \"{}\" matcher.", mode.as_str()),
      ))
    })?;
    define_accessor(ctx, instance, mode.as_str(), getter)?;
  }
  Ok(())
}

/// Upstream's `expect.poll` takes every generic matcher: it polls the
/// value and runs `expect(value)[matcher](...args)` on it until that
/// passes, and on timeout throws the last failure with its call log. The
/// matchers `ExpectPollJs` implements itself stay native; the proxy adds
/// the rest.
///
/// The poll is one step; the matcher it runs on each value is not a step
/// of its own, so it is called through the unwrapped matcher.
fn with_generic_poll_matchers<'js>(ctx: &Ctx<'js>, instance: Value<'js>) -> rquickjs::Result<Value<'js>> {
  let get = native(ctx, "get", 3, &[], |call| {
    let (ctx, name) = (call.ctx(), call.arg(1));
    let target: Object<'_> = call.arg(0).get()?;
    let atom = rquickjs::Atom::from_value(ctx.clone(), &name)?;
    if !name.is_string() || target.contains_key(atom.clone())? {
      let value: Value<'_> = target.get(atom)?;
      if !value.is_function() {
        return Ok(value);
      }
      // Called on the proxy, it is still the assertion's own.
      let bound = native(ctx, "", 0, &[value, call.arg(0)], |call| {
        Ok(call.give(call.pass_on(call.held_ref(0), call.held_ref(1), 0)?))
      })?;
      return Ok(bound.into_value());
    }
    let text: String = name.get()?;
    if !text.starts_with("to") {
      return call.undefined();
    }
    let polls = native(ctx, "", 0, &[call.arg(0), name], |call| {
      let polled = poll_matcher(call.ctx().clone(), call.held_as(0)?, call.held_as(1)?, call.args(0));
      rquickjs::promise::Promised::from(polled).into_js(call.ctx())
    })?;
    let stepped = step_of(ctx, &text, polls.into_value(), true)?;
    let called = native(ctx, "", 0, &[stepped.into_value(), call.arg(0)], |call| {
      Ok(call.give(call.pass_on(call.held_ref(0), call.held_ref(1), 0)?))
    })?;
    Ok(called.into_value())
  })?;
  let handler = Object::new(ctx.clone())?;
  handler.set("get", get)?;
  let proxy: Constructor<'js> = ctx.globals().get("Proxy")?;
  proxy.construct((instance, handler))
}

/// `expect(value)[matcher](...args)`, which may be a promise.
async fn try_matcher<'js>(
  ctx: &Ctx<'js>,
  value: Value<'js>,
  is_not: bool,
  matcher: &str,
  args: &[Value<'js>],
) -> rquickjs::Result<()> {
  let expect: Function<'js> = ctx.globals().get("expect")?;
  let mut subject: Value<'js> = expect.call((value,))?;
  if is_not {
    subject = subject.get::<Object<'js>>()?.get("not")?;
  }
  let stepped: Object<'js> = subject.get::<Object<'js>>()?.get(matcher)?;
  let raw: Value<'js> = stepped.get("_rawMatcher")?;
  let matcher = if raw.is_function() { raw } else { stepped.into_value() };
  let answer = apply(&matcher, &subject, args)?;
  settled(answer).await.map(drop)
}

/// `await value`
async fn settled(value: Value<'_>) -> rquickjs::Result<Value<'_>> {
  let (promise, resolve, _) = value.ctx().promise()?;
  resolve.call::<_, ()>((value,))?;
  promise.into_future().await
}

async fn poll_matcher<'js>(
  ctx: Ctx<'js>,
  target: Object<'js>,
  matcher: String,
  args: Vec<Value<'js>>,
) -> rquickjs::Result<()> {
  let (generator, timeout, intervals, is_not) = {
    let poll = Class::<ExpectPollJs>::from_value(target.as_value())?;
    let poll = poll.borrow();
    let generator = poll.generator.clone().restore(&ctx)?;
    (generator, poll.timeout, poll.intervals.clone(), poll.is_not)
  };
  let start = tokio::time::Instant::now();
  let mut round = 0;
  let last = loop {
    // What the generator throws is not the matcher's to wait out.
    let value = settled(apply(
      &generator.clone().into_value(),
      &Value::new_undefined(ctx.clone()),
      &[],
    )?)
    .await?;
    let Err(error) = try_matcher(&ctx, value, is_not, &matcher, &args).await else {
      return Ok(());
    };
    let error = caught(&ctx, error)?;
    let pause = intervals.get(round).or(intervals.last()).copied().unwrap_or_default();
    round += 1;
    let mut pause = Duration::from_millis(pause);
    // Without a limit it goes on until it passes.
    if !timeout.is_zero() {
      let left = timeout.saturating_sub(start.elapsed());
      if left.is_zero() {
        break error;
      }
      pause = pause.min(left);
    }
    tokio::time::sleep(pause).await;
  };
  let note = format!(
    "Timeout {}ms exceeded while waiting on the predicate",
    timeout.as_millis()
  );
  if let Some(error) = last.as_object()
    && error.contains_key("message")?
  {
    let said = error.get::<_, rquickjs::Coerced<String>>("message")?.0;
    error.set("message", format!("{said}\n\nCall Log:\n- {note}"))?;
    return Err(ctx.throw(last));
  }
  Err(crate::convert::throw_named(&ctx, "Error", note))
}

fn install_poll_not_getter<'js>(ctx: &Ctx<'js>, instance: &Value<'js>) -> rquickjs::Result<()> {
  let object_global: Object<'js> = ctx.globals().get("Object")?;
  let define_property: Function<'js> = object_global.get("defineProperty")?;
  let getter = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, this: rquickjs::function::This<Value<'js>>| -> rquickjs::Result<Value<'js>> {
      let class = Class::<ExpectPollJs>::from_value(&this.0)?;
      let inverted = class.borrow().not_inner();
      let new_class = Class::instance(ctx.clone(), inverted)?;
      let new_val = new_class.into_value();
      install_poll_not_getter(&ctx, &new_val)?;
      with_generic_poll_matchers(&ctx, new_val)
    },
  )?;
  let descriptor = Object::new(ctx.clone())?;
  descriptor.set("get", getter)?;
  descriptor.set("configurable", true)?;
  let _: rquickjs::Value<'js> = define_property.call((instance.clone(), "not", descriptor))?;
  Ok(())
}

// Accessor methods used by `build_expect` are defined in each binding
// module (`locator.rs::inner_ref`, `page.rs::page_arc`,
// `http_client.rs::inner_clone`) so they stay co-located with the
// private field they expose.
