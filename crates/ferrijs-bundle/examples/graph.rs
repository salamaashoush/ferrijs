//! How long a graph takes to compile, `graph <entry> [runs]`: from nothing, then from the
//! cache.

#![allow(clippy::expect_used, clippy::print_stdout)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use ferrijs::modules::ModuleRegistry;
use ferrijs_bundle::{BundlerOptions, BytecodeCache, GraphCompileStats, OxcGraphCompiler};

fn main() {
  let mut args = std::env::args().skip(1);
  let entry = PathBuf::from(args.next().expect("an entry"))
    .canonicalize()
    .expect("the entry");
  let runs = args.next().and_then(|runs| runs.parse().ok()).unwrap_or(10);
  let root = entry.parent().expect("a directory").to_path_buf();
  let compiler = |cache| OxcGraphCompiler::new(BundlerOptions::default(), Arc::new(ModuleRegistry::with_std()), cache);
  measure("cold", runs, &compiler(BytecodeCache::disabled()), &entry, &root);

  let dir = tempfile::tempdir().expect("a directory for the cache");
  let cached = compiler(BytecodeCache::at(dir.path()));
  cached
    .compile(std::slice::from_ref(&entry), &root, "entry")
    .expect("compile");
  measure("cached", runs * 5, &cached, &entry, &root);
}

fn measure(what: &str, runs: usize, compiler: &OxcGraphCompiler, entry: &PathBuf, root: &Path) {
  let mut times: Vec<(f64, GraphCompileStats)> = (0..runs)
    .map(|_| {
      let started = Instant::now();
      let (_, stats) = compiler
        .compile_with_stats(std::slice::from_ref(entry), root, "entry")
        .expect("compile");
      (started.elapsed().as_secs_f64() * 1000.0, stats)
    })
    .collect();
  times.sort_by(|a, b| a.0.total_cmp(&b.0));
  let (median, stats) = &times[times.len() / 2];
  println!(
    "{what:<7} {median:8.2} ms (best {:.2})  {} modules  resolve {:.2}  transpile {:.2}  bytecode {:.2}",
    times[0].0, stats.total_modules, stats.resolve_ms, stats.transpile_ms, stats.bytecode_ms
  );
}
