//! Decorators and `accessor`, which the engine has no syntax for.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use ferrijs::modules::{ModulePolicy, ModuleRegistry};
use ferrijs::{RunOptions, Runtime, ScriptError};
use ferrijs_bundle::{BundlerOptions, BytecodeCache, OxcGraphCompiler};

/// What the module in `file` exports by default, in a runtime that serves no module.
async fn run(file: &str, source: &str) -> Result<serde_json::Value, ScriptError> {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path().canonicalize().unwrap();
  std::fs::write(root.join(file), source).unwrap();
  let entry = root.join("entry.mjs");
  std::fs::write(&entry, format!("import it from './{file}';\nexport default it;\n")).unwrap();
  let registry = Arc::new(ModuleRegistry::with_std());
  let compiler = OxcGraphCompiler::new(BundlerOptions::default(), registry, BytecodeCache::disabled());
  let module = compiler.compile(&[entry], &root, "entry.mjs")?;
  let mut modules = ModulePolicy::new(&root);
  modules.builtins = ferrijs::permissions::Allow::None;
  let runtime = Runtime::builder().modules(modules).build().await.unwrap();
  runtime.eval_module(&module, &[], RunOptions::default()).await.result
}

const CLASS: &str = "
const log = [];
const trace = (label) => (value, context) => {
  log.push(`${label} ${context.kind} ${String(context.name)}`);
  if (context.kind === 'method') {
    return function (...args) { return `[${value.apply(this, args)}]`; };
  }
  if (context.kind === 'field') return (initial) => initial + 1;
  if (context.kind === 'class') context.addInitializer(function () { log.push(this.name); });
};
@trace('c')
class Page {
  @trace('f') count = 1;
  #secret = 5;
  accessor size = 2;
  static accessor made = 0;
  @trace('m1') @trace('m2') open(to) { return to + this.#secret; }
  @trace('p') #hidden() { return 'h'; }
  hidden() { return this.#hidden(); }
}
const page = new Page();
page.size += 40;
Page.made++;
const result = { log, count: page.count, size: page.size, made: Page.made, open: page.open('to'), hidden: page.hidden(),
  own: Object.keys(page), name: Page.name };
";

#[tokio::test]
async fn decorators_run_in_every_kind_of_module() {
  let expected = serde_json::json!({
    "log": ["m2 method open", "m1 method open", "p method #hidden", "f field count", "c class Page", "Page"],
    "count": 2, "size": 42, "made": 1, "open": "[[to5]]", "hidden": "[h]", "own": ["count"], "name": "Page",
  });
  let typed = CLASS
    .replace("(label)", "(label: string)")
    .replace("(to)", "(to: string)");
  for (file, source) in [
    ("page.mjs", format!("{CLASS}export default result;")),
    ("page.js", format!("{CLASS}export default result;")),
    ("page.ts", format!("{typed}export default result;")),
    ("page.cjs", format!("{CLASS}module.exports = result;")),
    ("page.cts", format!("{typed}module.exports = result;")),
  ] {
    let answer = run(file, &source)
      .await
      .unwrap_or_else(|error| panic!("{file}: {error}"));
    assert_eq!(answer, expected, "{file}");
  }
}

/// The words in a comment or a text are no syntax.
#[tokio::test]
async fn what_only_looks_like_a_decorator_is_left_alone() {
  let source = "/** @param accessor */\nconst accessor = '@dec class';\nexport default accessor;";
  assert_eq!(run("a.mjs", source).await.unwrap(), serde_json::json!("@dec class"));
}

#[tokio::test]
async fn a_syntax_error_names_its_file_and_place() {
  let source = "interface A { x: 1 }\n\nenum Z { Q }\nexport default function f() {\n  return delete Z;\n}\n";
  let error = run("wrong.ts", source).await.unwrap_err();
  assert!(error.message.contains("wrong.ts`: "), "{error}");
  assert_eq!((error.line, error.column.is_some()), (Some(5), true), "{error}");
}
