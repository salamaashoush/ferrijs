//! What a compiled test bundle can say about a failure: positions in the
//! code `QuickJS` ran, answered as the files the author wrote.

use std::path::Path;
use std::sync::Arc;

use ferrijs::ScriptError;
use ferrijs::source_map::{SourceMapper, resolve_source};
use ferrijs_bundle::CompiledModule;

/// Remap a `(file, line, col)` frame from either the bundle's entry module or
/// any staged dependency in its [`ferrijs::modules::ModuleGraph`].
#[must_use]
pub fn remap_frame(bundle: &CompiledModule, file: &str, line: u32, col: u32) -> Option<(String, u32, u32)> {
  if file.is_empty() || file == bundle.module_name {
    return bundle.remap(line, col);
  }
  if let Some(graph) = &bundle.graph
    && let Some(staged) = graph.get_module(file)
  {
    if staged.source_map.is_some() {
      return SourceMapper::new(staged.id.clone(), staged.source_map.clone()).remap(line, col);
    }
    return Some((staged.id.clone(), line, col));
  }
  None
}

/// A [`ScriptError`] with every bundled-output position translated back to
/// the original source: the primary `line:col`, the source snippet, and
/// each stack frame.
#[must_use]
pub fn format_error(bundle: &CompiledModule, e: &ScriptError) -> String {
  use std::fmt::Write as _;

  let mut m = e.message.clone();
  if let Some(line) = e.line {
    let col = e.column.unwrap_or(1);
    if let Some((src, sl, sc)) = bundle.remap(line, col) {
      let _ = write!(m, " (at {src}:{sl}:{sc})");
    } else {
      let _ = write!(m, " (at {}:{line}:{col})", bundle.module_name);
    }
  }
  if let Some(snippet) = &e.source_snippet {
    m.push('\n');
    m.push_str(snippet);
  }
  // QuickJS does not expose `lineNumber` as an own property on a plain
  // `throw new Error(...)`; the location lives in the stack.
  if let Some(stack) = &e.stack {
    let stack = stack.trim_end();
    if !stack.is_empty() {
      m.push('\n');
      m.push_str(&rewrite_stack(stack, |f, l, c| remap_frame(bundle, f, l, c)));
    }
  }
  m
}

/// `stack` with every frame whose file remaps through `remap` rewritten to its
/// authored source coordinates.
fn rewrite_stack(stack: &str, remap: impl Fn(&str, u32, u32) -> Option<(String, u32, u32)>) -> String {
  stack
    .split('\n')
    .map(|line| {
      let Some((file, l, c)) = ferrijs::source_map::innermost_frame(line) else {
        return line.to_string();
      };
      match remap(&file, l, c) {
        Some((src, sl, sc)) => line.replace(&format!("{file}:{l}:{c}"), &format!("{src}:{sl}:{sc}")),
        None => line.to_string(),
      }
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// A compiled bundle as the runner's [`ferrijs_test_runner::host::SourceMap`],
/// resolved against the directory the bundle was built from.
pub struct BundleSourceMap {
  bundle: Arc<CompiledModule>,
  cwd: Arc<Path>,
}

impl BundleSourceMap {
  #[must_use]
  pub fn new(bundle: Arc<CompiledModule>, cwd: Arc<Path>) -> Self {
    Self { bundle, cwd }
  }

  /// `stack` with every frame in the bundle rewritten to the absolute
  /// path, line and column of the source it came from, which is what a
  /// reporter's location and a code frame are read from.
  #[must_use]
  pub fn resolve_stack(&self, stack: &str) -> String {
    rewrite_stack(stack, |f, l, c| {
      ferrijs_test_runner::host::SourceMap::remap_file(self, f, l, c)
    })
  }
}

impl ferrijs_test_runner::host::SourceMap for BundleSourceMap {
  fn resolve_stack(&self, stack: &str) -> String {
    self.resolve_stack(stack)
  }

  fn remap(&self, line: u32, column: u32) -> Option<(String, u32, u32)> {
    let (src, src_line, src_col) = self.bundle.remap(line, column)?;
    Some((resolve_source(&self.cwd, &src).display().to_string(), src_line, src_col))
  }

  fn remap_file(&self, file: &str, line: u32, column: u32) -> Option<(String, u32, u32)> {
    let (src, src_line, src_col) = remap_frame(&self.bundle, file, line, column)?;
    Some((resolve_source(&self.cwd, &src).display().to_string(), src_line, src_col))
  }
}
