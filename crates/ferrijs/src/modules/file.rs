//! Module loading from disk, under a policy.
//!
//! Scripts import other files via ES module syntax:
//!
//! ```js
//! import { helper } from './helpers.js';
//! import data from './fixtures/users.js';
//! ```
//!
//! An import path is resolved relative to the importing module's
//! directory, or to the policy's root for an inline script with no base,
//! and read from disk. Bare specifiers (`import lodash from 'lodash'`)
//! are refused: there is no node_modules resolution here on purpose. A
//! program that needs one is bundled before it reaches this loader, and
//! native specifiers never reach it either (the registry's loader is
//! chained ahead of this pair). What `require` loads is another matter:
//! that is Node's to resolve, and the ES modules among it are in `esm`.
//!
//! With [`ModulePolicy::jail`] on, a resolution that lands outside the
//! root -- through `..`, an absolute path, or a symlink -- is refused,
//! so a script confined to a directory cannot pull code from beyond it.

use std::path::{Path, PathBuf};

use rquickjs::{Ctx, Error, Module, Result, loader::Loader, loader::Resolver, module::Declared};

/// Where relative imports resolve from, whether they may leave it, and
/// which native modules exist at all.
#[derive(Debug, Clone)]
pub struct ModulePolicy {
  /// The directory an inline script's relative import resolves against.
  pub root: PathBuf,
  /// Refuse any module whose resolved path is not under `root`. Off,
  /// the root is an anchor, not a boundary: a helper one directory up
  /// is ordinary.
  pub jail: bool,
  /// File extensions the loader reads. A file with any other extension
  /// is refused, so a stray `.json` or `.txt` never runs as code.
  pub extensions: Vec<String>,
  /// Which of the standard library's modules the realm serves. `All`
  /// (the default) serves every one; `Only` names the canonical
  /// specifiers to keep (`fs`, `path`, ... -- the bare spelling, which
  /// covers its `node:` twin); `None` serves no native module at all.
  /// A module not served is absent, not present and refusing.
  pub builtins: ferrijs_permissions::Allow<String>,
  /// Whether to serve files from disk at all. Off, an `import './x.js'`
  /// fails to resolve: for a realm that must run only what the host
  /// hands it.
  pub files: bool,
}

impl ModulePolicy {
  /// Anchored at `root`, unjailed, serving `.js` and `.mjs` and every
  /// builtin.
  #[must_use]
  pub fn new(root: impl Into<PathBuf>) -> Self {
    Self {
      root: root.into(),
      jail: false,
      extensions: vec!["js".to_string(), "mjs".to_string()],
      builtins: ferrijs_permissions::Allow::All,
      files: true,
    }
  }

  #[must_use]
  pub fn jailed(mut self) -> Self {
    self.jail = true;
    self
  }

  /// Serve only these builtins, by canonical (bare) specifier.
  #[must_use]
  pub fn builtins<I, S>(mut self, names: I) -> Self
  where
    I: IntoIterator<Item = S>,
    S: Into<String>,
  {
    self.builtins = ferrijs_permissions::Allow::Only(names.into_iter().map(Into::into).collect());
    self
  }

  /// Serve no builtin module.
  #[must_use]
  pub fn no_builtins(mut self) -> Self {
    self.builtins = ferrijs_permissions::Allow::None;
    self
  }

  /// Serve no file from disk.
  #[must_use]
  pub fn no_files(mut self) -> Self {
    self.files = false;
    self
  }

  /// Whether a builtin with canonical name `specifier` is served.
  #[must_use]
  pub fn serves_builtin(&self, specifier: &str) -> bool {
    match &self.builtins {
      ferrijs_permissions::Allow::All => true,
      ferrijs_permissions::Allow::None => false,
      ferrijs_permissions::Allow::Only(names) => names.iter().any(|n| n == specifier),
    }
  }
}

impl Default for ModulePolicy {
  fn default() -> Self {
    Self::new(working_dir())
  }
}

/// The working directory.
///
/// `getcwd` costs about 9 µs on macOS, and a host that builds a realm per
/// request with the default policy would pay it every time. The answer is
/// remembered with the identity of the directory it named, and reused
/// while the path still names the directory the process is in: a `chdir`
/// or a rename of the directory is seen as `getcwd` would see it.
#[cfg(unix)]
fn working_dir() -> PathBuf {
  use std::os::unix::fs::MetadataExt as _;
  use std::sync::{Mutex, PoisonError};

  static LAST: Mutex<Option<(PathBuf, u64, u64)>> = Mutex::new(None);

  let Ok(here) = std::fs::metadata(".") else {
    return PathBuf::from(".");
  };
  let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
  if let Some((path, dev, ino)) = last.as_ref()
    && (*dev, *ino) == (here.dev(), here.ino())
    && std::fs::metadata(path).is_ok_and(|named| (named.dev(), named.ino()) == (*dev, *ino))
  {
    return path.clone();
  }
  let Ok(path) = std::env::current_dir() else {
    return PathBuf::from(".");
  };
  *last = Some((path.clone(), here.dev(), here.ino()));
  path
}

#[cfg(not(unix))]
fn working_dir() -> PathBuf {
  std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Resolves relative ES module specifiers to absolute paths.
#[derive(Debug, Clone)]
pub struct FileResolver {
  policy: ModulePolicy,
  /// The root, canonicalised once, so the jail check compares like with
  /// like. Only a jailed policy reads it, so only a jailed one pays the
  /// filesystem round trip at build.
  canonical_root: Option<PathBuf>,
}

impl FileResolver {
  #[must_use]
  pub fn new(policy: ModulePolicy) -> Self {
    let canonical_root = policy
      .jail
      .then(|| ferrijs_std::node::require_resolve::real_path(&policy.root));
    Self { policy, canonical_root }
  }

  /// Resolve `name` against `base`, falling back to the root when the
  /// importer has no directory of its own.
  ///
  /// An inline script's base is empty, and a dynamic `import()` from one
  /// carries the eval's NAME (`eval_script`) -- whose parent is the empty
  /// path, not a directory. Both mean "no importer directory", so both
  /// resolve from the root.
  fn join_relative(&self, base: &str, name: &str) -> PathBuf {
    let base_dir = Path::new(base)
      .parent()
      .filter(|parent| !parent.as_os_str().is_empty())
      .map_or_else(|| self.policy.root.clone(), Path::to_path_buf);
    base_dir.join(name)
  }
}

impl Resolver for FileResolver {
  fn resolve<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    base: &str,
    name: &str,
    attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
  ) -> Result<String> {
    if let Some(found) = super::esm::resolve(ctx, base, name, attributes.as_ref()) {
      return found;
    }
    if !self.policy.files {
      return Err(Error::new_loading_message(
        name,
        "this realm serves no modules from disk",
      ));
    }
    if !(name.starts_with("./") || name.starts_with("../") || name.starts_with('/')) {
      return Err(Error::new_loading_message(
        name,
        "bare module specifiers are not supported; bundle the program instead",
      ));
    }

    let joined = self.join_relative(base, name);
    let resolved = dunce::canonicalize(&joined)
      .map_err(|e| Error::new_loading_message(name, format!("cannot resolve {}: {e}", joined.display())))?;

    if let Some(root) = &self.canonical_root
      && !ferrijs_std::node::require_resolve::is_below(&resolved, root)
    {
      return Err(Error::new_loading_message(
        name,
        format!(
          "module {} is outside the module root {}",
          resolved.display(),
          root.display()
        ),
      ));
    }

    Ok(resolved.to_string_lossy().into_owned())
  }
}

/// Reads a module the [`FileResolver`] resolved.
#[derive(Debug, Clone)]
pub struct FileLoader {
  extensions: Vec<String>,
  #[cfg(feature = "napi")]
  napi_enabled: bool,
}

impl FileLoader {
  #[must_use]
  pub fn new(policy: &ModulePolicy) -> Self {
    Self {
      extensions: policy.extensions.clone(),
      #[cfg(feature = "napi")]
      napi_enabled: true,
    }
  }

  #[cfg(feature = "napi")]
  #[must_use]
  pub fn with_napi(mut self, enabled: bool) -> Self {
    self.napi_enabled = enabled;
    self
  }
}

impl Loader for FileLoader {
  fn load<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    name: &str,
    _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
  ) -> Result<Module<'js, Declared>> {
    if let Some(module) = super::esm::load(ctx, name) {
      return module;
    }
    let path = Path::new(name);
    #[cfg(feature = "napi")]
    if self.napi_enabled && path.extension().and_then(|e| e.to_str()) == Some("node") {
      return ferrijs_napi::declare_addon_module(ctx, name, path);
    }
    let allowed = path
      .extension()
      .and_then(|e| e.to_str())
      .is_some_and(|e| self.extensions.iter().any(|x| x == e));
    if !allowed {
      return Err(Error::new_loading_message(
        name,
        format!("only {} modules are supported", self.extensions.join(" / ")),
      ));
    }

    let source = std::fs::read(path).map_err(|e| Error::new_loading_message(name, e.to_string()))?;
    Module::declare(ctx.clone(), name, source)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn mk_root() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(tmp.path()).expect("canonical");
    (tmp, root)
  }

  fn with_ctx(f: impl FnOnce(Ctx<'_>)) {
    let rt = rquickjs::Runtime::new().expect("runtime");
    let cx = rquickjs::Context::full(&rt).expect("context");
    cx.with(f);
  }

  #[test]
  fn resolver_rejects_bare_specifiers() {
    let (_tmp, root) = mk_root();
    let mut r = FileResolver::new(ModulePolicy::new(root));
    with_ctx(|ctx| {
      let err = r.resolve(&ctx, "", "lodash", None).expect_err("bare specifier");
      assert!(err.to_string().contains("bare module"));
    });
  }

  #[test]
  fn resolver_answers_for_a_relative_import() {
    let (tmp, root) = mk_root();
    std::fs::write(tmp.path().join("helper.js"), b"export const x = 1;").expect("write");
    let mut r = FileResolver::new(ModulePolicy::new(root.clone()));
    with_ctx(|ctx| {
      let resolved = r.resolve(&ctx, "", "./helper.js", None).expect("resolve");
      assert_eq!(PathBuf::from(resolved), root.join("helper.js"));
    });
  }

  /// Unjailed, a relative import that climbs out of the root resolves
  /// like any other path: the root is an anchor, not a boundary.
  #[test]
  fn resolver_follows_a_parent_import_when_unjailed() {
    let (tmp, root) = mk_root();
    let nested = tmp.path().join("specs");
    std::fs::create_dir_all(&nested).expect("mkdir");
    std::fs::write(tmp.path().join("shared.js"), b"export const x = 1;").expect("write");
    let mut r = FileResolver::new(ModulePolicy::new(nested.clone()));
    with_ctx(|ctx| {
      let base = nested.join("a.js").to_string_lossy().into_owned();
      let resolved = r.resolve(&ctx, &base, "../shared.js", None).expect("resolve");
      assert_eq!(PathBuf::from(resolved), root.join("shared.js"));
    });
  }

  #[cfg(unix)]
  #[test]
  fn jail_refuses_parent_absolute_and_symlinked_escapes() {
    let (tmp, root) = mk_root();
    let inside = root.join("inside");
    std::fs::create_dir_all(&inside).expect("mkdir");
    std::fs::write(root.join("outside.js"), b"export const x = 1;").expect("write");
    std::fs::write(inside.join("ok.js"), b"export const x = 1;").expect("write");
    std::os::unix::fs::symlink(root.join("outside.js"), inside.join("link.js")).expect("symlink");
    let mut r = FileResolver::new(ModulePolicy::new(inside.clone()).jailed());
    with_ctx(|ctx| {
      assert!(r.resolve(&ctx, "", "./ok.js", None).is_ok());
      assert!(r.resolve(&ctx, "", "../outside.js", None).is_err());
      assert!(r.resolve(&ctx, "", "./link.js", None).is_err());
      let abs = root.join("outside.js").to_string_lossy().into_owned();
      assert!(r.resolve(&ctx, "", &abs, None).is_err());
    });
    let _ = tmp;
  }

  #[test]
  fn loader_refuses_other_extensions() {
    let (tmp, _root) = mk_root();
    let file = tmp.path().join("data.json");
    std::fs::write(&file, b"{}").expect("write");
    let mut l = FileLoader::new(&ModulePolicy::default());
    with_ctx(|ctx| {
      assert!(l.load(&ctx, &file.to_string_lossy(), None).is_err());
    });
  }
}
