//! What is written out before a pattern is read: `{a,b}` and `{1..9}`.

use super::Wrong;

/// The most that braces may come to. Whatever is beyond is left out.
const MOST: usize = 100_000;
/// The same in bytes, since each is as long as the pattern.
const ROOM: usize = 16 << 20;
/// How deep anything may be nested.
pub(super) const DEEPEST: usize = 256;

/// `a{x,y}z` is `axz` and `ayz`.
pub(super) fn braces(text: &str) -> Result<Vec<String>, Wrong> {
  if !text.contains('{') {
    return Ok(vec![text.to_owned()]);
  }
  let mut depth = 0_usize;
  for byte in text.bytes() {
    match byte {
      b'{' => depth += 1,
      b'}' => depth = depth.saturating_sub(1),
      _ => {},
    }
    if depth > DEEPEST {
      return Err(Wrong::Deep);
    }
  }
  let (mut done, mut room) = (Vec::new(), ROOM);
  // The next one last, with how much of it is known to have none to write out.
  let mut waiting = vec![(text.to_owned(), 0)];
  while let Some((text, from)) = waiting.pop() {
    let Some((open, close, choices)) = first(&text, from, MOST - done.len()) else {
      done.push(text);
      if done.len() == MOST {
        break;
      }
      continue;
    };
    let (before, after) = (&text[..open], &text[close + 1..]);
    let mut written = Vec::new();
    for choice in choices {
      let length = before.len() + choice.len() + after.len();
      if room < length {
        break;
      }
      room -= length;
      written.push((format!("{before}{choice}{after}"), open));
    }
    waiting.extend(written.into_iter().rev());
  }
  Ok(done)
}

/// The first pair of braces with something to choose from.
fn first(text: &str, from: usize, most: usize) -> Option<(usize, usize, Vec<String>)> {
  let bytes = text.as_bytes();
  let mut open = from;
  loop {
    open += bytes.get(open..)?.iter().position(|byte| *byte == b'{')?;
    let Some((close, commas)) = closed(bytes, open) else {
      open += 1;
      continue;
    };
    // Which is a shell's variable.
    if open > 0 && bytes[open - 1] == b'$' {
      open = close + 1;
      continue;
    }
    if !commas.is_empty() {
      let ends = commas.iter().copied().chain([close]);
      let starts = [open].into_iter().chain(commas.iter().copied());
      let choices = starts.zip(ends).map(|(start, end)| text[start + 1..end].to_owned());
      return Some((open, close, choices.collect()));
    }
    if let Some(range) = range(&text[open + 1..close], most) {
      return Some((open, close, range));
    }
    open += 1;
  }
}

/// Where the braces that open at `open` are closed, and the commas between.
fn closed(bytes: &[u8], open: usize) -> Option<(usize, Vec<usize>)> {
  let (mut depth, mut commas) = (0_usize, Vec::new());
  for (at, byte) in bytes.iter().enumerate().skip(open) {
    match byte {
      b'{' => depth += 1,
      b',' if depth == 1 => commas.push(at),
      b'}' => {
        depth -= 1;
        if depth == 0 {
          return Some((at, commas));
        }
      },
      _ => {},
    }
  }
  None
}

/// `1..9`, `a..e`, and either with a step after another `..`.
fn range(text: &str, most: usize) -> Option<Vec<String>> {
  let parts: Vec<&str> = text.split("..").collect();
  let (from, to, step) = match parts[..] {
    [from, to] => (from, to, 1),
    [from, to, step] => (from, to, step.parse::<i64>().ok()?.unsigned_abs().max(1)),
    _ => return None,
  };
  let letter = |text: &str| {
    let byte = *text.as_bytes().first()?;
    (text.len() == 1 && byte.is_ascii_alphabetic()).then_some(i64::from(byte))
  };
  let numbers = || Some((from.parse::<i64>().ok()?, to.parse::<i64>().ok()?));
  let (start, end, is_text) = match (letter(from), letter(to)) {
    (Some(start), Some(end)) => (start, end, true),
    _ => numbers().map(|(start, end)| (start, end, false))?,
  };
  let is_padded = |text: &str| {
    let digits = text.trim_start_matches('-');
    digits.len() > 1 && digits.starts_with('0')
  };
  let width = if !is_text && (is_padded(from) || is_padded(to)) {
    from.len().max(to.len())
  } else {
    0
  };
  let count = start.abs_diff(end) / step + 1;
  let step = i64::try_from(step).unwrap_or(i64::MAX);
  let step = if start > end { -step } else { step };
  let one = |at: u64| {
    let value = start + i64::try_from(at).unwrap_or(0) * step;
    match u8::try_from(value) {
      Ok(byte) if is_text => char::from(byte).to_string(),
      _ => format!("{value:0width$}"),
    }
  };
  Some((0..count).take(most).map(one).collect())
}
