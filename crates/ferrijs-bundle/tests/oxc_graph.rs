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

#[tokio::test]
async fn oxc_graph_prunes_unused_exports_in_pure_barrels_and_widens_diamonds() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  std::fs::create_dir_all(root.join("pages")).unwrap();

  // Build a 100-file pure barrel `pages/index.ts`.
  let mut barrel = String::new();
  for i in 0..100 {
    // Deliberately put a syntax error in unused pages 2..100: if barrel pruning
    // ever fails to skip them, compilation would error out immediately!
    let content = if i < 2 {
      format!("export const PAGE_{i}: number = {};\n", (i + 1) * 10)
    } else {
      "this is intentionally invalid syntax so loading unused barrel leaves fails!;\n".to_string()
    };
    std::fs::write(root.join(format!("pages/p_{i}.ts")), content).unwrap();
    let _ = writeln!(barrel, "export {{ PAGE_{i} }} from './p_{i}';");
  }
  std::fs::write(root.join("pages/index.ts"), &barrel).unwrap();

  // Diamond import: `a.ts` imports PAGE_0, `b.ts` imports PAGE_1, both through `pages/index.ts`.
  std::fs::write(
    root.join("a.ts"),
    "import { PAGE_0 } from './pages';\nexport const fromA = PAGE_0;\n",
  )
  .unwrap();
  std::fs::write(
    root.join("b.ts"),
    "import { PAGE_1 } from './pages';\nexport const fromB = PAGE_1;\n",
  )
  .unwrap();
  let entry = root.join("entry.ts");
  std::fs::write(
    &entry,
    "import { fromA } from './a';\nimport { fromB } from './b';\nexport default fromA + fromB;\n",
  )
  .unwrap();

  let graph_compiler = OxcGraphCompiler::new(
    BundlerOptions::default(),
    Arc::new(ModuleRegistry::with_std()),
    BytecodeCache::disabled(),
  );
  let (compiled, stats) = graph_compiler
    .compile_with_stats(std::slice::from_ref(&entry), root, "entry.js")
    .unwrap();

  // Only entry + a + b + barrel + p_0 + p_1 = 6 modules (the other 98 are pruned!).
  assert_eq!(stats.total_modules, 6, "expected 98 unused barrel files pruned");
  assert_eq!(stats.pruned_barrels, 1);

  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  assert_eq!(run.result.unwrap(), serde_json::json!(30));
}

#[tokio::test]
async fn oxc_graph_keeps_an_export_a_later_importer_in_the_same_wave_asks_for() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  // `lib.ts` is reached in one wave from two importers: `gate.ts` wants `gate`, and
  // `commands.ts`, whose result is recorded before `lib.ts`'s, wants `normalize`.
  std::fs::write(
    root.join("lib.ts"),
    "export function gate(): string { return 'gate'; }\nexport function normalize(): string { return 'normalize'; }\n",
  )
  .unwrap();
  std::fs::write(
    root.join("gate.ts"),
    "import { gate } from './lib';\nexport const viaGate = (): string => gate();\n",
  )
  .unwrap();
  std::fs::write(
    root.join("commands.ts"),
    "import { normalize } from './lib';\nexport const viaCommands = (): string => normalize();\n",
  )
  .unwrap();
  std::fs::write(root.join("q.ts"), "export { viaCommands } from './commands';\n").unwrap();
  let entry = root.join("entry.ts");
  std::fs::write(
    &entry,
    "import { viaCommands } from './q';\nimport { viaGate } from './gate';\nexport default `${viaGate()} ${viaCommands()}`;\n",
  )
  .unwrap();

  let graph_compiler = OxcGraphCompiler::new(
    BundlerOptions::default(),
    Arc::new(ModuleRegistry::with_std()),
    BytecodeCache::disabled(),
  );
  let compiled = graph_compiler
    .compile(std::slice::from_ref(&entry), root, "entry.js")
    .unwrap();

  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  assert_eq!(run.result.unwrap(), serde_json::json!("gate normalize"));
}

#[tokio::test]
async fn oxc_graph_compiles_every_export_when_pruning_is_off() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  std::fs::write(
    root.join("lib.ts"),
    "export function gate(): string { return 'gate'; }\nexport function normalize(): string { return 'normalize'; }\n",
  )
  .unwrap();
  let entry = root.join("entry.ts");
  std::fs::write(&entry, "import { gate } from './lib';\nexport default gate();\n").unwrap();
  let compile = |prune_unused_exports| {
    OxcGraphCompiler::new(
      BundlerOptions {
        prune_unused_exports,
        ..BundlerOptions::default()
      },
      Arc::new(ModuleRegistry::with_std()),
      BytecodeCache::disabled(),
    )
    .compile_with_stats(std::slice::from_ref(&entry), root, "entry.js")
    .unwrap()
  };

  let (_, pruned) = compile(true);
  let (compiled, whole) = compile(false);

  assert_eq!(
    pruned.pruned_barrels, 1,
    "`normalize` is unused, so the default drops it"
  );
  assert_eq!(whole.pruned_barrels, 0);
  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  assert_eq!(run.result.unwrap(), serde_json::json!("gate"));
}

#[tokio::test]
async fn oxc_graph_binds_a_name_an_external_does_not_export_to_undefined() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  // A TypeScript re-export of a type from a host module, as a suite written for a
  // per-file transpiler does: under Node it reads `undefined`.
  std::fs::write(
    root.join("sdk.ts"),
    "import { join, SomeType } from 'node:path';\nexport { SomeType };\nexport const joined = join('a', 'b');\n",
  )
  .unwrap();
  let entry = root.join("entry.ts");
  std::fs::write(
    &entry,
    "import { SomeType, joined } from './sdk';\nexport default [typeof SomeType, joined];\n",
  )
  .unwrap();
  let compile = |external_exports: Vec<(String, Vec<String>)>| {
    OxcGraphCompiler::new(
      BundlerOptions {
        shim_missing_exports: true,
        external_exports,
        ..BundlerOptions::default()
      },
      Arc::new(ModuleRegistry::with_std()),
      BytecodeCache::disabled(),
    )
    .compile(std::slice::from_ref(&entry), root, "entry.js")
    .unwrap()
  };
  // One runtime each: a realm links a module by name, so the second would reuse the first's.
  let unlisted = compile(Vec::new());
  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt.eval_module(&unlisted, &[], RunOptions::default()).await;
  assert!(run.result.is_err(), "an external with unknown exports links as written");

  let listed = compile(vec![("node:path".to_string(), vec!["join".to_string()])]);
  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt.eval_module(&listed, &[], RunOptions::default()).await;
  let expected_ab = format!("a{}b", std::path::MAIN_SEPARATOR);
  assert_eq!(run.result.unwrap(), serde_json::json!(["undefined", expected_ab]));
}

#[test]
fn module_export_names_lists_runtime_exports_only() {
  let dir = tempfile::tempdir().unwrap();
  let typed = dir.path().join("typed.ts");
  std::fs::write(
    &typed,
    "export type Role = 'editor';\nexport interface User { id: string }\nexport const role = 'editor';\nexport function user(): void {}\nexport default 1;\n",
  )
  .unwrap();
  let star = dir.path().join("star.ts");
  std::fs::write(&star, "export * from './typed';\nexport const own = 1;\n").unwrap();

  assert_eq!(
    ferrijs_bundle::module_export_names(&typed),
    Some(vec!["default".to_string(), "role".to_string(), "user".to_string()])
  );
  assert_eq!(ferrijs_bundle::module_export_names(&star), None);
  assert_eq!(
    ferrijs_bundle::module_export_names(&dir.path().join("missing.ts")),
    None
  );
}

#[tokio::test]
async fn oxc_graph_require_returns_module_exports_of_a_commonjs_dependency() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  // The shape of `debug`: the entry picks an implementation with a conditional
  // `module.exports = require(...)`, and that implementation sets named exports and
  // then replaces `module.exports` with a function carrying them.
  let pkg = root.join("node_modules/logger");
  std::fs::create_dir_all(pkg.join("src")).unwrap();
  std::fs::write(
    pkg.join("package.json"),
    r#"{ "name": "logger", "main": "./src/index.js" }"#,
  )
  .unwrap();
  std::fs::write(
    pkg.join("src/index.js"),
    "if (typeof window !== 'undefined') { module.exports = require('./browser.js'); } else { module.exports = require('./node.js'); }\n",
  )
  .unwrap();
  std::fs::write(
    pkg.join("src/browser.js"),
    "module.exports = function browser() { return 'browser'; };\n",
  )
  .unwrap();
  std::fs::write(
    pkg.join("src/node.js"),
    "exports.init = function init() {};\nexports.colors = [6, 2];\nfunction create(name) { return 'log:' + name; }\ncreate.colors = exports.colors;\nmodule.exports = create;\n",
  )
  .unwrap();
  let entry = root.join("entry.ts");
  std::fs::write(
    &entry,
    "import logger from 'logger';\nexport default [typeof logger, logger('a'), logger.colors.length];\n",
  )
  .unwrap();

  let compiled = OxcGraphCompiler::new(
    BundlerOptions::default(),
    Arc::new(ModuleRegistry::with_std()),
    BytecodeCache::disabled(),
  )
  .compile(std::slice::from_ref(&entry), root, "entry.js")
  .unwrap();

  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  assert_eq!(run.result.unwrap(), serde_json::json!(["function", "log:a", 2]));
}

#[tokio::test]
async fn oxc_graph_shims_missing_external_reexports_and_plain_mjs_imports() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  // Re-exporting a missing name from an external alongside a real export,
  // plus a local variable with the same name so collision-free shimming is exercised.
  std::fs::write(
    root.join("reexport.mjs"),
    "const SomeType = 42;\nexport { join, SomeType, OtherType as AliasedType } from 'node:path';\nexport const localVal = SomeType;\n",
  )
  .unwrap();
  // Plain `.mjs` file (zero-transform fast path) importing a missing name from an external.
  std::fs::write(
    root.join("plain.mjs"),
    "import { join, MissingInMjs } from 'node:path';\nexport const out = [typeof MissingInMjs, join('x', 'y')];\n",
  )
  .unwrap();
  let entry = root.join("entry.mjs");
  std::fs::write(
    &entry,
    "import { join, SomeType, AliasedType, localVal } from './reexport.mjs';\n\
     import { out } from './plain.mjs';\n\
     export default [join('a', 'b'), typeof SomeType, typeof AliasedType, localVal, out];\n",
  )
  .unwrap();

  let compiled = OxcGraphCompiler::new(
    BundlerOptions {
      shim_missing_exports: true,
      external_exports: vec![("node:path".to_string(), vec!["join".to_string()])],
      ..BundlerOptions::default()
    },
    Arc::new(ModuleRegistry::with_std()),
    BytecodeCache::disabled(),
  )
  .compile(std::slice::from_ref(&entry), root, "entry.js")
  .unwrap();

  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  let expected_ab = format!("a{}b", std::path::MAIN_SEPARATOR);
  let expected_xy = format!("x{}y", std::path::MAIN_SEPARATOR);
  assert_eq!(
    run.result.unwrap(),
    serde_json::json!([expected_ab, "undefined", "undefined", 42, ["undefined", expected_xy]])
  );
}

#[tokio::test]
async fn oxc_graph_shim_missing_exports_does_not_collide_with_local_binding() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  // Unexported local `const Role = 7` in a module that only exported `type Role`
  // (erased by TS transform); shimming the missing export must not redeclare `Role`.
  std::fs::write(
    root.join("types.ts"),
    "const Role = 7;\nexport type Role = string;\nexport const value = Role;\n",
  )
  .unwrap();
  let entry = root.join("entry.ts");
  std::fs::write(
    &entry,
    "import { Role, value } from './types';\nexport default [typeof Role, value];\n",
  )
  .unwrap();

  let compiled = OxcGraphCompiler::new(
    BundlerOptions {
      shim_missing_exports: true,
      ..BundlerOptions::default()
    },
    Arc::new(ModuleRegistry::with_std()),
    BytecodeCache::disabled(),
  )
  .compile(std::slice::from_ref(&entry), root, "entry.js")
  .unwrap();

  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  assert_eq!(run.result.unwrap(), serde_json::json!(["undefined", 7]));
}

#[tokio::test]
async fn oxc_graph_cjs_wrapper_allows_exports_named_module_exports_or_require() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  std::fs::write(
    root.join("tricky.cjs"),
    "exports.require = 'req-val';\nexports.module = 'mod-val';\nexports.exports = 'exp-val';\n",
  )
  .unwrap();
  let entry = root.join("entry.mjs");
  std::fs::write(
    &entry,
    "import { require as r, module as m, exports as e } from './tricky.cjs';\nexport default [r, m, e];\n",
  )
  .unwrap();

  let compiled = OxcGraphCompiler::new(
    BundlerOptions::default(),
    Arc::new(ModuleRegistry::with_std()),
    BytecodeCache::disabled(),
  )
  .compile(std::slice::from_ref(&entry), root, "entry.js")
  .unwrap();

  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt.eval_module(&compiled, &[], RunOptions::default()).await;
  assert_eq!(
    run.result.unwrap(),
    serde_json::json!(["req-val", "mod-val", "exp-val"])
  );
}

#[test]
fn bundler_options_fingerprint_is_order_independent_for_external_exports() {
  let a = BundlerOptions {
    shim_missing_exports: true,
    external_exports: vec![
      ("pkg-b".to_string(), vec!["z".to_string(), "a".to_string()]),
      ("pkg-a".to_string(), vec!["y".to_string(), "x".to_string()]),
    ],
    ..BundlerOptions::default()
  };
  let b = BundlerOptions {
    shim_missing_exports: true,
    external_exports: vec![
      ("pkg-a".to_string(), vec!["x".to_string(), "y".to_string()]),
      ("pkg-b".to_string(), vec!["a".to_string(), "z".to_string()]),
    ],
    ..BundlerOptions::default()
  };
  assert_eq!(a.fingerprint(), b.fingerprint());
}

#[test]
fn module_export_names_handles_json_and_cjs() {
  let dir = tempfile::tempdir().unwrap();
  let json_file = dir.path().join("data.json");
  std::fs::write(&json_file, r#"{"a": 1}"#).unwrap();
  let cjs_file = dir.path().join("mod.cjs");
  std::fs::write(&cjs_file, "exports.alpha = 1;\nmodule.exports.beta = 2;\n").unwrap();

  assert_eq!(
    ferrijs_bundle::module_export_names(&json_file),
    Some(vec!["default".to_string()])
  );
  assert_eq!(
    ferrijs_bundle::module_export_names(&cjs_file),
    Some(vec![
      "alpha".to_string(),
      "beta".to_string(),
      "default".to_string(),
      "module.exports".to_string(),
    ])
  );
}

#[tokio::test]
#[ignore = "manual release benchmark for OxcGraphCompiler cold/warm/incremental/barrel timings"]
#[allow(clippy::too_many_lines)] // Self-contained manual benchmark harness.
async fn bench_oxc_graph_perf() {
  use std::time::Instant;

  fn median_ms(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
  }

  let registry = Arc::new(ModuleRegistry::with_std());

  // 1. 224-module TS + ESM/CJS node_modules suite
  {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/pages")).unwrap();
    std::fs::create_dir_all(root.join("src/utils")).unwrap();

    for pkg in ["pkg-a", "pkg-b"] {
      let p = root.join("node_modules").join(pkg);
      std::fs::create_dir_all(&p).unwrap();
      std::fs::write(
        p.join("package.json"),
        format!(r#"{{"name":"{pkg}","type":"module","main":"index.mjs"}}"#),
      )
      .unwrap();
      std::fs::write(
        p.join("index.mjs"),
        "export const tag = (s) => `[${s}]`;\nexport const inc = (n) => n + 1;\n",
      )
      .unwrap();
    }
    let cjs_p = root.join("node_modules/pkg-cjs");
    std::fs::create_dir_all(&cjs_p).unwrap();
    std::fs::write(cjs_p.join("package.json"), r#"{"name":"pkg-cjs","main":"index.js"}"#).unwrap();
    std::fs::write(cjs_p.join("index.js"), "exports.mul = (a, b) => a * b;\n").unwrap();

    let mut entry_src = String::new();
    let mut sum_terms = Vec::new();
    for p in 0..20usize {
      let mut page_src = String::from("import { tag, inc } from 'pkg-a';\nimport cjs from 'pkg-cjs';\n");
      let mut page_terms = Vec::new();
      for c in 0..10usize {
        let u = root.join(format!("src/utils/u_{p}_{c}.ts"));
        std::fs::write(
          &u,
          format!(
            "import {{ inc }} from 'pkg-b';\n\
             export interface Cfg_{p}_{c} {{ seed: number; label: string; }}\n\
             export function run_{p}_{c}(cfg: Cfg_{p}_{c}): number {{\n\
               let acc: number = cfg.seed;\n\
               for (let i = 0; i < 3; i++) acc += inc(i);\n\
               return acc + cfg.label.length;\n\
             }}\n"
          ),
        )
        .unwrap();
        let _ = writeln!(page_src, "import {{ run_{p}_{c} }} from '../utils/u_{p}_{c}';");
        page_terms.push(format!("run_{p}_{c}({{ seed: {c}, label: tag('p{p}c{c}') }})"));
      }
      let _ = writeln!(
        page_src,
        "export function page_{p}(): number {{ return cjs.mul(inc(1), {}); }}",
        page_terms.join(" + ")
      );
      std::fs::write(root.join(format!("src/pages/page_{p}.ts")), &page_src).unwrap();
      let _ = writeln!(entry_src, "import {{ page_{p} }} from './pages/page_{p}';");
      sum_terms.push(format!("page_{p}()"));
    }
    let _ = writeln!(entry_src, "export default {};", sum_terms.join(" + "));
    let entry = root.join("src/entry.ts");
    std::fs::write(&entry, &entry_src).unwrap();

    let nocache = OxcGraphCompiler::new(
      BundlerOptions::default(),
      Arc::clone(&registry),
      BytecodeCache::disabled(),
    );
    let mut cold = Vec::new();
    let mut last_st = None;
    for _ in 0..5 {
      let t = Instant::now();
      let (_, st) = nocache
        .compile_with_stats(std::slice::from_ref(&entry), root, "entry.ts")
        .unwrap();
      cold.push(t.elapsed().as_secs_f64() * 1000.0);
      last_st = Some(st);
    }
    let st = last_st.unwrap();

    let cache_dir = root.join(".cache");
    let cached = OxcGraphCompiler::new(
      BundlerOptions::default(),
      Arc::clone(&registry),
      BytecodeCache::at(&cache_dir),
    );
    let _ = cached
      .compile_with_stats(std::slice::from_ref(&entry), root, "entry.ts")
      .unwrap();

    let mut warm = Vec::new();
    for _ in 0..7 {
      let t = Instant::now();
      let _ = cached
        .compile_with_stats(std::slice::from_ref(&entry), root, "entry.ts")
        .unwrap();
      warm.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    let leaf = root.join("src/utils/u_0_0.ts");
    let mut inc = Vec::new();
    let mut inc_hits = 0;
    let mut inc_misses = 0;
    for iter in 0..7 {
      std::fs::write(
        &leaf,
        format!(
          "import {{ inc }} from 'pkg-b';\n\
           export interface Cfg_0_0 {{ seed: number; label: string; }}\n\
           export function run_0_0(cfg: Cfg_0_0): number {{ return cfg.seed + inc({iter}) + cfg.label.length; }}\n"
        ),
      )
      .unwrap();
      let t = Instant::now();
      let (_, st_inc) = cached
        .compile_with_stats(std::slice::from_ref(&entry), root, "entry.ts")
        .unwrap();
      inc.push(t.elapsed().as_secs_f64() * 1000.0);
      inc_hits = st_inc.cache_hits;
      inc_misses = st_inc.cache_misses;
    }

    println!("\n=== Optimized OxcGraphCompiler ({} modules) ===", st.total_modules);
    println!(
      "  cold (no cache):   {:.2} ms  [resolve={:.2} transpile={:.2} bc={:.2}]",
      median_ms(cold),
      st.resolve_ms,
      st.transpile_ms,
      st.bytecode_ms
    );
    println!("  warm cache:        {:.2} ms", median_ms(warm));
    println!(
      "  1-file edit (inc): {:.2} ms  [hits={inc_hits} misses={inc_misses}]",
      median_ms(inc)
    );
  }

  // 2. 200-file pure barrel importing 1 symbol
  {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("barrel")).unwrap();
    let mut idx = String::new();
    for i in 0..200usize {
      std::fs::write(
        root.join(format!("barrel/m_{i}.ts")),
        format!("export const m_{i}: number = {i};\n"),
      )
      .unwrap();
      let _ = writeln!(idx, "export {{ m_{i} }} from './m_{i}';");
    }
    std::fs::write(root.join("barrel/index.ts"), &idx).unwrap();
    let entry = root.join("entry.ts");
    std::fs::write(&entry, "import { m_42 } from './barrel';\nexport default m_42;\n").unwrap();

    let nocache = OxcGraphCompiler::new(BundlerOptions::default(), registry, BytecodeCache::disabled());
    let mut times = Vec::new();
    let mut mods = 0;
    for _ in 0..7 {
      let t = Instant::now();
      let (_, st) = nocache
        .compile_with_stats(std::slice::from_ref(&entry), root, "entry.ts")
        .unwrap();
      times.push(t.elapsed().as_secs_f64() * 1000.0);
      mods = st.total_modules;
    }
    println!("\n=== 200-file pure barrel (importing 1 symbol) ===");
    println!(
      "  cold compile: {:.2} ms  (compiled {mods}/202 modules!)",
      median_ms(times)
    );
  }
}

#[tokio::test]
async fn oxc_virtual_module_evaluates_without_nul_bytes() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  let entry = root.join("entry.ts");
  std::fs::write(
    &entry,
    "import { value } from 'virtual:answer';\nexport default value;\n",
  )
  .unwrap();

  let options = BundlerOptions {
    virtual_modules: vec![("virtual:answer".into(), "export const value = 42;\n".into())],
    ..BundlerOptions::default()
  };
  let compiler = OxcGraphCompiler::new(options, Arc::new(ModuleRegistry::default()), BytecodeCache::disabled());
  let module = compiler.compile(&[entry], root, "entry.js").unwrap();
  let rt = Runtime::builder().build().await.unwrap();
  let val = rt
    .eval_module(&module, &[], RunOptions::default())
    .await
    .result
    .unwrap();
  assert_eq!(val, serde_json::json!(42));
}

#[test]
fn oxc_plain_mjs_entry_emits_identity_source_map() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  let entry = root.join("spec.test.mjs");
  std::fs::write(&entry, "const a = 1;\nconst b = 2;\nexport default a + b;\n").unwrap();

  let compiler = OxcGraphCompiler::new(
    BundlerOptions::default(),
    Arc::new(ModuleRegistry::default()),
    BytecodeCache::disabled(),
  );
  let module = compiler.compile(&[entry], root, "bundle.js").unwrap();
  let (src, line, _col) = module
    .remap(3, 1)
    .expect("plain .mjs entry should have a 1:1 source map");
  assert!(src.ends_with("spec.test.mjs"), "unexpected remapped source: {src}");
  assert_eq!(line, 3);
}

#[test]
fn oxc_prunes_unreferenced_pure_exports_when_named_imports_narrow_demand() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path();
  std::fs::write(
    root.join("math.ts"),
    "export const add = (a: number, b: number): number => a + b;\n\
     export function deadCodeUnused(): string { return 'TREE_SHAKE_ME_AWAY_MARKER'; }\n",
  )
  .unwrap();
  let entry = root.join("entry.ts");
  std::fs::write(&entry, "import { add } from './math.ts';\nexport default add(1, 2);\n").unwrap();

  let compiler = OxcGraphCompiler::new(
    BundlerOptions::default(),
    Arc::new(ModuleRegistry::default()),
    BytecodeCache::disabled(),
  );
  let bundled = compiler.bundle_source(&[entry], root).unwrap();
  assert!(bundled.code.contains("add"));
  assert!(!bundled.code.contains("TREE_SHAKE_ME_AWAY_MARKER"));
}

/// A `.ts` module whose types are blanked, one that needs the transform, and a
/// plain `.mjs` report a throw where it was written, line and column.
#[tokio::test]
async fn positions_are_the_authored_ones_however_a_module_was_compiled() {
  let tmp = tempfile::tempdir().expect("tempdir");
  let dir = tmp.path().canonicalize().expect("canonicalize");
  std::fs::write(
    dir.join("stripped.ts"),
    "interface Pair<T> { a: T }\nexport function fail(p: Pair<string>, q?: number): never {\n  const x = p as unknown as string; throw new Error(x + q);\n}\n",
  )
  .expect("write");
  std::fs::write(
    dir.join("transformed.ts"),
    "enum E { A }\nexport function fail(p: E): never {\n  throw new Error(String(p));\n}\n",
  )
  .expect("write");
  std::fs::write(
    dir.join("plain.mjs"),
    "export function fail() {\n  const x = 1; throw new Error(x);\n}\n",
  )
  .expect("write");
  let rt = ferrijs::Runtime::builder().build().await.expect("runtime");
  for (file, line, columns) in [
    ("stripped.ts", 3, Some(37..=57)),
    ("transformed.ts", 3, None),
    ("plain.mjs", 2, Some(16..=36)),
  ] {
    let entry = dir.join(format!("main-{file}.ts"));
    std::fs::write(
      &entry,
      format!("import {{ fail }} from \"./{file}\";\nimport {{ type Unused }} from \"./absent-types\";\nexport type {{ Gone }} from \"./absent-types\";\nfail({{}} as any, 1 as any);\n"),
    )
    .expect("write");
    let compiler = OxcGraphCompiler::new(
      BundlerOptions::default(),
      Arc::new(ModuleRegistry::with_std()),
      BytecodeCache::disabled(),
    );
    let module = compiler.compile(&[entry], &dir, file).expect("compile");
    let run = rt.eval_module(&module, &[], ferrijs::RunOptions::default()).await;
    let stack = run.result.expect_err("the module throws").stack.expect("a stack");
    let (_, position) = stack
      .split_once(&format!("{file}:{line}:"))
      .unwrap_or_else(|| panic!("{file}: {stack}"));
    let column: u32 = position
      .split(|c: char| !c.is_ascii_digit())
      .next()
      .and_then(|digits| digits.parse().ok())
      .expect("column");
    if let Some(columns) = columns {
      assert!(columns.contains(&column), "{file}: {stack}");
    }
  }
}

/// `./a.node` is an addon only where no script goes by that name.
#[tokio::test]
async fn a_script_may_be_named_as_an_addon_is() {
  let tmp = tempfile::tempdir().expect("tempdir");
  let dir = dunce::canonicalize(tmp.path()).expect("canonical");
  let entry = dir.join("main.ts");
  for (name, text) in [
    (
      "main.ts",
      "import cjs from './outer'; import esm from './esm.node'; export default [cjs, esm];",
    ),
    ("outer.js", "module.exports = require('./inner.node');"),
    ("inner.node.js", "module.exports = 'inner';"),
    ("esm.node.js", "export default 'esm';"),
  ] {
    std::fs::write(dir.join(name), text).expect("write");
  }
  let registry = Arc::new(ModuleRegistry::with_std());
  let compiler = OxcGraphCompiler::new(BundlerOptions::default(), registry, BytecodeCache::disabled());
  let module = compiler.compile(&[entry], &dir, "main.ts").expect("compile");
  let rt = ferrijs::Runtime::builder().build().await.expect("runtime");
  let run = rt.eval_module(&module, &[], ferrijs::RunOptions::default()).await;
  assert_eq!(run.result.expect("runs"), serde_json::json!(["inner", "esm"]));
}
