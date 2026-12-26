//! The front-end a ferrijs host runs real projects through: `oxc` +
//! `oxc_resolver` compiles TypeScript and `node_modules` graphs to `QuickJS`
//! bytecode in parallel, and caches the compiled graph on disk under an ABI
//! tag so unchanged trees skip compilation and 1-file edits only recompile
//! the edited file.

#![allow(clippy::missing_errors_doc, clippy::too_many_lines, clippy::doc_markdown)]

pub mod bundle;
pub mod cache;
mod crew;
mod import_meta;
pub mod oxc_graph;
mod reexport;
mod strip;
mod transform;
pub mod transpile;

pub use bundle::{BundledSource, Bundler, BundlerOptions, CompileJob, is_typescript_path, source_is_es_module};
pub use cache::{
  BytecodeCache, CacheEntry, abi_tag, entry_key, input_set, inputs_fingerprint, is_current, source_stamp,
};
pub use ferrijs::source_map::{CompiledModule, LazyMap, SourceMapper};
pub use oxc_graph::{GraphCompileStats, ModuleCompile, OxcGraphCompiler, module_export_names};
pub use transpile::{TranspiledSource, transpile_ts, transpile_ts_with_sourcemap};
