//! Correctness tests for the rolldown-free `OxcGraphCompiler` on multi-file
//! TypeScript + `node_modules` + CJS + `tsconfig.json` + `import.meta` +
//! `shim_missing_exports` + `CompiledModule::encode_payload` projects.

// Test assertions and fixture setup unwrap freely.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use ferrijs::modules::ModuleRegistry;
use ferrijs::{CompiledModule, RunOptions, Runtime};
use ferrijs_bundle::{BundlerOptions, BytecodeCache, OxcGraphCompiler};

#[tokio::test]
async fn oxc_graph_resolves_ts_paths_node_modules_cjs_json_import_meta_and_shims() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();

  // tsconfig.json with path aliases
  std::fs::write(
    root.join("tsconfig.json"),
    r#"{
      "compilerOptions": {
        "baseUrl": ".",
        "paths": {
          "@pages/*": ["./src/pages/*"]
        }
      }
    }"#,
  )
  .unwrap();

  // ESM node_modules package with package.json `exports`
  let esm_pkg = root.join("node_modules/mini-esm");
  std::fs::create_dir_all(&esm_pkg).unwrap();
  std::fs::write(
    esm_pkg.join("package.json"),
    r#"{ "name": "mini-esm", "type": "module", "exports": { ".": "./dist/index.mjs" } }"#,
  )
  .unwrap();
  std::fs::create_dir_all(esm_pkg.join("dist")).unwrap();
  std::fs::write(esm_pkg.join("dist/index.mjs"), "export const double = (n) => n * 2;\n").unwrap();

  // CJS node_modules package using `require`, `module.exports = { ... }`, and `exports.*`
  let cjs_pkg = root.join("node_modules/mini-cjs");
  std::fs::create_dir_all(&cjs_pkg).unwrap();
  std::fs::write(
    cjs_pkg.join("package.json"),
    r#"{ "name": "mini-cjs", "main": "./index.js" }"#,
  )
  .unwrap();
  std::fs::write(
    cjs_pkg.join("helper.js"),
    "module.exports = function add(a, b) { return a + b; };\n",
  )
  .unwrap();
  std::fs::write(
    cjs_pkg.join("index.js"),
    "const add = require('./helper');\nexports.sum = (a, b) => add(a, b);\n",
  )
  .unwrap();

  // Multi-file TypeScript sources + JSON + type-only re-export + import.meta + RegExp
  std::fs::create_dir_all(root.join("src/pages")).unwrap();
  std::fs::write(root.join("src/config.json"), r#"{ "bonus": 5 }"#).unwrap();
  std::fs::write(
    root.join("src/types.ts"),
    "export interface Payload { value: number; }\nexport const BASE: number = 10;\n",
  )
  .unwrap();
  std::fs::write(
    root.join("src/pages/login.ts"),
    r"
      import path from 'node:path';
      import { double } from 'mini-esm';
      import cjs from 'mini-cjs';
      import cfg from '../config.json';
      import { Payload, BASE } from '../types';

      export function compute(p: Payload): { total: number; file: string; re: boolean } {
        const rx = /^login\.ts$/i;
        const file = path.basename(import.meta.filename);
        return {
          total: cjs.sum(double(p.value), BASE) + cfg.bonus,
          file,
          re: rx.test(file),
        };
      }
    ",
  )
  .unwrap();
  let entry = root.join("src/main.ts");
  std::fs::write(
    &entry,
    r"
      import { compute } from '@pages/login';
      export default compute({ value: (args[0] as number) });
    ",
  )
  .unwrap();

  let opts = BundlerOptions {
    shim_missing_exports: true,
    ..BundlerOptions::default()
  };
  let graph_compiler = OxcGraphCompiler::new(opts, Arc::new(ModuleRegistry::with_std()), BytecodeCache::disabled());
  let (compiled, stats) = graph_compiler
    .compile_with_stats(std::slice::from_ref(&entry), root, "main.ts")
    .unwrap();
  assert!(stats.total_modules >= 6);

  // Round-trip through `CompiledModule::encode_payload` / `decode_payload` as well.
  let blob = compiled.encode_payload();
  let restored = CompiledModule::decode_payload(
    &blob,
    compiled.module_name.clone(),
    compiled.source_map.clone(),
    compiled.cwd.clone(),
  );

  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt
    .eval_module(&restored, &[serde_json::json!(7)], RunOptions::default())
    .await;
  assert_eq!(
    run.result.unwrap(),
    serde_json::json!({ "total": 29, "file": "login.ts", "re": true })
  );
}

#[tokio::test]
async fn oxc_graph_per_file_cache_only_recompiles_edited_file() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  let cache_dir = root.join(".cache");
  std::fs::create_dir_all(root.join("src")).unwrap();

  for i in 0..20 {
    std::fs::write(
      root.join(format!("src/mod_{i}.ts")),
      format!("export const v{i}: number = {i};\n"),
    )
    .unwrap();
  }
  let mut entry_src = String::new();
  for i in 0..20 {
    let _ = writeln!(entry_src, "import {{ v{i} }} from './mod_{i}';");
  }
  let sum_expr = (0..20).map(|i| format!("v{i}")).collect::<Vec<_>>().join(" + ");
  let _ = writeln!(entry_src, "export default {sum_expr};");
  let entry = root.join("src/entry.ts");
  std::fs::write(&entry, &entry_src).unwrap();

  let graph_compiler = OxcGraphCompiler::new(
    BundlerOptions::default(),
    Arc::new(ModuleRegistry::with_std()),
    BytecodeCache::at(&cache_dir),
  );

  // Cold compile: 21 misses, 0 hits.
  let (c1, s1) = graph_compiler
    .compile_with_stats(std::slice::from_ref(&entry), root, "entry.ts")
    .unwrap();
  assert_eq!(s1.total_modules, 21);
  assert_eq!(s1.cache_hits, 0);
  assert_eq!(s1.cache_misses, 21);

  // Warm compile: 21 hits, 0 misses.
  let (_c2, s2) = graph_compiler
    .compile_with_stats(std::slice::from_ref(&entry), root, "entry.ts")
    .unwrap();
  assert_eq!(s2.cache_hits, 21);
  assert_eq!(s2.cache_misses, 0);

  // Edit ONE leaf file: 20 cache hits, ONLY 1 cache miss!
  std::fs::write(root.join("src/mod_19.ts"), "export const v19: number = 100;\n").unwrap();
  let (c3, s3) = graph_compiler
    .compile_with_stats(std::slice::from_ref(&entry), root, "entry.ts")
    .unwrap();
  assert_eq!(s3.cache_hits, 20);
  assert_eq!(s3.cache_misses, 1);

  let rt = Runtime::builder().minimal().build().await.unwrap();
  let r1 = rt.eval_module(&c1, &[], RunOptions::default()).await;
  assert_eq!(r1.result.unwrap(), serde_json::json!(190));
  let rt2 = Runtime::builder().minimal().build().await.unwrap();
  let r3 = rt2.eval_module(&c3, &[], RunOptions::default()).await;
  assert_eq!(r3.result.unwrap(), serde_json::json!(271));
}

#[tokio::test]
async fn oxc_graph_handles_multi_entry_and_source_bundle_roundtrip() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  let a: PathBuf = root.join("a.ts");
  let b: PathBuf = root.join("b.ts");
  std::fs::write(&a, "const x: number = 1;\n(globalThis as any).seen = [x];\n").unwrap();
  std::fs::write(&b, "const y: number = 2;\n(globalThis as any).seen.push(y);\n").unwrap();

  let registry = Arc::new(ModuleRegistry::with_std());
  let graph_compiler = OxcGraphCompiler::new(
    BundlerOptions::default(),
    Arc::clone(&registry),
    BytecodeCache::disabled(),
  );
  let module = graph_compiler
    .compile(&[a.clone(), b.clone()], root, "steps.js")
    .unwrap();

  let rt = Runtime::builder().minimal().build().await.unwrap();
  let r = rt.eval_module(&module, &[], RunOptions::default()).await;
  assert!(r.is_ok(), "err: {:?}", r.err());
  let seen = rt
    .eval_script("return globalThis.seen;", &[], RunOptions::default())
    .await;
  assert_eq!(seen.result.unwrap(), serde_json::json!([1, 2]));

  // Also test `bundle_source` -> `Bundler::compile_source` wire round-trip.
  let wire_src = graph_compiler.bundle_source(&[a, b], root).unwrap();
  let bundler = ferrijs_bundle::Bundler::new(BundlerOptions::default(), registry, BytecodeCache::disabled());
  let via_wire = bundler
    .compile_source(&wire_src.code, "steps-wire.js", wire_src.source_map_json.as_deref())
    .await
    .unwrap();
  let rt2 = Runtime::builder().minimal().build().await.unwrap();
  let r2 = rt2.eval_module(&via_wire, &[], RunOptions::default()).await;
  assert!(r2.is_ok(), "wire err: {:?}", r2.err());
  let seen2 = rt2
    .eval_script("return globalThis.seen;", &[], RunOptions::default())
    .await;
  assert_eq!(seen2.result.unwrap(), serde_json::json!([1, 2]));
}
