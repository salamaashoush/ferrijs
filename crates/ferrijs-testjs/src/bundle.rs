//! What a compiled test bundle can say about a failure: positions in the
//! code `QuickJS` ran, answered as the files the author wrote.

use std::path::Path;
use std::sync::Arc;

use ferrijs::ScriptError;
use ferrijs::source_map::resolve_source;
use ferrijs_bundle::CompiledModule;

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
      m.push_str(&rewrite_stack(stack, &bundle.module_name, |l, c| bundle.remap(l, c)));
    }
  }
  m
}

/// `stack` with every frame in the module named `module` rewritten
/// through `remap`.
fn rewrite_stack(stack: &str, module: &str, remap: impl Fn(u32, u32) -> Option<(String, u32, u32)>) -> String {
  stack
    .split('\n')
    .map(|line| {
      let Some((file, l, c)) = ferrijs::source_map::innermost_frame(line) else {
        return line.to_string();
      };
      if file != module {
        return line.to_string();
      }
      match remap(l, c) {
        Some((src, sl, sc)) => line.replace(&format!("{file}:{l}:{c}"), &format!("{src}:{sl}:{sc}")),
        None => line.to_string(),
      }
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// A compiled bundle as the runner's [`ferrijs_test::host::SourceMap`],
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
    rewrite_stack(stack, &self.bundle.module_name, |l, c| {
      ferrijs_test::host::SourceMap::remap(self, l, c)
    })
  }
}

impl ferrijs_test::host::SourceMap for BundleSourceMap {
  fn remap(&self, line: u32, column: u32) -> Option<(String, u32, u32)> {
    let (src, src_line, src_col) = self.bundle.remap(line, column)?;
    Some((resolve_source(&self.cwd, &src).display().to_string(), src_line, src_col))
  }
}
