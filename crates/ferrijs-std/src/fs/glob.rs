//! Patterns of paths, as Node's `minimatch` reads them where `fs` takes one:
//! `*`, `?`, `[...]`, `{a,b}`, and `**` for any number of directories.

pub(super) struct Pattern(Vec<Vec<Part>>);

enum Part {
  /// `**`
  Any,
  Named(Vec<Piece>),
}

enum Piece {
  Char(char),
  One,
  Many,
  Class(bool, Vec<(char, char)>),
}

impl Pattern {
  pub fn new(text: &str) -> Self {
    let texts = braces(text);
    Self(texts.iter().map(|text| text.split('/').map(part).collect()).collect())
  }

  pub fn matches(&self, path: &str) -> bool {
    let names: Vec<Vec<char>> = path
      .split(['/', std::path::MAIN_SEPARATOR])
      .map(|name| name.chars().collect())
      .collect();
    self.0.iter().any(|parts| all(parts, &names))
  }

  /// [`Self::matches`], where a pattern without a separator is one of the name
  /// alone: `*.log` matches `inside/one.log`.
  pub fn matches_name(&self, path: &str) -> bool {
    let name = path.rsplit(['/', std::path::MAIN_SEPARATOR]).next().unwrap_or(path);
    let name = [name.chars().collect::<Vec<char>>()];
    self.0.iter().any(|parts| parts.len() == 1 && all(parts, &name)) || self.matches(path)
  }
}

/// `a{x,y}z` is `axz` and `ayz`.
fn braces(text: &str) -> Vec<String> {
  let chars: Vec<char> = text.chars().collect();
  let Some(open) = chars.iter().position(|c| *c == '{') else {
    return vec![text.to_owned()];
  };
  let (mut depth, mut from, mut choices) = (0, open + 1, Vec::new());
  for (at, c) in chars.iter().enumerate().skip(open) {
    match c {
      '{' => depth += 1,
      ',' if depth == 1 => {
        choices.push((from, at));
        from = at + 1;
      },
      '}' => {
        depth -= 1;
        if depth == 0 && !choices.is_empty() {
          choices.push((from, at));
          let of = |from: usize, to: usize| chars[from..to].iter().collect::<String>();
          let (before, after) = (of(0, open), of(at + 1, chars.len()));
          return choices
            .iter()
            .flat_map(|(from, to)| braces(&format!("{before}{}{after}", of(*from, *to))))
            .collect();
        }
        if depth == 0 {
          break;
        }
      },
      _ => {},
    }
  }
  vec![text.to_owned()]
}

fn part(text: &str) -> Part {
  if text == "**" {
    return Part::Any;
  }
  let chars: Vec<char> = text.chars().collect();
  let mut pieces = Vec::new();
  let mut at = 0;
  while at < chars.len() {
    match chars[at] {
      '*' => pieces.push(Piece::Many),
      '?' => pieces.push(Piece::One),
      '\\' if at + 1 < chars.len() => {
        at += 1;
        pieces.push(Piece::Char(chars[at]));
      },
      '[' => match class(&chars[at + 1..]) {
        Some((piece, length)) => {
          pieces.push(piece);
          at += length;
        },
        None => pieces.push(Piece::Char('[')),
      },
      c => pieces.push(Piece::Char(c)),
    }
    at += 1;
  }
  Part::Named(pieces)
}

fn class(chars: &[char]) -> Option<(Piece, usize)> {
  let not = matches!(chars.first(), Some('!' | '^'));
  let start = usize::from(not);
  let end = chars.iter().skip(start + 1).position(|c| *c == ']')? + start + 1;
  let (mut ranges, mut at) = (Vec::new(), start);
  while at < end {
    if at + 2 < end && chars[at + 1] == '-' {
      ranges.push((chars[at], chars[at + 2]));
      at += 3;
    } else {
      ranges.push((chars[at], chars[at]));
      at += 1;
    }
  }
  Some((Piece::Class(not, ranges), end + 1))
}

fn all(parts: &[Part], names: &[Vec<char>]) -> bool {
  match (parts, names) {
    ([], []) => true,
    ([Part::Any], _) => names.iter().all(|name| name.first() != Some(&'.')),
    ([Part::Any, rest @ ..], _) => {
      let hidden = names.first().is_some_and(|name| name.first() == Some(&'.'));
      all(rest, names) || (!names.is_empty() && !hidden && all(parts, &names[1..]))
    },
    ([Part::Named(pieces), rest @ ..], [name, names @ ..]) => {
      // What is hidden is only matched by a dot.
      let hidden = name.first() == Some(&'.') && !matches!(pieces.first(), Some(Piece::Char('.')));
      !hidden && one(pieces, name) && all(rest, names)
    },
    _ => false,
  }
}

/// Without going back further than the last `*`, so a pattern cannot make this
/// take long.
fn one(pieces: &[Piece], name: &[char]) -> bool {
  let (mut piece, mut at, mut star) = (0, 0, None);
  while at < name.len() {
    let c = name[at];
    let fits = match pieces.get(piece) {
      Some(Piece::Many) => {
        star = Some((piece, at));
        piece += 1;
        continue;
      },
      Some(Piece::One) => true,
      Some(Piece::Char(wanted)) => *wanted == c,
      Some(Piece::Class(not, ranges)) => ranges.iter().any(|(from, to)| (*from..=*to).contains(&c)) != *not,
      None => false,
    };
    if fits {
      piece += 1;
      at += 1;
    } else if let Some((from, reached)) = star {
      piece = from + 1;
      at = reached + 1;
      star = Some((from, reached + 1));
    } else {
      return false;
    }
  }
  pieces[piece..].iter().all(|piece| matches!(piece, Piece::Many))
}

#[cfg(test)]
mod tests {
  use super::Pattern;

  #[test]
  fn patterns_match_as_minimatch_has_them() {
    for (pattern, path, matches) in [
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
    ] {
      assert_eq!(Pattern::new(pattern).matches(path), matches, "{pattern} {path}");
    }
    assert!(Pattern::new("*.log").matches_name("inside/a.log"));
    // Exponential for one that goes back on every star.
    assert!(!Pattern::new(&("a*".repeat(60) + "b")).matches(&"a".repeat(2000)));
  }
}
