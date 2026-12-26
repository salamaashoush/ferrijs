//! `test.step`.

use super::builders::current_bridge;
use super::test_info::attach;
use super::{
  Arc, Async, Ctx, Function, Future, MaybePromise, Object, Pin, Rest, ScriptError, StepBodyError, StepExpectation,
  StepFrame, StepLocation, StepOptions, StepSpec, TestHostBridge, Value, call_site, throw_script_error,
};

/// Name of the error `stepInfo.skip()` throws to unwind its own body.
/// Swallowed at the step boundary — the step is reported skipped, the
/// test carries on. Playwright's `StepSkipError`.
const STEP_SKIP_ERROR: &str = "StepSkipError";

/// `test.step(title, body, { box, location, timeout })` and
/// `test.step.skip(...)` — opens a live reporter/trace step around the
/// body, returns the body's resolved value, re-throws its error after
/// closing the step.
///
/// Every rule (which location the step reports, what `box` re-attributes
/// to, the timeout message, when the body is skipped) is
/// `ferrijs_test_runner::step`'s; this only lowers the JS option bag and
/// mirrors `TestStepInfo` onto a JS object.
pub(super) fn make_step_fn<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
  let step = step_callable(ctx, StepExpectation::Pass)?;
  let skip = step_callable(ctx, StepExpectation::Skip)?;
  if let Some(obj) = step.as_object() {
    obj.set("skip", skip)?;
  }
  Ok(step)
}

fn step_callable<'js>(ctx: &Ctx<'js>, expectation: StepExpectation) -> rquickjs::Result<Function<'js>> {
  Function::new(
    ctx.clone(),
    Async(
      move |ctx: Ctx<'js>,
            frames: call_site::CallFrames,
            title: String,
            f: Function<'js>,
            options: rquickjs::function::Opt<Value<'js>>|
            -> Pin<Box<dyn Future<Output = rquickjs::Result<Value<'js>>> + 'js>> {
        // The option bag and the stack are read here, on the calling
        // stack: an `Async` body first runs when the VM executor polls
        // it, by which time the caller's frames are gone.
        let options = parse_step_options(&ctx, options.0.as_ref());
        Box::pin(async move {
          let bridge = current_bridge(&ctx, "test.step()")?;
          let spec = StepSpec::new(title)
            .with_options(options?)
            .with_frames(
              frames
                .0
                .into_iter()
                .map(|(file, line, column)| StepFrame::Host { file, line, column })
                .collect(),
            )
            .expecting(expectation);

          let ctx_for_body = ctx.clone();
          let bridge_for_body = Arc::clone(&bridge);
          let outcome = ferrijs_test_runner::step::run(&*bridge, spec, move |run| async move {
            let ctx = ctx_for_body;
            let step_info = build_step_info(&ctx, &bridge_for_body, &run).map_err(|e| body_error(&ctx, e))?;
            if !run.should_run_body() {
              return Ok(Value::new_undefined(ctx.clone()));
            }
            let called: rquickjs::Result<MaybePromise<'_>> = f.call((step_info.clone(),));
            let settled = match called {
              Ok(mp) => mp.into_future::<Value<'js>>().await,
              Err(e) => Err(e),
            };
            collect_step_annotations(&step_info, &run);
            match settled {
              Ok(v) => Ok(v),
              Err(e) => {
                let failure = body_error(&ctx, e);
                if failure.name == STEP_SKIP_ERROR {
                  return Ok(Value::new_undefined(ctx.clone()));
                }
                Err(failure)
              },
            }
          })
          .await;

          match outcome {
            Ok(v) => Ok(v),
            // Re-throw as a real `Error` carrying the original name and
            // message. `rquickjs::Error::new_from_js_message` would
            // render as "Error converting from js 'bdd' into type
            // 'Error': ...", and that prefix reaches the user through
            // every report the run writes.
            Err(e) => Err(crate::convert::throw_named_with_stack(
              &ctx,
              e.name(),
              e.message().to_string(),
              e.stack().map(ToString::to_string),
            )),
          }
        })
      },
    ),
  )
}

/// A JS exception, in the host-neutral shape core reports steps with.
fn body_error(ctx: &Ctx<'_>, error: rquickjs::Error) -> StepBodyError {
  match error {
    rquickjs::Error::Exception => {
      let caught = ctx.catch();
      let exception = caught.as_exception();
      StepBodyError {
        name: exception
          .and_then(|ex| ex.as_object().get::<_, String>("name").ok())
          .filter(|n| !n.is_empty())
          .unwrap_or_else(|| "Error".to_string()),
        message: exception
          .and_then(rquickjs::Exception::message)
          .unwrap_or_else(|| "step failed".to_string()),
        stack: exception.and_then(rquickjs::Exception::stack),
      }
    },
    other => StepBodyError::new("Error", other.to_string()),
  }
}

/// `{ box?, location?, timeout?, params?, subtitle? }` — Playwright's
/// option bag (`packages/playwright/types/test.d.ts`, `test.step`).
fn parse_step_options<'js>(ctx: &Ctx<'js>, options: Option<&Value<'js>>) -> rquickjs::Result<StepOptions> {
  let Some(options) = options.and_then(Value::as_object) else {
    return Ok(StepOptions::default());
  };
  let mut parsed = StepOptions {
    box_step: options.get::<_, Option<bool>>("box")?.unwrap_or(false),
    location: None,
    timeout: options
      .get::<_, Option<f64>>("timeout")?
      .filter(|ms| *ms > 0.0)
      .map(|ms| std::time::Duration::from_millis(crate::convert::f64_to_u64(ms))),
    subtitle: options.get::<_, Option<String>>("subtitle")?,
    // Reports carry the params as JSON, which is what they are written as.
    params: match options.get::<_, Option<Object<'js>>>("params")? {
      Some(params) => ctx
        .json_stringify(params)?
        .map(|text| text.to_string())
        .transpose()?
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .map(Into::into),
      None => None,
    },
  };
  if let Some(location) = options.get::<_, Option<Object<'js>>>("location")? {
    let file: String = location.get("file").map_err(|_| {
      throw_script_error(
        ctx,
        &ScriptError::internal("test.step: location needs a `file`".to_string()),
      )
    })?;
    parsed.location = Some(StepLocation {
      file,
      line: crate::convert::f64_to_u32(location.get::<_, Option<f64>>("line")?.unwrap_or(0.0)),
      column: crate::convert::f64_to_u32(location.get::<_, Option<f64>>("column")?.unwrap_or(0.0)),
    });
  }
  let _ = ctx;
  Ok(parsed)
}

/// Playwright's `TestStepInfo` (`types/test.d.ts:10700-10816`):
/// `attach`, both `skip` forms, and `titlePath`. `annotations` is on
/// upstream's implementation but not in its public interface; it is
/// mirrored here as a real array so a push reaches the step's record.
fn build_step_info<'js>(
  ctx: &Ctx<'js>,
  bridge: &Arc<dyn TestHostBridge>,
  run: &Arc<ferrijs_test_runner::step::StepRun>,
) -> rquickjs::Result<Object<'js>> {
  let obj = Object::new(ctx.clone())?;
  obj.set("titlePath", run.title_path().to_vec())?;
  obj.set("annotations", rquickjs::Array::new(ctx.clone())?)?;

  let skip_run = Arc::clone(run);
  let skip = Function::new(ctx.clone(), move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
    // `skip()` unconditional; `skip(condition, description?)`.
    if let Some(condition) = args.0.first()
      && !condition
        .as_bool()
        .unwrap_or_else(|| !condition.is_null() && !condition.is_undefined())
    {
      return Ok(());
    }
    let description = args
      .0
      .get(1)
      .and_then(Value::as_string)
      .and_then(|s| s.to_string().ok());
    skip_run.record_skip(description.clone());
    Err::<(), _>(crate::convert::throw_named(
      &ctx,
      STEP_SKIP_ERROR,
      description.unwrap_or_else(|| "step skipped".to_string()),
    ))
  })?;
  obj.set("skip", skip)?;

  let attach_bridge = Arc::clone(bridge);
  let step_id = run.step_id().to_string();
  let attach = Function::new(
    ctx.clone(),
    Async(
      move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> Pin<Box<dyn Future<Output = rquickjs::Result<()>> + 'js>> {
        let bridge = Arc::clone(&attach_bridge);
        let step_id = Some(step_id.clone());
        Box::pin(async move { attach(&ctx, bridge.as_ref(), "stepInfo.attach", &args.0, step_id).await })
      },
    ),
  )?;
  obj.set("attach", attach)?;
  Ok(obj)
}

/// Fold whatever the body pushed onto `stepInfo.annotations` into the
/// step's record, so a reporter sees it.
fn collect_step_annotations<'js>(step_info: &Object<'js>, run: &Arc<ferrijs_test_runner::step::StepRun>) {
  let Ok(annotations) = step_info.get::<_, rquickjs::Array<'js>>("annotations") else {
    return;
  };
  for entry in annotations.iter::<Object<'js>>().flatten() {
    let Ok(type_name) = entry.get::<_, String>("type") else {
      continue;
    };
    run.annotate(type_name, entry.get::<_, Option<String>>("description").ok().flatten());
  }
}
