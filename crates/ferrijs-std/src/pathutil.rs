// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use std::{
  borrow::Cow,
  path::{Component, MAIN_SEPARATOR, MAIN_SEPARATOR_STR, Path, PathBuf},
};

use rquickjs::Result;

#[cfg(windows)]
const DELIMITER: char = ';';
#[cfg(windows)]
pub const CURRENT_DIR_STR: &str = ".\\";

#[cfg(windows)]
const FORWARD_SLASH_STR: &str = "/";

#[cfg(not(windows))]
pub const CURRENT_DIR_STR: &str = "./";

#[cfg(windows)]
use memchr::{memchr, memchr2, memchr2_iter};

#[cfg(windows)]
pub fn replace_backslash(path: impl Into<String>) -> String {
  let mut path = path.into();
  let bytes = unsafe { path.as_bytes_mut() };

  let mut start = 0;
  while let Some(pos) = memchr(b'\\', &bytes[start..]) {
    bytes[start + pos] = b'/';
    start += pos + 1;
  }
  path
}

#[cfg(windows)]
fn find_next_separator(s: &str) -> Option<usize> {
  memchr2(b'\\', b'/', s.as_bytes())
}

#[cfg(not(windows))]
fn find_next_separator(s: &str) -> Option<usize> {
  s.find(MAIN_SEPARATOR)
}

#[cfg(windows)]
fn find_last_sep(path: &str) -> Option<usize> {
  memchr2_iter(b'\\', b'/', path.as_bytes()).next_back()
}

#[cfg(not(windows))]
fn find_last_sep(path: &str) -> Option<usize> {
  path.rfind(MAIN_SEPARATOR)
}

#[cfg(windows)]
fn is_sep(c: u8) -> bool {
  c == b'/' || c == b'\\'
}

#[cfg(windows)]
fn is_drive_letter(c: u8) -> bool {
  c.is_ascii_alphabetic()
}

#[cfg(windows)]
fn parse_unc_root(bytes: &[u8], len: usize) -> Option<(usize, usize)> {
  let mut j = 2;
  // Skip server name
  while j < len && !is_sep(bytes[j]) {
    j += 1;
  }
  if j >= len || j == 2 {
    return None;
  }
  // Skip separators
  while j < len && is_sep(bytes[j]) {
    j += 1;
  }
  if j >= len {
    return None;
  }
  let share_start = j;
  // Skip share name
  while j < len && !is_sep(bytes[j]) {
    j += 1;
  }
  if j == share_start {
    return None;
  }
  if j == len {
    return None;
  } // UNC root only - caller handles this
  Some((j + 1, j + 1))
}

pub fn resolve_path<S, I>(parts: I) -> Result<String>
where
  S: AsRef<str>,
  I: IntoIterator<Item = S>,
{
  resolve_path_with_separator(parts, false)
}

pub fn resolve_path_with_separator<S, I>(parts: I, force_posix_sep: bool) -> Result<String>
where
  S: AsRef<str>,
  I: IntoIterator<Item = S>,
{
  let cwd = std::env::current_dir()?;

  let mut result = cwd.to_string_lossy().into_owned();
  //add MAIN_SEPARATOR if we're not on already MAIN_SEPARATOR
  if !result.ends_with(MAIN_SEPARATOR) {
    result.push(MAIN_SEPARATOR);
  }
  #[cfg(windows)]
  {
    if force_posix_sep {
      result = result.replace(MAIN_SEPARATOR, FORWARD_SLASH_STR);
    }
  }
  Ok(join_resolve_path(parts, true, result, cwd, force_posix_sep))
}

fn join_resolve_path<S, I>(parts: I, resolve: bool, mut result: String, cwd: PathBuf, force_posix_sep: bool) -> String
where
  S: AsRef<str>,
  I: IntoIterator<Item = S>,
{
  let (sep, sep_str) = if force_posix_sep {
    ('/', "/")
  } else {
    (MAIN_SEPARATOR, MAIN_SEPARATOR_STR)
  };

  let mut resolve_cow: Cow<'_, str>;
  let mut empty = true;
  let mut prefix_len = 0;

  let mut index_stack = Vec::with_capacity(16);

  // Remove the trailing sep: /a/b// -> /a/b
  if ends_with_sep(&result) && result.len() > 1 {
    result.truncate(result.len() - 1);
  }

  for part in parts {
    let mut part_ref: &str = part.as_ref();
    let mut start = 0;
    if resolve {
      if cfg!(not(windows)) {
        if part_ref.starts_with(MAIN_SEPARATOR) {
          empty = false;
          result = MAIN_SEPARATOR.into();
          start = 1;
        }
      } else {
        let starts_with_sep = starts_with_sep(part_ref);
        if starts_with_sep {
          let (prefix, _) = get_path_prefix(&cwd);
          prefix_len = prefix.len();
          result = prefix;
          empty = false;
          result.push(sep);
        } else {
          let path_buf: PathBuf = PathBuf::from(part_ref);
          if path_buf.is_absolute() {
            empty = false;
            let (prefix, mut components) = get_path_prefix(&path_buf);
            if !prefix.is_empty() {
              components.next(); //consume prefix
            }
            prefix_len = prefix.len();
            result = prefix;
            result.push(sep);
            resolve_cow = components
              .map(|comp| comp.as_os_str().to_str().unwrap_or_default()) // Convert each component to &str
              .collect::<Vec<&str>>() // Collect into a vector of &str
              .join(sep_str)
              .into();
            part_ref = resolve_cow.as_ref();
          }
        }
      }
    } else if starts_with_sep(part_ref) && empty {
      empty = false;
      result.push(sep);
      start = 1;
    }

    while start < part_ref.len() {
      let end = find_next_separator(&part_ref[start..]).map_or(part_ref.len(), |i| i + start);
      match &part_ref[start..end] {
        ".." => {
          if let Some(last_index) = index_stack.pop() {
            result.truncate(last_index);
          } else if empty && let Some(last_index) = find_last_sep(&result) {
            result.truncate(last_index);
          }
        },
        "" | "." => {
          //ignore
        },
        sub_part => {
          let len = result.len();
          if !result.ends_with(sep) && !result.is_empty() {
            result.push(sep);
          }
          result.push_str(sub_part);
          result.push(sep);
          index_stack.push(len);
        },
      }
      start = end + 1;
    }
  }

  if result.len() > prefix_len + 1 && ends_with_sep(&result) {
    result.truncate(result.len() - 1);
  }

  result
}

fn get_path_prefix(cwd: &Path) -> (String, std::iter::Peekable<std::path::Components<'_>>) {
  let mut components = cwd.components().peekable();

  let prefix = if let Some(Component::Prefix(prefix)) = components.peek() {
    prefix.as_os_str().to_string_lossy().into_owned()
  } else {
    String::new()
  };

  (prefix, components)
}

#[allow(dead_code)] //used by windows
fn starts_with_sep(path: &str) -> bool {
  matches!(path.as_bytes().first().unwrap_or(&0), b'/' | b'\\')
}

#[cfg(windows)]
pub fn ends_with_sep(path: &str) -> bool {
  matches!(path.as_bytes().last().unwrap_or(&0), b'/' | b'\\')
}

#[cfg(not(windows))]
#[must_use]
pub fn ends_with_sep(path: &str) -> bool {
  path.ends_with(MAIN_SEPARATOR)
}

#[cfg(windows)]
pub fn is_absolute(path: &str) -> bool {
  starts_with_sep(path) || PathBuf::from(path).is_absolute()
}

#[cfg(test)]
mod tests {
  use std::sync::Mutex;

  static THREAD_LOCK: LazyLock<Mutex<()>> = LazyLock::new(Mutex::default);

  use std::sync::LazyLock;

  use super::*;

  #[test]
  fn test_resolve_path() {
    let _shared = THREAD_LOCK.lock().unwrap();
    let prefix = if cfg!(windows) {
      if let Some(Component::Prefix(prefix)) = std::env::current_dir().unwrap().components().next() {
        prefix.as_os_str().to_string_lossy().into_owned()
      } else {
        String::new()
      }
    } else {
      String::new()
    };

    assert_eq!(
      resolve_path(["", "foo/bar"].iter()).unwrap(),
      std::env::current_dir()
        .unwrap()
        .join("foo/bar".replace('/', MAIN_SEPARATOR_STR))
        .to_string_lossy()
        .to_string()
    );

    // Standard cases
    assert_eq!(resolve_path(["/"].iter()).unwrap(), prefix.clone() + MAIN_SEPARATOR_STR);

    // Standard cases
    assert_eq!(
      resolve_path(["/foo/bar", "../baz"].iter()).unwrap(),
      prefix.clone() + &"/foo/baz".replace('/', MAIN_SEPARATOR_STR)
    );
    assert_eq!(
      resolve_path(["/foo/bar", "./baz"].iter()).unwrap(),
      prefix.clone() + &"/foo/bar/baz".replace('/', MAIN_SEPARATOR_STR)
    );
    assert_eq!(
      resolve_path(["foo/bar", "/baz"].iter()).unwrap(),
      prefix.clone() + &"/baz".replace('/', MAIN_SEPARATOR_STR)
    );

    // Complex cases
    assert_eq!(
      resolve_path(["/foo", "bar", ".", "baz"].iter()).unwrap(),
      prefix.clone() + &"/foo/bar/baz".replace('/', MAIN_SEPARATOR_STR)
    ); // Current dir in middle
    assert_eq!(
      resolve_path(["/foo", "bar", "..", "baz"].iter()).unwrap(),
      prefix.clone() + &"/foo/baz".replace('/', MAIN_SEPARATOR_STR)
    ); // Parent dir in middle
    assert_eq!(
      resolve_path(["/foo", "bar", "../..", "baz"].iter()).unwrap(),
      prefix.clone() + &"/baz".replace('/', MAIN_SEPARATOR_STR)
    ); // Double parent dir
    assert_eq!(
      resolve_path(["/foo", "bar", ".hidden"].iter()).unwrap(),
      prefix.clone() + &"/foo/bar/.hidden".replace('/', MAIN_SEPARATOR_STR)
    ); // Hidden file
    assert_eq!(
      resolve_path(["/foo", ".", "bar", "."].iter()).unwrap(),
      prefix.clone() + &"/foo/bar".replace('/', MAIN_SEPARATOR_STR)
    ); // Multiple current dirs
    assert_eq!(
      resolve_path(["/foo", "..", "..", "bar"].iter()).unwrap(),
      prefix.clone() + &"/bar".replace('/', MAIN_SEPARATOR_STR)
    ); // Multiple parent dirs
    assert_eq!(
      resolve_path(["/foo/bar", "/..", "baz"].iter()).unwrap(),
      prefix.clone() + &"/baz".replace('/', MAIN_SEPARATOR_STR)
    ); // Parent dir with absolute path

    assert_eq!(
      resolve_path(["../foo"].iter()).unwrap(),
      std::env::current_dir()
        .unwrap()
        .parent()
        .unwrap()
        .join("foo".replace('/', MAIN_SEPARATOR_STR))
        .to_string_lossy()
        .to_string()
    ); // Start with ..

    assert_eq!(resolve_path(["../".repeat(32)].iter()).unwrap(), prefix.clone()); // Many ..
  }
}
