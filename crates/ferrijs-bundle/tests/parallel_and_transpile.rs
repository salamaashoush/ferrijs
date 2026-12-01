//! Tests for parallel `Bundler::compile_many` and single-file `oxc`
//! `transpile_ts` execution inside `ferrijs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use ferrijs::modules::ModuleRegistry;
use ferrijs::{RunOptions, Runtime};
use ferrijs_bundle::{Bundler, BundlerOptions, BytecodeCache, CompileJob, transpile_ts};

#[tokio::test]
async fn compile_many_preserves_order_and_evaluates_all_modules() {
  let dir = tempfile::tempdir().unwrap();
  let mut jobs = Vec::new();
  for i in 0..6usize {
    let path = dir.path().join(format!("mod_{i}.ts"));
    std::fs::write(&path, format!("export default (args[0] as number) + {i};\n")).unwrap();
    jobs.push(CompileJob::new(vec![path], dir.path(), format!("mod_{i}.ts")));
  }

  let cache = BytecodeCache::at(dir.path().join(".cache"));
  let bundler = Bundler::new(BundlerOptions::default(), Arc::new(ModuleRegistry::with_std()), cache);
  let compiled = bundler.compile_many(jobs, 4).await.unwrap();
  assert_eq!(compiled.len(), 6);

  let rt = Runtime::builder().minimal().build().await.unwrap();
  for (i, module) in compiled.iter().enumerate() {
    assert_eq!(module.module_name, format!("mod_{i}.ts"));
    let run = rt
      .eval_module(module, &[serde_json::json!(10)], RunOptions::default())
      .await;
    assert_eq!(run.result.unwrap(), serde_json::json!(10 + i));
  }
}

#[tokio::test]
async fn transpile_ts_output_executes_directly_in_ferrijs() {
  let ts = r"
    interface Item { price: number; qty: number; }
    const total = (items: Item[]): number => items.reduce((s, i) => s + i.price * i.qty, 0);
    export default total([{ price: 12, qty: 3 }, { price: 5, qty: 2 }]);
  ";
  let js = transpile_ts(ts, "calc.ts").unwrap();
  let rt = Runtime::builder().minimal().build().await.unwrap();
  let run = rt.eval_module_source("calc.js", &js, &[], RunOptions::default()).await;
  assert_eq!(run.result.unwrap(), serde_json::json!(46));
}
