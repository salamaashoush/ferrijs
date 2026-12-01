#![allow(clippy::expect_used, clippy::unwrap_used)]
//! A TypeScript entry with relative and native imports bundles, compiles,
//! runs in a realm built over the same module table, and comes back from
//! the cache unchanged.

use std::path::PathBuf;
use std::sync::Arc;

use ferrijs::{ModuleRegistry, Permissions, RunOptions, Runtime, ScriptErrorKind};
use ferrijs_bundle::{Bundler, BundlerOptions, BytecodeCache};

fn project() -> tempfile::TempDir {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(
    dir.path().join("helper.ts"),
    "export const double = (n: number): number => n * 2;\nexport interface Shape { n: number }\n",
  )
  .expect("write");
  std::fs::write(
    dir.path().join("entry.ts"),
    r"
    import { double, type Shape } from './helper';
    import path from 'node:path';
    import { Buffer } from 'buffer';
    const shape: Shape = { n: 21 };
    export default {
      answer: double(shape.n),
      base: path.basename('/x/y.txt'),
      b64: Buffer.from('hi').toString('base64'),
      arg: (globalThis as any).args?.[0] ?? null,
    };
    ",
  )
  .expect("write");
  dir
}

fn bundler(cache: BytecodeCache) -> Bundler {
  Bundler::new(BundlerOptions::default(), Arc::new(ModuleRegistry::with_std()), cache)
}

#[tokio::test]
async fn a_typescript_entry_bundles_compiles_and_runs() {
  let dir = project();
  let entry = dir.path().join("entry.ts");
  let compiled = bundler(BytecodeCache::disabled())
    .compile(&[entry], dir.path(), "entry.js")
    .await
    .expect("compile");
  assert_eq!(compiled.module_name, "entry.js");
  assert!(compiled.source_map.is_some());

  let rt = Runtime::builder()
    .permissions(Permissions::none())
    .build()
    .await
    .expect("runtime");
  let run = rt
    .eval_module(&compiled, &["from-args".into()], RunOptions::default())
    .await;
  assert_eq!(
    run.result.expect("run"),
    serde_json::json!({ "answer": 42, "base": "y.txt", "b64": "aGk=", "arg": "from-args" })
  );
}

#[tokio::test]
async fn the_cache_answers_the_second_compile_and_notices_an_edit() {
  let dir = project();
  let cache_dir = tempfile::tempdir().expect("cache dir");
  let cache = BytecodeCache::at(cache_dir.path());
  assert!(cache.is_enabled());
  let bundler = bundler(cache.clone());
  let entry = dir.path().join("entry.ts");
  let first = bundler
    .compile(std::slice::from_ref(&entry), dir.path(), "entry.js")
    .await
    .expect("compile");
  let key = bundler.cache_key("bundle:entry.js", std::slice::from_ref(&entry), dir.path());
  let hit = cache.load(key).expect("cache hit");
  assert_eq!(hit.module_name, "entry.js");
  let warm = bundler
    .compile(std::slice::from_ref(&entry), dir.path(), "entry.js")
    .await
    .expect("warm compile");
  assert_eq!(&*first.bytecode, &*warm.bytecode);
  // The helper is a transitive input: editing it must miss.
  std::thread::sleep(std::time::Duration::from_millis(20));
  std::fs::write(
    dir.path().join("helper.ts"),
    "export const double = (n: number): number => n * 3;\n",
  )
  .expect("write");
  assert!(cache.load(key).is_none());
  let second = bundler
    .compile(&[entry], dir.path(), "entry.js")
    .await
    .expect("compile");
  let rt = Runtime::builder().build().await.expect("runtime");
  let run = rt.eval_module(&second, &[], RunOptions::default()).await;
  assert_eq!(run.result.expect("run")["answer"], 63);
}

#[tokio::test]
async fn the_cache_tag_names_the_bytecode_format_the_bundler_writes() {
  let dir = project();
  let compiled = bundler(BytecodeCache::disabled())
    .compile(&[dir.path().join("entry.ts")], dir.path(), "entry.js")
    .await
    .expect("compile");
  let format = compiled.bytecode[0];
  let tag = ferrijs_bundle::abi_tag();
  assert!(tag.contains(&format!("-bc{format}-")), "{tag}");
}

#[tokio::test]
async fn a_bundle_error_names_the_file_and_line() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(dir.path().join("bad.ts"), "const x: number = ;\n").expect("write");
  let err = bundler(BytecodeCache::disabled())
    .compile(&[dir.path().join("bad.ts")], dir.path(), "bad.js")
    .await
    .expect_err("bundle fails");
  assert_eq!(err.kind, ScriptErrorKind::Internal);
  assert!(err.message.contains("bad.ts"), "{}", err.message);
}

#[tokio::test]
async fn a_throw_in_bundled_code_maps_back_to_the_source() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(
    dir.path().join("throws.ts"),
    "const label: string = 'x';\n\nfunction boom(): never {\n  throw new Error('from ts ' + label);\n}\nboom();\nexport default 1;\n",
  )
  .expect("write");
  let compiled = bundler(BytecodeCache::disabled())
    .compile(&[dir.path().join("throws.ts")], dir.path(), "throws.js")
    .await
    .expect("compile");
  let rt = Runtime::builder().build().await.expect("runtime");
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  let err = run.err().expect("error");
  assert_eq!(err.message.split(" (at ").next(), Some("from ts x"));
  assert!(err.message.contains("throws.ts:4:"), "{}", err.message);
  let stack = err.stack.as_deref().unwrap_or_default();
  assert!(stack.contains("throws.ts:4:"), "{stack}");
}

#[tokio::test]
async fn several_entries_become_one_chunk() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(
    dir.path().join("a.js"),
    "globalThis.seen = (globalThis.seen ?? []).concat('a');\n",
  )
  .expect("write");
  std::fs::write(
    dir.path().join("b.js"),
    "globalThis.seen = (globalThis.seen ?? []).concat('b');\n",
  )
  .expect("write");
  let entries: Vec<PathBuf> = vec![dir.path().join("a.js"), dir.path().join("b.js")];
  let compiled = bundler(BytecodeCache::disabled())
    .compile(&entries, dir.path(), "multi.js")
    .await
    .expect("compile");
  let rt = Runtime::builder().build().await.expect("runtime");
  rt.eval_module(&compiled, &[], RunOptions::default())
    .await
    .result
    .expect("run");
  let seen = rt
    .eval_script("return globalThis.seen", &[], RunOptions::default())
    .await;
  assert_eq!(seen.result.expect("run"), serde_json::json!(["a", "b"]));
}

#[tokio::test]
async fn each_bundled_module_reads_its_own_import_meta() {
  let dir = tempfile::tempdir().expect("tempdir");
  let nested = dir.path().join("nested");
  std::fs::create_dir(&nested).expect("mkdir");
  std::fs::write(
    nested.join("where.ts"),
    "export const where = { url: import.meta.url, filename: import.meta.filename, dirname: import.meta.dirname };\n",
  )
  .expect("write");
  std::fs::write(
    dir.path().join("entry.ts"),
    r"
    import { where } from './nested/where';
    export default {
      helper: where,
      entry: import.meta.url,
      sibling: new URL('./data.json', import.meta.url).href,
    };
    ",
  )
  .expect("write");
  let compiled = bundler(BytecodeCache::disabled())
    .compile(&[dir.path().join("entry.ts")], dir.path(), "entry.js")
    .await
    .expect("compile");
  let rt = Runtime::builder()
    .permissions(Permissions::none())
    .build()
    .await
    .expect("runtime");
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  let root = dunce::canonicalize(dir.path()).expect("canonical root");
  let file_url = |path: &std::path::Path| url::Url::from_file_path(path).expect("file url").to_string();
  let helper = root.join("nested").join("where.ts");
  assert_eq!(
    run.result.expect("run"),
    serde_json::json!({
      "helper": {
        "url": file_url(&helper),
        "filename": helper.to_string_lossy(),
        "dirname": root.join("nested").to_string_lossy(),
      },
      "entry": file_url(&root.join("entry.ts")),
      "sibling": file_url(&root.join("data.json")),
    })
  );
}

#[tokio::test]
async fn commonjs_module_globals_name_the_file_that_reads_them() {
  let dir = tempfile::tempdir().expect("tempdir");
  let nested = dir.path().join("nested");
  std::fs::create_dir(&nested).expect("mkdir");
  std::fs::write(
    nested.join("where.cjs"),
    "module.exports = { dirname: __dirname, filename: __filename, shorthand: { __dirname, __filename }, kind: typeof __dirname };\n",
  )
  .expect("write");
  std::fs::write(
    nested.join("own.ts"),
    "const __dirname = 'declared here';\nexport const own = __dirname;\n",
  )
  .expect("write");
  std::fs::write(
    dir.path().join("entry.ts"),
    "import where from './nested/where.cjs';\nimport { own } from './nested/own';\nexport default { where, own, entry: __filename };\n",
  )
  .expect("write");
  let compiled = bundler(BytecodeCache::disabled())
    .compile(&[dir.path().join("entry.ts")], dir.path(), "entry.js")
    .await
    .expect("compile");
  let rt = Runtime::builder()
    .permissions(Permissions::none())
    .build()
    .await
    .expect("runtime");
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  let root = dunce::canonicalize(dir.path()).expect("canonical root");
  let helper = root.join("nested").join("where.cjs");
  assert_eq!(
    run.result.expect("run"),
    serde_json::json!({
      "where": {
        "dirname": root.join("nested").to_string_lossy(),
        "filename": helper.to_string_lossy(),
        "shorthand": {
          "__dirname": root.join("nested").to_string_lossy(),
          "__filename": helper.to_string_lossy(),
        },
        "kind": "string",
      },
      "own": "declared here",
      "entry": root.join("entry.ts").to_string_lossy(),
    })
  );
}

#[test]
fn source_kind_heuristics() {
  assert!(ferrijs_bundle::is_typescript_path(std::path::Path::new("a.mts")));
  assert!(!ferrijs_bundle::is_typescript_path(std::path::Path::new("a.mjs")));
  assert!(ferrijs_bundle::source_is_es_module("import x from 'y';\n"));
  assert!(ferrijs_bundle::source_is_es_module("export const a = 1;"));
  assert!(!ferrijs_bundle::source_is_es_module(
    "const m = await import('y');\nreturn m;"
  ));
}

#[tokio::test]
async fn a_host_body_evaluates_a_bundle_and_names_failures_in_the_source() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(
    dir.path().join("handler.ts"),
    "export const ready: string = 'yes';\n\nexport function fail(): never {\n  throw new Error('from the handler');\n}\n",
  )
  .expect("write");
  let compiled = Arc::new(
    bundler(BytecodeCache::disabled())
      .compile(&[dir.path().join("handler.ts")], dir.path(), "handler.js")
      .await
      .expect("compile"),
  );
  let rt = Runtime::builder().build().await.expect("runtime");

  let module = Arc::clone(&compiled);
  let run = rt
    .run(
      RunOptions::default(),
      Box::new(move |ctx| {
        Box::pin(async move {
          use ferrijs::JsResultExt as _;
          let namespace = module.evaluate(&ctx).await?.namespace().or_script_error(&ctx)?;
          let ready: String = namespace.get("ready").or_script_error(&ctx)?;
          let fail: ferrijs::rquickjs::Function<'_> = namespace.get("fail").or_script_error(&ctx)?;
          fail.call::<_, ()>(()).or_script_error(&ctx)?;
          Ok(ready)
        })
      }),
    )
    .await;
  let error = compiled.remap_error(run.result.unwrap_err());
  assert!(error.message.starts_with("from the handler (at "), "{}", error.message);
  assert!(error.message.contains("handler.ts:4:"), "{}", error.message);
}

#[test]
fn the_cache_location_comes_from_the_environment() {
  let base = tempfile::tempdir().expect("tempdir");
  let dir = base.path().as_os_str().to_owned();
  let cache = BytecodeCache::from_lookup("acme-app", |name| (name == "ACME_APP_CACHE_DIR").then(|| dir.clone()));
  assert!(cache.dir().unwrap().starts_with(base.path().join("acme-app")));
  let off = BytecodeCache::from_lookup("acme-app", |name| {
    (name == "ACME_APP_NO_BYTECODE_CACHE" || name == "ACME_APP_CACHE_DIR").then(|| dir.clone())
  });
  assert!(!off.is_enabled());
}

#[tokio::test]
async fn native_node_addons_stay_external_in_bundle() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(dir.path().join("local.node"), b"not-executed").expect("write dummy .node");
  std::fs::write(
    dir.path().join("wrapper.cjs"),
    r"
    module.exports = function load(which) {
      if (which === 'local') return require('./local.node');
      if (which === 'missing') return require('./other-platform.node');
      return 'ok';
    };
    ",
  )
  .expect("write wrapper");
  std::fs::write(
    dir.path().join("entry.ts"),
    "import load from './wrapper.cjs';\nexport default load('none');\n",
  )
  .expect("write entry");

  let compiled = bundler(BytecodeCache::disabled())
    .compile(&[dir.path().join("entry.ts")], dir.path(), "entry.js")
    .await
    .expect("compile bundle with .node requires");
  let rt = Runtime::builder()
    .permissions(Permissions::none())
    .build()
    .await
    .expect("runtime");
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  assert_eq!(run.result.expect("run"), serde_json::json!("ok"));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn bundled_cjs_allows_missing_require_inside_try_and_exports_module_exports_props() {
  let dir = tempfile::tempdir().expect("tempdir");
  let pkg = dir.path().join("node_modules/@acme/addon");
  let installed_plat = dir.path().join("node_modules/@acme/addon-installed");
  std::fs::create_dir_all(&pkg).expect("mkdir pkg");
  std::fs::create_dir_all(&installed_plat).expect("mkdir installed plat");

  std::fs::write(
    pkg.join("package.json"),
    r#"{"name":"@acme/addon","version":"1.2.3","main":"index.js"}"#,
  )
  .expect("write pkg.json");
  // Platform optional package whose `main` is a `.node` file: must stay lazy
  // inside `__cjs_addons` and NEVER be hoisted to top-level ESM import.
  std::fs::write(
    installed_plat.join("package.json"),
    r#"{"name":"@acme/addon-installed","version":"1.2.3","main":"addon.installed.node"}"#,
  )
  .expect("write plat pkg.json");
  std::fs::write(installed_plat.join("addon.installed.node"), b"not-a-real-binary").expect("write dummy node");

  std::fs::write(
    pkg.join("index.js"),
    r"
const loadErrors = [];
let loadedVersion = null;
function load() {
  try {
    return require('./addon.android-arm64.node');
  } catch (e) {
    loadErrors.push(e.code || e.message);
  }
  try {
    const binding = require('@acme/addon-android-arm64');
    const ver = require('@acme/addon-android-arm64/package.json').version;
    return { binding, ver };
  } catch (e) {
    loadErrors.push(e.code || e.message);
  }
  try {
    return require('node:nonexistent_module_for_test');
  } catch (e) {
    loadErrors.push(e.code || e.message);
  }
  if (false) {
    // Installed `.node`-backed package must stay lazy and never dlopen here.
    return require('@acme/addon-installed');
  }
  loadedVersion = require('@acme/addon-installed/package.json').version;
  return { add: (a, b) => a + b, version: loadedVersion };
}
const nativeBinding = load();
module.exports.add = nativeBinding.add;
module.exports.version = nativeBinding.version;
module.exports.errorCount = loadErrors.length;
module.exports.hasModuleNotFound = loadErrors.includes('MODULE_NOT_FOUND');
Object.defineProperty(module.exports, 'definedExport', { enumerable: true, value: 'ok' });
",
  )
  .expect("write index.js");

  std::fs::write(
    dir.path().join("entry.ts"),
    r"
import * as ns from '@acme/addon';
import def, { add, version, definedExport } from '@acme/addon';
export default {
  nsAdd: ns.add(10, 32),
  namedAdd: add(20, 22),
  defAdd: def.add(1, 2),
  version,
  definedExport,
  errorCount: ns.errorCount,
  hasModuleNotFound: ns.hasModuleNotFound,
};
",
  )
  .expect("write entry.ts");

  let compiled = bundler(BytecodeCache::disabled())
    .compile(&[dir.path().join("entry.ts")], dir.path(), "entry.js")
    .await
    .expect("bundle napi-rs-style loader with missing optional try-requires");

  let rt = Runtime::builder()
    .permissions(Permissions::none())
    .build()
    .await
    .expect("runtime");
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  assert_eq!(
    run.result.expect("run"),
    serde_json::json!({
      "nsAdd": 42,
      "namedAdd": 42,
      "defAdd": 3,
      "version": "1.2.3",
      "definedExport": "ok",
      "errorCount": 3,
      "hasModuleNotFound": true,
    })
  );

  // A missing `require(...)` OUTSIDE a `try` block must still fail bundling.
  std::fs::write(
    dir.path().join("broken.cjs"),
    "module.exports = require('@acme/definitely-missing-top-level');\n",
  )
  .expect("write broken.cjs");
  let err = bundler(BytecodeCache::disabled())
    .compile(&[dir.path().join("broken.cjs")], dir.path(), "broken.js")
    .await
    .expect_err("top-level missing require must still fail at bundle time");
  assert!(
    err.message.contains("@acme/definitely-missing-top-level"),
    "unexpected error: {}",
    err.message
  );
}
