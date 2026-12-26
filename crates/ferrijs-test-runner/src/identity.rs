//! Machine-independent test identity.
//!
//! A test's file arrives relative to the process working directory, which
//! is a fact about one invocation, not about the suite: two CI machines, or
//! one machine started from a subdirectory, would hash the same test to two
//! different ids and shard it differently. Identity is therefore computed
//! from the file relative to the config root (Playwright's `configDir`),
//! which is the same wherever the suite is checked out.

use std::path::{Component, Path, PathBuf};

use crate::config::TestConfig;

/// The directory ids are relative to: the directory of the config file the
/// run resolved from, or the working directory when there is none.
#[must_use]
pub fn root(config: &TestConfig) -> PathBuf {
  config
    .config_dir
    .clone()
    .or_else(|| std::env::current_dir().ok())
    .unwrap_or_else(|| PathBuf::from("."))
}

/// `path` in the form a prefix comparison can trust.
///
/// Canonical when the path exists, so a symlinked temp directory (`/var` vs
/// `/private/var`) resolves the same way on both sides; otherwise absolute
/// and lexically normalized, since a `..` kept verbatim is under no prefix.
#[must_use]
pub fn comparable_path(path: &Path) -> PathBuf {
  if let Ok(real) = std::fs::canonicalize(path) {
    return real;
  }
  let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
  normalize_path(&absolute)
}

/// [`comparable_path`] for many files, which are in fewer folders: where a folder really is
/// takes the system a look at each part of its path.
#[derive(Default)]
pub(crate) struct ComparablePaths {
  folders: rustc_hash::FxHashMap<PathBuf, Option<PathBuf>>,
}

impl ComparablePaths {
  pub(crate) fn of(&mut self, path: &Path) -> PathBuf {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
      return comparable_path(path);
    };
    if !self.folders.contains_key(folder) {
      let shown = if folder.as_os_str().is_empty() {
        Path::new(".")
      } else {
        folder
      };
      self
        .folders
        .insert(folder.to_path_buf(), std::fs::canonicalize(shown).ok());
    }
    let found = self
      .folders
      .get(folder)
      .and_then(Option::as_ref)
      .map(|real| real.join(name));
    // A link leads elsewhere, and what is not there is no more than its text.
    let is_itself = |file: &PathBuf| std::fs::symlink_metadata(file).is_ok_and(|file| !file.is_symlink());
    found.filter(is_itself).unwrap_or_else(|| comparable_path(path))
  }
}

/// `file` relative to `root` (already a [`comparable_path`]), with `/`
/// separators on every platform. A file outside the root climbs out of it
/// with `..`, which is still the same string on every machine that checks
/// the two out side by side.
#[must_use]
pub fn relative_to(root: &Path, file: &str) -> String {
  below(root, &comparable_path(Path::new(file)))
}

/// [`relative_to`] for a file that is a [`comparable_path`] already.
pub(crate) fn below(root: &Path, file: &Path) -> String {
  let root: Vec<Component<'_>> = root.components().collect();
  let target: Vec<Component<'_>> = file.components().collect();
  let common = root.iter().zip(&target).take_while(|(a, b)| a == b).count();
  if common == 0 {
    return slashes(file);
  }
  let mut parts: Vec<String> = std::iter::repeat_n("..".to_string(), root.len() - common).collect();
  parts.extend(
    target[common..]
      .iter()
      .map(|component| component.as_os_str().to_string_lossy().into_owned()),
  );
  parts.join("/")
}

/// `path` with `/` separators. Joining components would put a separator
/// after the root (`//repo`) and, on Windows, between the drive and the
/// root (`C:/\\repo`), so the separators are swapped in place instead.
fn slashes(path: &Path) -> String {
  let text = path.to_string_lossy();
  if std::path::MAIN_SEPARATOR == '/' {
    text.into_owned()
  } else {
    text.replace(std::path::MAIN_SEPARATOR, "/")
  }
}

/// Lowercase hex SHA-1 of `bytes`, the digest test and file ids are
/// built from.
#[must_use]
pub fn sha1_hex(bytes: &[u8]) -> String {
  use sha1::{Digest, Sha1};
  const DIGITS: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
  ];
  let mut out = String::with_capacity(40);
  for byte in Sha1::digest(bytes) {
    out.push(DIGITS[usize::from(byte >> 4)]);
    out.push(DIGITS[usize::from(byte & 15)]);
  }
  out
}

/// The current time as ISO-8601 UTC with millisecond precision.
#[must_use]
pub fn now_iso8601() -> String {
  let now = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .unwrap_or_default();
  epoch_ms_to_iso8601(i64::try_from(now.as_millis()).unwrap_or(i64::MAX))
}

/// Milliseconds since the Unix epoch as ISO-8601 UTC with millisecond
/// precision (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
#[must_use]
pub fn epoch_ms_to_iso8601(total_ms: i64) -> String {
  let secs = total_ms.div_euclid(1000);
  let ms = total_ms.rem_euclid(1000);
  let days = secs.div_euclid(86_400);
  let tod = secs.rem_euclid(86_400);
  let (hour, minute, second) = (tod / 3600, (tod % 3600) / 60, tod % 60);
  let (year, month, day) = civil_from_days(days);
  format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z")
}

/// Howard Hinnant's `civil_from_days`: a day count since the Unix epoch
/// as a `(year, month, day)` Gregorian date.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
  let z = z + 719_468;
  let era = z.div_euclid(146_097);
  let doe = z.rem_euclid(146_097);
  let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
  let y = yoe + era * 400;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
  let mp = (5 * doy + 2) / 153;
  let d = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
  let m = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
  (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `path` with `.` and `..` resolved lexically. A `..` that would climb
/// past the root is dropped, as the OS drops it (`/..` is `/`).
#[must_use]
pub fn normalize_path(path: &Path) -> PathBuf {
  let mut out = PathBuf::new();
  let mut rooted = false;
  for component in path.components() {
    match component {
      std::path::Component::CurDir => {},
      std::path::Component::ParentDir => {
        if !out.pop() && !rooted {
          out.push("..");
        }
      },
      other => {
        rooted |= matches!(other, std::path::Component::RootDir | std::path::Component::Prefix(_));
        out.push(other.as_os_str());
      },
    }
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::model::{TestId, TestPlan, TestSuite};

  fn plan_with(file: &str) -> TestPlan {
    TestPlan {
      suites: vec![TestSuite {
        name: "suite".into(),
        file: file.into(),
        tests: vec![crate::model::TestCase::new(
          TestId {
            file: file.into(),
            suite: Some(format!("{file}::suite")),
            name: "works".into(),
            line: Some(3),
            ..TestId::default()
          },
          |_| async { Ok(()) },
        )],
        annotations: Vec::new(),
        scope: std::sync::Arc::default(),
        remote: None,
      }],
      total_tests: 1,
      ..TestPlan::default()
    }
  }

  fn id_of(plan: &TestPlan) -> String {
    plan.suites[0].tests[0].id.stable_id("chromium")
  }

  #[test]
  fn a_file_under_the_root_is_relative_with_forward_slashes() {
    let root = comparable_path(Path::new("/repo"));
    assert_eq!(relative_to(&root, "/repo/tests/a.spec.ts"), "tests/a.spec.ts");
  }

  #[test]
  fn a_file_beside_the_root_climbs_out_of_it() {
    let root = comparable_path(Path::new("/repo/config"));
    assert_eq!(relative_to(&root, "/repo/tests/a.spec.ts"), "../tests/a.spec.ts");
  }

  #[test]
  fn the_id_is_the_same_from_any_working_directory() {
    // The same spec seen from the repository root and from a subdirectory:
    // the working-directory paths differ, the anchored ids must not.
    let root = std::env::temp_dir().join(format!("ferri-identity-{}", std::process::id()));
    std::fs::create_dir_all(root.join("tests")).expect("dir");
    std::fs::write(root.join("tests/a.spec.ts"), "").expect("spec");
    let root = comparable_path(&root);

    let mut from_root = plan_with(&root.join("tests/a.spec.ts").display().to_string());
    from_root.anchor(&root);
    let other_cwd = root.join("tests").join("..").join("tests").join("a.spec.ts");
    let mut from_sub = plan_with(&other_cwd.display().to_string());
    from_sub.anchor(&root);

    assert_eq!(
      from_root.suites[0].tests[0].id.root_path.as_deref(),
      Some("tests/a.spec.ts")
    );
    assert_eq!(id_of(&from_root), id_of(&from_sub));

    // A checkout somewhere else entirely gives the same id too.
    let elsewhere = std::env::temp_dir().join(format!("ferri-identity-b-{}", std::process::id()));
    std::fs::create_dir_all(elsewhere.join("tests")).expect("dir");
    std::fs::write(elsewhere.join("tests/a.spec.ts"), "").expect("spec");
    let elsewhere = comparable_path(&elsewhere);
    let mut moved = plan_with(&elsewhere.join("tests/a.spec.ts").display().to_string());
    moved.anchor(&elsewhere);
    assert_eq!(id_of(&from_root), id_of(&moved));

    std::fs::remove_dir_all(&root).expect("remove the test directory");
    std::fs::remove_dir_all(&elsewhere).expect("remove the test directory");
  }

  #[test]
  fn many_paths_are_what_each_is_alone() {
    let root = tempfile::tempdir().expect("tempdir");
    let at = |name: &str| root.path().join(name);
    std::fs::create_dir_all(at("real/deep")).expect("dir");
    for file in ["real/a.ts", "real/deep/b.ts"] {
      std::fs::write(at(file), "").expect("file");
    }
    #[cfg(unix)]
    {
      std::os::unix::fs::symlink(at("real"), at("folder")).expect("link");
      std::os::unix::fs::symlink(at("real/a.ts"), at("real/deep/link.ts")).expect("link");
    }
    let mut paths = ComparablePaths::default();
    for name in [
      "real/a.ts",
      "real/./a.ts",
      "real/deep/b.ts",
      "real/deep/../a.ts",
      "real/deep/..",
      "folder/a.ts",
      "folder/deep/b.ts",
      "real/deep/link.ts",
      "real/nobody.ts",
      "nowhere/x.ts",
    ] {
      let path = at(name);
      assert_eq!(paths.of(&path), comparable_path(&path), "{name}");
      assert_eq!(paths.of(&path), comparable_path(&path), "{name}, again");
    }
    for name in [
      "Cargo.toml",
      "src/lib.rs",
      "./src/lib.rs",
      "../nobody.rs",
      ".",
      "..",
      "/",
      "",
    ] {
      assert_eq!(paths.of(Path::new(name)), comparable_path(Path::new(name)), "{name:?}");
    }
  }

  #[test]
  fn an_unanchored_id_still_hashes_its_file() {
    let plan = plan_with("tests/a.spec.ts");
    let mut anchored = plan.clone();
    anchored.suites[0].tests[0].id.root_path = Some("tests/a.spec.ts".into());
    assert_eq!(id_of(&plan), id_of(&anchored));
  }
}
