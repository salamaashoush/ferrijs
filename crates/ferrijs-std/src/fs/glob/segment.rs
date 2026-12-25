//! What a pattern has between two separators.

use std::cell::Cell;

use super::Wrong;
use super::parse::DEEPEST;

#[derive(Clone)]
pub(super) enum Segment {
  /// Nothing but what it says.
  Plain(Vec<char>),
  Pieces(Vec<Piece>),
}

#[derive(Clone)]
pub(super) enum Piece {
  Char(char),
  One,
  Many,
  Class(bool, Vec<Item>),
  Group(Times, Vec<Vec<Piece>>),
}

/// `?(...)`, `*(...)`, `+(...)`, `@(...)` and `!(...)`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Times {
  Maybe,
  Any,
  Some,
  Once,
  Not,
}

#[derive(Clone)]
pub(super) enum Item {
  Range(char, char),
  Known(Is),
}

/// Where what is magic does not tell cases apart, as its file systems do not.
const FOLDS: bool = cfg!(any(target_os = "macos", windows));

/// The most that one name may take, for a pattern that goes over it again and
/// again. One that takes more does not match.
const EFFORT: usize = 1 << 21;

impl Segment {
  pub fn new(text: &str) -> Result<Self, Wrong> {
    let chars: Vec<char> = text.chars().collect();
    if !chars.iter().any(|c| matches!(c, '*' | '?' | '[' | '(')) {
      return Ok(Self::Plain(chars));
    }
    let opened = chars
      .windows(2)
      .filter(|pair| pair[1] == '(' && times(pair[0]).is_some());
    if opened.count() > DEEPEST && nesting(&chars) > DEEPEST {
      return Err(Wrong::Deep);
    }
    let pieces = pieces(&chars);
    // A class of one is how something magic is written as itself.
    let plain = |piece: &Piece| match piece {
      Piece::Char(c) => Some(*c),
      Piece::Class(false, items) => match items[..] {
        [Item::Range(from, to)] if from == to => Some(from),
        _ => None,
      },
      _ => None,
    };
    if let Some(chars) = pieces.iter().map(plain).collect() {
      return Ok(Self::Plain(chars));
    }
    Ok(Self::Pieces(pieces))
  }

  /// What it is, if it is one name only.
  pub fn plain(&self) -> Option<String> {
    match self {
      Self::Plain(chars) => Some(chars.iter().collect()),
      Self::Pieces(_) => None,
    }
  }

  /// Whether it is this name. What it only names is the same in another case, if it
  /// `folds` and the file system does.
  pub fn matches(&self, name: &[char], folds: bool) -> bool {
    let same = |(one, other): (&char, &char)| one == other || (FOLDS && folds && folded(*one) == folded(*other));
    let pieces = match self {
      Self::Plain(chars) => return chars.len() == name.len() && chars.iter().zip(name).all(same),
      Self::Pieces(pieces) => pieces,
    };
    match name.first() {
      None if !matches!(pieces.first(), Some(Piece::Group(..))) => return false,
      // What is hidden is only matched by a dot.
      Some('.') if !begins_with_dot(pieces) || name == ['.'] || name == ['.', '.'] => return false,
      _ => {},
    }
    let has_groups = pieces.iter().any(|piece| matches!(piece, Piece::Group(..)));
    if !has_groups {
      return simple(pieces, name);
    }
    let effort = Cell::new(EFFORT);
    let run = Run { name, effort: &effort };
    run.reaches_end(pieces, None, 0) && effort.get() > 0
  }
}

fn times(c: char) -> Option<Times> {
  Some(match c {
    '?' => Times::Maybe,
    '*' => Times::Any,
    '+' => Times::Some,
    '@' => Times::Once,
    '!' => Times::Not,
    _ => return None,
  })
}

/// How deep the groups are nested.
fn nesting(chars: &[char]) -> usize {
  let (mut depth, mut most) = (0_usize, 0);
  for (at, c) in chars.iter().enumerate() {
    match c {
      '(' if at > 0 && times(chars[at - 1]).is_some() => depth += 1,
      ')' => depth = depth.saturating_sub(1),
      _ => {},
    }
    most = most.max(depth);
  }
  most
}

fn pieces(chars: &[char]) -> Vec<Piece> {
  let mut pieces = Vec::new();
  let mut at = 0;
  while at < chars.len() {
    let c = chars[at];
    if let Some(times) = times(c)
      && chars.get(at + 1) == Some(&'(')
      && let Some((end, bars)) = group(chars, at + 1)
    {
      let ends = bars.iter().copied().chain([end]);
      let starts = [at + 1].into_iter().chain(bars.iter().copied());
      let choices = starts
        .zip(ends)
        .map(|(start, end)| self::pieces(&chars[start + 1..end]));
      pieces.push(Piece::Group(times, choices.collect()));
      at = end + 1;
      continue;
    }
    match c {
      '*' if matches!(pieces.last(), Some(Piece::Many)) => {},
      '*' => pieces.push(Piece::Many),
      '?' => pieces.push(Piece::One),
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
  pieces
}

/// Where the group that opens at `open` ends, and the bars between its choices.
fn group(chars: &[char], open: usize) -> Option<(usize, Vec<usize>)> {
  let (mut depth, mut bars, mut at) = (0_usize, Vec::new(), open);
  while at < chars.len() {
    match chars[at] {
      '(' if at == open || times(chars[at - 1]).is_some() => depth += 1,
      ')' => {
        depth -= 1;
        if depth == 0 {
          return Some((at, bars));
        }
      },
      '|' if depth == 1 => bars.push(at),
      '[' => at += class(&chars[at + 1..]).map_or(0, |(_, length)| length),
      _ => {},
    }
    at += 1;
  }
  None
}

/// Whether a character is of some kind.
type Is = fn(char) -> bool;

const KNOWN: &[(&str, Is)] = &[
  ("alnum", char::is_alphanumeric),
  ("alpha", char::is_alphabetic),
  ("ascii", |c| c.is_ascii()),
  ("blank", |c| {
    c == '\t' || (c.is_whitespace() && !matches!(c, '\n'..='\r' | '\u{85}' | '\u{2028}' | '\u{2029}'))
  }),
  ("cntrl", char::is_control),
  ("digit", char::is_numeric),
  ("graph", |c| !c.is_whitespace() && !c.is_control()),
  ("lower", char::is_lowercase),
  ("print", |c| !c.is_control()),
  ("punct", |c| {
    c.is_ascii_punctuation() || (!c.is_ascii() && !c.is_alphanumeric() && !c.is_whitespace() && !c.is_control())
  }),
  ("space", char::is_whitespace),
  ("upper", char::is_uppercase),
  ("word", |c| c.is_alphanumeric() || c == '_'),
  ("xdigit", |c| c.is_ascii_hexdigit()),
];

/// `[...]` after its bracket, and how long it is.
fn class(chars: &[char]) -> Option<(Piece, usize)> {
  let not = matches!(chars.first(), Some('!' | '^'));
  let start = usize::from(not);
  let (mut items, mut at) = (Vec::new(), start);
  loop {
    let c = *chars.get(at)?;
    if c == ']' && at > start {
      break;
    }
    if let Some((known, length)) = known(&chars[at..]) {
      items.push(Item::Known(known));
      at += length;
      continue;
    }
    let is_range = chars.get(at + 1) == Some(&'-') && chars.get(at + 2).is_some_and(|to| *to != ']');
    if !is_range {
      items.push(Item::Range(c, c));
      at += 1;
      continue;
    }
    if known(&chars[at + 2..]).is_some() {
      // From something to a kind of them is nothing, and all after it is lost.
      return Some((Piece::Class(false, Vec::new()), chars.len()));
    }
    if c <= chars[at + 2] {
      items.push(Item::Range(c, chars[at + 2]));
    }
    at += 3;
  }
  Some((Piece::Class(not, items), at + 1))
}

/// `[:alpha:]` and the rest, within a class.
fn known(chars: &[char]) -> Option<(Is, usize)> {
  if chars.get(..2) != Some(&['[', ':']) {
    return None;
  }
  let length = chars.iter().take(12).position(|c| *c == ']')?;
  let name: String = chars.get(2..length.checked_sub(1)?)?.iter().collect();
  if chars[length - 1] != ':' {
    return None;
  }
  let (_, is) = KNOWN.iter().find(|(known, _)| *known == name)?;
  Some((*is, length + 1))
}

fn begins_with_dot(pieces: &[Piece]) -> bool {
  match pieces.first() {
    Some(Piece::Char('.')) => true,
    Some(Piece::Class(false, items)) => items.iter().any(|item| matches!(item, Item::Range('.', '.'))),
    Some(Piece::Group(Times::Not, _)) | None => false,
    Some(Piece::Group(times, choices)) => {
      let may_be_nothing = matches!(times, Times::Any | Times::Maybe) || choices.iter().any(Vec::is_empty);
      choices.iter().any(|choice| begins_with_dot(choice)) || (may_be_nothing && begins_with_dot(&pieces[1..]))
    },
    _ => false,
  }
}

impl Piece {
  /// Whether it is this one character. Not to be asked of what may be several.
  fn is(&self, c: char) -> bool {
    match self {
      Self::Char(wanted) => *wanted == c || (FOLDS && folded(*wanted) == folded(c)),
      Self::One => true,
      Self::Class(not, items) => {
        let has = |c: char| {
          items.iter().any(|item| match item {
            Item::Range(from, to) => (*from..=*to).contains(&c),
            Item::Known(is) => is(c),
          })
        };
        !items.is_empty() && (has(c) || (FOLDS && (has(folded(c)) || has(raised(c))))) != *not
      },
      Self::Many | Self::Group(..) => false,
    }
  }
}

fn folded(c: char) -> char {
  let mut lower = c.to_lowercase();
  lower.next().filter(|_| lower.next().is_none()).unwrap_or(c)
}

fn raised(c: char) -> char {
  let mut upper = c.to_uppercase();
  upper.next().filter(|_| upper.next().is_none()).unwrap_or(c)
}

/// Without going back further than the last `*`, so a pattern cannot make this
/// take long.
fn simple(pieces: &[Piece], name: &[char]) -> bool {
  let (mut piece, mut at, mut star) = (0, 0, None);
  while at < name.len() {
    if let Some(Piece::Many) = pieces.get(piece) {
      star = Some((piece, at));
      piece += 1;
    } else if pieces.get(piece).is_some_and(|piece| piece.is(name[at])) {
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

/// A pattern with groups, followed through every way there is at once: what is kept
/// is how much of the name may have been matched.
struct Run<'a> {
  name: &'a [char],
  /// What may still be spent.
  effort: &'a Cell<usize>,
}

/// What comes after the group that is looked at.
struct After<'a> {
  pieces: &'a [Piece],
  then: Option<&'a After<'a>>,
}

type Reached = Vec<bool>;

impl Run<'_> {
  fn spend(&self) -> bool {
    let left = self.effort.get().saturating_sub(self.name.len() + 1);
    self.effort.set(left);
    left > 0
  }

  fn nowhere(&self) -> Reached {
    vec![false; self.name.len() + 1]
  }

  fn from(&self, at: usize) -> Reached {
    let mut reached = self.nowhere();
    reached[at] = true;
    reached
  }

  fn reaches_end(&self, pieces: &[Piece], after: Option<&After<'_>>, at: usize) -> bool {
    let mut reached = self.follow(pieces, after, self.from(at));
    let mut next = after;
    while let Some(after) = next {
      reached = self.follow(after.pieces, after.then, reached);
      next = after.then;
    }
    reached[self.name.len()]
  }

  fn follow(&self, pieces: &[Piece], after: Option<&After<'_>>, mut reached: Reached) -> Reached {
    let end = self.name.len();
    for (at, piece) in pieces.iter().enumerate() {
      if !self.spend() || !reached.contains(&true) {
        return self.nowhere();
      }
      let after = After {
        pieces: &pieces[at + 1..],
        then: after,
      };
      reached = match piece {
        Piece::Many => {
          let first = reached.iter().position(|is| *is).unwrap_or(end);
          (0..=end).map(|at| at >= first).collect()
        },
        Piece::Group(times, choices) => self.group(*times, choices, &after, reached),
        piece => {
          for at in (0..end).rev() {
            reached[at + 1] = reached[at] && piece.is(self.name[at]);
          }
          reached[0] = false;
          reached
        },
      };
    }
    reached
  }

  fn group(&self, times: Times, choices: &[Vec<Piece>], after: &After<'_>, reached: Reached) -> Reached {
    let once = |reached: &Reached| {
      let mut all = self.nowhere();
      for choice in choices {
        let one = self.follow(choice, Some(after), reached.clone());
        all.iter_mut().zip(one).for_each(|(all, one)| *all |= one);
      }
      all
    };
    match times {
      Times::Once => once(&reached),
      Times::Maybe | Times::Any | Times::Some => {
        let mut all = if times == Times::Some {
          once(&reached)
        } else {
          reached.clone()
        };
        let mut new = if times == Times::Some { all.clone() } else { reached };
        while times != Times::Maybe && new.contains(&true) && self.spend() {
          new = once(&new);
          for (all, new) in all.iter_mut().zip(new.iter_mut()) {
            *new &= !*all;
            *all |= *new;
          }
        }
        if times == Times::Maybe {
          let one = once(&all);
          all.iter_mut().zip(one).for_each(|(all, one)| *all |= one);
        }
        all
      },
      // Anything, unless one of the choices is followed by all that comes after.
      Times::Not => {
        let mut all = self.nowhere();
        for from in 0..=self.name.len() {
          if !reached[from] {
            continue;
          }
          let ends = once(&self.from(from));
          let is_one = (0..ends.len())
            .filter(|end| ends[*end])
            .any(|end| self.reaches_end(after.pieces, after.then, end));
          if !is_one {
            all[from..].fill(true);
            break;
          }
        }
        all
      },
    }
  }
}
