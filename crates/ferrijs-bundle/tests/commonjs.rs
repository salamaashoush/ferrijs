#![allow(clippy::expect_used, clippy::unwrap_used)]
//! `CommonJS` in a bundle runs as Node runs it: each case is a small project
//! whose entry exports what it saw, held to the answer Node gives.

use std::path::Path;
use std::sync::Arc;

use ferrijs::modules::ModuleRegistry;
use ferrijs::{ModulePolicy, Permissions, RunOptions, Runtime};
use ferrijs_bundle::{BundlerOptions, BytecodeCache, OxcGraphCompiler};
use serde_json::{Value, json};

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
  let dir = tempfile::tempdir().expect("tempdir");
  for (name, text) in files {
    let path = dir.path().join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
  }
  dir
}

async fn run_with(dir: &Path, entry: &str, cache: BytecodeCache) -> Result<Value, String> {
  let dir = dir.canonicalize().expect("canonicalize");
  let compiler = OxcGraphCompiler::new(BundlerOptions::default(), Arc::new(ModuleRegistry::with_std()), cache);
  let module = compiler
    .compile(&[dir.join(entry)], &dir, "entry")
    .map_err(|error| error.message)?;
  let rt = Runtime::builder()
    .permissions(Permissions::none().allow_read([&dir]))
    .modules(ModulePolicy::new(&dir))
    .build()
    .await
    .expect("runtime");
  let run = rt.eval_module(&module, &[], RunOptions::default()).await;
  run
    .result
    .map_err(|error| format!("{}\n{}", error.message, error.stack.unwrap_or_default()))
}

async fn run(files: &[(&str, &str)], entry: &str) -> Value {
  let dir = project(files);
  run_with(dir.path(), entry, BytecodeCache::disabled())
    .await
    .unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test]
async fn a_file_runs_when_it_is_first_required_and_a_cycle_sees_what_is_there() {
  let out = run(
    &[
      ("main.mjs", "import log from './a.cjs'; export default log;"),
      (
        "a.cjs",
        "const log = module.exports = []; log.push('a starts'); module.exports.a = 1; const b = require('./b.cjs'); log.push('a has ' + b.b);
         if (false) require('./never.cjs'); function later() { return require('./later.cjs') } log.push('before later'); later(); later();",
      ),
      (
        "b.cjs",
        "const a = require('./a.cjs'); a.push('b sees ' + a.a); exports.b = 2;",
      ),
      ("never.cjs", "require('./a.cjs').push('never')"),
      ("later.cjs", "require('./a.cjs').push('later')"),
    ],
    "main.mjs",
  )
  .await;
  assert_eq!(out, json!(["a starts", "b sees 1", "a has 2", "before later", "later"]));
}

#[tokio::test]
async fn a_file_is_sloppy_and_has_nodes_module_scope() {
  let out = run(
    &[
      ("main.mjs", "import x from './x.js'; export default x;"),
      ("package.json", "{}"),
      (
        "x.js",
        "#!/usr/bin/env node\nvar out = { self: this === exports && this === module.exports, octal: '\\033'.length, strict: (function () { return !this })() };
         implicit = 1; out.implicit = typeof implicit; out.file = __filename.split(/[\\\\/]/).pop() === module.filename.split(/[\\\\/]/).pop();
         out.main = require.main === module; out.cached = require.cache[__filename] === module; out.loaded = module.loaded; out.resolved = require.resolve('./y.js') === require('./y.js').name;
         out.line = new Error().stack.split('\\n')[0].match(/:(\\d+):/)[1]; module.exports = out;",
      ),
      ("y.js", "exports.name = __filename"),
    ],
    "main.mjs",
  )
  .await;
  assert_eq!(
    out,
    json!({ "self": true, "octal": 1, "strict": false, "implicit": "number", "file": true, "main": false, "cached": true,
      "loaded": false, "resolved": true, "line": "5" })
  );
}

#[tokio::test]
async fn an_es_module_imports_names_a_file_hands_on() {
  let out = run(
    &[
      (
        "main.mjs",
        "import d, { own, star, whole } from './index.cjs'; import * as ns from './index.cjs'; export default [own, star, whole, d.own, Object.keys(ns).includes('module.exports')];",
      ),
      (
        "index.cjs",
        "const tslib = { __exportStar(m, e) { for (const k in m) e[k] = m[k]; } }; exports.own = 1; tslib.__exportStar(require('./star.cjs'), exports); __exportStar2 = 0; exports.whole = require('./whole.cjs').whole;",
      ),
      ("star.cjs", "module.exports = require('./deep.cjs')"),
      ("deep.cjs", "exports.star = 2"),
      ("whole.cjs", "module.exports = require('./lazy.js')"),
      ("lazy.js", "Object.defineProperty(module, 'exports', { get: () => ({ whole: 3 }) })"),
    ],
    "main.mjs",
  )
  .await;
  assert_eq!(out, json!([1, 2, 3, 1, true]));
}

#[tokio::test]
async fn requiring_an_es_module_json_or_a_builtin_answers_as_node_does() {
  let out = run(
    &[
      (
        "main.cjs",
        "const esm = require('./esm.mjs'), named = require('./named.mjs'), custom = require('./custom.mjs');
         let missing; try { require('./absent.cjs') } catch (e) { missing = e.code } let unserved; try { require('node:unserved') } catch (e) { unserved = e.code }
         module.exports = [esm.default, esm.x, esm.__esModule, named.y, named.__esModule === undefined, custom, require('./data.json').a, require('node:path').sep === require('path').sep, missing, unserved, require.main === module];",
      ),
      ("esm.mjs", "export default 1; export const x = 2;"),
      ("named.mjs", "export const y = 3;"),
      (
        "custom.mjs",
        "const c = 'custom'; export { c as 'module.exports' }; export default 0;",
      ),
      ("data.json", "{\"a\": [1]}"),
    ],
    "main.cjs",
  )
  .await;
  assert_eq!(
    out,
    json!([
      1,
      2,
      true,
      3,
      true,
      "custom",
      [1],
      true,
      "MODULE_NOT_FOUND",
      "MODULE_NOT_FOUND",
      true
    ])
  );
}

#[tokio::test]
async fn dynamic_import_reaches_bundled_files_from_either_kind() {
  let out = run(
    &[
      (
        "main.mjs",
        "import load from './load.cjs'; const own = await import('./other.mjs'); let failed; try { await import('./absent.mjs') } catch { failed = true } export default [own.n, await load(), failed];",
      ),
      (
        "load.cjs",
        "module.exports = async () => { const m = await import('./other.mjs'); return [m.n, (await import('./plain.cjs')).default] }",
      ),
      ("other.mjs", "export const n = 1;"),
      ("plain.cjs", "module.exports = 'plain'"),
    ],
    "main.mjs",
  )
  .await;
  assert_eq!(out, json!([1, [1, "plain"], true]));
}

#[tokio::test]
async fn an_edit_that_changes_what_a_file_is_reaches_its_importers_through_the_cache() {
  let dir = project(&[
    (
      "main.mjs",
      "import { v } from './mid.cjs'; import * as leaf from './leaf.js'; export default [v, leaf.v];",
    ),
    ("mid.cjs", "exports.v = require('./leaf.js').v"),
    ("leaf.js", "exports.v = 1"),
  ]);
  let store = tempfile::tempdir().expect("cache");
  let cache = || BytecodeCache::at(store.path());
  for _ in 0..2 {
    assert_eq!(
      run_with(dir.path(), "main.mjs", cache()).await.expect("run"),
      json!([1, 1])
    );
  }
  std::fs::write(dir.path().join("leaf.js"), "export const v = 'an es module now';").expect("write");
  for _ in 0..2 {
    assert_eq!(
      run_with(dir.path(), "main.mjs", cache()).await.expect("run"),
      json!(["an es module now", "an es module now"])
    );
  }
  std::fs::write(
    dir.path().join("mid.cjs"),
    "exports.v = 'edited: ' + require('./leaf.js').v",
  )
  .expect("write");
  assert_eq!(
    run_with(dir.path(), "main.mjs", cache()).await.expect("run"),
    json!(["edited: an es module now", "an es module now"])
  );
}

/// A package whose `exports` list `require` first, as `date-fns` has them, with `lines` for
/// each of its two files.
const DUAL: [(&str, &str); 5] = [
  (
    "node_modules/dual/package.json",
    r#"{ "type": "module", "exports": {
      ".": { "require": "./index.cjs", "import": "./index.js" },
      "./only-require": { "require": "./index.cjs" },
      "./only-import": { "import": "./index.js" } } }"#,
  ),
  ("node_modules/dual/index.js", "export * from './part.js';"),
  (
    "node_modules/dual/part.js",
    "export const form = 'import'; export default form;",
  ),
  (
    "node_modules/dual/index.cjs",
    "const part = require('./part.cjs'); Object.keys(part).forEach((key) => { exports[key] = part[key] });",
  ),
  ("node_modules/dual/part.cjs", "exports.form = 'require';"),
];

#[tokio::test]
async fn a_package_is_taken_in_the_form_that_it_is_asked_for() {
  let mut files = DUAL.to_vec();
  files.extend([
    (
      "main.mjs",
      "import { form } from 'dual'; import * as only from 'dual/only-require'; import asked from './asked.cjs';
       export default [form, only.default.form, ...asked, await asked.later];",
    ),
    (
      "asked.cjs",
      "module.exports = [require('dual').form, require('dual/only-import').form];
       module.exports.later = require('./lazy.cjs')();",
    ),
    ("lazy.cjs", "module.exports = async () => (await import('dual')).form;"),
  ]);
  let expected = json!(["import", "require", "require", "import", "import"]);
  assert_eq!(run(&files, "main.mjs").await, expected);
}

#[tokio::test]
async fn a_tsconfig_that_is_new_counts_for_what_is_cached() {
  let dir = project(&[
    ("main.ts", "import { at } from '#at'; export default at;"),
    (
      "package.json",
      r##"{ "type": "module", "imports": { "#at": "./one.ts" } }"##,
    ),
    ("one.ts", "export const at = 'package';"),
    ("two.ts", "export const at = 'tsconfig';"),
  ]);
  let cache = || BytecodeCache::at(dir.path().join("cache"));
  for _ in 0..2 {
    assert_eq!(run_with(dir.path(), "main.ts", cache()).await, Ok(json!("package")));
  }
  let paths = r##"{ "compilerOptions": { "paths": { "#at": ["./two.ts"] } } }"##;
  std::fs::write(dir.path().join("tsconfig.json"), paths).expect("write");
  assert_eq!(run_with(dir.path(), "main.ts", cache()).await, Ok(json!("tsconfig")));
}

#[tokio::test]
async fn an_import_passed_on_by_two_modules_is_one_export() {
  let passed_on = "import own, { x, y as z, 'a b' as c } from './leaf.mjs'; import { sep } from 'node:path';
    const here = x; export { x, own as d, z, c as 'c d', sep, here as '%' }; export const used = x + z;";
  let out = run(
    &[
      (
        "main.mjs",
        "import * as all from './all.mjs'; import * as typed from './typed.ts'; import { x } from './one.mjs';
         export default [Object.keys(all), all.x, all.d, all.z, all['c d'], x, Object.keys(typed)];",
      ),
      ("all.mjs", "export * from './one.mjs'; export * from './two.mjs';"),
      ("one.mjs", &passed_on.replace('%', "one")),
      ("two.mjs", &passed_on.replace('%', "two").replace("used", "unused")),
      (
        "leaf.mjs",
        "export const x = 1; export const y = 2; export default 3; const q = 4; export { q as 'a b' };",
      ),
      ("typed.ts", "export * from './left'; export * from './right';"),
      (
        "left.ts",
        "import { x, type T } from './shape'; export { x, type T }; export type { T as U };",
      ),
      (
        "right.ts",
        "import { x, type T } from './shape'; export { x, type T }; export type { T as U };",
      ),
      ("shape.ts", "export type T = number; export const x: T = 1;"),
    ],
    "main.mjs",
  )
  .await;
  let names = json!(["c d", "d", "one", "sep", "two", "unused", "used", "x", "z"]);
  assert_eq!(out, json!([names, 1, 3, 2, 4, 1, ["x"]]));
}
