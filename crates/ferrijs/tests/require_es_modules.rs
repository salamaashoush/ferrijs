#![allow(clippy::expect_used, clippy::panic)]
//! `require` of files that are ES modules, and what those import. The expected answers
//! are Node 27's.

use std::path::Path;

use ferrijs::{ModulePolicy, Permissions, RunOptions, Runtime};
use serde_json::{Value, json};

fn write(dir: &Path, files: &[(&str, &str)]) {
  for (name, text) in files {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
  }
}

fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
  let dir = tempfile::tempdir().expect("tempdir");
  write(dir.path(), files);
  let root = dunce::canonicalize(dir.path()).expect("canonicalize");
  (dir, root)
}

async fn realm(root: &Path) -> Runtime {
  Runtime::builder()
    .permissions(Permissions::none().allow_read([root]))
    .modules(ModulePolicy::new(root).jailed())
    .build()
    .await
    .expect("realm")
}

/// `source` in `rt`, with `require` as a file in `root` has it and `code` for the code
/// that a call throws.
async fn eval(rt: &Runtime, root: &Path, source: &str) -> Value {
  let source = format!(
    "const require = module.createRequire(args[0]); const code = (call) => {{ try {{ return call() }} catch (e) {{ return e.code ?? e.name + ' ' + e.message }} }}; {source}"
  );
  let source = format!("const module = globalThis.require('module'); {{ {source} }}");
  let at = json!(root.join("main.cjs").to_string_lossy());
  let run = rt.eval_script(&source, &[at], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

async fn run(files: &[(&str, &str)], source: &str) -> Value {
  let (_dir, root) = project(files);
  eval(&realm(&root).await, &root, source).await
}

#[tokio::test]
async fn a_required_module_is_its_namespace() {
  let out = run(
    &[
      ("named.mjs", "export const a = 1; export default function own() {}"),
      ("bare.mjs", "export const b = 2; export const a = 1"),
      ("marked.mjs", "export const __esModule = false; export default 5"),
      ("whole.mjs", "const it = { own: 1 }; export { it as 'module.exports' }; export const z = 1"),
      ("detected.js", "export const here = [typeof import.meta.url, import.meta.main, import.meta.filename.endsWith('detected.js'), import.meta.resolve('./bare.mjs') === new URL('bare.mjs', import.meta.url).href]"),
      ("later.mjs", "export let count = 0; export const add = () => ++count"),
    ],
    "const named = require('./named.mjs'); const later = require('./later.mjs'); later.add();
     return [Object.keys(named), named.__esModule, String(named), named === require('./named.mjs'), Object.keys(require('./bare.mjs')),
       Object.keys(require('./marked.mjs')), require('./marked.mjs').__esModule, require('./whole.mjs'), require('./detected.js').here, later.count,
       require.cache[require.resolve('./named.mjs')].exports === named]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      ["__esModule", "a", "default"],
      true,
      "[object Module]",
      true,
      ["a", "b"],
      ["__esModule", "default"],
      false,
      { "own": 1 },
      ["string", false, true, true],
      1,
      true
    ])
  );
}

#[tokio::test]
async fn a_module_finds_packages_and_files_of_either_kind() {
  let out = run(
    &[
      ("package.json", r#"{"type":"commonjs"}"#),
      ("node_modules/acme/package.json", r##"{"type":"module","exports":"./index.js","imports":{"#path":"node:path","#own":{"browser":"./none.js","default":"./own.js"}}}"##),
      (
        "node_modules/acme/index.js",
        "import kit, { x, late } from 'kit'; import * as all from 'kit'; import data from './data.json' with { type: 'json' };
         import { sep } from '#path'; import { own } from '#own'; import { log } from 'kit/log';
         log.push('module'); export const seen = [kit.x, x, late, Object.keys(all), data.n, sep, own, log];",
      ),
      ("node_modules/acme/own.js", "import { log } from 'kit/log'; log.push('own'); export const own = 'own'"),
      ("node_modules/acme/data.json", r#"{"n":7}"#),
      ("node_modules/kit/package.json", r#"{"exports":{".":{"import":{"node":"./main.cjs"},"default":"./none.js"},"./log":"./log.js"}}"#),
      ("node_modules/kit/log.js", "exports.log = []"),
      (
        "node_modules/kit/main.cjs",
        "require('./log').log.push('kit'); exports.x = 1; for (const name of ['late']) exports[name] = 2; Object.defineProperty(exports, 'bad', { enumerable: true, get() { throw 1 } })",
      ),
    ],
    "return require('acme').seen",
  )
  .await;
  let sep = std::path::MAIN_SEPARATOR_STR;
  assert_eq!(
    out,
    json!([
      1,
      1,
      2,
      ["bad", "default", "late", "module.exports", "x"],
      7,
      sep,
      "own",
      ["kit", "own", "module"]
    ])
  );
}

#[tokio::test]
async fn a_module_that_is_running_is_never_run_again() {
  let out = run(
    &[
      ("a.mjs", "import { createRequire } from 'node:module'; export const a = 1; export let said; try { createRequire(import.meta.url)('./b.mjs') } catch (e) { said = e.code }"),
      ("b.mjs", "import { a } from './a.mjs'; export const b = a + 1"),
      ("c.cjs", "exports.early = 1; try { require('./d.mjs') } catch (e) { exports.said = e.code }"),
      ("d.mjs", "import c from './c.cjs'; export const seen = Object.keys(c)"),
      // Each imports the other, and one of them asks for a third that comes back.
      ("e.mjs", "import { f } from './f.mjs'; export const e = () => 'e' + f; export { said } from './f.mjs'"),
      ("f.mjs", "import { e } from './e.mjs'; import { createRequire } from 'node:module'; export const f = 'f'; export let said; try { createRequire(import.meta.url)('./g.mjs') } catch (error) { said = error.code }"),
      ("g.mjs", "import { e } from './e.mjs'; export const g = e()"),
      // What has run already is no cycle.
      ("shared.mjs", "globalThis.runs = (globalThis.runs ?? 0) + 1; export const s = 1"),
      ("next.mjs", "import { s } from './shared.mjs'; export const t = s + 1"),
      ("first.mjs", "import { s } from './shared.mjs'; import { createRequire } from 'node:module'; export const p = createRequire(import.meta.url)('./next.mjs').t + s"),
    ],
    "return [require('./a.mjs').said, require('./b.mjs').b, require('./c.cjs').said, require('./d.mjs').seen, require('./e.mjs').said,
       require('./g.mjs').g, require('./first.mjs').p, globalThis.runs]",
  )
  .await;
  let cycle = "ERR_REQUIRE_CYCLE_MODULE";
  assert_eq!(out, json!([cycle, 2, cycle, ["early", "said"], cycle, "ef", 3, 1]));
}

#[tokio::test]
async fn what_fails_says_so_every_time_and_what_is_mended_loads() {
  let (_dir, root) = project(&[
    ("throws.mjs", "export const x = 1; throw new RangeError('inside')"),
    ("needs.mjs", "import './throws.mjs'"),
    ("waits.mjs", "await null; export const x = 1"),
    ("refused.mjs", "await null; throw new Error('late')"),
    (
      "lacks.mjs",
      "import './left.mjs'; import './gone.mjs'; export const x = 1",
    ),
    ("left.mjs", "import './lacks.mjs'; export const left = 1"),
    ("wrong.mjs", "import { none } from './left2.mjs'"),
    ("left2.mjs", "export const left = 1"),
    ("broken.js", "const = 1"),
    (
      "script.cjs",
      "globalThis.tries = (globalThis.tries ?? 0) + 1; if (tries < 2) throw new Error('first'); exports.x = tries",
    ),
    ("over.mjs", "import { x } from './script.cjs'; export { x }"),
    ("plain.mjs", "import data from './data.json'"),
    ("data.json", "{}"),
  ]);
  let rt = realm(&root).await;
  let source = "const twice = (name) => [code(() => require(name)), code(() => require(name))];
    return [twice('./throws.mjs'), code(() => require('./needs.mjs')), code(() => require('./waits.mjs')), code(() => require('./refused.mjs')),
      twice('./lacks.mjs'), code(() => require('./left.mjs')), twice('./wrong.mjs').map((said) => said.split(' ')[0]), require('./left2.mjs').left,
      code(() => require('./broken.js')).split(' ')[0], code(() => require('./over.mjs')), code(() => require('./over.mjs')).x,
      code(() => require('./plain.mjs')), code(() => require('../outside.mjs'))]";
  let gone = "ERR_MODULE_NOT_FOUND";
  assert_eq!(
    eval(&rt, &root, source).await,
    json!([
      ["RangeError inside", "RangeError inside"],
      "RangeError inside",
      "ERR_REQUIRE_ASYNC_MODULE",
      "ERR_REQUIRE_ASYNC_MODULE",
      [gone, gone],
      gone,
      ["SyntaxError", "SyntaxError"],
      1,
      "SyntaxError",
      "Error first",
      2,
      "ERR_IMPORT_ATTRIBUTE_MISSING",
      "MODULE_NOT_FOUND"
    ])
  );
  write(&root, &[("gone.mjs", "")]);
  let source = "return [require('./lacks.mjs').x, require('./left.mjs').left]";
  assert_eq!(eval(&rt, &root, source).await, json!([1, 1]));
}

#[tokio::test]
async fn an_import_call_shares_what_was_required() {
  let out = run(
    &[
      ("main.cjs", "exports.load = (name) => import(name)"),
      ("lazy.mjs", "export const load = (name) => import(name)"),
      ("shared.mjs", "export let count = 0; export const add = () => ++count"),
      ("waits.mjs", "import { add } from './shared.mjs'; await null; export const x = add()"),
      ("script.cjs", "exports.y = 1"),
      ("throws.mjs", "throw new Error('inside')"),
      ("node_modules/acme/package.json", r#"{"type":"module","main":"./index.js"}"#),
      ("node_modules/acme/index.js", "export const acme = 'acme'"),
    ],
    "const { load } = require('./main.cjs'); const lazy = require('./lazy.mjs'); const shared = require('./shared.mjs');
     const failed = (promise) => promise.then(() => 'loaded', (e) => e.code ?? e.message);
     const both = await Promise.all([load('./waits.mjs'), lazy.load('./waits.mjs')]);
     return [both[0] === both[1], both[0].x, shared.count, (await load('acme')).acme, { ...await lazy.load('./script.cjs') }, typeof (await load('node:path')).join,
       typeof (await lazy.load('path')).join, await failed(load('./throws.mjs')), await failed(lazy.load('./none.mjs')), code(() => require('./waits.mjs'))]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      true,
      1,
      1,
      "acme",
      { "default": { "y": 1 }, "module.exports": { "y": 1 }, "y": 1 },
      "function",
      "function",
      "inside",
      "ERR_MODULE_NOT_FOUND",
      "ERR_REQUIRE_ASYNC_MODULE"
    ])
  );
}

/// A name that ends as an addon's does may be the start of a script's.
#[tokio::test]
async fn a_script_may_be_named_as_an_addon_is() {
  let (_dir, root) = project(&[
    ("a.js", ""),
    ("impl.node.js", "module.exports = 'script'"),
    (
      "node_modules/acme/index.js",
      "module.exports = require('./lib/impl.node')",
    ),
    ("node_modules/acme/lib/impl.node.js", "module.exports = 'inner'"),
  ]);
  let rt = realm(&root).await;
  let out = eval(
    &rt,
    &root,
    "return [require('./impl.node'), require('acme'), require('acme/lib/impl.node'), code(() => require('./gone.node'))]",
  )
  .await;
  assert_eq!(out, json!(["script", "inner", "inner", "MODULE_NOT_FOUND"]));
}
