//! End-to-end test bundling a real `@napi-rs/cli` 3.x-style package
//! (`import * as addon from '@acme/addon'` and named imports) through
//! `ferrijs-bundle` and executing it in a `ferrijs` realm with a real
//! compiled `napi-rs` v3 `.node` binary.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use ferrijs::{ModulePolicy, ModuleRegistry, Permissions, RunOptions, Runtime};
use ferrijs_bundle::{Bundler, BundlerOptions, BytecodeCache};

const ADDON_CARGO_TOML: &str = r#"[package]
name = "ferrijs_napi_rs_bundle_fixture"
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

const ADDON_BUILD_RS: &str = "fn main() {\n  napi_build::setup();\n}\n";

const ADDON_LIB_RS: &str = r"use napi::bindgen_prelude::*;
use napi_derive::napi;

#[napi]
pub fn add(a: i32, b: i32) -> i32 {
  a + b
}

#[napi]
pub struct Counter {
  value: i32,
}

#[napi]
impl Counter {
  #[napi(constructor)]
  pub fn new(initial: i32) -> Self {
    Self { value: initial }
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
}

#[napi]
pub async fn async_double(input: i32) -> Result<i32> {
  napi::tokio::task::yield_now().await;
  Ok(input * 2)
}

#[napi]
pub fn module_info(env: Env) -> Result<String> {
  env.get_module_file_name()
}
";

fn shared_lib_name() -> (&'static str, &'static str) {
  if cfg!(target_os = "macos") {
    ("lib", "dylib")
  } else if cfg!(target_os = "windows") {
    ("", "dll")
  } else {
    ("lib", "so")
  }
}

fn current_napi_platform_triple() -> &'static str {
  if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    "darwin-arm64"
  } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
    "darwin-x64"
  } else if cfg!(all(target_os = "linux", target_arch = "x86_64", target_env = "musl")) {
    "linux-x64-musl"
  } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    "linux-x64-gnu"
  } else if cfg!(all(target_os = "linux", target_arch = "aarch64", target_env = "musl")) {
    "linux-arm64-musl"
  } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
    "linux-arm64-gnu"
  } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
    "win32-x64-msvc"
  } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
    "win32-arm64-msvc"
  } else {
    "unknown"
  }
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
        assert!(start.elapsed() < std::time::Duration::from_secs(300));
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
  std::fs::write(path, content).expect("write fixture file");
}

fn compiled_addon() -> &'static Path {
  static ADDON: OnceLock<PathBuf> = OnceLock::new();
  ADDON.get_or_init(|| {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().and_then(Path::parent).expect("workspace root");
    let build_root = workspace_root.join("target/napi-rs-bundle-fixture");
    let src_dir = build_root.join("src");
    std::fs::create_dir_all(&src_dir).expect("mkdir src");
    let _lock = acquire_build_lock(&build_root.join(".build-lock"));

    write_if_changed(&build_root.join("Cargo.toml"), ADDON_CARGO_TOML);
    write_if_changed(&build_root.join("build.rs"), ADDON_BUILD_RS);
    write_if_changed(&src_dir.join("lib.rs"), ADDON_LIB_RS);

    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let target_dir = build_root.join("target");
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
        "building napi-rs bundle fixture failed:\n{}",
        String::from_utf8_lossy(&online.stderr),
      );
    }

    let (prefix, ext) = shared_lib_name();
    let built = target_dir
      .join("release")
      .join(format!("{prefix}ferrijs_napi_rs_bundle_fixture.{ext}"));
    let out_dir = build_root.join(format!("out-{}", std::process::id()));
    std::fs::create_dir_all(&out_dir).expect("mkdir out");
    let node_path = out_dir.join("ferrijs_napi_rs_bundle_fixture.node");
    std::fs::copy(&built, &node_path).expect("copy .node");
    node_path
  })
}

fn generated_index_js() -> &'static str {
  r"/* auto-generated by NAPI-RS */
const { readFileSync } = require('node:fs')
let nativeBinding = null
const loadErrors = []

const isMusl = () => {
  let musl = false
  if (process.platform === 'linux') {
    try {
      musl = readFileSync('/usr/bin/ldd', 'utf-8').includes('musl')
    } catch {
      musl = false
    }
  }
  return musl
}

function requireNative() {
  if (process.platform === 'android') {
    if (process.arch === 'arm64') {
      try { return require('./addon.android-arm64.node') } catch (e) { loadErrors.push(e) }
      try {
        const binding = require('@acme/addon-android-arm64')
        const ver = require('@acme/addon-android-arm64/package.json').version
        if (ver !== '0.1.0') throw new Error('mismatch')
        return binding
      } catch (e) { loadErrors.push(e) }
    }
  } else if (process.platform === 'win32') {
    if (process.arch === 'x64') {
      try { return require('./addon.win32-x64-msvc.node') } catch (e) { loadErrors.push(e) }
      try {
        const binding = require('@acme/addon-win32-x64-msvc')
        const ver = require('@acme/addon-win32-x64-msvc/package.json').version
        if (ver !== '0.1.0') throw new Error('mismatch')
        return binding
      } catch (e) { loadErrors.push(e) }
    } else if (process.arch === 'arm64') {
      try { return require('./addon.win32-arm64-msvc.node') } catch (e) { loadErrors.push(e) }
      try {
        const binding = require('@acme/addon-win32-arm64-msvc')
        const ver = require('@acme/addon-win32-arm64-msvc/package.json').version
        if (ver !== '0.1.0') throw new Error('mismatch')
        return binding
      } catch (e) { loadErrors.push(e) }
    }
  } else if (process.platform === 'darwin') {
    try { return require('./addon.darwin-universal.node') } catch (e) { loadErrors.push(e) }
    try {
      const binding = require('@acme/addon-darwin-universal')
      const ver = require('@acme/addon-darwin-universal/package.json').version
      if (ver !== '0.1.0') throw new Error('mismatch')
      return binding
    } catch (e) { loadErrors.push(e) }
    if (process.arch === 'x64') {
      try { return require('./addon.darwin-x64.node') } catch (e) { loadErrors.push(e) }
      try {
        const binding = require('@acme/addon-darwin-x64')
        const ver = require('@acme/addon-darwin-x64/package.json').version
        if (ver !== '0.1.0') throw new Error('mismatch')
        return binding
      } catch (e) { loadErrors.push(e) }
    } else if (process.arch === 'arm64') {
      try { return require('./addon.darwin-arm64.node') } catch (e) { loadErrors.push(e) }
      try {
        const binding = require('@acme/addon-darwin-arm64')
        const ver = require('@acme/addon-darwin-arm64/package.json').version
        if (ver !== '0.1.0') throw new Error('mismatch')
        return binding
      } catch (e) { loadErrors.push(e) }
    }
  } else if (process.platform === 'linux') {
    if (process.arch === 'x64') {
      if (isMusl()) {
        try { return require('./addon.linux-x64-musl.node') } catch (e) { loadErrors.push(e) }
        try {
          const binding = require('@acme/addon-linux-x64-musl')
          const ver = require('@acme/addon-linux-x64-musl/package.json').version
          if (ver !== '0.1.0') throw new Error('mismatch')
          return binding
        } catch (e) { loadErrors.push(e) }
      } else {
        try { return require('./addon.linux-x64-gnu.node') } catch (e) { loadErrors.push(e) }
        try {
          const binding = require('@acme/addon-linux-x64-gnu')
          const ver = require('@acme/addon-linux-x64-gnu/package.json').version
          if (ver !== '0.1.0') throw new Error('mismatch')
          return binding
        } catch (e) { loadErrors.push(e) }
      }
    } else if (process.arch === 'arm64') {
      if (isMusl()) {
        try { return require('./addon.linux-arm64-musl.node') } catch (e) { loadErrors.push(e) }
        try {
          const binding = require('@acme/addon-linux-arm64-musl')
          const ver = require('@acme/addon-linux-arm64-musl/package.json').version
          if (ver !== '0.1.0') throw new Error('mismatch')
          return binding
        } catch (e) { loadErrors.push(e) }
      } else {
        try { return require('./addon.linux-arm64-gnu.node') } catch (e) { loadErrors.push(e) }
        try {
          const binding = require('@acme/addon-linux-arm64-gnu')
          const ver = require('@acme/addon-linux-arm64-gnu/package.json').version
          if (ver !== '0.1.0') throw new Error('mismatch')
          return binding
        } catch (e) { loadErrors.push(e) }
      }
    }
  }
  return null
}

nativeBinding = requireNative()
if (!nativeBinding) {
  const msgs = loadErrors.map(e => (e && e.message) ? e.message : String(e)).join('\n')
  throw new Error(`Failed to load native binding:\n${msgs}`)
}

module.exports.add = nativeBinding.add
module.exports.Counter = nativeBinding.Counter
module.exports.asyncDouble = nativeBinding.asyncDouble
module.exports.moduleInfo = nativeBinding.moduleInfo
"
}

#[tokio::test(flavor = "multi_thread")]
async fn bundled_esm_imports_napi_rs_package_via_generated_loader_and_enforces_ffi() {
  let addon = compiled_addon();
  let triple = current_napi_platform_triple();
  let tmp = tempfile::tempdir().expect("tempdir");
  let root = std::fs::canonicalize(tmp.path()).expect("canonical root");

  // Layout 1: sibling `.node` next to `node_modules/@acme/addon/index.js`.
  let pkg = root.join("node_modules/@acme/addon");
  std::fs::create_dir_all(&pkg).expect("mkdir pkg");
  std::fs::write(
    pkg.join("package.json"),
    r#"{"name":"@acme/addon","version":"0.1.0","main":"index.js"}"#,
  )
  .expect("write pkg.json");
  std::fs::write(pkg.join("index.js"), generated_index_js()).expect("write index.js");
  let sibling = pkg.join(format!("addon.{triple}.node"));
  std::fs::copy(addon, &sibling).expect("copy sibling .node");

  let entry = root.join("entry.ts");
  std::fs::write(
    &entry,
    r"
import * as addon from '@acme/addon';
import { add, Counter, asyncDouble } from '@acme/addon';

const c = new Counter(10);
c.add(7);
export default {
  nsSum: addon.add(20, 22),
  namedSum: add(19, 23),
  counter: c.value,
  asyncVal: await asyncDouble(12),
  loadedFile: addon.moduleInfo(),
};
",
  )
  .expect("write entry.ts");

  let registry = Arc::new(ModuleRegistry::with_std());
  let bundler = Bundler::new(BundlerOptions::default(), registry, BytecodeCache::disabled());
  let compiled = bundler
    .compile(std::slice::from_ref(&entry), &root, "entry.js")
    .await
    .expect("bundle entry importing @acme/addon");

  // With `ffi` granted (and no `read`), the bundled module loads the sibling `.node`.
  let rt = Runtime::builder()
    .permissions(Permissions::none().allow_ffi([&root]))
    .modules(ModulePolicy::new(&root))
    .build()
    .await
    .expect("build runtime");
  let val = rt
    .eval_module(&compiled, &[], RunOptions::default())
    .await
    .result
    .unwrap_or_else(|e| panic!("bundled sibling loader failed: {e}"));
  assert_eq!(val["nsSum"], 42);
  assert_eq!(val["namedSum"], 42);
  assert_eq!(val["counter"], 17);
  assert_eq!(val["asyncVal"], 24);
  assert!(
    val["loadedFile"]
      .as_str()
      .is_some_and(|s| s.ends_with(&format!("addon.{triple}.node"))),
    "unexpected loadedFile: {val}"
  );

  // Without `ffi` granted, the bundled loader fails with an `ffi` denial.
  let rt_denied = Runtime::builder()
    .permissions(Permissions::none())
    .modules(ModulePolicy::new(&root))
    .build()
    .await
    .expect("build runtime without ffi");
  let err = rt_denied
    .eval_module(&compiled, &[], RunOptions::default())
    .await
    .result
    .expect_err("ffi denial must block bundled loader");
  assert!(
    err.message.contains("Failed to load native binding") && err.message.contains("ffi"),
    "expected ffi denial, got: {}",
    err.message
  );

  // Layout 2: use a fresh workspace with NO sibling `.node` and install the
  // optional platform package `node_modules/@acme/addon-<triple>` with
  // `"main": "addon.<triple>.node"` (avoids unlinking a loaded DLL on Windows).
  let tmp_plat = tempfile::tempdir().expect("tempdir plat");
  let root_plat = std::fs::canonicalize(tmp_plat.path()).expect("canonical root plat");
  let pkg_plat = root_plat.join("node_modules/@acme/addon");
  std::fs::create_dir_all(&pkg_plat).expect("mkdir pkg plat");
  std::fs::write(
    pkg_plat.join("package.json"),
    r#"{"name":"@acme/addon","version":"0.1.0","main":"index.js"}"#,
  )
  .expect("write pkg.json plat");
  std::fs::write(pkg_plat.join("index.js"), generated_index_js()).expect("write index.js plat");
  let plat = root_plat.join(format!("node_modules/@acme/addon-{triple}"));
  std::fs::create_dir_all(&plat).expect("mkdir plat");
  std::fs::write(
    plat.join("package.json"),
    format!(r#"{{"name":"@acme/addon-{triple}","version":"0.1.0","main":"addon.{triple}.node"}}"#),
  )
  .expect("write plat pkg.json");
  std::fs::copy(addon, plat.join(format!("addon.{triple}.node"))).expect("copy plat .node");
  let entry_plat = root_plat.join("entry.ts");
  std::fs::copy(&entry, &entry_plat).expect("copy entry.ts");

  let compiled_plat = bundler
    .compile(std::slice::from_ref(&entry_plat), &root_plat, "entry.js")
    .await
    .expect("bundle entry with platform optional package");
  let rt_plat = Runtime::builder()
    .permissions(Permissions::none().allow_ffi([&root_plat]))
    .modules(ModulePolicy::new(&root_plat))
    .build()
    .await
    .expect("build runtime for plat");
  let plat_val = rt_plat
    .eval_module(&compiled_plat, &[], RunOptions::default())
    .await
    .result
    .unwrap_or_else(|e| panic!("bundled platform package loader failed: {e}"));
  assert_eq!(plat_val["nsSum"], 42);
  assert_eq!(plat_val["namedSum"], 42);
  assert_eq!(plat_val["counter"], 17);
  assert_eq!(plat_val["asyncVal"], 24);
  assert!(
    plat_val["loadedFile"]
      .as_str()
      .is_some_and(|s| s.contains(&format!("addon-{triple}"))),
    "expected platform package .node, got: {plat_val}"
  );
}
