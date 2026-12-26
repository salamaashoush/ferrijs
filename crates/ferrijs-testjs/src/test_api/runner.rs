use ferrijs_test::host::ConfigDocument;
use rquickjs::function::This;
use rquickjs::object::{Accessor, Property};

use super::builders::{BASE_FIXTURE_SET, current_bridge, namespace, optional_bridge, runtime_modifier, truthy};
use super::registry::{
  AnnotationsMirror, CurrentTest, FixtureBox, PendingFixture, TestRegistry, WorkerFixture, fold_pushed_annotations,
  with_test_registry,
};
use super::{
  Arc, Async, CatchResultExt, CollectedFixture, Ctx, FixtureScope, FixtureSlot, Function, Future, MaybePromise, Mutex,
  Object, Persistent, Pin, Promise, Rest, RunTestSpec, ScriptError, StepBodyError, StepExpectation, StepFrame,
  StepLocation, StepOptions, StepSpec, TEST_SKIP_SENTINEL, TestHostBridge, TestInfoData, TestWorldData, Value,
  call_site, caught_to_script_error, fixture_graph, throw_script_error,
};

// ── Invocation ───────────────────────────────────────────────────────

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
/// `ferrijs_test::step`'s; this only lowers the JS option bag and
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
          let outcome = ferrijs_test::step::run(&*bridge, spec, move |run| async move {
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
  run: &Arc<ferrijs_test::step::StepRun>,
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
        let step_id = step_id.clone();
        Box::pin(async move {
          let (name, content_type, source) = parse_attach_args(&ctx, &args.0)?;
          let bytes = match source {
            AttachSource::Bytes(b) => b,
            AttachSource::Path(p) => tokio::fs::read(&p).await.map_err(|e| {
              throw_script_error(
                &ctx,
                &ScriptError::internal(format!("stepInfo.attach: reading {p}: {e}")),
              )
            })?,
          };
          bridge.attach(name, content_type, bytes, Some(step_id)).await;
          Ok(())
        })
      },
    ),
  )?;
  obj.set("attach", attach)?;
  Ok(obj)
}

/// Fold whatever the body pushed onto `stepInfo.annotations` into the
/// step's record, so a reporter sees it.
fn collect_step_annotations<'js>(step_info: &Object<'js>, run: &Arc<ferrijs_test::step::StepRun>) {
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

fn se(e: impl std::fmt::Display) -> ScriptError {
  ScriptError::internal(e.to_string())
}

/// The methods of `testInfo` that ask for the running test when they are called, which
/// every test of a realm has from here.
fn shared_methods<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>, ScriptError> {
  if let Some(kept) = with_test_registry(ctx, |r| r.info_methods.clone())? {
    return kept.restore(ctx).map_err(se);
  }
  let methods = Object::new(ctx.clone()).map_err(se)?;
  for kind in ["skip", "fixme", "fail", "slow"] {
    let f = Function::new(ctx.clone(), move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
      runtime_modifier(&ctx, kind, &args.0)
    })
    .map_err(se)?;
    methods.set(kind, f).map_err(se)?;
  }
  let set_timeout = Function::new(ctx.clone(), |ctx: Ctx<'js>, ms: f64| -> rquickjs::Result<()> {
    current_bridge(&ctx, "testInfo.setTimeout()")?.set_timeout_override(crate::convert::f64_to_u64(ms));
    Ok(())
  })
  .map_err(se)?;
  methods.set("setTimeout", set_timeout).map_err(se)?;
  let kept = Persistent::save(ctx, methods.clone());
  with_test_registry(ctx, |r| r.info_methods = Some(kept))?;
  Ok(methods)
}

/// `testInfo.config`, which becomes a plain member once it is read or assigned.
fn lend_config<'js>(ctx: &Ctx<'js>, obj: &Object<'js>, config: &ConfigDocument) -> rquickjs::Result<()> {
  fn settle<'js>(on: &Object<'js>, value: Value<'js>) -> rquickjs::Result<()> {
    on.prop("config", Property::from(value).writable().enumerable().configurable())
  }
  let config = config.clone();
  let read = move |ctx: Ctx<'js>, this: This<Object<'js>>| -> rquickjs::Result<Value<'js>> {
    let made = crate::convert::json_to_js(&ctx, &config.get())?;
    settle(&this.0, made.clone())?;
    Ok(made)
  };
  let write = |this: This<Object<'js>>, value: Value<'js>| settle(&this.0, value);
  let _ = ctx;
  obj.prop("config", Accessor::new(read, write).enumerable().configurable())
}

fn build_test_info<'js>(
  ctx: &Ctx<'js>,
  info: &TestInfoData,
  bridge: &Arc<dyn TestHostBridge>,
  annotations: &AnnotationsMirror,
) -> Result<Object<'js>, ScriptError> {
  let obj = Object::new_proto(ctx.clone(), Some(&shared_methods(ctx)?)).map_err(se)?;
  set_test_info_fields(ctx, &obj, info)?;

  // Live getters backed by the bridge: annotations grows via
  // `annotate()` and pushes, attachmentCount via `attach()`.
  install_bridge_getter(ctx, &obj, "annotations", {
    let bridge = Arc::clone(bridge);
    let mirror = annotations.clone();
    move |ctx: &Ctx<'js>| -> rquickjs::Result<Value<'js>> { Ok(mirror.sync(ctx, bridge.as_ref())?.into_value()) }
  })
  .map_err(se)?;
  install_bridge_getter(ctx, &obj, "attachmentCount", {
    let bridge = Arc::clone(bridge);
    move |ctx: &Ctx<'js>| -> rquickjs::Result<Value<'js>> {
      rquickjs::IntoJs::into_js(u32::try_from(bridge.attachment_count()).unwrap_or(u32::MAX), ctx)
    }
  })
  .map_err(se)?;
  install_bridge_getter(ctx, &obj, "errors", {
    let bridge = Arc::clone(bridge);
    move |ctx: &Ctx<'js>| -> rquickjs::Result<Value<'js>> { rquickjs::IntoJs::into_js(bridge.errors(), ctx) }
  })
  .map_err(se)?;

  // testInfo.attach(name, contentType, body[, opts]) — positional — or
  // Playwright's testInfo.attach(name, { body?, contentType?, path? }).
  obj.set("attach", make_attach_fn(ctx, bridge)?).map_err(se)?;

  let annotate_bridge = Arc::clone(bridge);
  let annotate = Function::new(
    ctx.clone(),
    move |kind: String, description: rquickjs::function::Opt<String>| {
      annotate_bridge.annotate(kind, description.0);
    },
  )
  .map_err(se)?;
  obj.set("annotate", annotate).map_err(se)?;

  let output_bridge = Arc::clone(bridge);
  let output_path = Function::new(ctx.clone(), move |parts: Rest<String>| {
    output_bridge.output_path(&parts.0)
  })
  .map_err(se)?;
  obj.set("outputPath", output_path).map_err(se)?;
  obj
    .set("snapshotPath", make_snapshot_path_fn(ctx, bridge)?)
    .map_err(se)?;

  Ok(obj)
}

/// The plain data fields of `testInfo`.
fn set_test_info_fields<'js>(ctx: &Ctx<'js>, obj: &Object<'js>, info: &TestInfoData) -> Result<(), ScriptError> {
  obj.set("title", info.title.clone()).map_err(se)?;
  obj.set("titlePath", info.title_path.clone()).map_err(se)?;
  obj.set("file", info.file.clone()).map_err(se)?;
  obj.set("line", info.line).map_err(se)?;
  obj.set("column", info.column).map_err(se)?;
  obj.set("retry", info.retry).map_err(se)?;
  obj.set("workerIndex", info.worker_index).map_err(se)?;
  obj.set("parallelIndex", info.parallel_index).map_err(se)?;
  obj.set("repeatEachIndex", info.repeat_each_index).map_err(se)?;
  obj.set("timeout", info.timeout_ms).map_err(se)?;
  obj.set("expectedStatus", info.expected_status.clone()).map_err(se)?;
  obj.set("tags", info.tags.clone()).map_err(se)?;
  obj.set("outputDir", info.output_dir.clone()).map_err(se)?;
  obj.set("snapshotDir", info.snapshot_dir.clone()).map_err(se)?;
  obj.set("snapshotSuffix", info.snapshot_suffix.clone()).map_err(se)?;
  lend_config(ctx, obj, &info.config).map_err(se)?;
  // A config without projects runs Playwright's one unnamed project, so
  // `testInfo.project` is always there, its name empty.
  let project = Object::new(ctx.clone()).map_err(se)?;
  project
    .set("name", info.project_name.clone().unwrap_or_default())
    .map_err(se)?;
  obj.set("project", project).map_err(se)?;
  Ok(())
}

/// `testInfo.attach`.
fn make_attach_fn<'js>(ctx: &Ctx<'js>, bridge: &Arc<dyn TestHostBridge>) -> Result<Function<'js>, ScriptError> {
  let attach_bridge = Arc::clone(bridge);
  Function::new(
    ctx.clone(),
    Async(
      move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> Pin<Box<dyn Future<Output = rquickjs::Result<()>> + 'js>> {
        let bridge = Arc::clone(&attach_bridge);
        Box::pin(async move {
          let (name, content_type, source) = parse_attach_args(&ctx, &args.0)?;
          let bytes = match source {
            AttachSource::Bytes(b) => b,
            AttachSource::Path(p) => tokio::fs::read(&p).await.map_err(|e| {
              throw_script_error(
                &ctx,
                &ScriptError::internal(format!("testInfo.attach: reading {p}: {e}")),
              )
            })?,
          };
          bridge.attach(name, content_type, bytes, None).await;
          Ok(())
        })
      },
    ),
  )
  .map_err(se)
}

/// `testInfo.snapshotPath(...)`.
fn make_snapshot_path_fn<'js>(ctx: &Ctx<'js>, bridge: &Arc<dyn TestHostBridge>) -> Result<Function<'js>, ScriptError> {
  let snap_bridge = Arc::clone(bridge);
  // Playwright: `snapshotPath(...name: string[])` and
  // `snapshotPath(name, { kind })` (`worker/testInfo.ts:644-662`) — a
  // trailing object is the options bag, everything before it is a path.
  Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<String> {
      let mut parts: Vec<String> = Vec::with_capacity(args.0.len());
      let mut kind = "snapshot".to_string();
      let last = args.0.len().saturating_sub(1);
      for (index, value) in args.0.iter().enumerate() {
        if index == last
          && let Some(obj) = value.as_object()
          && !value.is_string()
        {
          if let Some(k) = obj.get::<_, Option<String>>("kind")? {
            kind = k;
          }
          break;
        }
        if let Some(s) = value.as_string() {
          parts.push(s.to_string()?);
        }
      }
      snap_bridge
        .snapshot_path(&parts, &kind)
        .map_err(|message| throw_script_error(&ctx, &ScriptError::internal(message)))
    },
  )
  .map_err(se)
}

fn install_bridge_getter<'js>(
  ctx: &Ctx<'js>,
  target: &Object<'js>,
  name: &str,
  getter: impl Fn(&Ctx<'js>) -> rquickjs::Result<Value<'js>> + 'js,
) -> rquickjs::Result<()> {
  let _ = ctx;
  let read = move |ctx: Ctx<'js>| getter(&ctx);
  target.prop(name, Accessor::from(read).configurable())
}

enum AttachSource {
  Bytes(Vec<u8>),
  Path(String),
}

fn parse_attach_args<'js>(ctx: &Ctx<'js>, args: &[Value<'js>]) -> rquickjs::Result<(String, String, AttachSource)> {
  let name = args
    .first()
    .and_then(Value::as_string)
    .ok_or_else(|| {
      throw_script_error(
        ctx,
        &ScriptError::internal("testInfo.attach: name must be a string".to_string()),
      )
    })?
    .to_string()?;
  // Positional: (name, contentType, body[, opts]).
  if let Some(ct) = args.get(1).and_then(Value::as_string) {
    let content_type = ct.to_string()?;
    let body = args
      .get(2)
      .ok_or_else(|| throw_script_error(ctx, &ScriptError::internal("testInfo.attach: missing body".to_string())))?;
    let bytes = ferrijs::std::node::bytes::value_to_bytes(ctx, body, None)?;
    return Ok((name, content_type, AttachSource::Bytes(bytes)));
  }
  // Option bag: (name, { body?, contentType?, path? }).
  let Some(opts) = args.get(1).and_then(Value::as_object) else {
    return Err(throw_script_error(
      ctx,
      &ScriptError::internal(
        "testInfo.attach: second argument must be a content type or an options object".to_string(),
      ),
    ));
  };
  let content_type = opts
    .get::<_, Value<'js>>("contentType")
    .ok()
    .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()));
  if let Ok(path) = opts.get::<_, String>("path") {
    crate::convert::readable(ctx, std::path::Path::new(&path))?;
    let content_type = content_type.unwrap_or_else(|| "application/octet-stream".to_string());
    return Ok((name, content_type, AttachSource::Path(path)));
  }
  let body: Value<'js> = opts.get("body").map_err(|_| {
    throw_script_error(
      ctx,
      &ScriptError::internal("testInfo.attach: options need `body` or `path`".to_string()),
    )
  })?;
  let default_ct = if body.as_string().is_some() {
    "text/plain"
  } else {
    "application/octet-stream"
  };
  let bytes = ferrijs::std::node::bytes::value_to_bytes(ctx, &body, None)?;
  Ok((
    name,
    content_type.unwrap_or_else(|| default_ct.to_string()),
    AttachSource::Bytes(bytes),
  ))
}

/// Build the per-test fixtures object (`{ testInfo, ...custom }`) and
/// register it as the VM's current test.
pub(crate) fn set_current_test(
  ctx: &Ctx<'_>,
  world: &TestWorldData,
  bridge: Arc<dyn TestHostBridge>,
) -> Result<(), ScriptError> {
  let obj = Object::new(ctx.clone()).map_err(se)?;
  let annotations = AnnotationsMirror::new(ctx).map_err(se)?;
  let info_obj = build_test_info(ctx, &world.info, &bridge, &annotations)?;
  obj.set("testInfo", info_obj.clone()).map_err(se)?;
  // The `expect` block this test's project resolved to — every bare
  // `expect(...)` the body makes starts from its timeout.
  crate::expect_api::set_expect_defaults(ctx, Arc::clone(&world.expect));

  let world_saved = Persistent::save(ctx, obj);
  let info_saved = Persistent::save(ctx, info_obj);
  with_test_registry(ctx, |r| {
    r.current = Some(CurrentTest {
      world: world_saved,
      test_info: info_saved,
      bridge,
      pending: Vec::new(),
      annotations,
    });
  })
}

/// The `test.extend` chain for a fixture set, in extend order — the
/// input to [`fixture_graph`]'s Playwright-shaped resolution.
pub(crate) fn fixture_slots(reg: &TestRegistry, fixture_set: usize) -> Vec<FixtureSlot> {
  reg
    .fixture_sets
    .get(fixture_set)
    .map_or_default(Vec::as_slice)
    .iter()
    .map(|&i| {
      let f = &reg.fixtures[i];
      FixtureSlot {
        reg: i,
        name: f.name.clone(),
        deps: f.deps.clone(),
        auto: f.auto,
        scope: f.scope,
        option: f.option,
      }
    })
    .collect()
}

/// Every fixture registration in this VM, in registration order — the
/// table [`fixture_set_table`]'s indices point into.
pub(crate) fn fixture_table(reg: &TestRegistry) -> Vec<CollectedFixture> {
  reg
    .fixtures
    .iter()
    .map(|f| CollectedFixture {
      name: f.name.clone(),
      scope: f.scope,
      auto: f.auto,
      option: f.option,
      deps: f.deps.clone(),
    })
    .collect()
}

/// Resolve the custom fixtures a test (plus its each-hooks) needs, in
/// dependency order, running `use()`-handshake factories to their
/// suspension point. Worker-scoped fixtures are set up once per VM and
/// reused.
/// Playwright's per-function unknown-parameter check
/// (`common/fixtures.ts:250-256`), applied before anything is resolved.
///
/// The built-in set is core's, not this world's key set: a `beforeAll`
/// world carries no `page`, and answering `beforeAll hook has unknown
/// parameter "page"` for a name the runtime plainly knows would be a
/// worse lie than the `undefined` this replaces. A name of the wrong
/// SCOPE is a different failure and is deliberately not decided here.
///
/// Playwright raises these as load errors, failing every test in the
/// file; here they are raised per function, so only the test that asks
/// for the name fails.
pub(crate) fn validate_requested_names<'js>(
  ctx: &Ctx<'js>,
  world_obj: &Object<'js>,
  fixture_set: usize,
  functions: &[(String, Vec<String>)],
) -> Result<(), ScriptError> {
  let slots = with_test_registry(ctx, |r| fixture_slots(r, fixture_set))?;
  let is_builtin = |name: &str| {
    ferrijs_test::fixture_graph::BUILTIN_FIXTURES.contains(&name) || world_obj.contains_key(name).unwrap_or(false)
  };
  for (prefix, requested) in functions {
    fixture_graph::validate_requested(&slots, requested, &is_builtin, prefix).map_err(ScriptError::internal)?;
  }
  Ok(())
}

pub(crate) async fn resolve_custom_fixtures<'js>(
  ctx: &Ctx<'js>,
  world_obj: &Object<'js>,
  fixture_set: usize,
  requested: &[String],
  use_options: &serde_json::Value,
  source_label: &str,
) -> Result<(), ScriptError> {
  let slots = with_test_registry(ctx, |r| fixture_slots(r, fixture_set))?;
  // A name the runtime already put on the fixtures object IS the base
  // implementation an override shadows (`page`, `context`, `request`,
  // `browser`, the config scalars). That is the only thing separating a
  // legitimate override from a self-reference with nothing under it.
  let is_builtin = |name: &str| world_obj.contains_key(name).unwrap_or(false);
  let ordered = fixture_graph::resolution_order(&slots, requested, &is_builtin).map_err(ScriptError::internal)?;

  for pos in ordered {
    resolve_one_fixture(ctx, world_obj, slots[pos].reg, use_options, source_label).await?;
  }
  Ok(())
}

async fn resolve_one_fixture<'js>(
  ctx: &Ctx<'js>,
  world_obj: &Object<'js>,
  reg_idx: usize,
  use_options: &serde_json::Value,
  source_label: &str,
) -> Result<(), ScriptError> {
  enum Plan {
    CachedWorker(Persistent<Value<'static>>),
    Static(Option<Persistent<Value<'static>>>),
    Factory {
      factory: Persistent<Function<'static>>,
      worker_scoped: bool,
    },
  }
  let (name, option, plan, setup) = with_test_registry(ctx, |r| {
    let f = &r.fixtures[reg_idx];
    let plan = if let Some(cached) = r.worker_fixtures.get(&reg_idx) {
      Plan::CachedWorker(cached.value.clone())
    } else if let Some(factory) = &f.factory {
      Plan::Factory {
        factory: factory.clone(),
        worker_scoped: f.scope == FixtureScope::Worker,
      }
    } else {
      Plan::Static(f.static_value.clone())
    };
    (
      f.name.clone(),
      f.option,
      plan,
      FixtureSetup {
        timeout_ms: f.timeout_ms,
        title: f.title.clone(),
        boxed: f.boxed,
      },
    )
  })?;

  // An option fixture named in a `use` bag takes that value whatever
  // its declaration was: Playwright replaces the registration's `fn`
  // with the override, and a value that came out of a config file is
  // never a factory (`common/fixtures.ts:98-101`).
  let override_v = option.then(|| use_options.get(&name)).flatten();

  match (plan, override_v) {
    (Plan::CachedWorker(value), _) => {
      let v = value.restore(ctx).map_err(se)?;
      world_obj.set(name.as_str(), v).map_err(se)?;
      Ok(())
    },
    (_, Some(json)) => {
      let v = crate::convert::json_to_js(ctx, json).map_err(se)?;
      world_obj.set(name.as_str(), v).map_err(se)?;
      Ok(())
    },
    (Plan::Static(value), None) => {
      let v: Value<'_> = match value {
        Some(saved) => saved.restore(ctx).map_err(se)?,
        None => Value::new_undefined(ctx.clone()),
      };
      world_obj.set(name.as_str(), v).map_err(se)?;
      Ok(())
    },
    (Plan::Factory { factory, worker_scoped }, None) => {
      Box::pin(setup.around(ctx, &name, || {
        run_fixture_factory(ctx, world_obj, reg_idx, &name, factory, worker_scoped, source_label)
      }))
      .await
    },
  }
}

/// What a fixture's step is called: `{ title }` when it has one, the
/// fixture's own name otherwise, quoted inside `Fixture "…"`
/// (`worker/fixtureRunner.ts:48-50`).
pub(super) fn fixture_step_title(title: Option<&str>, name: &str) -> String {
  format!("Fixture \"{}\"", title.unwrap_or(name))
}

/// The `{ timeout, title, box }` half of a fixture's option bag.
struct FixtureSetup {
  timeout_ms: Option<u64>,
  title: Option<String>,
  boxed: Option<FixtureBox>,
}

impl FixtureSetup {
  /// Run a fixture's setup as Playwright runs it: inside a step titled
  /// `Fixture "name"`, under its own timeout.
  ///
  /// `box: 'self'` opens no step — the fixture still runs, it just does
  /// not appear — and `box: true` keeps the step but marks it grouped,
  /// which is what keeps a framework's own fixtures out of the way of a
  /// test's steps (`worker/fixtureRunner.ts:47-53`).
  async fn around<F, Fut>(&self, ctx: &Ctx<'_>, name: &str, body: F) -> Result<(), ScriptError>
  where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), ScriptError>>,
  {
    let run = async {
      match self.timeout_ms {
        Some(ms) if ms > 0 => match tokio::time::timeout(std::time::Duration::from_millis(ms), body()).await {
          Ok(r) => r,
          Err(_) => Err(ScriptError::internal(format!(
            "fixture `{name}` setup timed out after {ms}ms"
          ))),
        },
        _ => body().await,
      }
    };
    if self.boxed == Some(FixtureBox::SelfOnly) {
      return run.await;
    }
    let Some(bridge) = optional_bridge(ctx) else {
      // No test is running (collection, a worker-scope setup outside a
      // test): the fixture still resolves, it just has nothing to
      // attach a step to.
      return run.await;
    };
    let mut spec = ferrijs_test::step::StepSpec::new(fixture_step_title(self.title.as_deref(), name));
    spec.category = ferrijs_test::model::StepCategory::Fixture;
    if self.boxed == Some(FixtureBox::Group) {
      // Upstream marks a boxed fixture's step `group: 'configuration'`
      // for one a user registered (`worker/fixtureRunner.ts:52`).
      // There is no framework-registered boxed fixture, so that
      // is the only group reachable here.
      spec.metadata = Some(serde_json::json!({ "group": "configuration" }));
    }
    ferrijs_test::step::run(&*bridge, spec, move |_run| async move {
      run
        .await
        .map_err(|e| ferrijs_test::step::StepBodyError::new("Error", e.message))
    })
    .await
    .map_err(|f| ScriptError::internal(f.message()))
  }
}

/// A fixture function's third argument: the running test's `testInfo`
/// for a test-scoped fixture, and for a worker-scoped one the worker's
/// part of it (`workerIndex`, `parallelIndex`, `project`), which every
/// test in the worker shares. `undefined` when no test is running.
fn fixture_info<'js>(ctx: &Ctx<'js>, worker_scoped: bool) -> Result<Value<'js>, ScriptError> {
  let saved = with_test_registry(ctx, |r| r.current.as_ref().map(|c| c.test_info.clone()))?;
  let Some(info) = saved else {
    return Ok(Value::new_undefined(ctx.clone()));
  };
  let info = info.restore(ctx).map_err(se)?;
  if !worker_scoped {
    return Ok(info.into_value());
  }
  let worker = Object::new(ctx.clone()).map_err(se)?;
  for key in ["workerIndex", "parallelIndex", "project", "config"] {
    let value: Value<'js> = info.get(key).map_err(se)?;
    if !value.is_undefined() {
      worker.set(key, value).map_err(se)?;
    }
  }
  Ok(worker.into_value())
}

/// Run one `use()`-handshake factory to its suspension point: call
/// `factory(fixtures, use, info)`, drive it on the VM schedular, and wait
/// until it either calls `use(value)` (setup done, factory parked on
/// the gate promise) or settles without doing so (error).
async fn run_fixture_factory<'js>(
  ctx: &Ctx<'js>,
  world_obj: &Object<'js>,
  reg_idx: usize,
  name: &str,
  factory: Persistent<Function<'static>>,
  worker_scoped: bool,
  source_label: &str,
) -> Result<(), ScriptError> {
  let factory = factory.restore(ctx).map_err(se)?;
  let (setup_tx, mut setup_rx) = tokio::sync::oneshot::channel::<()>();
  let setup_slot: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>> = Arc::new(Mutex::new(Some(setup_tx)));

  let use_name = name.to_string();
  let use_fn = Function::new(
    ctx.clone(),
    // `use()` with no value is a fixture that provides nothing, only
    // setup and teardown around the test: its value is `undefined`.
    move |ctx: Ctx<'js>, value: rquickjs::function::Opt<Value<'js>>| -> rquickjs::Result<Promise<'js>> {
      let value = value.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
      let (gate, resolve, _reject) = Promise::new(&ctx)?;
      let resolve_saved = Persistent::save(&ctx, resolve);
      let value_saved = Persistent::save(&ctx, value.clone());
      let world = with_test_registry(&ctx, |r| {
        if worker_scoped {
          r.worker_fixtures.insert(
            reg_idx,
            WorkerFixture {
              name: use_name.clone(),
              value: value_saved,
              gate_resolve: Some(resolve_saved),
              done_rx: None,
            },
          );
        } else if let Some(c) = r.current.as_mut() {
          c.pending.push(PendingFixture {
            name: use_name.clone(),
            gate_resolve: Some(resolve_saved),
            done_rx: None,
          });
        }
        r.current.as_ref().map(|c| c.world.clone())
      })
      .map_err(|e| throw_script_error(&ctx, &e))?;
      if let Some(w) = world {
        let w = w.restore(&ctx)?;
        w.set(use_name.as_str(), value)?;
      }
      let tx = setup_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
      if let Some(tx) = tx {
        let _ = tx.send(());
      }
      Ok(gate)
    },
  )
  .map_err(se)?;

  let info = fixture_info(ctx, worker_scoped)?;
  let called: rquickjs::Result<MaybePromise<'_>> = factory.call((world_obj.clone(), use_fn, info));
  let mp = called.catch(ctx).map_err(|e| {
    let inner = caught_to_script_error(e, source_label);
    ScriptError::internal(format!("fixture `{name}` setup failed: {}", inner.message))
  })?;
  let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
  let fut = mp.into_future::<Value<'_>>();
  let ctx2 = ctx.clone();
  let label = source_label.to_string();
  ctx.spawn(async move {
    let r = match fut.await.catch(&ctx2) {
      Ok(_) => Ok(()),
      Err(e) => Err(caught_to_script_error(e, &label).message),
    };
    let _ = done_tx.send(r);
  });

  let setup_outcome = tokio::select! {
    setup = &mut setup_rx => setup,
    done = &mut done_rx => {
      return match done {
        Ok(Err(msg)) => Err(ScriptError::internal(format!("fixture `{name}` setup failed: {msg}"))),
        _ => Err(ScriptError::internal(format!(
          "fixture `{name}` factory finished without calling use()"
        ))),
      };
    },
  };
  if setup_outcome.is_err() {
    // The setup channel closed without a send: the factory settled (or
    // was collected) without ever calling `use()` — the completion
    // channel tells which.
    return match done_rx.await {
      Ok(Err(msg)) => Err(ScriptError::internal(format!("fixture `{name}` setup failed: {msg}"))),
      _ => Err(ScriptError::internal(format!(
        "fixture `{name}` factory finished without calling use()"
      ))),
    };
  }

  // Park the completion receiver for teardown.
  with_test_registry(ctx, |r| {
    if worker_scoped {
      if let Some(w) = r.worker_fixtures.get_mut(&reg_idx) {
        w.done_rx = Some(done_rx);
      }
    } else if let Some(c) = r.current.as_mut()
      && let Some(p) = c.pending.iter_mut().rev().find(|p| p.name == name)
    {
      p.done_rx = Some(done_rx);
    }
  })
}

/// Resume suspended test-scoped fixture factories (LIFO) and await
/// their teardown halves. Returns the first teardown error.
pub(crate) async fn teardown_test_fixtures(ctx: &Ctx<'_>) -> Result<(), ScriptError> {
  let mut first_err: Option<ScriptError> = None;
  loop {
    let entry = with_test_registry(ctx, |r| r.current.as_mut().and_then(|c| c.pending.pop()))?;
    let Some(mut entry) = entry else { break };
    if let Some(resolve) = entry.gate_resolve.take() {
      let resolve = resolve.restore(ctx).map_err(se)?;
      let called: rquickjs::Result<()> = resolve.call((Value::new_undefined(ctx.clone()),));
      if let Err(e) = called.catch(ctx) {
        let msg = caught_to_script_error(e, "fixture teardown").message;
        first_err
          .get_or_insert_with(|| ScriptError::internal(format!("fixture `{}` teardown failed: {msg}", entry.name)));
        continue;
      }
    }
    if let Some(done_rx) = entry.done_rx.take()
      && let Ok(Err(msg)) = done_rx.await
    {
      first_err
        .get_or_insert_with(|| ScriptError::internal(format!("fixture `{}` teardown failed: {msg}", entry.name)));
    }
  }
  match first_err {
    Some(e) => Err(e),
    None => Ok(()),
  }
}

/// A failure caught from test code, with the `matcherResult.ariaSnapshot`
/// an `expect` failure carries, which the host needs alongside the
/// message to write `error-context.md`.
struct Thrown {
  error: ScriptError,
  aria_snapshot: Option<String>,
}

impl Thrown {
  fn caught(caught: rquickjs::CaughtError<'_>, source: &str) -> Self {
    let thrown = match &caught {
      rquickjs::CaughtError::Exception(e) => Some(e.as_object()),
      rquickjs::CaughtError::Value(v) => v.as_object(),
      rquickjs::CaughtError::Error(_) => None,
    };
    let aria_snapshot = thrown
      .and_then(|e| e.get::<_, Object<'_>>("matcherResult").ok())
      .and_then(|r| r.get::<_, Option<String>>("ariaSnapshot").ok().flatten());
    Self {
      error: caught_to_script_error(caught, source),
      aria_snapshot,
    }
  }
}

impl From<ScriptError> for Thrown {
  fn from(error: ScriptError) -> Self {
    Self {
      error,
      aria_snapshot: None,
    }
  }
}

/// Resume every suspended worker-scoped fixture factory — the glue
/// calls this once per worker session after the run completes.
///
/// # Errors
///
/// When the VM has shut down, the test registry is missing, or a fixture's
/// teardown throws (the first failure is returned once every fixture has
/// been resumed).
pub async fn teardown_worker_fixtures(vm: &ferrijs::VmHandle) -> Result<(), ScriptError> {
  ferrijs::vm_with!(vm => |ctx| {
    let mut first_err: Option<ScriptError> = None;
    loop {
      // Highest registration index first: within an extend chain that is
      // reverse setup order, so an override is torn down before the
      // super it shadows (hash order would be arbitrary).
      let entry = with_test_registry(&ctx, |r| {
        let key = r.worker_fixtures.keys().copied().max();
        key.and_then(|k| r.worker_fixtures.remove(&k))
      })?;
      let Some(mut fixture) = entry else { break };
      let name = fixture.name.clone();
      if let Some(resolve) = fixture.gate_resolve.take() {
        let resolve = resolve.restore(&ctx).map_err(se)?;
        let called: rquickjs::Result<()> = resolve.call((Value::new_undefined(ctx.clone()),));
        if let Err(e) = called.catch(&ctx) {
          let msg = caught_to_script_error(e, "fixture teardown").message;
          first_err.get_or_insert_with(|| ScriptError::internal(format!("fixture `{name}` teardown failed: {msg}")));
          continue;
        }
      }
      if let Some(done_rx) = fixture.done_rx.take()
        && let Ok(Err(msg)) = done_rx.await
      {
        first_err.get_or_insert_with(|| ScriptError::internal(format!("fixture `{name}` teardown failed: {msg}")));
      }
    }
    match first_err {
      Some(e) => Err(e),
      None => Ok(()),
    }
  })
  .await?
}

/// Names of custom fixtures a test + its each-hooks request (their
/// requested lists intersected with the fixture set happens in
/// `resolve_custom_fixtures`).
/// What each function of this test asks for, labelled the way
/// Playwright labels it in the unknown-parameter message
/// (`common/poolBuilder.ts:66-71`: `'Test'` for the body,
/// `hook.type + ' hook'` for each hook).
fn requested_per_function(reg: &TestRegistry, spec: &RunTestSpec) -> Vec<(String, Vec<String>)> {
  let mut out = vec![(
    "Test".to_string(),
    reg.test_requests(spec.test_idx).cloned().unwrap_or_default(),
  )];
  for &h in spec.hooks_before.iter().chain(spec.hooks_after.iter()) {
    let hook = &reg.hooks[h];
    out.push((
      format!("{} hook", hook.kind),
      reg.hook_requests(h).cloned().unwrap_or_default(),
    ));
  }
  for &m in &spec.modifiers {
    let modifier = &reg.modifiers[m];
    out.push((
      format!("{} modifier", modifier.kind),
      reg.modifier_requests(m).cloned().unwrap_or_default(),
    ));
  }
  out
}

fn requested_names(reg: &TestRegistry, spec: &RunTestSpec) -> Vec<String> {
  let mut names: Vec<String> = Vec::new();
  let mut add = |req: Option<&Vec<String>>| {
    if let Some(list) = req {
      for n in list {
        if !names.contains(n) {
          names.push(n.clone());
        }
      }
    }
  };
  add(reg.test_requests(spec.test_idx));
  for &h in spec.hooks_before.iter().chain(spec.hooks_after.iter()) {
    add(reg.hook_requests(h));
  }
  for &m in &spec.modifiers {
    add(reg.modifier_requests(m));
  }
  names
}

/// Execute one registered test end-to-end inside the worker's VM:
/// build the fixtures object, resolve custom fixtures, run each-hooks
/// and the body, tear down, and clear the current-test slot. The
/// returned error carries the raw (bundled) stack — the glue remaps it.
///
/// # Errors
///
/// When the VM has shut down, `spec.test_idx` is out of range, setting up
/// the test fails, the body or a hook throws, or a fixture's teardown fails.
pub async fn run_test(
  vm: &ferrijs::VmHandle,
  spec: RunTestSpec,
  world: TestWorldData,
  bridge: Arc<dyn TestHostBridge>,
) -> Result<(), ScriptError> {
  ferrijs::vm_with!(vm => |ctx| {
    let test_count = with_test_registry(&ctx, |r| r.tests.len())?;
    if spec.test_idx >= test_count {
      return Err(ScriptError::internal(format!(
        "test index {} out of range ({} registered)",
        spec.test_idx, test_count
      )));
    }
    set_current_test(&ctx, &world, Arc::clone(&bridge))?;

    let result = drive_current_test(&ctx, &spec, &world).await;

    fold_pushed_annotations(&ctx);
    let teardown = teardown_test_fixtures(&ctx).await;
    let _ = with_test_registry(&ctx, |r| r.current = None);
    match (result, teardown) {
      (Err(e), _) | (Ok(()), Err(e)) => Err(e),
      (Ok(()), Ok(())) => Ok(()),
    }
  })
  .await?
}

/// The globals a plain script sees for the length of its run: the test's
/// own fixtures, under the names a test body destructures them by.
const SCRIPT_FIXTURES: [&str; 4] = ["page", "context", "browser", "request"];

/// Execute a plain script as the body of one test: the base chain's
/// fixtures (an extension's auto fixtures and overrides included) are set
/// up as for any test, put on the global object together with the base
/// `test`, and the script's module evaluates from its own bytecode, so
/// every run starts from a fresh top level and its frames map through its
/// own source map onto the file the user wrote.
///
/// # Errors
///
/// When the VM has shut down, setting up the test fails, the script
/// throws, or a fixture's teardown fails.
pub async fn run_script_test(
  vm: &ferrijs::VmHandle,
  script: Arc<ferrijs_bundle::CompiledModule>,
  world: TestWorldData,
  bridge: Arc<dyn TestHostBridge>,
) -> Result<(), ScriptError> {
  ferrijs::vm_with!(vm => |ctx| {
    set_current_test(&ctx, &world, Arc::clone(&bridge))?;
    let result = drive_script(&ctx, &script, &world).await;
    clear_script_globals(&ctx);
    fold_pushed_annotations(&ctx);
    let teardown = teardown_test_fixtures(&ctx).await;
    let _ = with_test_registry(&ctx, |r| r.current = None);
    match (result, teardown) {
      (Err(thrown), _) => {
        bridge.set_failure_context(thrown.aria_snapshot);
        Err(thrown.error)
      },
      (Ok(()), Err(e)) => Err(e),
      (Ok(()), Ok(())) => Ok(()),
    }
  })
  .await?
}

async fn drive_script(
  ctx: &Ctx<'_>,
  script: &ferrijs_bundle::CompiledModule,
  world: &TestWorldData,
) -> Result<(), Thrown> {
  let world_obj = with_test_registry(ctx, |r| r.current.as_ref().map(|c| c.world.clone()))?
    .ok_or_else(|| ScriptError::internal("no current test".to_string()))?
    .restore(ctx)
    .map_err(se)?;
  let requested: Vec<String> = SCRIPT_FIXTURES.iter().map(|name| (*name).to_string()).collect();
  resolve_custom_fixtures(
    ctx,
    &world_obj,
    BASE_FIXTURE_SET,
    &requested,
    &world.use_options,
    &script.module_name,
  )
  .await?;
  let globals = ctx.globals();
  for name in SCRIPT_FIXTURES {
    let value: Value<'_> = world_obj.get(name).map_err(se)?;
    globals.set(name, value).map_err(se)?;
  }
  let test = namespace(ctx)
    .and_then(|fd| fd.get::<_, Value<'_>>("test"))
    .map_err(se)?;
  globals.set("test", test).map_err(se)?;

  crate::call_site::register_bundle(ctx, script.mapper());
  // SAFETY: `script.bytecode` was produced by `Module::write` by this
  // exact rquickjs/QuickJS build, in this process or restored from the
  // bytecode disk cache whose ABI tag guarantees an ABI-identical
  // toolchain wrote it: the precondition `Module::load` documents. QuickJS
  // creates a new module at every load, so a retry evaluates it afresh.
  #[expect(unsafe_code, reason = "rquickjs declares loading module bytecode unsafe")]
  let declared = unsafe { rquickjs::Module::load(ctx.clone(), &script.bytecode) }
    .catch(ctx)
    .map_err(|e| Thrown::caught(e, &script.module_name))?;
  let (_, promise) = declared
    .eval()
    .catch(ctx)
    .map_err(|e| Thrown::caught(e, &script.module_name))?;
  promise
    .into_future::<()>()
    .await
    .catch(ctx)
    .map_err(|e| Thrown::caught(e, &script.module_name))
}

/// A later test in the same VM must not find this run's page.
fn clear_script_globals(ctx: &Ctx<'_>) {
  let globals = ctx.globals();
  for name in SCRIPT_FIXTURES.iter().chain(&["test"]) {
    let _ = globals.remove(*name);
  }
}

async fn drive_current_test(ctx: &Ctx<'_>, spec: &RunTestSpec, world: &TestWorldData) -> Result<(), ScriptError> {
  let (world_obj, info_obj, bridge) = with_test_registry(ctx, |r| {
    r.current
      .as_ref()
      .map(|c| (c.world.clone(), c.test_info.clone(), Arc::clone(&c.bridge)))
      .ok_or_else(|| ScriptError::internal("no current test".to_string()))
  })??;
  let world_obj = world_obj.restore(ctx).map_err(se)?;
  let info_obj = info_obj.restore(ctx).map_err(se)?;

  let (fixture_set, each_arg, func) = with_test_registry(ctx, |r| {
    let t = &r.tests[spec.test_idx];
    (t.fixture_set, t.each_arg.clone(), t.func.clone())
  })?;
  let per_function = with_test_registry(ctx, |r| requested_per_function(r, spec))?;
  validate_requested_names(ctx, &world_obj, fixture_set, &per_function)?;
  let custom = with_test_registry(ctx, |r| requested_names(r, spec))?;
  resolve_custom_fixtures(
    ctx,
    &world_obj,
    fixture_set,
    &custom,
    &world.use_options,
    &spec.source_label,
  )
  .await?;

  let mut first_err: Option<Thrown> = None;

  // Modifiers first, then hooks — Playwright's order
  // (`worker/workerMain.ts:556`). A `skip` here must stop the test
  // before its beforeEach hooks run, but afterEach still runs, so the
  // failure travels the same road a hook failure does.
  for &m in &spec.modifiers {
    match apply_suite_modifier(ctx, m, &world_obj, &info_obj, &spec.source_label).await {
      Ok(()) => {},
      Err(e) => {
        first_err = Some(e.into());
        break;
      },
    }
  }

  for &h in &spec.hooks_before {
    if let Err(e) = invoke_hook_fn(ctx, h, &world_obj, &info_obj, &spec.source_label).await {
      first_err = Some(e);
      break;
    }
  }

  if first_err.is_none() {
    let func = func.restore(ctx).map_err(se)?;
    let second: Value<'_> = match &each_arg {
      Some(row) => crate::convert::json_to_js(ctx, row).map_err(se)?,
      None => info_obj.clone().into_value(),
    };
    let called: rquickjs::Result<MaybePromise<'_>> = func.call((world_obj.clone(), second));
    match called.catch(ctx) {
      Ok(mp) => {
        if let Err(e) = mp.into_future::<Value<'_>>().await.catch(ctx) {
          first_err = Some(Thrown::caught(e, &spec.source_label));
        }
      },
      Err(e) => first_err = Some(Thrown::caught(e, &spec.source_label)),
    }
  }

  // afterEach hooks always run (Playwright); the first error wins.
  for &h in &spec.hooks_after {
    if let Err(e) = invoke_hook_fn(ctx, h, &world_obj, &info_obj, &spec.source_label).await {
      first_err.get_or_insert(e);
    }
  }

  match first_err {
    Some(thrown) => {
      bridge.set_failure_context(thrown.aria_snapshot);
      Err(thrown.error)
    },
    None => Ok(()),
  }
}

/// Evaluate one suite modifier with the test's fixtures and apply it.
///
/// Playwright wraps the callback so its result becomes
/// `testInfo._modifier(type, location, [!!result, description])`
/// (`worker/workerMain.ts:545-548`) — the truthy return is the
/// condition, and the description came from the registration. A
/// `skip`/`fixme` therefore aborts the test exactly as the runtime form
/// does, through the sentinel the worker recognises.
async fn apply_suite_modifier<'js>(
  ctx: &Ctx<'js>,
  modifier_idx: usize,
  world_obj: &Object<'js>,
  info_obj: &Object<'js>,
  source_label: &str,
) -> Result<(), ScriptError> {
  let (kind, description, func) = with_test_registry(ctx, |r| {
    r.modifiers
      .get(modifier_idx)
      .map(|m| (m.kind.clone(), m.description.clone(), m.func.clone()))
      .ok_or_else(|| ScriptError::internal(format!("modifier index {modifier_idx} out of range")))
  })??;
  let func = func.restore(ctx).map_err(se)?;
  let called: rquickjs::Result<MaybePromise<'js>> = func.call((world_obj.clone(), info_obj.clone()));
  let mp = called.catch(ctx).map_err(|e| caught_to_script_error(e, source_label))?;
  let result: Value<'js> = mp
    .into_future()
    .await
    .catch(ctx)
    .map_err(|e| caught_to_script_error(e, source_label))?;
  if !truthy(&result) {
    return Ok(());
  }
  let bridge = with_test_registry(ctx, |r| r.current.as_ref().map(|c| Arc::clone(&c.bridge)))?
    .ok_or_else(|| ScriptError::internal("no current test for a suite modifier".to_string()))?;
  bridge.annotate(kind.clone(), description.clone());
  match kind.as_str() {
    "skip" | "fixme" => {
      bridge.set_skip(description.clone());
      Err(ScriptError::internal(format!(
        "{TEST_SKIP_SENTINEL}{}",
        description.unwrap_or_default()
      )))
    },
    "fail" => {
      bridge.set_expected_failure();
      Ok(())
    },
    "slow" => {
      bridge.set_slow();
      Ok(())
    },
    other => Err(ScriptError::internal(format!("unknown suite modifier `{other}`"))),
  }
}

async fn invoke_hook_fn<'js>(
  ctx: &Ctx<'js>,
  hook_idx: usize,
  world_obj: &Object<'js>,
  info_obj: &Object<'js>,
  source_label: &str,
) -> Result<(), Thrown> {
  let func = with_test_registry(ctx, |r| {
    r.hooks
      .get(hook_idx)
      .map(|h| h.func.clone())
      .ok_or_else(|| ScriptError::internal(format!("hook index {hook_idx} out of range")))
  })??;
  let func = func.restore(ctx).map_err(se)?;
  let called: rquickjs::Result<MaybePromise<'_>> = func.call((world_obj.clone(), info_obj.clone()));
  let mp = called.catch(ctx).map_err(|e| Thrown::caught(e, source_label))?;
  mp.into_future::<Value<'_>>()
    .await
    .catch(ctx)
    .map(|_| ())
    .map_err(|e| Thrown::caught(e, source_label))
}

/// Execute one `beforeAll`/`afterAll` hook with its own fixtures
/// object and current-test slot (so `test.info()`/steps work inside).
///
/// # Errors
///
/// When the VM has shut down, setting up the hook's fixtures fails, a
/// requested fixture name is unknown, the hook throws, or a fixture's
/// teardown fails.
pub async fn run_standalone_hook(
  vm: &ferrijs::VmHandle,
  hook_idx: usize,
  world: TestWorldData,
  bridge: Arc<dyn TestHostBridge>,
  source_label: String,
) -> Result<(), ScriptError> {
  ferrijs::vm_with!(vm => |ctx| {
    set_current_test(&ctx, &world, Arc::clone(&bridge))?;
    let (world_obj, info_obj) = with_test_registry(&ctx, |r| {
      r.current
        .as_ref()
        .map(|c| (c.world.clone(), c.test_info.clone()))
        .ok_or_else(|| ScriptError::internal("no current test".to_string()))
    })??;
    let world_obj = world_obj.restore(&ctx).map_err(se)?;
    let info_obj = info_obj.restore(&ctx).map_err(se)?;

    let (requested, fixture_set, kind) = with_test_registry(&ctx, |r| {
      let hook = r.hooks.get(hook_idx);
      let req = r.hook_requests(hook_idx).cloned().unwrap_or_default();
      // The chain the hook was registered on, so a `beforeAll` declared
      // on an extended object can ask for that chain's fixtures.
      (
        req,
        hook.map_or(0, |h| h.fixture_set),
        hook.map_or_else(String::new, |h| h.kind.clone()),
      )
    })?;
    validate_requested_names(
      &ctx,
      &world_obj,
      fixture_set,
      &[(format!("{kind} hook"), requested.clone())],
    )?;
    let result = async {
      resolve_custom_fixtures(&ctx, &world_obj, fixture_set, &requested, &world.use_options, &source_label).await?;
      invoke_hook_fn(&ctx, hook_idx, &world_obj, &info_obj, &source_label)
        .await
        .map_err(|thrown| {
          bridge.set_failure_context(thrown.aria_snapshot);
          thrown.error
        })
    }
    .await;

    fold_pushed_annotations(&ctx);
    let teardown = teardown_test_fixtures(&ctx).await;
    let _ = with_test_registry(&ctx, |r| r.current = None);
    match (result, teardown) {
      (Err(e), _) | (Ok(()), Err(e)) => Err(e),
      (Ok(()), Ok(())) => Ok(()),
    }
  })
  .await?
}
