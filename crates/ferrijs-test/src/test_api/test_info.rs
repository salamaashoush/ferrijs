//! `testInfo`: what the runner knows of the running test, and how the test talks to it.

use ferrijs::js::{Bytes, Class, Opt, This};
use ferrijs_test_runner::host::ConfigDocument;
use ferrijs_test_runner::model::{Attachment, AttachmentBody, TestFailure, TestStatus};
use rquickjs::object::Property;

use super::builders::{namespace, runtime_modifier};
use super::registry::{AnnotationsMirror, CurrentTest, with_test_registry};
use super::{
  Arc, Ctx, Function, Object, Persistent, Rest, ScriptError, TestHostBridge, TestInfoData, TestWorldData, Value,
  throw_script_error,
};

pub(super) fn se(e: impl std::fmt::Display) -> ScriptError {
  ScriptError::internal(e.to_string())
}

fn refused(ctx: &Ctx<'_>, message: impl Into<String>) -> rquickjs::Error {
  throw_script_error(ctx, &ScriptError::internal(message))
}

/// What a test has of the runner. Its plain members (`title`, `retry`, `outputDir`) are the
/// object's own, which a test may assign to as it may to Playwright's.
#[ferrijs::class(rename = "TestInfo", frozen)]
pub(super) struct TestInfoJs {
  bridge: Arc<dyn TestHostBridge>,
  annotations: AnnotationsMirror,
  config: ConfigDocument,
  project: ConfigDocument,
  project_name: Option<String>,
}

#[ferrijs::methods]
impl<'js> TestInfoJs {
  /// One array that grows with what is recorded, and records what is pushed.
  #[js(get)]
  fn annotations(&self, ctx: Ctx<'js>) -> rquickjs::Result<rquickjs::Array<'js>> {
    self.annotations.sync(&ctx, self.bridge.as_ref())
  }

  #[js(get)]
  fn attachment_count(&self) -> usize {
    self.bridge.attachment_count()
  }

  #[js(get)]
  fn attachments(&self, ctx: Ctx<'js>) -> rquickjs::Result<Vec<Object<'js>>> {
    let shown = |attachment| shown_attachment(&ctx, attachment);
    self.bridge.attachments().into_iter().map(shown).collect()
  }

  #[js(get)]
  fn duration(&self) -> f64 {
    self.bridge.elapsed().as_secs_f64() * 1000.0
  }

  #[js(get)]
  fn error(&self, ctx: Ctx<'js>) -> rquickjs::Result<Option<Object<'js>>> {
    let first = self.bridge.errors().into_iter().next();
    first.map(|error| shown_error(&ctx, &error)).transpose()
  }

  #[js(get)]
  fn errors(&self, ctx: Ctx<'js>) -> rquickjs::Result<Vec<Object<'js>>> {
    let errors = self.bridge.errors();
    errors.iter().map(|error| shown_error(&ctx, error)).collect()
  }

  #[js(get)]
  fn locks(&self) -> Vec<String> {
    let info = self.bridge.test_info();
    info.map_or_default(|info| info.locks.clone())
  }

  /// `undefined` while the body runs.
  #[js(get)]
  fn status(&self) -> Option<&'static str> {
    self.bridge.status().map(|status| match status {
      TestStatus::Passed | TestStatus::Flaky => "passed",
      TestStatus::Failed => "failed",
      TestStatus::TimedOut => "timedOut",
      TestStatus::Skipped => "skipped",
      TestStatus::Interrupted => "interrupted",
    })
  }

  #[js(get)]
  fn test_id(&self) -> String {
    self.bridge.test_id()
  }

  fn annotate(&self, kind: String, description: Opt<String>) {
    self.bridge.annotate(kind, description.0);
  }

  /// `attach(name, { body?, contentType?, path? })`, or `attach(name, contentType, body)`.
  async fn attach(&self, ctx: Ctx<'js>, args: Rest<Value<'js>>) -> rquickjs::Result<()> {
    attach(&ctx, self.bridge.as_ref(), "testInfo.attach", &args.0, None).await
  }

  fn fail(&self, ctx: Ctx<'js>, args: Rest<Value<'js>>) -> rquickjs::Result<()> {
    runtime_modifier(&ctx, self.bridge.as_ref(), "fail", &args.0)
  }

  fn fixme(&self, ctx: Ctx<'js>, args: Rest<Value<'js>>) -> rquickjs::Result<()> {
    runtime_modifier(&ctx, self.bridge.as_ref(), "fixme", &args.0)
  }

  fn skip(&self, ctx: Ctx<'js>, args: Rest<Value<'js>>) -> rquickjs::Result<()> {
    runtime_modifier(&ctx, self.bridge.as_ref(), "skip", &args.0)
  }

  fn slow(&self, ctx: Ctx<'js>, args: Rest<Value<'js>>) -> rquickjs::Result<()> {
    runtime_modifier(&ctx, self.bridge.as_ref(), "slow", &args.0)
  }

  fn set_timeout(&self, ctx: Ctx<'js>, ms: f64) -> rquickjs::Result<()> {
    self.bridge.set_timeout_override(crate::convert::f64_to_u64(ms));
    show_timeout(&ctx, self.bridge.as_ref())
  }

  fn output_path(&self, parts: Rest<String>) -> String {
    self.bridge.output_path(&parts.0)
  }

  /// `snapshotPath(...name)` and `snapshotPath(name, { kind })`: an object at the end is
  /// the options, and everything before it a path (`worker/testInfo.ts:644-662`).
  fn snapshot_path(&self, ctx: Ctx<'js>, args: Rest<Value<'js>>) -> rquickjs::Result<String> {
    let mut parts: Vec<String> = Vec::with_capacity(args.0.len());
    let mut kind = "snapshot".to_string();
    let last = args.0.len().saturating_sub(1);
    for (index, value) in args.0.iter().enumerate() {
      if let Some(text) = value.as_string() {
        parts.push(text.to_string()?);
      } else if index == last
        && let Some(options) = value.as_object()
      {
        kind = options.get::<_, Option<String>>("kind")?.unwrap_or(kind);
      }
    }
    let path = self.bridge.snapshot_path(&parts, &kind);
    path.map_err(|message| refused(&ctx, message))
  }
}

/// Playwright's `TestInfoError`, whose message starts with the class of the error.
fn shown_error<'js>(ctx: &Ctx<'js>, error: &TestFailure) -> rquickjs::Result<Object<'js>> {
  let shown = Object::new(ctx.clone())?;
  shown.set("message", error.headline().as_ref())?;
  if let Some(stack) = &error.stack {
    shown.set("stack", stack.as_str())?;
  }
  Ok(shown)
}

fn shown_attachment<'js>(ctx: &Ctx<'js>, attachment: Attachment) -> rquickjs::Result<Object<'js>> {
  let shown = Object::new(ctx.clone())?;
  shown.set("name", attachment.name)?;
  shown.set("contentType", attachment.content_type)?;
  match attachment.body {
    AttachmentBody::Bytes(bytes) => {
      let bytes = rquickjs::IntoJs::into_js(Bytes(bytes), ctx)?;
      let buffer: Object<'js> = ctx.globals().get("Buffer")?;
      let bytes: Object<'js> = bytes.try_into_object().map_err(|_| rquickjs::Error::Unknown)?;
      let whole: Value<'js> = bytes.get("buffer")?;
      let made: Value<'js> = buffer.get::<_, Function<'js>>("from")?.call((whole,))?;
      shown.set("body", made)?;
    },
    AttachmentBody::Path(path) => shown.set("path", path.display().to_string())?,
  }
  Ok(shown)
}

/// What gives a `testInfo` its `config` and `project`, each a plain member once it is read or
/// assigned. They are large and few tests look at them. The functions are made once for a
/// realm: every test has the members, and pays for no closures.
#[derive(Clone)]
pub(crate) struct Documents {
  define: Persistent<Function<'static>>,
  descriptors: Persistent<Object<'static>>,
}

impl Documents {
  pub(super) fn new(ctx: &Ctx<'_>) -> rquickjs::Result<Self> {
    let descriptors = Object::new(ctx.clone())?;
    lend(&descriptors, "config", |ctx, info| {
      crate::convert::json_to_js(ctx, &info.config.get())
    })?;
    lend(&descriptors, "project", |ctx, info| {
      if info.project.is_there() {
        return crate::convert::json_to_js(ctx, &info.project.get());
      }
      // A config without projects runs Playwright's one unnamed project.
      let project = Object::new(ctx.clone())?;
      project.set("name", info.project_name.as_deref().unwrap_or_default())?;
      Ok(project.into_value())
    })?;
    let object: Object<'_> = ctx.globals().get("Object")?;
    let define: Function<'_> = object.get("defineProperties")?;
    Ok(Self {
      define: Persistent::save(ctx, define),
      descriptors: Persistent::save(ctx, descriptors),
    })
  }

  fn add_to<'js>(self, ctx: &Ctx<'js>, info: &Object<'js>) -> rquickjs::Result<()> {
    let define = self.define.restore(ctx)?;
    define.call((info.clone(), self.descriptors.restore(ctx)?))
  }
}

fn lend<'js>(
  descriptors: &Object<'js>,
  name: &'static str,
  make: for<'a> fn(&Ctx<'a>, &TestInfoJs) -> rquickjs::Result<Value<'a>>,
) -> rquickjs::Result<()> {
  fn settle<'js>(on: &Object<'js>, name: &str, value: Value<'js>) -> rquickjs::Result<()> {
    on.prop(name, Property::from(value).writable().enumerable().configurable())
  }
  let read = move |ctx: Ctx<'js>, this: This<Class<'js, TestInfoJs>>| -> rquickjs::Result<Value<'js>> {
    let document = make(&ctx, &this.0.borrow())?;
    settle(&this.0, name, document.clone())?;
    Ok(document)
  };
  let write = move |this: This<Object<'js>>, value: Value<'js>| settle(&this.0, name, value);
  let ctx = descriptors.ctx();
  let descriptor = Object::new(ctx.clone())?;
  descriptor.set("get", Function::new(ctx.clone(), read)?)?;
  descriptor.set("set", Function::new(ctx.clone(), write)?)?;
  descriptor.set("enumerable", true)?;
  descriptor.set("configurable", true)?;
  descriptors.set(name, descriptor)
}

/// The plain members of `testInfo`.
fn set_members<'js>(ctx: &Ctx<'js>, obj: &Object<'js>, info: &TestInfoData) -> rquickjs::Result<()> {
  obj.set("title", info.title.as_str())?;
  let path = rquickjs::Array::new(ctx.clone())?;
  for (index, title) in info.title_path.iter().enumerate() {
    path.set(index, title.as_str())?;
  }
  obj.set("titlePath", path)?;
  obj.set("file", info.file.as_str())?;
  obj.set("line", info.line)?;
  obj.set("column", info.column)?;
  obj.set("retry", info.retry)?;
  obj.set("workerIndex", info.worker_index)?;
  obj.set("parallelIndex", info.parallel_index)?;
  obj.set("repeatEachIndex", info.repeat_each_index)?;
  obj.set("timeout", info.timeout_ms)?;
  obj.set("expectedStatus", info.expected_status.as_str())?;
  obj.set("tags", info.tags.clone())?;
  obj.set("outputDir", info.output_dir.as_str())?;
  obj.set("snapshotDir", info.snapshot_dir.as_str())?;
  obj.set("snapshotSuffix", info.snapshot_suffix.as_str())
}

/// `testInfo.timeout`, once the running test has asked for another.
pub(super) fn show_timeout(ctx: &Ctx<'_>, bridge: &dyn TestHostBridge) -> rquickjs::Result<()> {
  let info = with_test_registry(ctx, |r| r.current.as_ref().map(|current| current.test_info.clone()));
  let Ok(Some(info)) = info else { return Ok(()) };
  let timeout = u64::try_from(bridge.timeout().as_millis()).unwrap_or(u64::MAX);
  info.restore(ctx)?.set("timeout", timeout)
}

/// `testInfo.expectedStatus`, once the running test has said how it is to end.
pub(super) fn expect_status(ctx: &Ctx<'_>, status: &str) -> rquickjs::Result<()> {
  let info = with_test_registry(ctx, |r| r.current.as_ref().map(|current| current.test_info.clone()));
  let Ok(Some(info)) = info else { return Ok(()) };
  let info = info.restore(ctx)?;
  if info.get::<_, String>("expectedStatus")? != "skipped" {
    info.set("expectedStatus", status)?;
  }
  Ok(())
}

/// Make the fixtures object of a test, `{ testInfo }` to begin with, and the test the
/// realm's current one.
pub(super) fn open_current(
  ctx: &Ctx<'_>,
  world: TestWorldData,
  bridge: Arc<dyn TestHostBridge>,
) -> Result<(), ScriptError> {
  let annotations = AnnotationsMirror::new(ctx).map_err(se)?;
  let info = Class::instance(
    ctx.clone(),
    TestInfoJs {
      bridge: Arc::clone(&bridge),
      annotations: annotations.clone(),
      config: world.info.config.clone(),
      project: world.info.project.clone(),
      project_name: world.info.project_name.clone(),
    },
  )
  .map_err(se)?;
  let info: Object<'_> = info.as_object().ok_or_else(|| se("testInfo is no object"))?.clone();
  set_members(ctx, &info, &world.info).map_err(se)?;
  if let Some(documents) = with_test_registry(ctx, |r| r.documents.clone())? {
    documents.add_to(ctx, &info).map_err(se)?;
  }
  let fixtures = Object::new(ctx.clone()).map_err(se)?;
  fixtures.set("testInfo", info.clone()).map_err(se)?;
  // Every bare `expect(...)` of the test starts from its project's settings.
  crate::expect_api::set_expect_defaults(ctx, world.expect);

  let current = CurrentTest {
    world: Persistent::save(ctx, fixtures),
    test_info: Persistent::save(ctx, info),
    bridge,
    pending: Vec::new(),
    annotations,
    fixture_set: super::builders::BASE_FIXTURE_SET,
    use_options: world.use_options,
    pool: world.pool,
    resolved: Vec::new(),
  };
  with_test_registry(ctx, |r| {
    r.interrupt.open();
    r.current = Some(current);
  })
}

enum AttachSource {
  Bytes(Vec<u8>),
  Path(String),
}

/// `attach` of a test or of one of its steps.
pub(super) async fn attach<'js>(
  ctx: &Ctx<'js>,
  bridge: &dyn TestHostBridge,
  what: &str,
  args: &[Value<'js>],
  step_id: Option<String>,
) -> rquickjs::Result<()> {
  let (name, content_type, source) = parse_attach_args(ctx, args)?;
  let bytes = match source {
    AttachSource::Bytes(bytes) => bytes,
    AttachSource::Path(path) => tokio::fs::read(&path)
      .await
      .map_err(|e| refused(ctx, format!("{what}: reading {path}: {e}")))?,
  };
  bridge.attach(name, content_type, bytes, step_id).await;
  Ok(())
}

fn parse_attach_args<'js>(ctx: &Ctx<'js>, args: &[Value<'js>]) -> rquickjs::Result<(String, String, AttachSource)> {
  let name = args
    .first()
    .and_then(Value::as_string)
    .ok_or_else(|| refused(ctx, "testInfo.attach: name must be a string"))?
    .to_string()?;
  // Positional: (name, contentType, body[, opts]).
  if let Some(ct) = args.get(1).and_then(Value::as_string) {
    let content_type = ct.to_string()?;
    let body = args
      .get(2)
      .ok_or_else(|| refused(ctx, "testInfo.attach: missing body"))?;
    let bytes = ferrijs::std::node::bytes::value_to_bytes(ctx, body, None)?;
    return Ok((name, content_type, AttachSource::Bytes(bytes)));
  }
  // Option bag: (name, { body?, contentType?, path? }).
  let Some(opts) = args.get(1).and_then(Value::as_object) else {
    return Err(refused(
      ctx,
      "testInfo.attach: second argument must be a content type or an options object",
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
  let body: Value<'js> = opts
    .get("body")
    .map_err(|_| refused(ctx, "testInfo.attach: options need `body` or `path`"))?;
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

/// The base `test`, for a plain script.
pub(super) fn base_test<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
  namespace(ctx)?.get("test")
}
