use super::{
  Arc, Class, Ctx, ExpectJs, Function, IntoJs, JsLive, LiveValue, Object, Opt, PromiseMismatch, PromiseMode,
  ThrownError, Value, assertion_to_rq, capture_stack, define_hidden, extract_error, install_user_matchers, type_error,
  with_expect_cache,
};

// ── .resolves / .rejects ─────────────────────────────────────────────
//
// Playwright builds these the same way (`matchers/expect.ts:311-320`):
// one object per mode carrying every matcher name, plus a `not` twin.
// Here each name binds a native function that settles the subject and
// then delegates to the ordinary matcher on a fresh Expect built over
// the settled value — so a promise resolving to a Locator gets the
// Locator matchers, and there is no second copy of the matcher list.

/// A settled matcher's body. Boxed because a closure cannot name an
/// `impl Future` return type.
pub(super) type SettledFuture<'js> = std::pin::Pin<Box<dyn std::future::Future<Output = rquickjs::Result<()>> + 'js>>;

/// Where the settled-matcher object keeps the assertion it came from.
/// Non-enumerable, and a plain property so `QuickJS` traces it — a native
/// closure must never capture a JS value.
const SETTLED_SOURCE: &str = "_expect";
const SETTLED_NEGATED: &str = "_not";

/// One matcher-name-keyed object for `mode`. `with_not` adds the `not`
/// twin — one level deep, as upstream (`resolves.not` exists,
/// `resolves.not.not` does not).
pub(super) fn build_settled<'js>(
  ctx: &Ctx<'js>,
  source: &Value<'js>,
  mode: PromiseMode,
  with_not: bool,
) -> rquickjs::Result<Object<'js>> {
  let obj = Object::new(ctx.clone())?;
  define_hidden(ctx, &obj, SETTLED_SOURCE, source.clone())?;
  define_hidden(ctx, &obj, SETTLED_NEGATED, (!with_not).into_js(ctx)?)?;
  let builtin = matcher_names(ctx)?;
  let custom = if let Ok(class) = Class::<ExpectJs>::from_value(source) {
    let mut borrowed = class.borrow_mut();
    if borrowed.stack.is_none() {
      borrowed.stack = capture_stack(ctx);
    }
    Arc::clone(&borrowed.matcher_names)
  } else {
    Arc::from([])
  };
  for name in builtin.iter().chain(custom.iter()) {
    let bound = name.clone();
    let f = Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>,
            this: rquickjs::function::This<Value<'js>>,
            args: rquickjs::function::Rest<Value<'js>>|
            -> rquickjs::Result<rquickjs::promise::Promised<SettledFuture<'js>>> {
        let name = bound.clone();
        let this = this.0;
        let args = args.0;
        Ok(rquickjs::promise::Promised::from(
          Box::pin(async move { settled_call(ctx, this, name, mode, args).await }) as SettledFuture<'js>,
        ))
      },
    )?;
    f.set_name(name)?;
    obj.set(name.as_str(), f)?;
  }
  if with_not {
    let not = build_settled(ctx, source, mode, false)?;
    obj.set("not", not)?;
  }
  Ok(obj)
}

/// Every `to*` on the Expect prototype (cached per realm).
fn matcher_names<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Arc<[String]>> {
  if let Some(Some(cached)) = with_expect_cache(ctx, |c| c.builtin_matcher_names.clone()) {
    return Ok(cached);
  }
  let object_global: Object<'js> = ctx.globals().get("Object")?;
  let own_names: Function<'js> = object_global.get("getOwnPropertyNames")?;
  let proto = Class::<ExpectJs>::prototype(ctx)?.ok_or_else(|| {
    type_error(
      ctx,
      "expect.resolves: the Expect class has no prototype in this context",
    )
  })?;
  let names: Vec<String> = own_names.call((proto,))?;
  let arc: Arc<[String]> = Arc::from(names.into_iter().filter(|n| n.starts_with("to")).collect::<Vec<_>>());
  let _ = with_expect_cache(ctx, |c| {
    c.builtin_matcher_names = Some(Arc::clone(&arc));
  });
  Ok(arc)
}

/// Settle the subject, then run `name` against what it settled to.
async fn settled_call<'js>(
  ctx: Ctx<'js>,
  this: Value<'js>,
  name: String,
  mode: PromiseMode,
  args: Vec<Value<'js>>,
) -> rquickjs::Result<()> {
  let holder = this.as_object().ok_or_else(|| {
    type_error(
      &ctx,
      "expect.resolves: a settled matcher was called without its receiver",
    )
  })?;
  let source: Value<'js> = holder.get(SETTLED_SOURCE)?;
  let negated: bool = holder.get::<_, Value<'js>>(SETTLED_NEGATED)?.as_bool().unwrap_or(false);
  let class = Class::<ExpectJs>::from_value(&source)?;
  // Copy the assertion's state out and drop the borrow: nothing may hold
  // a class borrow across the await below.
  let base = {
    let borrowed = class.borrow();
    borrowed.clone_with(|e| {
      if negated {
        e.is_not = !e.is_not;
      }
    })
  };
  let fail = |mismatch, received: &str| {
    assertion_to_rq(
      &ctx,
      ferrijs_expect::promise_failure(mode, &name, base.is_not, base.message.as_deref(), mismatch, received),
      base.stack.as_deref(),
    )
  };

  // Playwright accepts a promise OR a function returning one.
  let mut actual = base.live(&ctx)?.0;
  if let Some(f) = actual.as_function().cloned() {
    actual = f.call(())?;
  }
  let Some(promise) = actual.as_promise().cloned() else {
    return Err(fail(PromiseMismatch::NotAPromise, &JsLive(actual).describe()));
  };

  let settled = promise.into_future::<Value<'js>>().await;
  let receiver = match (mode, settled) {
    (PromiseMode::Resolves, Ok(v)) => v,
    (PromiseMode::Rejects, Ok(v)) => {
      return Err(fail(PromiseMismatch::ResolvedNotRejected, &JsLive(v).describe()));
    },
    (PromiseMode::Rejects, Err(rquickjs::Error::Exception)) => ctx.catch(),
    (PromiseMode::Resolves, Err(rquickjs::Error::Exception)) => {
      let reason = ctx.catch();
      return Err(fail(PromiseMismatch::RejectedNotResolved, &JsLive(reason).describe()));
    },
    // Not a JS rejection at all: a host-side error, which belongs to the
    // caller unchanged whichever way the chain was pointed.
    (_, Err(other)) => return Err(other),
  };

  let settled_expect = base.with_subject(&ctx, receiver.clone());
  // `toThrow` under a settled chain reads the value as the thrown error
  // instead of calling it (Playwright's `createThrowMatcher(_, true)`).
  if matches!(name.as_str(), "toThrow" | "toThrowError") {
    let thrown = if receiver.is_error() {
      let (message, class_name) = extract_error(&receiver);
      Some(ThrownError { message, class_name })
    } else if let Some(f) = receiver.as_function().cloned() {
      match f.call::<_, Value<'js>>(()) {
        Ok(_) => None,
        Err(rquickjs::Error::Exception) => {
          let (message, class_name) = extract_error(&ctx.catch());
          Some(ThrownError { message, class_name })
        },
        Err(other) => Some(ThrownError {
          message: other.to_string(),
          class_name: None,
        }),
      }
    } else {
      None
    };
    return settled_expect.check_thrown(&ctx, thrown, Opt(args.into_iter().next()));
  }

  let has_custom = !settled_expect.matcher_names.is_empty();
  let instance = Class::instance(ctx.clone(), settled_expect)?.into_value();
  if has_custom {
    install_user_matchers(&ctx, &instance)?;
  }
  let matcher: Function<'js> = instance
    .as_object()
    .and_then(|o| o.get(name.as_str()).ok())
    .ok_or_else(|| type_error(&ctx, "expect.resolves: no such matcher on the settled assertion"))?;
  let outcome: Value<'js> = matcher.call((
    rquickjs::function::This(instance.clone()),
    rquickjs::function::Rest(args),
  ))?;
  if let Some(p) = outcome.as_promise() {
    let _: Value<'js> = p.clone().into_future().await?;
  }
  Ok(())
}
