//! Patterns of paths, as Node reads them: `*`, `?`, `[...]`, `@(a|b)` and its
//! kin, `{a,b}`, and `**` for any number of directories.

mod parse;
mod segment;
pub(super) mod walk;

use segment::Segment;

/// The longest pattern there may be, in the units of a script's strings.
const LONGEST: usize = 64 << 10;

pub(crate) struct Pattern(Vec<Parts>);

/// One of what a pattern with braces comes to.
#[derive(Clone)]
struct Parts {
  parts: Vec<Part>,
  /// Whether it begins at the root.
  absolute: bool,
  /// Whether it ends in a separator, as one of a directory does.
  directory: bool,
}

#[derive(Clone)]
enum Part {
  /// `**`
  Any,
  /// `..`, where what is before it is not known.
  Up,
  Named(Segment),
}

/// Why something is no pattern.
pub(crate) enum Wrong {
  Long,
  Deep,
}

impl Wrong {
  pub fn message(&self) -> &'static str {
    match self {
      Self::Long => "pattern is too long",
      Self::Deep => "pattern nests too deeply",
    }
  }
}

/// How a path is cut into names.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Separators {
  Slash,
  /// The other one as well, as Windows has them.
  Both,
}

impl Separators {
  pub const HERE: Self = if cfg!(windows) { Self::Both } else { Self::Slash };

  fn cut(self, path: &str) -> Vec<&str> {
    match self {
      Self::Slash => path.split('/').collect(),
      Self::Both => path.split(['/', '\\']).collect(),
    }
  }
}

impl Pattern {
  pub fn new(text: &str) -> Result<Self, Wrong> {
    if text.len() > LONGEST && text.encode_utf16().count() > LONGEST {
      return Err(Wrong::Long);
    }
    let texts = parse::braces(text)?;
    let all = texts.iter().map(|text| Parts::new(text)).collect::<Result<_, _>>()?;
    Ok(Self(all))
  }

  pub fn matches(&self, path: &str, separators: Separators) -> bool {
    let names = names(path, separators);
    let is_directory = path.len() > 1
      && path.ends_with(if separators == Separators::Both {
        &['/', '\\'][..]
      } else {
        &['/']
      });
    self.0.iter().any(|parts| parts.matches(&names, is_directory, false))
  }

  /// [`Self::matches`], where a pattern without a separator is one of the name
  /// alone: `*.log` matches `inside/one.log`.
  #[cfg(any(feature = "watch", test))]
  pub fn matches_name(&self, path: &str) -> bool {
    let names = names(path, Separators::HERE);
    let name = &names[names.len() - 1..];
    let is_name = |parts: &Parts| !parts.absolute && parts.parts.len() == 1;
    let by_name = |parts: &&Parts| is_name(parts) && parts.matches(name, false, false);
    self.0.iter().any(|parts| by_name(&parts)) || self.0.iter().any(|parts| parts.matches(&names, false, false))
  }
}

/// The names in a path. What is between two separators is nothing, and what is after
/// the last is not looked at.
fn names(path: &str, separators: Separators) -> Vec<Vec<char>> {
  let cut = separators.cut(path);
  let last = cut.len() - 1;
  let is_name = |(at, name): &(usize, &str)| *at == 0 || !name.is_empty();
  let mut names: Vec<Vec<char>> = cut
    .into_iter()
    .enumerate()
    .filter(is_name)
    .map(|(_, name)| name.chars().collect())
    .collect();
  if last > 0 && names.len() == 1 && names[0].is_empty() {
    // The root.
    names.push(Vec::new());
  }
  names
}

impl Parts {
  fn new(text: &str) -> Result<Self, Wrong> {
    let cut = Separators::Both.cut(text);
    let absolute = cut.len() > 1 && cut[0].is_empty();
    let last = cut.len() - 1;
    let directory = last > 0 && cut[last].is_empty();
    let mut parts: Vec<Part> = Vec::new();
    for (at, name) in cut.iter().enumerate() {
      let is_skipped = (*name == "." && cut.len() > 1) || (name.is_empty() && last > 0);
      if is_skipped || (*name == "**" && matches!(parts.last(), Some(Part::Any))) {
        continue;
      }
      parts.push(match *name {
        "**" => Part::Any,
        ".." if matches!(parts.last(), Some(Part::Named(_))) => {
          parts.pop();
          continue;
        },
        ".." => Part::Up,
        name => Part::Named(Segment::new(name)?),
      });
      debug_assert!(at <= last);
    }
    Ok(Self {
      parts,
      absolute,
      directory,
    })
  }

  /// Whether it is these names. One that ends in `**` is also `itself`, the
  /// directory, where that is asked for.
  fn matches(&self, names: &[Vec<char>], itself: bool, folds: bool) -> bool {
    let is_absolute = names.len() > 1 && names[0].is_empty();
    if is_absolute != self.absolute || (self.directory && !folds) {
      return false;
    }
    let names = &names[usize::from(is_absolute)..];
    let count = names.len();
    // How many of the names may have been matched so far.
    let mut reached = vec![false; count + 1];
    reached[0] = true;
    for (at, part) in self.parts.iter().enumerate() {
      match part {
        Part::Any => {
          let is_last = at + 1 == self.parts.len();
          let mut next = vec![false; count + 1];
          for from in (0..=count).filter(|from| reached[*from]) {
            next[from] |= !is_last || itself;
            for to in from..count {
              if names[to].is_empty() || (names[to][0] == '.' && names[to].len() > 1) {
                break;
              }
              if std::mem::replace(&mut next[to + 1], true) {
                break;
              }
            }
          }
          reached = next;
        },
        part => {
          let fits = |name: &[char]| match part {
            Part::Named(segment) => segment.matches(name, folds),
            _ => *name == ['.', '.'],
          };
          for to in (0..count).rev() {
            reached[to + 1] = reached[to] && fits(&names[to]);
          }
          reached[0] = false;
        },
      }
    }
    reached[count]
  }
}

#[cfg(test)]
mod tests {
  use super::{Pattern, Separators};

  fn matches(pattern: &str, path: &str) -> bool {
    Pattern::new(pattern).is_ok_and(|pattern| pattern.matches(path, Separators::Slash))
  }

  #[test]
  fn patterns_match_as_minimatch_has_them() {
    for (pattern, path, expected) in [
      ("*.log", "a.log", true),
      ("*.log", "b/a.log", false),
      ("**/*.log", "b/c/a.log", true),
      ("**/*.log", "a.log", true),
      ("**/node_modules/**", "x/node_modules/y/z", true),
      ("a/**/z", "a/z", true),
      ("a?c", "abc", true),
      ("[a-c]x", "bx", true),
      ("[!a-c]x", "bx", false),
      ("*.{js,ts}", "a.ts", true),
      ("*.{js,ts}", "a.rs", false),
      ("*", ".hidden", false),
      (".*", ".hidden", true),
      ("a*b*c", "aXbYbZc", true),
      ("a*b*d", "aXbYbZc", false),
      ("*.!(js)", "a.ts", true),
      ("*.!(js)", "a.js", false),
      ("+(a|b)c", "abac", true),
      ("a{1..3}", "a2", true),
    ] {
      assert_eq!(matches(pattern, path), expected, "{pattern} {path}");
    }
    assert!(Pattern::new("*.log").is_ok_and(|pattern| pattern.matches_name("inside/a.log")));
  }

  #[test]
  fn a_pattern_cannot_take_long() {
    let name = "a".repeat(2000);
    assert!(!matches(&("a*".repeat(60) + "b"), &name));
    assert!(!matches(&("**/a/".repeat(60) + "b"), &"a/".repeat(2000)));
    assert!(!matches(&("!(a)".repeat(60) + "b"), &name));
    assert!(!matches(&("*(a|a)".repeat(60) + "b"), &name));
    assert!(!matches(&"{a,b}".repeat(60), &name));
    assert!(!matches("{1..2000000000}", &name));
  }
}
