use super::steps::matcher_step_wrapper;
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

  /// What the generic matchers on `expect.poll` read to poll the way the
  /// native ones do.
  ///
  /// # Errors
  ///
  /// When the generator cannot be restored into this context or the object
  /// cannot be built.
  #[qjs(rename = "_pollInfo")]
  pub fn poll_info<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
  ) -> rquickjs::Result<Object<'js>> {
    let info = Object::new(ctx.clone())?;
    info.set("generator", self.generator.clone().restore(&ctx)?)?;
    info.set(
      "timeout",
      crate::convert::u64_to_f64(crate::convert::duration_ms_to_u64(self.timeout)),
    )?;
    info.set(
      "intervals",
      self
        .intervals
        .iter()
        .map(|&ms| crate::convert::u64_to_f64(ms))
        .collect::<Vec<_>>(),
    )?;
    info.set("isNot", self.is_not)?;
    Ok(info)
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
const GENERIC_POLL_MATCHERS: &str = r"(target, expect, step) => new Proxy(target, {
  get(t, prop) {
    if (typeof prop !== 'string' || prop in t) {
      const value = Reflect.get(t, prop, t);
      return typeof value === 'function' ? value.bind(t) : value;
    }
    if (!prop.startsWith('to')) return undefined;
    const poll = step(prop, async (...args) => {
      const { generator, timeout, intervals, isNot } = t._pollInfo();
      const deadline = timeout ? Date.now() + timeout : Infinity;
      let index = 0;
      let last;
      for (;;) {
        const value = await generator();
        try {
          const subject = isNot ? expect(value).not : expect(value);
          const matcher = subject[prop];
          await (matcher._rawMatcher ?? matcher).apply(subject, args);
          return;
        } catch (error) {
          last = error;
        }
        const left = deadline - Date.now();
        if (left <= 0) break;
        const step = intervals[Math.min(index++, intervals.length - 1)];
        await new Promise(resolve => setTimeout(resolve, Math.min(step, left)));
      }
      const note = `Timeout ${timeout}ms exceeded while waiting on the predicate`;
      if (last !== null && typeof last === 'object' && 'message' in last) {
        last.message = `${last.message}\n\nCall Log:\n- ${note}`;
        throw last;
      }
      throw new Error(note);
    }, true);
    return (...args) => poll.apply(t, args);
  },
})";

fn with_generic_poll_matchers<'js>(ctx: &Ctx<'js>, instance: Value<'js>) -> rquickjs::Result<Value<'js>> {
  let wrap: Function<'js> = ctx.eval(GENERIC_POLL_MATCHERS)?;
  let expect: Value<'js> = ctx.globals().get("expect")?;
  wrap.call((instance, expect, matcher_step_wrapper(ctx)?))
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
