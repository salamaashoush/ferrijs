//! The lines of source around where a test failed.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use crate::model::TestFailure;
use crate::reporter::base::parse_error_location;

const LINES_ABOVE: usize = 2;
const LINES_BELOW: usize = 3;
/// A longer line is generated code, which an excerpt says nothing with.
const LONGEST_LINE: usize = 1000;
const LARGEST_FILE: u64 = 8 << 20;

/// Playwright's code frame: the line that `line` and `column` (both from 1) name, marked, and
/// those around it. `None` where `source` has no such line, or it was not written by hand.
#[must_use]
pub fn code_frame(source: &str, line: usize, column: usize) -> Option<String> {
  let first = line.checked_sub(1)?.saturating_sub(LINES_ABOVE);
  let shown: Vec<&str> = source
    .split('\n')
    .skip(first)
    .take(line + LINES_BELOW - first)
    .map(|text| text.trim_end_matches('\r'))
    .collect();
  let marked = shown.get(line - 1 - first)?;
  if shown.iter().any(|text| text.len() > LONGEST_LINE) {
    return None;
  }
  let width = (first + shown.len()).to_string().len();
  let mut out = String::new();
  for (index, text) in shown.iter().enumerate() {
    let number = first + index + 1;
    let mark = if number == line { '>' } else { ' ' };
    let gap = if text.is_empty() { "" } else { " " };
    let _ = write!(
      out,
      "{}{mark} {number:>width$} |{gap}{text}",
      if index == 0 { "" } else { "\n" }
    );
    if number == line && column > 0 {
      // A tab stays a tab, so that the caret is under its character.
      let before = marked.chars().chain(std::iter::repeat(' ')).take(column - 1);
      let before: String = before.map(|c| if c == '\t' { c } else { ' ' }).collect();
      let _ = write!(out, "\n  {:width$} | {before}^", "");
    }
  }
  Some(out)
}

/// The file read last. The tests of one file mostly come one after the other.
#[derive(Default)]
pub(crate) struct Sources(Mutex<Option<(String, Option<Arc<str>>)>>);

impl Sources {
  /// Give `failure` the excerpt that its stack points at.
  pub fn excerpt(&self, failure: &mut TestFailure) {
    if failure.snippet.is_none()
      && let Some(at) = failure.stack.as_deref().and_then(parse_error_location)
      && at.column < LONGEST_LINE
      && let Some(source) = self.read(&at.file)
    {
      failure.snippet = code_frame(&source, at.line, at.column);
    }
  }

  fn read(&self, file: &str) -> Option<Arc<str>> {
    let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
    match &*last {
      Some((name, source)) if name == file => source.clone(),
      _ => {
        let source = read_source(Path::new(file));
        *last = Some((file.to_owned(), source.clone()));
        source
      },
    }
  }
}

/// A script can put any path into a stack, a device that never ends among them.
fn read_source(path: &Path) -> Option<Arc<str>> {
  let is_script = path.extension().is_some_and(|extension| {
    ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "rs"]
      .iter()
      .any(|known| extension == *known)
  });
  let about = is_script.then(|| std::fs::metadata(path).ok()).flatten()?;
  let is_readable = about.is_file() && about.len() <= LARGEST_FILE;
  is_readable.then(|| std::fs::read_to_string(path).ok())?.map(Arc::from)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_marked_line_has_two_above_and_three_below() {
    let source = "one\ntwo\nthree\n\tfour()\nfive\n\nseven\neight\n";
    assert_eq!(
      code_frame(source, 4, 6).as_deref(),
      Some("  2 | two\n  3 | three\n> 4 | \tfour()\n    | \t    ^\n  5 | five\n  6 |\n  7 | seven")
    );
  }

  #[test]
  fn numbers_line_up_and_a_file_ends() {
    let source = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10";
    assert_eq!(
      code_frame(source, 10, 1).as_deref(),
      Some("   8 | 8\n   9 | 9\n> 10 | 10\n     | ^")
    );
    assert_eq!(code_frame(source, 11, 1), None);
    assert_eq!(code_frame(source, 0, 1), None);
    assert_eq!(code_frame(&"x".repeat(LONGEST_LINE + 1), 1, 1), None);
  }

  #[test]
  fn only_a_source_file_is_read() {
    let dir = tempfile::tempdir().expect("a directory");
    let excerpt = |name: &str| {
      let path = dir.path().join(name);
      std::fs::write(&path, "boom()").expect("written");
      let mut failure = TestFailure::msg("no");
      failure.stack = Some(format!("    at f ({}:1:1)", path.display()));
      Sources::default().excerpt(&mut failure);
      failure.snippet
    };
    assert_eq!(excerpt("a.ts").as_deref(), Some("> 1 | boom()\n    | ^"));
    assert_eq!(excerpt("passwords"), None);
  }
}
