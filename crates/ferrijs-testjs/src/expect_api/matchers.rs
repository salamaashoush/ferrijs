use super::{
  AssertionFailure, CallStack, Ctx, Duration, ExpectJs, JsLive, JsonValue, Opt, POLL_INTERVALS, Persistent,
  StringOrRegex, ThrowMatcher, ThrownError, Value, expect_defaults, opts_obj, parse_property_path,
  parse_string_or_regex, report, serde_from_js, snapshot_failure, snapshot_name, type_error, u64_array_field,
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
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    let actual = self.live(&ctx)?;
    let expected = JsLive(expected);
    self
      .live_expect(&actual)
      .to_be(&expected)
      .or_else(|e| self.live_fail(&ctx, e))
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
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    let (actual, expected) = (self.live(&ctx)?, JsLive(expected));
    let ev = self.evaluator(&ctx);
    self
      .live_expect(&actual)
      .to_equal(
        &expected,
        ev.as_ref().map(|e| e as &dyn ferrijs_expect::CustomAsymmetric),
      )
      .or_else(|e| self.live_fail(&ctx, e))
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
    expected: Value<'js>,
  ) -> rquickjs::Result<()> {
    let (actual, expected) = (self.live(&ctx)?, JsLive(expected));
    let ev = self.evaluator(&ctx);
    self
      .live_expect(&actual)
      .to_strict_equal(
        &expected,
        ev.as_ref().map(|e| e as &dyn ferrijs_expect::CustomAsymmetric),
      )
      .or_else(|e| self.live_fail(&ctx, e))
  }

  /// Playwright: `toBeNull`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeNull")]
  pub fn to_be_null(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
  ) -> rquickjs::Result<()> {
    let actual = self.live(&ctx)?;
    self
      .live_expect(&actual)
      .to_be_null()
      .or_else(|e| self.live_fail(&ctx, e))
  }

  /// Playwright: `toBeUndefined`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeUndefined")]
  pub fn to_be_undefined(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
  ) -> rquickjs::Result<()> {
    let actual = self.live(&ctx)?;
    self
      .live_expect(&actual)
      .to_be_undefined()
      .or_else(|e| self.live_fail(&ctx, e))
  }

  /// Playwright: `toBeDefined`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeDefined")]
  pub fn to_be_defined(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
  ) -> rquickjs::Result<()> {
    let actual = self.live(&ctx)?;
    self
      .live_expect(&actual)
      .to_be_defined()
      .or_else(|e| self.live_fail(&ctx, e))
  }

  /// Playwright: `toBeTruthy`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeTruthy")]
  pub fn to_be_truthy(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
  ) -> rquickjs::Result<()> {
    let actual = self.live(&ctx)?;
    self
      .live_expect(&actual)
      .to_be_truthy()
      .or_else(|e| self.live_fail(&ctx, e))
  }

  /// Playwright: `toBeFalsy`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeFalsy")]
  pub fn to_be_falsy(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
  ) -> rquickjs::Result<()> {
    let actual = self.live(&ctx)?;
    self
      .live_expect(&actual)
      .to_be_falsy()
      .or_else(|e| self.live_fail(&ctx, e))
  }

  /// Playwright: `toBeNaN`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` for a value
  /// the matcher cannot compare.
  #[qjs(rename = "toBeNaN")]
  pub fn to_be_nan(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
  ) -> rquickjs::Result<()> {
    let actual = self.live(&ctx)?;
    self
      .live_expect(&actual)
      .to_be_nan()
      .or_else(|e| self.live_fail(&ctx, e))
  }

  /// Playwright: `toBeCloseTo`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` when the
  /// subject cannot be serialized.
  #[qjs(rename = "toBeCloseTo")]
  pub fn to_be_close_to(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
    expected: f64,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs extracts JS arguments by value; a `&T` parameter would mean a borrowed class instance"
    )]
    digits: Opt<i32>,
  ) -> rquickjs::Result<()> {
    self
      .build_value_expect(&ctx)?
      .to_be_close_to(expected, digits.0)
      .or_else(|e| self.fail(&ctx, e))
  }

  /// Playwright: `toBeGreaterThan`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` when the
  /// subject cannot be serialized.
  #[qjs(rename = "toBeGreaterThan")]
  pub fn to_be_greater_than(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
    expected: f64,
  ) -> rquickjs::Result<()> {
    self
      .build_value_expect(&ctx)?
      .to_be_greater_than(expected)
      .or_else(|e| self.fail(&ctx, e))
  }

  /// Playwright: `toBeGreaterThanOrEqual`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` when the
  /// subject cannot be serialized.
  #[qjs(rename = "toBeGreaterThanOrEqual")]
  pub fn to_be_greater_than_or_equal(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
    expected: f64,
  ) -> rquickjs::Result<()> {
    self
      .build_value_expect(&ctx)?
      .to_be_greater_than_or_equal(expected)
      .or_else(|e| self.fail(&ctx, e))
  }

  /// Playwright: `toBeLessThan`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` when the
  /// subject cannot be serialized.
  #[qjs(rename = "toBeLessThan")]
  pub fn to_be_less_than(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
    expected: f64,
  ) -> rquickjs::Result<()> {
    self
      .build_value_expect(&ctx)?
      .to_be_less_than(expected)
      .or_else(|e| self.fail(&ctx, e))
  }

  /// Playwright: `toBeLessThanOrEqual`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` when the
  /// subject cannot be serialized.
  #[qjs(rename = "toBeLessThanOrEqual")]
  pub fn to_be_less_than_or_equal(
    &self,
    #[expect(
      clippy::needless_pass_by_value,
      reason = "rquickjs hands a method its `Ctx` by value"
    )]
    ctx: Ctx<'_>,
    expected: f64,
  ) -> rquickjs::Result<()> {
    self
      .build_value_expect(&ctx)?
      .to_be_less_than_or_equal(expected)
      .or_else(|e| self.fail(&ctx, e))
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
    let actual = self.live(&ctx)?;
    let expected = JsLive(expected);
    self
      .live_expect(&actual)
      .to_contain(&expected)
      .or_else(|e| self.live_fail(&ctx, e))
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
    let (actual, expected) = (self.live(&ctx)?, JsLive(expected));
    let ev = self.evaluator(&ctx);
    self
      .live_expect(&actual)
      .to_contain_equal(
        &expected,
        ev.as_ref().map(|e| e as &dyn ferrijs_expect::CustomAsymmetric),
      )
      .or_else(|e| self.live_fail(&ctx, e))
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
    let actual = self.live(&ctx)?;
    self
      .live_expect(&actual)
      .to_have_length(expected)
      .or_else(|e| self.live_fail(&ctx, e))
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
    let segments = parse_property_path(&ctx, &path)?;
    let expected = match expected.0 {
      Some(v) if !v.is_undefined() => Some(JsLive(v)),
      _ => None,
    };
    let actual = self.live(&ctx)?;
    let ev = self.evaluator(&ctx);
    self
      .live_expect(&actual)
      .to_have_property(
        &segments,
        expected.as_ref(),
        ev.as_ref().map(|e| e as &dyn ferrijs_expect::CustomAsymmetric),
      )
      .or_else(|e| self.live_fail(&ctx, e))
  }

  /// Playwright: `toMatch`.
  ///
  /// # Errors
  ///
  /// Throws an `AssertionError` when the assertion fails (a soft assertion
  /// records the failure and returns instead), or a `TypeError` when the
  /// subject cannot be serialized or `pattern` is not a string or `RegExp`.
  #[qjs(rename = "toMatch")]
  pub fn to_match<'js>(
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
    pattern: Value<'js>,
  ) -> rquickjs::Result<()> {
    let pat = parse_string_or_regex(&ctx, &pattern)?;
    self
      .build_value_expect(&ctx)?
      .to_match(&pat)
      .or_else(|e| self.fail(&ctx, e))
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
    subset: Value<'js>,
  ) -> rquickjs::Result<()> {
    let (actual, subset) = (self.live(&ctx)?, JsLive(subset));
    let ev = self.evaluator(&ctx);
    self
      .live_expect(&actual)
      .to_match_object(&subset, ev.as_ref().map(|e| e as &dyn ferrijs_expect::CustomAsymmetric))
      .or_else(|e| self.live_fail(&ctx, e))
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
    ctor: Value<'js>,
  ) -> rquickjs::Result<()> {
    let actual = self.live(&ctx)?;
    let ctor = JsLive(ctor);
    self
      .live_expect(&actual)
      .to_be_instance_of(&ctor)
      .or_else(|e| self.live_fail(&ctx, e))
  }

  /// Playwright: `toThrow`.
  ///
  /// # Errors
  ///
  /// Rejects with an `AssertionError` when the function's outcome does not
  /// match, or a `TypeError` when the subject is not a function or `matcher`
  /// is an invalid `RegExp` or an unserializable object.
  #[qjs(rename = "toThrow")]
  pub async fn to_throw<'js>(&self, ctx: Ctx<'js>, matcher: Opt<Value<'js>>) -> rquickjs::Result<()> {
    (async move {
      let f = self.function_target(&ctx, "toThrow")?;
      let call_outcome: rquickjs::Result<rquickjs::Value<'js>> = f.call(());
      // If the function returned a Promise (async fn), await it so a
      // post-microtask throw is captured.
      let final_outcome = match call_outcome {
        Ok(v) => match v.as_promise() {
          Some(p) => p.clone().into_future::<rquickjs::Value<'js>>().await,
          None => Ok(v),
        },
        Err(e) => Err(e),
      };
      let caught = match final_outcome {
        Ok(_) => None,
        Err(rquickjs::Error::Exception) => {
          let exc = ctx.catch();
          let (msg, name) = extract_error(&exc);
          Some(ThrownError {
            message: msg,
            class_name: name,
          })
        },
        Err(other) => Some(ThrownError {
          message: other.to_string(),
          class_name: None,
        }),
      };
      self.check_thrown(&ctx, caught, matcher)
    })
    .await
  }

  /// Jest's other name for `toThrow`.
  ///
  /// # Errors
  ///
  /// As `toThrow`.
  #[qjs(rename = "toThrowError")]
  pub async fn to_throw_error<'js>(&self, ctx: Ctx<'js>, matcher: Opt<Value<'js>>) -> rquickjs::Result<()> {
    self.to_throw(ctx, matcher).await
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
      Some(text) => ferrijs_test::snapshot::SnapshotValue::Text(text.to_string()?),
      None => ferrijs_test::snapshot::SnapshotValue::Bytes(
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

pub(super) fn parse_throw_matcher<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<ThrowMatcher> {
  if let Some(s) = value.as_string() {
    return Ok(ThrowMatcher::Substring(s.to_string()?));
  }
  if let Some(obj) = value.as_object() {
    if let Ok(source) = obj.get::<_, rquickjs::Value<'js>>("source")
      && let Some(s) = source.as_string()
    {
      let flags = obj
        .get::<_, rquickjs::Value<'js>>("flags")
        .ok()
        .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
        .unwrap_or_default();
      let pat = s.to_string()?;
      let re = StringOrRegex::regex(pat, flags)
        .compile()
        .transpose()
        .map_err(|e| type_error(ctx, format!("expect: invalid RegExp: {e}")))?
        .ok_or_else(|| type_error(ctx, "expect: invalid RegExp"))?;
      return Ok(ThrowMatcher::Regex(re));
    }
    // Plain object → treat as match-against-{message,name}
    let json: JsonValue = serde_from_js(ctx, value)?;
    return Ok(ThrowMatcher::Object(json));
  }
  if let Some(func) = value.as_function() {
    let name: String = func
      .get::<_, rquickjs::Value<'js>>("name")
      .ok()
      .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
      .unwrap_or_default();
    if !name.is_empty() {
      return Ok(ThrowMatcher::ClassName(name));
    }
  }
  Ok(ThrowMatcher::Any)
}

pub(super) fn extract_error<'js>(v: &Value<'js>) -> (String, Option<String>) {
  if let Some(obj) = v.as_object() {
    let msg = obj
      .get::<_, rquickjs::Value<'js>>("message")
      .ok()
      .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
      .unwrap_or_default();
    let name = obj
      .get::<_, rquickjs::Value<'js>>("name")
      .ok()
      .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
      .filter(|s| !s.is_empty());
    return (msg, name);
  }
  if let Some(s) = v.as_string() {
    return (s.to_string().unwrap_or_default(), None);
  }
  (String::new(), None)
}
