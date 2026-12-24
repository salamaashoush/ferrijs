//! Fast single-file TypeScript/TSX -> JavaScript transpilation via `oxc`
//! without spinning up a full multi-file graph walk.
//!
//! Ideal for standalone TypeScript scripts, inline configs, or single-file
//! mock handlers that do not need multi-file bundling or `node_modules`
//! resolution. Runs in tens of microseconds instead of milliseconds.

use std::path::{Path, PathBuf};

use ferrijs::ScriptError;
use oxc::allocator::Allocator;
use oxc::codegen::{Codegen, CodegenOptions};
use oxc::parser::Parser;
use oxc::semantic::SemanticBuilder;
use oxc::span::SourceType;
use oxc::transformer::{TransformOptions, Transformer};

/// Output of [`transpile_ts_with_sourcemap`].
#[derive(Debug, Clone)]
pub struct TranspiledSource {
  /// Transpiled JavaScript source ready for `QuickJS` evaluation or module
  /// declaration.
  pub code: String,
  /// JSON source map mapping transpiled positions back to `filename`, when
  /// requested.
  pub source_map_json: Option<String>,
}

/// Transpile a single TypeScript / TSX / JavaScript file to plain JavaScript
/// using `oxc` (no bundler, no filesystem I/O).
///
/// `filename` drives syntax detection (`.ts`, `.tsx`, `.mts`, `.cts`, `.js`,
/// `.jsx`); an unrecognised extension defaults to TypeScript.
///
/// # Errors
///
/// Returns [`ScriptError`] on syntax or TypeScript transform diagnostics.
pub fn transpile_ts(source: &str, filename: &str) -> Result<String, ScriptError> {
  transpile_inner(source, filename, false).map(|out| out.code)
}

/// Like [`transpile_ts`], also emitting a v3 source map JSON string mapping
/// generated positions back to `filename`.
///
/// # Errors
///
/// Returns [`ScriptError`] on syntax or TypeScript transform diagnostics.
pub fn transpile_ts_with_sourcemap(source: &str, filename: &str) -> Result<TranspiledSource, ScriptError> {
  transpile_inner(source, filename, true)
}

fn transpile_inner(source: &str, filename: &str, with_sourcemap: bool) -> Result<TranspiledSource, ScriptError> {
  let path = Path::new(filename);
  let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());

  let allocator = Allocator::default();
  let parsed = Parser::new(&allocator, source, source_type).parse();
  if !parsed.diagnostics.is_empty() {
    let msgs: Vec<String> = parsed.diagnostics.iter().map(ToString::to_string).collect();
    return Err(ScriptError::internal(format!(
      "oxc parse `{filename}`: {}",
      msgs.join("; ")
    )));
  }

  let mut program = parsed.program;
  let semantic = SemanticBuilder::new()
    .with_excess_capacity(2.0)
    .with_enum_eval(true)
    .build(&program);
  if !semantic.diagnostics.is_empty() {
    let msgs: Vec<String> = semantic.diagnostics.iter().map(ToString::to_string).collect();
    return Err(ScriptError::internal(format!(
      "oxc semantic `{filename}`: {}",
      msgs.join("; ")
    )));
  }

  let scoping = semantic.semantic.into_scoping();
  let options = TransformOptions::default();
  let transformed = Transformer::new(&allocator, path, &options).build_with_scoping(scoping, &mut program);
  if !transformed.diagnostics.is_empty() {
    let msgs: Vec<String> = transformed.diagnostics.iter().map(ToString::to_string).collect();
    return Err(ScriptError::internal(format!(
      "oxc transform `{filename}`: {}",
      msgs.join("; ")
    )));
  }

  let codegen_options = CodegenOptions {
    source_map_path: with_sourcemap.then(|| PathBuf::from(filename)),
    ..CodegenOptions::default()
  };
  let generated = Codegen::new().with_options(codegen_options).build(&program);
  let source_map_json = generated.map.map(|m| m.to_json_string());

  Ok(TranspiledSource {
    code: generated.code,
    source_map_json,
  })
}

/// Attempt to transpile a single standalone `.js`/`.mjs`/`.ts`/`.mts` source
/// file directly via `oxc` when it has no local/npm imports, no CommonJS
/// syntax, and no `import.meta`/`__dirname`/`__filename` rewriting needs.
///
/// Returns `Some(transpiled)` when the fast path applies, or `None` to fall
/// back cleanly to [`crate::OxcGraphCompiler`].
pub(crate) fn try_transpile_standalone(
  source: &str,
  entry_path: &Path,
  source_map_path: PathBuf,
  is_external: impl Fn(&str) -> bool,
) -> Option<TranspiledSource> {
  let ext = entry_path.extension()?.to_str()?;
  let is_ts = match ext {
    "ts" | "mts" => true,
    "js" | "mjs" => false,
    _ => return None,
  };
  // Fall back to the full graph pipeline for CommonJS, `import.meta` /
  // `__dirname` rewriting, or TypeScript decorators.
  if source.contains("import.meta")
    || source.contains("__dirname")
    || source.contains("__filename")
    || source.contains("module.exports")
    || source.contains("exports.")
    || source.contains("require(")
    || (is_ts && source.contains('@'))
  {
    return None;
  }

  let source_type = SourceType::from_path(entry_path).ok()?;
  let allocator = Allocator::default();
  let parsed = Parser::new(&allocator, source, source_type)
    .with_options(crate::oxc_graph::module_record_options())
    .parse();
  if !parsed.diagnostics.is_empty() {
    return None;
  }
  let record = parsed.module_record?;
  if !record.dynamic_imports.is_empty() {
    return None;
  }
  if !record.requested_modules.keys().all(|spec| is_external(spec.as_str())) {
    return None;
  }

  if !is_ts {
    return Some(TranspiledSource {
      code: source.to_string(),
      source_map_json: None,
    });
  }

  let mut program = parsed.program;
  if let Some(code) = crate::strip::strip_types(&program, source) {
    return Some(TranspiledSource {
      code,
      source_map_json: Some(crate::oxc_graph::identity_source_map_json(&source_map_path, source)),
    });
  }
  let semantic = SemanticBuilder::new()
    .with_excess_capacity(2.0)
    .with_enum_eval(true)
    .build(&program);
  if !semantic.diagnostics.is_empty() {
    return None;
  }
  let scoping = semantic.semantic.into_scoping();
  let options = TransformOptions::default();
  let transformed = Transformer::new(&allocator, entry_path, &options).build_with_scoping(scoping, &mut program);
  if !transformed.diagnostics.is_empty() {
    return None;
  }

  let codegen_options = CodegenOptions {
    source_map_path: Some(source_map_path),
    ..CodegenOptions::default()
  };
  let generated = Codegen::new().with_options(codegen_options).build(&program);
  let source_map_json = generated.map.as_ref().map(|m| {
    let j = m.to_json();
    compact_sourcemap_json(&j.sources, &j.names, &j.mappings).unwrap_or_else(|| m.to_json_string())
  });

  Some(TranspiledSource {
    code: generated.code,
    source_map_json,
  })
}

/// Serialize source-map `sources`, `names`, and `mappings` WITHOUT
/// `sourcesContent`, avoiding tripling cached bytecode blobs with full source
/// text (only `sources` and `mappings` are consulted by `ferrijs::source_map`).
pub(crate) fn compact_sourcemap_json<S: serde::Serialize>(
  sources: &[S],
  names: &[String],
  mappings: &str,
) -> Option<String> {
  #[derive(serde::Serialize)]
  struct CompactMap<'a, S: serde::Serialize> {
    version: u8,
    sources: &'a [S],
    names: &'a [String],
    mappings: &'a str,
  }
  serde_json::to_string(&CompactMap {
    version: 3,
    sources,
    names,
    mappings,
  })
  .ok()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn strips_typescript_types_enums_and_parameter_properties() {
    let ts = r#"
      interface User { id: number; name: string; }
      enum Role { Admin = "admin", Guest = "guest" }
      class Account {
        constructor(public readonly user: User, public role: Role) {}
        label(): string { return `${this.user.name}:${this.role}`; }
      }
      export const out: string = new Account({ id: 1, name: "ada" }, Role.Admin).label();
    "#;
    let js = transpile_ts(ts, "account.ts").unwrap();
    assert!(!js.contains("interface User"));
    assert!(js.contains("Account"));
    assert!(js.contains("ada"));
  }

  #[test]
  fn emits_valid_source_map_json() {
    let ts = "export const add = (a: number, b: number): number => a + b;\n";
    let out = transpile_ts_with_sourcemap(ts, "math.ts").unwrap();
    assert!(out.code.contains("a + b"));
    let map = out.source_map_json.expect("source map requested");
    let parsed: serde_json::Value = serde_json::from_str(&map).unwrap();
    assert_eq!(parsed["version"], 3);
  }

  #[test]
  fn reports_syntax_errors_with_filename() {
    let err = transpile_ts("const x: number = ;", "broken.ts").unwrap_err();
    assert!(err.message.contains("broken.ts"));
  }
}
