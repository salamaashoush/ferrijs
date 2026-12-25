//! Node's `require.resolve`: a specifier plus the directory it was
//! written in, answered as an absolute path.
//!
//! Host-neutral on purpose. The algorithm is Node's and belongs here; WHO
//! is asking — which file a bundled frame came from, which specifiers the
//! runtime serves natively — is the host's to decide, so nothing in this
//! module looks at a `Ctx` or knows a builtin from a package.
//!
//! Node's algorithm, minus the parts that cannot exist here. It reports a
//! path and nothing else — unlike a loader, which resolves a specifier in
//! order to LOAD it and can therefore insist the target is ESM. `require.resolve('./legacy.cjs')` is a legitimate
//! question with a legitimate answer, so nothing here inspects module
//! format.
//!
//! Not implemented, and documented rather than faked: `require.resolve`'s
//! `{ paths }` option and `require.resolve.paths()`. Both describe a
//! module search path this runtime does not have.

use std::path::{Path, PathBuf};

/// Extensions tried when a specifier names no file that exists, in order.
///
/// Node's own list is `.js`, `.json`, `.node`; the TypeScript ones are
/// here because this runtime serves them as source and a suite written in
/// TypeScript resolves its own siblings.
const EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "ts", "mts", "cts", "tsx", "jsx", "json", "node"];

/// Index files tried when a specifier names a directory.
const INDEX_STEMS: &[&str] = &["index"];

/// Resolve `specifier` as written in a file inside `base_dir` (ESM-first condition order).
///
/// # Errors
///
/// Returns an error naming the specifier when nothing resolves, the way
/// Node's `MODULE_NOT_FOUND` does.
pub fn resolve(base_dir: &Path, specifier: &str) -> Result<PathBuf, String> {
  resolve_with_mode(base_dir, specifier, ResolveMode::EsmFirst)
}

/// Resolve `specifier` as written in a `CommonJS` `require()` call inside `base_dir`,
/// preferring `"require"` / `"node"` / `"default"` export conditions and `"main"`
/// ahead of `"module"`.
///
/// # Errors
///
/// Returns an error naming the specifier when nothing resolves, the way
/// Node's `MODULE_NOT_FOUND` does.
pub fn resolve_cjs(base_dir: &Path, specifier: &str) -> Result<PathBuf, String> {
  resolve_with_mode(base_dir, specifier, ResolveMode::CjsFirst)
}

#[derive(Clone, Copy)]
enum ResolveMode {
  EsmFirst,
  CjsFirst,
}

fn resolve_with_mode(base_dir: &Path, specifier: &str, mode: ResolveMode) -> Result<PathBuf, String> {
  if specifier.is_empty() {
    return Err(not_found(specifier, base_dir));
  }

  if is_path_specifier(specifier) {
    let joined = if Path::new(specifier).is_absolute() {
      PathBuf::from(specifier)
    } else {
      base_dir.join(specifier)
    };
    return as_file_or_directory(&joined, mode).ok_or_else(|| not_found(specifier, base_dir));
  }

  from_node_modules(base_dir, specifier, mode).ok_or_else(|| not_found(specifier, base_dir))
}

/// `./x`, `../x`, `/x`, `.`, `..`, or a Windows drive-rooted path — everything else is a package name.
fn is_path_specifier(specifier: &str) -> bool {
  specifier.starts_with("./")
    || specifier.starts_with("../")
    || specifier.starts_with('/')
    || specifier == "."
    || specifier == ".."
    || Path::new(specifier).is_absolute()
}

/// Node's `LOAD_AS_FILE` then `LOAD_AS_DIRECTORY`.
fn as_file_or_directory(path: &Path, mode: ResolveMode) -> Option<PathBuf> {
  as_file(path).or_else(|| as_directory(path, mode))
}

/// The path itself, then the path with each extension appended.
///
/// Appended, never substituted: `./chart.min` resolves to
/// `./chart.min.js`, and `Path::with_extension` would have looked for
/// `./chart.js`.
fn as_file(path: &Path) -> Option<PathBuf> {
  if path.is_file() {
    return canonical(path);
  }
  for ext in EXTENSIONS {
    let mut candidate = path.as_os_str().to_os_string();
    candidate.push(".");
    candidate.push(ext);
    let candidate = PathBuf::from(candidate);
    if candidate.is_file() {
      return canonical(&candidate);
    }
  }
  None
}

/// A directory resolves through its `package.json` entry, then `index.*`.
fn as_directory(path: &Path, mode: ResolveMode) -> Option<PathBuf> {
  if !path.is_dir() {
    return None;
  }
  if let Some(entry) = manifest_entry(path, None, mode)
    && let Some(found) = as_entry(&path.join(entry))
  {
    return Some(found);
  }
  as_index(path)
}

/// What a manifest points at. Its own is not asked again if that is a directory,
/// which may be the one it is in.
fn as_entry(path: &Path) -> Option<PathBuf> {
  as_file(path).or_else(|| as_index(path))
}

fn as_index(path: &Path) -> Option<PathBuf> {
  INDEX_STEMS.iter().find_map(|stem| as_file(&path.join(stem)))
}

/// The file a package's `package.json` points at (root or `./subpath`).
///
/// `exports` first, then `module`/`main` (order depends on `mode`).
fn manifest_entry(pkg_dir: &Path, subpath: Option<&str>, mode: ResolveMode) -> Option<String> {
  let text = std::fs::read(pkg_dir.join("package.json")).ok()?;
  let json: serde_json::Value = serde_json::from_slice(&text).ok()?;
  if let Some(exports) = json.get("exports")
    && let Some(entry) = export_target(exports, subpath, mode)
  {
    return Some(entry);
  }
  if subpath.is_some() {
    return None;
  }
  let fields = match mode {
    ResolveMode::EsmFirst => ["module", "main"],
    ResolveMode::CjsFirst => ["main", "module"],
  };
  for field in fields {
    if let Some(value) = json.get(field).and_then(|v| v.as_str()) {
      return Some(value.to_string());
    }
  }
  None
}

/// The target of an `exports` field for `"."` or `"./<subpath>"`, resolved
/// through the conditions this runtime presents.
fn export_target(exports: &serde_json::Value, subpath: Option<&str>, mode: ResolveMode) -> Option<String> {
  let conditions = match mode {
    ResolveMode::EsmFirst => ["import", "require", "default", "node"],
    ResolveMode::CjsFirst => ["require", "node", "default", "import"],
  };
  if subpath.is_none()
    && let Some(direct) = exports.as_str()
  {
    return Some(direct.to_string());
  }
  let key = match subpath {
    Some(sub) => format!("./{sub}"),
    None => ".".to_string(),
  };
  if let Some(exact) = exports.get(key.as_str()) {
    return select_condition(exact, &conditions);
  }
  if subpath.is_none() {
    return select_condition(exports, &conditions);
  }
  let (target, matched) = pattern(exports.as_object()?, &key)?;
  Some(select_condition(target, &conditions)?.replace('*', matched))
}

/// The entry with a `*` in it that fits `key` most closely, and what that stands for.
fn pattern<'a, 'k>(
  exports: &'a serde_json::Map<String, serde_json::Value>,
  key: &'k str,
) -> Option<(&'a serde_json::Value, &'k str)> {
  let fitting = exports.iter().filter_map(|(name, target)| {
    let (before, after) = name.split_once('*')?;
    let matched = key.strip_prefix(before)?.strip_suffix(after)?;
    (!matched.is_empty()).then_some(((before.len(), after.len()), target, matched))
  });
  let closest = fitting.max_by_key(|(length, ..)| *length);
  closest.map(|(_, target, matched)| (target, matched))
}

fn select_condition(node: &serde_json::Value, conditions: &[&str]) -> Option<String> {
  if let Some(direct) = node.as_str() {
    return Some(direct.to_string());
  }
  if let Some(several) = node.as_array() {
    return several.iter().find_map(|one| select_condition(one, conditions));
  }
  for &condition in conditions {
    if let Some(value) = node.get(condition) {
      if let Some(direct) = value.as_str() {
        return Some(direct.to_string());
      }
      if let Some(nested) = select_condition(value, conditions) {
        return Some(nested);
      }
    }
  }
  None
}

/// Walk `node_modules` upward from `base_dir`, as Node does.
fn from_node_modules(base_dir: &Path, specifier: &str, mode: ResolveMode) -> Option<PathBuf> {
  let (package, subpath) = split_package(specifier);
  for dir in base_dir.ancestors() {
    // `node_modules/node_modules` is not a thing; skip a directory that
    // is itself inside one only when it names no package of its own.
    let candidate = dir.join("node_modules").join(&package);
    if !candidate.is_dir() {
      continue;
    }
    let found = match subpath {
      Some(sub) => {
        if let Some(mapped) = manifest_entry(&candidate, Some(sub), mode) {
          as_entry(&candidate.join(mapped))
        } else {
          as_file_or_directory(&candidate.join(sub), mode)
        }
      },
      None => as_directory(&candidate, mode),
    };
    if found.is_some() {
      return found;
    }
  }
  None
}

/// `@scope/name/sub/path` -> (`@scope/name`, `sub/path`).
fn split_package(specifier: &str) -> (String, Option<&str>) {
  let mut parts = specifier.splitn(if specifier.starts_with('@') { 3 } else { 2 }, '/');
  let mut name = parts.next().unwrap_or(specifier).to_string();
  if specifier.starts_with('@')
    && let Some(second) = parts.next()
  {
    name.push('/');
    name.push_str(second);
  }
  let rest = parts.next().filter(|s| !s.is_empty());
  (name, rest)
}

fn canonical(path: &Path) -> Option<PathBuf> {
  Some(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn not_found(specifier: &str, base_dir: &Path) -> String {
  format!("Cannot find module '{specifier}' from {}", base_dir.display())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn tree() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::write(root.join("sibling.ts"), b"").expect("write");
    std::fs::write(root.join("chart.min.js"), b"").expect("write");
    std::fs::create_dir_all(root.join("folder")).expect("mkdir");
    std::fs::write(root.join("folder/index.js"), b"").expect("write");
    std::fs::create_dir_all(root.join("nested/deep")).expect("mkdir");
    std::fs::write(root.join("nested/deep/leaf.ts"), b"").expect("write");
    tmp
  }

  #[test]
  fn a_relative_specifier_gets_its_extension_appended() {
    let tmp = tree();
    let found = resolve(tmp.path(), "./sibling").expect("resolve");
    assert_eq!(found.file_name().expect("name"), "sibling.ts");
  }

  #[test]
  fn a_manifest_that_points_at_its_own_directory_is_no_way_round() {
    let tmp = tempfile::tempdir().expect("tempdir");
    for (name, manifest) in [
      ("empty", r#"{"main":""}"#),
      ("here", r#"{"main":"."}"#),
      ("exports", r#"{"exports":"./"}"#),
      ("round", r#"{"main":"../round"}"#),
    ] {
      let package = tmp.path().join("node_modules").join(name);
      std::fs::create_dir_all(&package).expect("mkdir");
      std::fs::write(package.join("package.json"), manifest).expect("write");
      assert!(resolve_cjs(tmp.path(), name).is_err(), "{name}");
      std::fs::write(package.join("index.js"), b"").expect("write");
      let found = resolve_cjs(tmp.path(), name).expect(name);
      assert_eq!(found.file_name().expect("name"), "index.js");
    }
  }

  #[test]
  fn a_subpath_is_found_by_the_closest_pattern() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let package = tmp.path().join("node_modules/acme");
    std::fs::create_dir_all(package.join("dist/deep")).expect("mkdir");
    for file in ["dist/a.cjs", "dist/deep/b.cjs", "dist/c.js"] {
      std::fs::write(package.join(file), b"").expect("write");
    }
    let manifest = r#"{"exports":{
      "./*": {"import": "./none.js", "require": "./dist/*.cjs"},
      "./deep/*.js": "./dist/deep/*.cjs",
      "./c": ["./dist/c.js", "./none.js"]
    }}"#;
    std::fs::write(package.join("package.json"), manifest).expect("write");
    for (asked, file) in [("acme/a", "a.cjs"), ("acme/deep/b.js", "b.cjs"), ("acme/c", "c.js")] {
      let found = resolve_cjs(tmp.path(), asked).expect(asked);
      assert_eq!(found.file_name().expect("name"), file);
    }
  }

  /// An extension is APPENDED, not substituted: `./chart.min` is not a
  /// request for `./chart.js`.
  #[test]
  fn a_dotted_stem_keeps_its_own_suffix() {
    let tmp = tree();
    let found = resolve(tmp.path(), "./chart.min").expect("resolve");
    assert_eq!(found.file_name().expect("name"), "chart.min.js");
  }

  #[test]
  fn a_directory_resolves_through_its_index() {
    let tmp = tree();
    let found = resolve(tmp.path(), "./folder").expect("resolve");
    assert_eq!(found.file_name().expect("name"), "index.js");
  }

  #[test]
  fn a_parent_specifier_resolves_from_the_asking_directory() {
    let tmp = tree();
    let found = resolve(&tmp.path().join("nested/deep"), "../../sibling.ts").expect("resolve");
    assert_eq!(found.file_name().expect("name"), "sibling.ts");
  }

  #[test]
  fn a_missing_module_names_itself_and_where_it_was_asked_from() {
    let tmp = tree();
    let err = resolve(tmp.path(), "./nope").expect_err("missing");
    assert!(err.contains("Cannot find module './nope'"), "{err}");
    assert!(err.contains(&tmp.path().display().to_string()), "{err}");
  }

  #[test]
  fn a_bare_specifier_walks_node_modules_upward() {
    let tmp = tree();
    let pkg = tmp.path().join("node_modules/acme");
    std::fs::create_dir_all(&pkg).expect("mkdir");
    std::fs::write(pkg.join("package.json"), br#"{"main":"./lib/entry.js"}"#).expect("write");
    std::fs::create_dir_all(pkg.join("lib")).expect("mkdir");
    std::fs::write(pkg.join("lib/entry.js"), b"").expect("write");

    let found = resolve(&tmp.path().join("nested/deep"), "acme").expect("resolve");
    assert_eq!(found, canonical(&pkg.join("lib/entry.js")).expect("canonical"));
  }

  #[test]
  fn a_scoped_package_subpath_resolves() {
    let tmp = tree();
    let pkg = tmp.path().join("node_modules/@acme/kit");
    std::fs::create_dir_all(pkg.join("src")).expect("mkdir");
    std::fs::write(pkg.join("package.json"), br#"{"main":"./index.js"}"#).expect("write");
    std::fs::write(pkg.join("src/helper.ts"), b"").expect("write");

    let found = resolve(tmp.path(), "@acme/kit/src/helper").expect("resolve");
    assert_eq!(found.file_name().expect("name"), "helper.ts");
  }

  #[test]
  fn an_exports_condition_decides_the_entry() {
    let tmp = tree();
    let pkg = tmp.path().join("node_modules/conditional");
    std::fs::create_dir_all(&pkg).expect("mkdir");
    std::fs::write(
      pkg.join("package.json"),
      br#"{"exports":{".":{"import":"./esm.js","require":"./cjs.js"}},"main":"./ignored.js"}"#,
    )
    .expect("write");
    std::fs::write(pkg.join("esm.js"), b"").expect("write");
    std::fs::write(pkg.join("cjs.js"), b"").expect("write");
    std::fs::write(pkg.join("ignored.js"), b"").expect("write");

    let found = resolve(tmp.path(), "conditional").expect("resolve");
    assert_eq!(found.file_name().expect("name"), "esm.js");

    let cjs_found = resolve_cjs(tmp.path(), "conditional").expect("resolve_cjs");
    assert_eq!(cjs_found.file_name().expect("name"), "cjs.js");
  }

  #[test]
  fn resolve_cjs_handles_subpath_exports_and_main_before_module() {
    let tmp = tree();
    let pkg = tmp.path().join("node_modules/@acme/dual");
    std::fs::create_dir_all(pkg.join("dist")).expect("mkdir");
    std::fs::write(
      pkg.join("package.json"),
      br#"{
        "main": "./dist/index.cjs",
        "module": "./dist/index.mjs",
        "exports": {
          ".": { "import": "./dist/index.mjs", "require": "./dist/index.cjs" },
          "./sub": { "require": "./dist/sub.cjs", "default": "./dist/sub.mjs" },
          "./package.json": "./package.json"
        }
      }"#,
    )
    .expect("write");
    std::fs::write(pkg.join("dist/index.cjs"), b"").expect("write");
    std::fs::write(pkg.join("dist/index.mjs"), b"").expect("write");
    std::fs::write(pkg.join("dist/sub.cjs"), b"").expect("write");
    std::fs::write(pkg.join("dist/sub.mjs"), b"").expect("write");

    assert_eq!(
      resolve_cjs(tmp.path(), "@acme/dual")
        .expect("root")
        .file_name()
        .expect("name"),
      "index.cjs"
    );
    assert_eq!(
      resolve_cjs(tmp.path(), "@acme/dual/sub")
        .expect("sub")
        .file_name()
        .expect("name"),
      "sub.cjs"
    );
    assert_eq!(
      resolve_cjs(tmp.path(), "@acme/dual/package.json")
        .expect("pkg.json")
        .file_name()
        .expect("name"),
      "package.json"
    );
  }
}
