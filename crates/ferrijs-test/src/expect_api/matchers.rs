use ferrijs_std::utils::native::caught;

use super::promise::SettledFuture;
use super::{
  AssertionFailure, CallStack, Ctx, Duration, ExpectJs, IntoJs, Opt, POLL_INTERVALS, Persistent, Value, capture_stack,
  expect_defaults, opts_obj, parse_property_path, report, snapshot_failure, snapshot_name, type_error, u64_array_field,
  u64_field,
};

#[rquickjs::methods]
impl ExpectJs {
  // ── modifiers ────────────────────────────────────────────────────

  /// `.not` getter — returns a new `ExpectJs` with the negation flag
  /// toggled. Implemented as a method so `expect(x).not.toBe(y)` reads
  /// naturally; the JS-side `Object.defineProperty` shim in
  /// `install_expect` adapts it into a getter on the class prototype.
  #[qjs(rename = "_notInner")]
  #[must_use]
  pub fn not_inner(&self) -> ExpectJs {
    self.clone_with(|e| e.is_not = !e.is_not)
  }

  /// `.soft` modifier.
  #[qjs(rename = "soft")]
  #[must_use]
  pub fn soft(&self) -> ExpectJs {
    self.clone_with(|e| e.is_soft = true)
  }

  /// Override the timeout for web-first matchers on this assertion
  /// (milliseconds).
  #[qjs(rename = "withTimeout")]
  #[must_use]
  pub fn with_timeout(&self, timeout_ms: u32) -> ExpectJs {
    self.clone_with(|e| e.timeout = Duration::from_millis(u64::from(timeout_ms)))
  }

  /// Attach a custom failure-message prefix.
  #[qjs(rename = "withMessage")]
  #[must_use]
  pub fn with_message(&self, msg: String) -> ExpectJs {
    self.clone_with(|e| e.message = Some(msg))
  }

  // ── value matchers ───────────────────────────────────────────────

  /// Playwright: `toBeNull`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeNull")]
  pub fn to_be_null<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    nothing: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    refuse_expected(&ctx, nothing)?;
    self.judge_alone(&ctx, |subject| subject.to_be_null())
  }

  /// Playwright: `toBeUndefined`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeUndefined")]
  pub fn to_be_undefined<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    nothing: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    refuse_expected(&ctx, nothing)?;
    self.judge_alone(&ctx, |subject| subject.to_be_undefined())
  }

  /// Playwright: `toBeDefined`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeDefined")]
  pub fn to_be_defined<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    nothing: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    refuse_expected(&ctx, nothing)?;
    self.judge_alone(&ctx, |subject| subject.to_be_defined())
  }

  /// Playwright: `toBeTruthy`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeTruthy")]
  pub fn to_be_truthy<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    nothing: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    refuse_expected(&ctx, nothing)?;
    self.judge_alone(&ctx, |subject| subject.to_be_truthy())
  }

  /// Playwright: `toBeFalsy`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeFalsy")]
  pub fn to_be_falsy<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    nothing: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    refuse_expected(&ctx, nothing)?;
    self.judge_alone(&ctx, |subject| subject.to_be_falsy())
  }

  /// Playwright: `toBeNaN`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeNaN")]
  pub fn to_be_nan<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    nothing: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    refuse_expected(&ctx, nothing)?;
    self.judge_alone(&ctx, |subject| subject.to_be_nan())
  }

  /// Playwright: `Object.is` equality (jest `expectLibrary.ts:623`) —
  /// two structurally equal objects are NOT `toBe`-equal, and a
  /// reference IS `toBe`-equal to itself.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBe")]
  pub fn to_be<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, or_undefined(&ctx, expected), |subject, expected, _| {
      subject.to_be(expected)
    })
  }

  /// Playwright: `toEqual`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toEqual")]
  pub fn to_equal<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, or_undefined(&ctx, expected), |subject, expected, custom| {
      subject.to_equal(expected, custom)
    })
  }

  /// Playwright: `toStrictEqual`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toStrictEqual")]
  pub fn to_strict_equal<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, or_undefined(&ctx, expected), |subject, expected, custom| {
      subject.to_strict_equal(expected, custom)
    })
  }

  /// Playwright: `toMatchObject`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toMatchObject")]
  pub fn to_match_object<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, expected, |subject, expected, custom| {
      subject.to_match_object(expected, custom)
    })
  }

  /// Playwright: substring for a string receiver, otherwise
  /// `[...received].indexOf(expected)` — strict equality over the live
  /// items, so a structurally equal copy is NOT contained.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toContain")]
  pub fn to_contain<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, expected, |subject, expected, _| subject.to_contain(expected))
  }

  /// Playwright: `toContainEqual`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toContainEqual")]
  pub fn to_contain_equal<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, expected, |subject, expected, custom| {
      subject.to_contain_equal(expected, custom)
    })
  }

  /// Playwright: `toBeGreaterThan`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeGreaterThan")]
  pub fn to_be_greater_than<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, expected, |subject, expected, _| {
      subject.to_be_greater_than(expected)
    })
  }

  /// Playwright: `toBeGreaterThanOrEqual`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeGreaterThanOrEqual")]
  pub fn to_be_greater_than_or_equal<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, expected, |subject, expected, _| {
      subject.to_be_greater_than_or_equal(expected)
    })
  }

  /// Playwright: `toBeLessThan`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeLessThan")]
  pub fn to_be_less_than<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, expected, |subject, expected, _| subject.to_be_less_than(expected))
  }

  /// Playwright: `toBeLessThanOrEqual`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeLessThanOrEqual")]
  pub fn to_be_less_than_or_equal<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, expected, |subject, expected, _| {
      subject.to_be_less_than_or_equal(expected)
    })
  }

  /// Playwright: `toMatch`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toMatch")]
  pub fn to_match<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, expected, |subject, expected, _| subject.to_match(expected))
  }

  /// Playwright: the real `instanceof` operator (jest
  /// `expectLibrary.ts:789`) — a subclass instance IS an instance of
  /// its base, which a constructor-name comparison cannot see.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeInstanceOf")]
  pub fn to_be_instance_of<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    self.judge(&ctx, expected, |subject, expected, _| {
      subject.to_be_instance_of(expected)
    })
  }

  /// Playwright: `toBeCloseTo`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeCloseTo")]
  pub fn to_be_close_to<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    expected: Value<'js>,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs extracts JS arguments by value; a `&T` parameter would mean a borrowed class instance"
    )]
    digits: Opt<i32>,
  ) -> rquickjs::Result<()> {
    let digits = digits.0.unwrap_or(2);
    self.judge(&ctx, expected, |subject, expected, _| {
      subject.to_be_close_to(expected, digits)
    })
  }

  /// Playwright reads the receiver's own `.length`, so a function's
  /// arity and a typed array's length answer here too.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toHaveLength")]
  pub fn to_have_length(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
    expected: f64,
  ) -> rquickjs::Result<()> {
    self.judge_alone(&ctx, |subject| subject.to_have_length(expected))
  }

  /// Playwright: `toHaveProperty`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a
  /// malformed property path or a value the matcher cannot compare.
  #[qjs(rename = "toHaveProperty")]
  pub fn to_have_property<'js>(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'js>,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs extracts JS arguments by value; a `&T` parameter would mean a borrowed class instance"
    )]
    path: Value<'js>,
    expected: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    let path = parse_property_path(&ctx, &path)?;
    // `undefined` is a value to look for, where it is given.
    let Some(expected) = expected.0 else {
      return self.judge_alone(&ctx, |subject| subject.to_have_property(&path, None, None));
    };
    self.judge(&ctx, expected, |subject, expected, custom| {
      subject.to_have_property(&path, Some(expected), custom)
    })
  }

  /// Playwright: `toThrow`. It is settled when it returns, as every matcher of a
  /// function is: a test that does not wait for it is not told of the failure otherwise.
  /// Only of an async function is there something to wait for.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the function's outcome does not
  /// match, or a `TypeError` when the subject is not a function or `matcher`
  /// is nothing that an error can be compared with.
  #[qjs(rename = "toThrow")]
  pub fn to_throw<'js>(&self, ctx: Ctx<'js>, matcher: Opt<Value<'js>>) -> rquickjs::Result<Value<'js>> {
    let answer: rquickjs::Result<Value<'js>> = self.function_target(&ctx, "toThrow")?.call(());
    let thrown = match answer {
      Ok(answer) => {
        if let Some(promise) = answer.into_promise() {
          let base = self.clone_with(|own| own.stack = own.stack.take().or_else(|| capture_stack(&ctx)));
          let settles_in = ctx.clone();
          let waits: SettledFuture<'js> = Box::pin(async move {
            let thrown = match promise.into_future::<Value<'js>>().await {
              Ok(_) => None,
              Err(error) => Some(caught(&ctx, error)?),
            };
            base.check_thrown(&ctx, thrown, matcher.0)
          });
          return rquickjs::promise::Promised::from(waits).into_js(&settles_in);
        }
        None
      },
      Err(error) => Some(caught(&ctx, error)?),
    };
    self.check_thrown(&ctx, thrown, matcher.0)?;
    Ok(Value::new_undefined(ctx))
  }

  /// Jest's other name for `toThrow`.
  ///
  /// # Errors
  ///
  /// As `toThrow`.
  #[qjs(rename = "toThrowError")]
  pub fn to_throw_error<'js>(&self, ctx: Ctx<'js>, matcher: Opt<Value<'js>>) -> rquickjs::Result<Value<'js>> {
    self.to_throw(ctx, matcher)
  }

  // ── Retrying function matcher ──────────────────────────────────────

  /// Playwright: `expect(callback).toPass(options?: { intervals?, timeout? })`.
  /// Retries the callback until it stops throwing. Timeout defaults to 0
  /// (unbounded, Playwright parity); intervals default to
  /// `[100, 250, 500, 1000]`. With `.not`, passes as soon as the callback
  /// throws.
  ///
  /// # Errors
  ///
  /// Rejects with an `AssertionError` when the callback is still throwing
  /// (or, with `.not`, still passing) at the timeout, or a `TypeError` when the
  /// subject is not a function.
  #[qjs(rename = "toPass")]
  pub async fn to_pass<'js>(
    &self,
    ctx: Ctx<'js>,
    call_stack: CallStack,
    options: Opt<Value<'js>>,
  ) -> rquickjs::Result<()> {
    (async move {
      let func = Persistent::save(&ctx, self.function_target(&ctx, "toPass")?);
      let o = opts_obj(&options);
      // Playwright: the call's bag, then `expect.toPass` from config,
      // then its own defaults (`matchers/matchers.ts:504-505`).
      let cfg = expect_defaults(&ctx);
      let timeout_ms = u64_field(o.as_ref(), "timeout").or(cfg.to_pass.timeout).unwrap_or(0);
      let intervals = u64_array_field(o.as_ref(), "intervals")
        .or_else(|| cfg.to_pass.intervals.clone())
        .unwrap_or_else(|| POLL_INTERVALS.to_vec());
      // Playwright treats timeout 0 as "no deadline"; the retry loop needs
      // a finite instant, so unbounded is modeled as a year.
      let timeout = if timeout_ms == 0 {
        Duration::from_hours(8760)
      } else {
        Duration::from_millis(timeout_ms)
      };
      let is_not = self.is_not;
      let body = || {
        let func = func.clone();
        let ctx = ctx.clone();
        async move {
          let call: rquickjs::Result<()> = async {
            let f = func.restore(&ctx)?;
            let v: Value<'_> = f.call(())?;
            if let Some(p) = v.as_promise() {
              let _: Value<'_> = p.clone().into_future().await?;
            }
            Ok(())
          }
          .await;
          match call {
            Ok(()) if !is_not => Ok(()),
            Ok(()) => Err(AssertionFailure::new(
              "the callback unexpectedly passed".to_string(),
              None,
            )),
            Err(e) if is_not => {
              // `.not.toPass` succeeds once the callback fails — but the
              // pending exception must be consumed or it leaks into the
              // next VM call.
              let _ = crate::caught_to_script_error(rquickjs::CaughtError::from_error(&ctx, e), "toPass");
              Ok(())
            },
            Err(e) => Err(AssertionFailure::new(
              crate::caught_to_script_error(rquickjs::CaughtError::from_error(&ctx, e), "toPass").message,
              None,
            )),
          }
        }
      };
      ferrijs_expect::to_pass_with_options(
        body,
        ferrijs_expect::ToPassOptions {
          timeout,
          intervals,
          message: self.message.clone(),
        },
      )
      .await
      .or_else(|e| {
        let stack = self.stack.as_deref().or(call_stack.0.as_deref());
        report(&ctx, e, stack)
      })
    })
    .await
  }

  // ── Snapshot matchers (test-runner host only) ────────────────────
  //
  // These need the run's snapshot directory and update mode, which live
  // runner-side, so the calls cross the `TestHostBridge`. Outside a test
  // they throw a typed error, the stance Playwright takes for snapshot
  // assertions without a runner.

  /// Playwright: `toMatchSnapshot(name?: string | string[], options?)` /
  /// `toMatchSnapshot(options?)` on a `string` or a `Buffer` —
  /// synchronous, as upstream. Text compares line by line, bytes exactly.
  ///
  /// # Errors
  ///
  /// Throws an `Error` outside a running test, an `AssertionError` on a
  /// mismatch (a soft assertion records it instead), or a `TypeError` for an
  /// unresolved promise, an unsupported subject or a malformed `options`; for a
  /// `Locator` the returned promise rejects with those instead.
  #[qjs(rename = "toMatchSnapshot")]
  pub fn to_match_snapshot<'js>(
    &self,
    ctx: Ctx<'js>,
    name_or_options: Opt<Value<'js>>,
    options: Opt<Value<'js>>,
  ) -> rquickjs::Result<Value<'js>> {
    let host = super::current_expect_host(&ctx, "expect(...).toMatchSnapshot()")?;
    let name = snapshot_name(name_or_options.0, options.0)?;
    let (is_not, is_soft) = (self.is_not, self.is_soft);
    let received = self.subject.live.clone().restore(&ctx)?;
    if received.as_promise().is_some() {
      return Err(type_error(
        &ctx,
        "An unresolved Promise was passed to toMatchSnapshot(), make sure to resolve it by adding await to it.",
      ));
    }
    let received = match received.as_string() {
      Some(text) => ferrijs_test_runner::snapshot::SnapshotValue::Text(text.to_string()?),
      None => ferrijs_test_runner::snapshot::SnapshotValue::Bytes(
        ferrijs::std::node::bytes::value_to_bytes(&ctx, &received, None)
          .map_err(|_| type_error(&ctx, "expect.toMatchSnapshot: the value must be a string or bytes"))?,
      ),
    };
    host.match_value_snapshot(received, name, is_not).or_else(|m| {
      let stack = self.stack_for_failure(&ctx);
      snapshot_failure(&ctx, is_soft, m, stack.as_deref())
    })?;
    Ok(Value::new_undefined(ctx))
  }
}

/// `expect(x).toBeNull(y)` is taken for a comparison by whoever writes it, and is none.
fn refuse_expected<'js>(ctx: &Ctx<'js>, given: Opt<Value<'js>>) -> rquickjs::Result<()> {
  match given.0.filter(|given| !given.is_undefined()) {
    None => Ok(()),
    Some(given) => {
      let shown = super::describe(ctx, given);
      let message = format!("this matcher must not have an expected argument\n\nExpected: {shown}");
      Err(type_error(ctx, message))
    },
  }
}

/// An argument that a script left out, which is `undefined` to it.
fn or_undefined<'js>(ctx: &Ctx<'js>, value: Opt<Value<'js>>) -> Value<'js> {
  value.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()))
}
