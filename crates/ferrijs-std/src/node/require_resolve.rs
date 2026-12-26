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

/// How a specifier is asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Form {
  /// By an `import`: the conditions of an ES module.
  Import,
  /// By a `require`: those of `CommonJS`.
  Require,
  /// By a `require.resolve` that may be about either: as an `import`, with a package's
  /// `module` ahead of its `main`.
  Either,
}

/// What a specifier names.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Found {
  File(PathBuf),
  /// What a package's `imports` maps to a name that no package has: a module of the
  /// runtime.
  Named(String),
}

/// Resolve `specifier` as written in a file inside `base_dir` (ESM-first condition order).
///
/// # Errors
///
/// Returns an error naming the specifier when nothing resolves, the way
/// Node's `MODULE_NOT_FOUND` does.
pub fn resolve(base_dir: &Path, specifier: &str) -> Result<PathBuf, String> {
  only_file(find(base_dir, specifier, Form::Either), base_dir, specifier)
}

/// Resolve `specifier` as written in a `CommonJS` `require()` call inside `base_dir`,
/// with `"require"` among the export conditions and `"main"` ahead of `"module"`.
///
/// # Errors
///
/// Returns an error naming the specifier when nothing resolves, the way
/// Node's `MODULE_NOT_FOUND` does.
pub fn resolve_cjs(base_dir: &Path, specifier: &str) -> Result<PathBuf, String> {
  only_file(find(base_dir, specifier, Form::Require), base_dir, specifier)
}

fn only_file(found: Result<Found, String>, base_dir: &Path, specifier: &str) -> Result<PathBuf, String> {
  match found? {
    Found::File(path) => Ok(path),
    Found::Named(_) => Err(not_found(specifier, base_dir)),
  }
}

/// What `specifier` names, asked for in `form` by a file inside `base_dir`.
///
/// # Errors
///
/// Returns an error naming the specifier when nothing resolves, the way
/// Node's `MODULE_NOT_FOUND` does.
pub fn find(base_dir: &Path, specifier: &str, form: Form) -> Result<Found, String> {
  let missing = || not_found(specifier, base_dir);
  if specifier.is_empty() {
    return Err(missing());
  }
  if specifier.starts_with('#') {
    return from_imports(base_dir, specifier, form).ok_or_else(missing);
  }
  let found = if is_path_specifier(specifier) {
    let joined = if Path::new(specifier).is_absolute() {
      PathBuf::from(specifier)
    } else {
      base_dir.join(specifier)
    };
    as_file_or_directory(&joined, form)
  } else {
    from_node_modules(base_dir, specifier, form).or_else(|| from_itself(base_dir, specifier, form))
  };
  found.map(Found::File).ok_or_else(missing)
}

/// The nearest `package.json` above, and where it is.
fn nearest_manifest(base_dir: &Path) -> Option<(&Path, Json)> {
  base_dir
    .ancestors()
    .find_map(|dir| read_manifest(dir).map(|manifest| (dir, manifest)))
}

/// Whether the package that `file` is in says its `.js` files are ES modules, or that
/// they are not. `None` where it says neither.
#[must_use]
pub fn is_module_package(file: &Path) -> Option<bool> {
  let (_, manifest) = nearest_manifest(file.parent()?)?;
  match manifest.get("type")?.as_str()? {
    "module" => Some(true),
    "commonjs" => Some(false),
    _ => None,
  }
}

/// A name that a package gives something for its own files.
fn from_imports(base_dir: &Path, specifier: &str, form: Form) -> Option<Found> {
  let (dir, manifest) = nearest_manifest(base_dir)?;
  let target = mapped(manifest.get("imports")?, specifier, form)?;
  if target.starts_with("./") {
    return as_entry(&dir.join(target)).map(Found::File);
  }
  let package = from_node_modules(dir, &target, form).map(Found::File);
  Some(package.unwrap_or(Found::Named(target)))
}

/// A package asked for by a file of its own, which only its `exports` allow.
fn from_itself(base_dir: &Path, specifier: &str, form: Form) -> Option<PathBuf> {
  let (package, subpath) = split_package(specifier);
  let (dir, manifest) = nearest_manifest(base_dir)?;
  if manifest.get("name")?.as_str()? != package {
    return None;
  }
  let entry = export_target(manifest.get("exports")?, subpath, form)?;
  as_entry(&dir.join(entry))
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
fn as_file_or_directory(path: &Path, form: Form) -> Option<PathBuf> {
  as_file(path).or_else(|| as_directory(path, form))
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
fn as_directory(path: &Path, form: Form) -> Option<PathBuf> {
  if !path.is_dir() {
    return None;
  }
  if let Some(entry) = manifest_entry(path, None, form)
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

/// A `package.json`, or part of one. The first condition of a map that holds is the one
/// that counts, so its entries stay in the order they are written in.
enum Json {
  Text(String),
  List(Vec<Json>),
  Map(Vec<(String, Json)>),
  Other,
}

impl Json {
  fn get(&self, key: &str) -> Option<&Self> {
    match self {
      Self::Map(entries) => entries.iter().find(|(name, _)| name == key).map(|(_, value)| value),
      _ => None,
    }
  }

  fn as_str(&self) -> Option<&str> {
    match self {
      Self::Text(text) => Some(text),
      _ => None,
    }
  }
}

impl<'de> serde::Deserialize<'de> for Json {
  fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
    struct Visitor;

    impl<'de> serde::de::Visitor<'de> for Visitor {
      type Value = Json;

      fn expecting(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        to.write_str("JSON")
      }

      fn visit_bool<E>(self, _: bool) -> Result<Json, E> {
        Ok(Json::Other)
      }

      fn visit_i64<E>(self, _: i64) -> Result<Json, E> {
        Ok(Json::Other)
      }

      fn visit_u64<E>(self, _: u64) -> Result<Json, E> {
        Ok(Json::Other)
      }

      fn visit_f64<E>(self, _: f64) -> Result<Json, E> {
        Ok(Json::Other)
      }

      fn visit_unit<E>(self) -> Result<Json, E> {
        Ok(Json::Other)
      }

      fn visit_str<E>(self, text: &str) -> Result<Json, E> {
        Ok(Json::Text(text.to_owned()))
      }

      fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut items: A) -> Result<Json, A::Error> {
        let mut list = Vec::new();
        while let Some(item) = items.next_element()? {
          list.push(item);
        }
        Ok(Json::List(list))
      }

      fn visit_map<A: serde::de::MapAccess<'de>>(self, mut entries: A) -> Result<Json, A::Error> {
        let mut map = Vec::new();
        while let Some(entry) = entries.next_entry()? {
          map.push(entry);
        }
        Ok(Json::Map(map))
      }
    }

    from.deserialize_any(Visitor)
  }
}

fn read_manifest(dir: &Path) -> Option<Json> {
  let text = std::fs::read(dir.join("package.json")).ok()?;
  serde_json::from_slice(&text).ok()
}

/// The file a package's `package.json` points at (root or `./subpath`).
///
/// `exports` first, then `module`/`main` (order depends on `form`).
fn manifest_entry(pkg_dir: &Path, subpath: Option<&str>, form: Form) -> Option<String> {
  let json = read_manifest(pkg_dir)?;
  if let Some(exports) = json.get("exports")
    && let Some(entry) = export_target(exports, subpath, form)
  {
    return Some(entry);
  }
  if subpath.is_some() {
    return None;
  }
  let fields = match form {
    Form::Either => ["module", "main"],
    Form::Import | Form::Require => ["main", "module"],
  };
  fields
    .into_iter()
    .find_map(|field| json.get(field).and_then(Json::as_str).map(str::to_owned))
}

/// The target of an `exports` field for `"."` or `"./<subpath>"`, resolved
/// through the conditions this runtime presents.
fn export_target(exports: &Json, subpath: Option<&str>, form: Form) -> Option<String> {
  let Some(subpath) = subpath else {
    return select(exports.get(".").unwrap_or(exports), form);
  };
  mapped(exports, &format!("./{subpath}"), form)
}

/// What `key` stands for in a map of names, some of them patterns.
fn mapped(names: &Json, key: &str, form: Form) -> Option<String> {
  if let Some(exact) = names.get(key) {
    return select(exact, form);
  }
  let (target, matched) = pattern(names, key)?;
  Some(select(target, form)?.replace('*', matched))
}

/// The entry with a `*` in it that fits `key` most closely, and what that stands for.
fn pattern<'a, 'k>(names: &'a Json, key: &'k str) -> Option<(&'a Json, &'k str)> {
  let Json::Map(entries) = names else {
    return None;
  };
  let fitting = entries.iter().filter_map(|(name, target)| {
    let (before, after) = name.split_once('*')?;
    let matched = key.strip_prefix(before)?.strip_suffix(after)?;
    (!matched.is_empty()).then_some(((before.len(), after.len()), target, matched))
  });
  let closest = fitting.max_by_key(|(length, ..)| *length);
  closest.map(|(_, target, matched)| (target, matched))
}

/// What the conditions of `form` lead to, or else those of the other form: a package
/// for one of them alone is still that package.
fn select(target: &Json, form: Form) -> Option<String> {
  let (own, other) = match form {
    Form::Require => ("require", "import"),
    Form::Import | Form::Either => ("import", "require"),
  };
  let holds = |name: &str| matches!(name, "node" | "module-sync" | "default") || name == own;
  first(target, &holds).or_else(|| first(target, &|name| holds(name) || name == other))
}

fn first(target: &Json, holds: &dyn Fn(&str) -> bool) -> Option<String> {
  match target {
    Json::Text(path) => Some(path.clone()),
    Json::List(several) => several.iter().find_map(|one| first(one, holds)),
    Json::Map(conditions) => conditions
      .iter()
      .filter(|(name, _)| holds(name))
      .find_map(|(_, target)| first(target, holds)),
    Json::Other => None,
  }
}

/// Walk `node_modules` upward from `base_dir`, as Node does.
fn from_node_modules(base_dir: &Path, specifier: &str, form: Form) -> Option<PathBuf> {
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
        if let Some(mapped) = manifest_entry(&candidate, Some(sub), form) {
          as_entry(&candidate.join(mapped))
        } else {
          as_file_or_directory(&candidate.join(sub), form)
        }
      },
      None => as_directory(&candidate, form),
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

/// Where `path` really is, as Node names it. On Windows the system answers with
/// `\\?\C:\a`, which a script is not to see; only a name too long for the other form stays so.
#[must_use]
pub fn real_path(path: &Path) -> PathBuf {
  dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn canonical(path: &Path) -> Option<PathBuf> {
  Some(real_path(path))
}

/// Whether `path` is `root` or below it, both as [`real_path`] has them, whichever form
/// that is for each.
#[must_use]
pub fn is_below(path: &Path, root: &Path) -> bool {
  fn plain(path: &Path) -> &Path {
    let text = path.to_str().and_then(|text| text.strip_prefix(r"\\?\"));
    text.filter(|text| !text.starts_with("UNC\\")).map_or(path, Path::new)
  }
  plain(path).starts_with(plain(root))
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
  fn a_long_name_is_below_a_root_with_a_short_one() {
    let below = |path: &str, root: &str| is_below(Path::new(path), Path::new(root));
    assert!(below("/a/b/c", "/a/b") && below("/a/b", "/a/b") && !below("/a/bc", "/a/b"));
    #[cfg(windows)]
    {
      assert!(below(r"\\?\C:\a\b", r"C:\a") && below(r"C:\a\b", r"\\?\C:\a"));
      assert!(!below(r"\\?\C:\ab", r"C:\a") && !below(r"\\?\UNC\C:\a\b", r"C:\a"));
    }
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

  #[test]
  fn the_first_condition_that_holds_is_the_one_a_package_wrote_first() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let package = tmp.path().join("node_modules/acme");
    std::fs::create_dir_all(&package).expect("mkdir");
    for file in ["node.mjs", "node.cjs", "browser.js", "sync.mjs", "web.js", "own.js"] {
      std::fs::write(package.join(file), b"").expect("write");
    }
    let manifest = r##"{"name":"acme","type":"module","imports":{"#own/*":"./*.js","#fs":{"node":"node:fs"},"#dep":"acme/sync"},
      "exports":{
        ".": {"node": {"import": "./node.mjs", "require": "./node.cjs"}, "default": "./browser.js"},
        "./sync": {"types": "./sync.d.ts", "module-sync": "./sync.mjs", "default": "./web.js"},
        "./web": {"browser": "./browser.js", "default": "./web.js"}
      }}"##;
    std::fs::write(package.join("package.json"), manifest).expect("write");
    let file = |base: &Path, asked: &str, form| match find(base, asked, form).expect(asked) {
      Found::File(path) => path.file_name().expect("name").to_string_lossy().into_owned(),
      Found::Named(name) => name,
    };
    for (asked, form, expected) in [
      ("acme", Form::Import, "node.mjs"),
      ("acme", Form::Require, "node.cjs"),
      ("acme/sync", Form::Require, "sync.mjs"),
      ("acme/web", Form::Import, "web.js"),
    ] {
      assert_eq!(file(tmp.path(), asked, form), expected, "{asked}");
    }
    for (asked, expected) in [
      ("#own/own", "own.js"),
      ("#fs", "node:fs"),
      ("#dep", "sync.mjs"),
      ("acme/web", "web.js"),
    ] {
      assert_eq!(file(&package, asked, Form::Import), expected, "{asked}");
    }
    assert!(find(&package, "#none", Form::Import).is_err());
    assert_eq!(is_module_package(&package.join("own.js")), Some(true));
  }
}
