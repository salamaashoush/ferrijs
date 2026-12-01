//! End-to-end tests loading a real `napi-rs` v3 `.node` addon inside `ferrijs`
//! and comparing its behavior against Node.js.

#![cfg(feature = "napi")]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use ferrijs::{ModulePolicy, Permissions, RunOptions, Runtime};

const ADDON_CARGO_TOML: &str = r#"[package]
name = "ferrijs_napi_rs_fixture"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
napi = { version = "3", default-features = false, features = ["napi10", "async", "tokio_rt"] }
napi-derive = "3"

[build-dependencies]
napi-build = "2"

[workspace]
"#;

const ADDON_BUILD_RS: &str = r"fn main() {
  napi_build::setup();
}
";

const ADDON_LIB_RS: &str = r#"use std::collections::HashMap;
use std::thread;

use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;

#[napi]
pub fn add(a: i32, b: i32) -> i32 {
  a + b
}

#[napi]
pub fn greet(name: String, excited: Option<bool>) -> String {
  if excited.unwrap_or(false) {
    format!("Hello, {name}! 🚀")
  } else {
    format!("Hello, {name}")
  }
}

#[napi]
pub fn sum_vec(nums: Vec<f64>) -> f64 {
  nums.into_iter().sum()
}

#[napi]
pub fn invert_map(input: HashMap<String, i32>) -> HashMap<String, i32> {
  input.into_iter().map(|(k, v)| (k, -v)).collect()
}

#[napi(object)]
pub struct Point {
  pub x: f64,
  pub y: f64,
  pub label: Option<String>,
}

#[napi]
pub fn translate(mut p: Point, dx: f64, dy: f64) -> Point {
  p.x += dx;
  p.y += dy;
  p.label = Some(format!("{}:moved", p.label.unwrap_or_else(|| "anon".to_string())));
  p
}

#[napi]
pub fn checked_div(a: f64, b: f64) -> Result<f64> {
  if b == 0.0 {
    return Err(Error::new(Status::InvalidArg, "division by zero"));
  }
  Ok(a / b)
}

#[napi]
pub struct Counter {
  value: i32,
  tag: String,
}

#[napi]
impl Counter {
  #[napi(constructor)]
  pub fn new(initial: i32, tag: Option<String>) -> Self {
    Self {
      value: initial,
      tag: tag.unwrap_or_else(|| "default".to_string()),
    }
  }

  #[napi(factory)]
  pub fn from_double(n: i32) -> Self {
    Self {
      value: n * 2,
      tag: "doubled".to_string(),
    }
  }

  #[napi]
  pub fn add(&mut self, delta: i32) -> i32 {
    self.value += delta;
    self.value
  }

  #[napi(getter)]
  pub fn value(&self) -> i32 {
    self.value
  }

  #[napi(setter)]
  pub fn set_value(&mut self, next: i32) {
    self.value = next;
  }

  #[napi(getter)]
  pub fn tag(&self) -> String {
    self.tag.clone()
  }

  #[napi]
  pub fn merge(&mut self, other: &Counter) -> i32 {
    self.value += other.value;
    self.value
  }

  #[napi]
  pub fn kind() -> String {
    "Counter".to_string()
  }
}

#[napi]
pub fn xor_buffer(mut buf: BufferSlice<'_>, mask: u32) -> u32 {
  let bytes = buf.as_mut();
  let m = (mask & 0xff) as u8;
  for b in bytes.iter_mut() {
    *b ^= m;
  }
  bytes.len() as u32
}

#[napi]
pub fn make_buffer(text: String) -> Buffer {
  Buffer::from(text.into_bytes())
}

#[napi]
pub fn scale_f64_array(mut arr: Float64Array, factor: f64) -> f64 {
  let mut total = 0.0;
  for x in unsafe { arr.as_mut() }.iter_mut() {
    *x *= factor;
    total += *x;
  }
  total
}

#[napi]
pub fn bigint_add_one(input: BigInt) -> BigInt {
  let (val, _lossless) = input.get_i128();
  BigInt::from(val + 1)
}

#[napi]
pub fn make_external(n: i64) -> External<i64> {
  External::new(n)
}

#[napi]
pub fn read_external(ext: &External<i64>) -> i64 {
  **ext
}

#[napi]
pub fn call_js_fn(f: Function<i32, i32>, x: i32) -> Result<i32> {
  f.call(x)
}

pub struct ComputeTask {
  input: i32,
}

#[napi]
impl Task for ComputeTask {
  type Output = i32;
  type JsValue = i32;

  fn compute(&mut self) -> Result<Self::Output> {
    Ok(self.input * self.input + 1)
  }

  fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
    Ok(output)
  }
}

#[napi]
pub fn run_async_task(input: i32) -> AsyncTask<ComputeTask> {
  AsyncTask::new(ComputeTask { input })
}

#[napi]
pub async fn tokio_async_double(input: i32) -> Result<i32> {
  if input < 0 {
    return Err(Error::from_reason("negative input"));
  }
  napi::tokio::task::yield_now().await;
  Ok(input * 2)
}

#[napi]
pub fn emit_from_thread(
  values: Vec<i32>,
  callback: ThreadsafeFunction<i32, (), i32, Status, false>,
) -> Result<()> {
  thread::spawn(move || {
    for v in values {
      callback.call(v, ThreadsafeFunctionCallMode::Blocking);
    }
    drop(callback);
  });
  Ok(())
}

#[napi]
pub fn module_info(env: Env) -> Result<String> {
  env.get_module_file_name()
}
"#;

fn shared_lib_name() -> (&'static str, &'static str) {
  if cfg!(target_os = "macos") {
    ("lib", "dylib")
  } else if cfg!(target_os = "windows") {
    ("", "dll")
  } else {
    ("lib", "so")
  }
}

fn compiled_napi_rs_addon() -> &'static Path {
  static ADDON: OnceLock<PathBuf> = OnceLock::new();
  ADDON.get_or_init(|| {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().and_then(Path::parent).expect("workspace root");
    let build_root = workspace_root.join("target/napi-rs-test-addon");
    let src_dir = build_root.join("src");
    std::fs::create_dir_all(&src_dir).expect("create fixture dir");

    // Serialize fixture source writes + `cargo build` across parallel `cargo nextest`
    // processes so they never race on `Cargo.lock` or build artifacts on Windows.
    let _build_lock = acquire_build_lock(&build_root.join(".build-lock"));

    write_if_changed(&build_root.join("Cargo.toml"), ADDON_CARGO_TOML);
    write_if_changed(&build_root.join("build.rs"), ADDON_BUILD_RS);
    write_if_changed(&src_dir.join("lib.rs"), ADDON_LIB_RS);

    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let target_dir = build_root.join("target");

    // Prefer `--offline` so local and cached runs never touch the network;
    // fall back to online resolution when a fresh CI runner hasn't cached `napi`.
    let offline = Command::new(&cargo)
      .args(["build", "--release", "--offline"])
      .current_dir(&build_root)
      .env("CARGO_TARGET_DIR", &target_dir)
      .output()
      .expect("spawn cargo");

    if !offline.status.success() {
      let online = Command::new(&cargo)
        .args(["build", "--release"])
        .current_dir(&build_root)
        .env("CARGO_TARGET_DIR", &target_dir)
        .output()
        .expect("spawn cargo online");
      assert!(
        online.status.success(),
        "building napi-rs test addon failed:\noffline stderr:\n{}\nonline stderr:\n{}",
        String::from_utf8_lossy(&offline.stderr),
        String::from_utf8_lossy(&online.stderr),
      );
    }

    let (prefix, ext) = shared_lib_name();
    let built = target_dir
      .join("release")
      .join(format!("{prefix}ferrijs_napi_rs_fixture.{ext}"));
    // Per-PID directory so parallel `cargo nextest` test processes never race
    // or hit Windows sharing violations when copying the shared library, while
    // keeping the filename `ferrijs_napi_rs_fixture.node`.
    let out_dir = build_root.join(format!("out-{}", std::process::id()));
    std::fs::create_dir_all(&out_dir).expect("create per-pid addon output dir");
    let node_path = out_dir.join("ferrijs_napi_rs_fixture.node");
    std::fs::copy(&built, &node_path)
      .unwrap_or_else(|e| panic!("copy {} -> {} failed: {e}", built.display(), node_path.display()));
    node_path
  })
}

struct BuildLockGuard(PathBuf);

impl Drop for BuildLockGuard {
  fn drop(&mut self) {
    let _ = std::fs::remove_dir(&self.0);
  }
}

fn acquire_build_lock(lock_dir: &Path) -> BuildLockGuard {
  let start = std::time::Instant::now();
  loop {
    match std::fs::create_dir(lock_dir) {
      Ok(()) => return BuildLockGuard(lock_dir.to_path_buf()),
      Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
        if let Ok(meta) = std::fs::metadata(lock_dir)
          && let Ok(modified) = meta.modified()
          && modified
            .elapsed()
            .is_ok_and(|age| age > std::time::Duration::from_secs(300))
        {
          let _ = std::fs::remove_dir(lock_dir);
          continue;
        }
        assert!(
          start.elapsed() < std::time::Duration::from_secs(300),
          "timed out waiting for napi-rs fixture build lock at {}",
          lock_dir.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
      },
      Err(err) => panic!("failed to acquire build lock {}: {err}", lock_dir.display()),
    }
  }
}

fn write_if_changed(path: &Path, content: &str) {
  if let Ok(existing) = std::fs::read_to_string(path)
    && existing == content
  {
    return;
  }
  let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
  std::fs::write(&tmp, content).expect("write temp fixture file");
  if std::fs::rename(&tmp, path).is_err() {
    let _ = std::fs::remove_file(&tmp);
    if std::fs::read_to_string(path).ok().as_deref() != Some(content) {
      std::fs::write(path, content).expect("write fixture file");
    }
  }
}

const EXERCISE_SCRIPT: &str = r"
  const addonPath = args[0];
  const addon = require(addonPath);

  const sum = addon.add(19, 23);
  const greeting = addon.greet('ferrijs', true);
  const plainGreeting = addon.greet('world');
  const vecSum = addon.sumVec([1.5, 2.5, 3.0, 4.0]);
  const inverted = addon.invertMap({ a: 1, b: -5, c: 42 });
  const moved = addon.translate({ x: 1, y: 2, label: 'pt' }, 10, -3);

  let divErr = null;
  try {
    addon.checkedDiv(1, 0);
  } catch (e) {
    divErr = e.message;
  }
  const divOk = addon.checkedDiv(9, 2);

  const c1 = new addon.Counter(10, 'primary');
  const afterAdd = c1.add(5);
  c1.value = 30;
  const c2 = addon.Counter.fromDouble(6);
  const merged = c1.merge(c2);
  const kind = addon.Counter.kind();

  const buf = Buffer.from([0x10, 0x20, 0x30, 0x40]);
  const xorLen = addon.xorBuffer(buf, 0x0f);
  const made = addon.makeBuffer('napi-rs-ok');
  const madeIsBuf = Buffer.isBuffer(made);
  const madeText = made.toString('utf8');

  const f64 = new Float64Array([1.5, 2.5, 4.0]);
  const scaledTotal = addon.scaleF64Array(f64, 2.0);

  const big = addon.bigintAddOne(18446744073709551616n);

  const ext = addon.makeExternal(987654321);
  const extVal = addon.readExternal(ext);

  const cbRes = addon.callJsFn((n) => n * 3 + 1, 14);

  const taskRes = await addon.runAsyncTask(11);
  const tokioRes = await addon.tokioAsyncDouble(21);
  let tokioErr = null;
  try {
    await addon.tokioAsyncDouble(-3);
  } catch (e) {
    tokioErr = e.message;
  }

  const emitted = [];
  await new Promise((resolve) => {
    addon.emitFromThread([7, 8, 9, 10], (v) => {
      emitted.push(v);
      if (emitted.length === 4) resolve();
    });
  });

  const modFile = addon.moduleInfo();

  return {
    sum,
    greeting,
    plainGreeting,
    vecSum,
    inverted,
    moved,
    divErr,
    divOk,
    afterAdd,
    c1Value: c1.value,
    c1Tag: c1.tag,
    c2Tag: c2.tag,
    merged,
    kind,
    xorLen,
    xored: Array.from(buf),
    madeIsBuf,
    madeText,
    scaledTotal,
    scaledArr: Array.from(f64),
    big: big.toString(),
    extVal,
    cbRes,
    taskRes,
    tokioRes,
    tokioErr,
    emitted,
    modEndsWithNode: modFile.endsWith('ferrijs_napi_rs_fixture.node'),
  };
";

#[tokio::test(flavor = "multi_thread")]
async fn napi_rs_v3_addon_runs_end_to_end_and_matches_node() {
  let addon = compiled_napi_rs_addon();
  let dir = addon.parent().expect("addon parent");

  let rt = Runtime::builder()
    .permissions(Permissions::none().allow_ffi([dir]).allow_read([dir]))
    .build()
    .await
    .expect("build runtime");

  let run = rt
    .eval_script(EXERCISE_SCRIPT, &[serde_json::json!(addon)], RunOptions::default())
    .await;

  let actual = run.result.unwrap_or_else(|e| panic!("ferrijs script failed: {e}"));
  assert_eq!(actual["sum"], 42);
  assert_eq!(actual["greeting"], "Hello, ferrijs! 🚀");
  assert_eq!(actual["plainGreeting"], "Hello, world");
  assert_eq!(actual["vecSum"], 11);
  assert_eq!(actual["inverted"], serde_json::json!({ "a": -1, "b": 5, "c": -42 }));
  assert_eq!(
    actual["moved"],
    serde_json::json!({ "x": 11, "y": -1, "label": "pt:moved" })
  );
  assert_eq!(actual["divErr"], "division by zero");
  assert_eq!(actual["divOk"], 4.5);
  assert_eq!(actual["afterAdd"], 15);
  assert_eq!(actual["c1Value"], 42);
  assert_eq!(actual["c1Tag"], "primary");
  assert_eq!(actual["c2Tag"], "doubled");
  assert_eq!(actual["merged"], 42);
  assert_eq!(actual["kind"], "Counter");
  assert_eq!(actual["xorLen"], 4);
  assert_eq!(actual["xored"], serde_json::json!([0x1f, 0x2f, 0x3f, 0x4f]));
  assert_eq!(actual["madeIsBuf"], true);
  assert_eq!(actual["madeText"], "napi-rs-ok");
  assert_eq!(actual["scaledTotal"], 16);
  assert_eq!(actual["scaledArr"], serde_json::json!([3, 5, 8]));
  assert_eq!(actual["big"], "18446744073709551617");
  assert_eq!(actual["extVal"], 987_654_321);
  assert_eq!(actual["cbRes"], 43);
  assert_eq!(actual["taskRes"], 122);
  assert_eq!(actual["tokioRes"], 42);
  assert_eq!(actual["tokioErr"], "negative input");
  assert_eq!(actual["emitted"], serde_json::json!([7, 8, 9, 10]));
  assert_eq!(actual["modEndsWithNode"], true);

  // Differential check against local `node` when available on PATH.
  if let Ok(out) = Command::new("node")
    .args([
      "-e",
      &format!(
        "(async () => {{ const args = [process.argv[1]]; const fn = async () => {{\n{EXERCISE_SCRIPT}\n}}; console.log(JSON.stringify(await fn())); }})().catch((e) => {{ console.error(e); process.exit(1); }});"
      ),
      &addon.to_string_lossy(),
    ])
    .output()
    && out.status.success()
  {
    let expected: serde_json::Value =
      serde_json::from_slice(&out.stdout).expect("parse node output JSON");
    assert_eq!(actual, expected, "ferrijs output must match Node.js identically");
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn napi_rs_v3_addon_works_in_esm_and_across_realms() {
  let addon = compiled_napi_rs_addon();
  let dir = addon.parent().expect("addon parent");
  let fname = addon.file_name().expect("fname").to_string_lossy().into_owned();

  // Direct ESM import of the napi-rs `.node` addon.
  let rt = Runtime::builder()
    .permissions(Permissions::none().allow_ffi([dir]).allow_read([dir]))
    .modules(ModulePolicy::new(dir))
    .build()
    .await
    .expect("build runtime");

  let esm_run = rt
    .eval_module_source(
      "entry.mjs",
      &format!(
        r"
        import addon, {{ add, Counter, tokioAsyncDouble }} from './{fname}';
        const c = new Counter(5);
        c.add(7);
        export default {{
          sum: add(3, 4),
          defSum: addon.add(10, 20),
          counter: c.value,
          asyncVal: await tokioAsyncDouble(15),
        }};
        "
      ),
      &[],
      RunOptions::default(),
    )
    .await;
  let val = esm_run.result.expect("ESM napi-rs run");
  assert_eq!(
    val,
    serde_json::json!({
      "sum": 7,
      "defSum": 30,
      "counter": 12,
      "asyncVal": 30,
    })
  );

  // Drop first realm and load the same napi-rs `.node` addon in a fresh realm
  // (verifies CustomGC TSFN teardown + clean re-registration in a second realm).
  drop(rt);
  let rt2 = Runtime::builder()
    .permissions(Permissions::none().allow_ffi([dir]).allow_read([dir]))
    .build()
    .await
    .expect("build runtime 2");

  let second = rt2
    .eval_script(
      r"
        const addon = require(args[0]);
        return {
          sum: addon.add(100, 23),
          msg: addon.greet('realm2', false),
          doubled: await addon.tokioAsyncDouble(8),
        };
      ",
      &[serde_json::json!(addon)],
      RunOptions::default(),
    )
    .await
    .result
    .expect("second realm napi-rs run");
  assert_eq!(
    second,
    serde_json::json!({
      "sum": 123,
      "msg": "Hello, realm2",
      "doubled": 16,
    })
  );
}
