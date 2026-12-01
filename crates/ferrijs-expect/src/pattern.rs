//! JavaScript `RegExp` patterns matched from Rust, and the string-or-regex
//! expectation the text matchers take.

use std::fmt;

/// A pattern the `regex` crate refused, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternError(pub String);

impl fmt::Display for PatternError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.0)
  }
}

impl std::error::Error for PatternError {}

/// A string or a regular expression, the `string | RegExp` union the
/// text matchers take.
///
/// * `StringOrRegex::from("foo")`: a literal string.
/// * `StringOrRegex::regex("foo\\d+", "i")`: an `ECMAScript` source and flags,
///   which is what a JS `RegExp` hands over.
/// * `StringOrRegex::from(regex::Regex::new("^/todos$")?)`: a Rust regex; a
///   leading inline flag group such as `(?i)` becomes the JS flag and
///   `(?P<name>` becomes `(?<name>`.
#[derive(Debug, Clone)]
pub enum StringOrRegex {
  String(String),
  Regex { source: String, flags: String },
}

impl StringOrRegex {
  /// Return the literal string if this is a `String` variant. Used by
  /// backends that only accept a literal (no regex support).
  #[must_use]
  pub fn as_str(&self) -> Option<&str> {
    match self {
      Self::String(s) => Some(s),
      Self::Regex { .. } => None,
    }
  }

  /// Convenience — construct the regex variant from source + flags.
  #[must_use]
  pub fn regex(source: impl Into<String>, flags: impl Into<String>) -> Self {
    Self::Regex {
      source: source.into(),
      flags: flags.into(),
    }
  }

  /// The regex variant compiled for Rust-side matching.
  ///
  /// `None` for the string variant.
  ///
  /// # Errors
  ///
  /// [`PatternError`] when the pattern uses a
  /// JavaScript-only feature (lookaround, backreferences).
  #[must_use]
  pub fn compile(&self) -> Option<Result<regex::Regex, PatternError>> {
    match self {
      Self::String(_) => None,
      Self::Regex { source, flags } => Some(compile_for_match(source, flags)),
    }
  }

  /// Rust-side match: exact equality for a string, `test` for a regex. A
  /// pattern Rust cannot compile matches nothing.
  #[must_use]
  pub fn matches(&self, actual: &str) -> bool {
    match self {
      Self::String(expected) => actual == expected,
      Self::Regex { .. } => self.compile().is_some_and(|re| re.is_ok_and(|re| re.is_match(actual))),
    }
  }

  /// [`Self::matches`] with Playwright's `ignoreCase` semantics: strings
  /// compare case-folded, regexes are re-evaluated with the `i` flag.
  #[must_use]
  pub fn matches_with(&self, actual: &str, ignore_case: bool) -> bool {
    if !ignore_case {
      return self.matches(actual);
    }
    match self {
      Self::String(expected) => actual.to_lowercase() == expected.to_lowercase(),
      Self::Regex { source, flags } => {
        let flags = if flags.contains('i') {
          flags.clone()
        } else {
          format!("{flags}i")
        };
        compile_for_match(source, &flags).is_ok_and(|re| re.is_match(actual))
      },
    }
  }

  /// Playwright's `ExpectedTextMatcher.matches` with
  /// `normalizeWhiteSpace: true`: a string expectation compares
  /// normalized against normalized, a regex is tested against the raw
  /// text.
  #[must_use]
  pub fn matches_normalized(&self, actual: &str, ignore_case: bool, substring: bool) -> bool {
    match self {
      Self::String(expected) => {
        let (mut exp, mut act) = (normalize_white_space(expected), normalize_white_space(actual));
        if ignore_case {
          exp = exp.to_lowercase();
          act = act.to_lowercase();
        }
        if substring { act.contains(&exp) } else { act == exp }
      },
      Self::Regex { .. } => self.matches_with(actual, ignore_case),
    }
  }

  /// `"text"` for a string, `/source/flags` for a regex.
  #[must_use]
  pub fn description(&self) -> String {
    self.to_string()
  }
}

impl std::fmt::Display for StringOrRegex {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::String(s) => write!(f, "\"{s}\""),
      Self::Regex { source, flags } => write!(f, "/{source}/{flags}"),
    }
  }
}

/// Rust-side compile for matching: the flags that change nothing about
/// whether a string matches (`y`, `d`) are dropped rather than refused.
fn compile_for_match(source: &str, flags: &str) -> Result<regex::Regex, PatternError> {
  let flags: String = flags
    .chars()
    .filter(|c| matches!(c, 'i' | 'm' | 's' | 'g' | 'u'))
    .collect();
  compile_js_regex(source, &flags)
}

/// Playwright's `normalizeWhiteSpace` (`isomorphic/stringUtils.ts`):
/// drop zero-width spaces and soft hyphens, trim, then collapse every
/// whitespace run to a single space.
#[must_use]
pub fn normalize_white_space(text: &str) -> String {
  let stripped: String = text.chars().filter(|c| *c != '\u{200b}' && *c != '\u{ad}').collect();
  stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Split a Rust regex source into an `ECMAScript` source and flags: a
/// leading inline flag group made only of `i`, `m` and `s` becomes the
/// flags, and Python-style named groups become JS named groups.
fn rust_regex_to_js(source: &str) -> (String, String) {
  let mut body = source;
  let mut flags = String::new();
  if let Some(rest) = source.strip_prefix("(?")
    && let Some((group, after)) = rest.split_once(')')
    && !group.is_empty()
    && group.chars().all(|c| matches!(c, 'i' | 'm' | 's'))
  {
    flags = group.to_string();
    body = after;
  }
  (body.replace("(?P<", "(?<"), flags)
}

impl From<regex::Regex> for StringOrRegex {
  fn from(re: regex::Regex) -> Self {
    Self::from(&re)
  }
}

impl From<&regex::Regex> for StringOrRegex {
  fn from(re: &regex::Regex) -> Self {
    let (source, flags) = rust_regex_to_js(re.as_str());
    Self::Regex { source, flags }
  }
}

impl From<&String> for StringOrRegex {
  fn from(s: &String) -> Self {
    Self::String(s.clone())
  }
}

impl From<&str> for StringOrRegex {
  fn from(s: &str) -> Self {
    Self::String(s.to_string())
  }
}

impl From<String> for StringOrRegex {
  fn from(s: String) -> Self {
    Self::String(s)
  }
}

/// A JS `RegExp` source in the `regex` crate's syntax. JS (Annex B) reads
/// a brace that opens no `{n}`, `{n,}` or `{n,m}` quantifier as a literal,
/// so `/{}/` matches the two characters; the `regex` crate rejects it.
#[must_use]
pub fn js_regex_source(source: &str) -> std::borrow::Cow<'_, str> {
  if !source.contains(['{', '}']) {
    return std::borrow::Cow::Borrowed(source);
  }
  let chars: Vec<char> = source.chars().collect();
  let mut out = String::with_capacity(source.len() + 4);
  let mut in_class = false;
  let mut i = 0;
  while i < chars.len() {
    let c = chars[i];
    match c {
      '\\' => {
        out.push(c);
        if let Some(&next) = chars.get(i + 1) {
          out.push(next);
          i += 1;
        }
      },
      '[' if !in_class => {
        in_class = true;
        out.push(c);
      },
      ']' if in_class => {
        in_class = false;
        out.push(c);
      },
      '{' if !in_class => match quantifier_len(&chars[i..]) {
        Some(len) => {
          out.extend(&chars[i..i + len]);
          i += len - 1;
        },
        None => out.push_str("\\{"),
      },
      '}' if !in_class => out.push_str("\\}"),
      _ => out.push(c),
    }
    i += 1;
  }
  std::borrow::Cow::Owned(out)
}

/// Length of the `{n}` / `{n,}` / `{n,m}` quantifier `chars` starts with.
fn quantifier_len(chars: &[char]) -> Option<usize> {
  let mut i = 1;
  let digits = |i: &mut usize| {
    let start = *i;
    while chars.get(*i).is_some_and(char::is_ascii_digit) {
      *i += 1;
    }
    *i > start
  };
  if !digits(&mut i) {
    return None;
  }
  if chars.get(i) == Some(&',') {
    i += 1;
    digits(&mut i);
  }
  (chars.get(i) == Some(&'}')).then_some(i + 1)
}

/// Compile a JS `RegExp` source/flags pair into a [`regex::Regex`].
///
/// JS flags are translated to `regex` crate inline flags at the front of
/// the pattern. `i`, `m`, `s` are honored; `g` (global) has no meaning
/// for the `regex` crate (it does not track match position across calls)
/// and `u` (unicode) is on by default — both are silently dropped. `y`
/// (sticky) has no equivalent and `d` (hasIndices) does not affect match
/// semantics; unknown flags yield a [`PatternError`] so a
/// typo on the TS side surfaces instead of being silently ignored.
///
/// # Errors
///
/// Returns [`PatternError`] for unknown flags or when the
/// resulting regex fails to compile.
pub fn compile_js_regex(source: &str, flags: &str) -> Result<regex::Regex, PatternError> {
  use std::borrow::Borrow;
  use std::cell::RefCell;
  use std::collections::HashMap;
  use std::hash::{Hash, Hasher};

  const MAX_CACHED_REGEXES: usize = 256;

  #[derive(Eq)]
  struct OwnedKey(String, String);

  trait KeyPair {
    fn parts(&self) -> (&str, &str);
  }

  impl KeyPair for OwnedKey {
    fn parts(&self) -> (&str, &str) {
      (&self.0, &self.1)
    }
  }

  impl KeyPair for (&str, &str) {
    fn parts(&self) -> (&str, &str) {
      (self.0, self.1)
    }
  }

  impl<'a> Borrow<dyn KeyPair + 'a> for OwnedKey {
    fn borrow(&self) -> &(dyn KeyPair + 'a) {
      self
    }
  }

  impl PartialEq for dyn KeyPair + '_ {
    fn eq(&self, other: &Self) -> bool {
      self.parts() == other.parts()
    }
  }

  impl Eq for dyn KeyPair + '_ {}

  impl PartialEq for OwnedKey {
    fn eq(&self, other: &Self) -> bool {
      self.parts() == other.parts()
    }
  }

  impl Hash for dyn KeyPair + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
      self.parts().hash(state);
    }
  }

  impl Hash for OwnedKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
      self.parts().hash(state);
    }
  }

  thread_local! {
    static CACHE: RefCell<HashMap<OwnedKey, regex::Regex>> = RefCell::new(HashMap::new());
  }

  if let Some(re) = CACHE.with(|c| {
    let lookup: &dyn KeyPair = &(source, flags);
    c.borrow().get(lookup).cloned()
  }) {
    return Ok(re);
  }

  let mut inline_flags = String::new();
  for c in flags.chars() {
    match c {
      'i' | 'm' | 's' => inline_flags.push(c),
      'g' | 'u' => {},
      other => {
        return Err(PatternError(format!(
          "unsupported JS regex flag {other:?} (supported: i, m, s, g, u)"
        )));
      },
    }
  }
  let translated = js_regex_source(source);
  let pattern = if inline_flags.is_empty() {
    translated.into_owned()
  } else {
    format!("(?{inline_flags}){translated}")
  };
  let re = regex::Regex::new(&pattern).map_err(|e| PatternError(format!("regex {source:?} failed to compile: {e}")))?;

  CACHE.with(|c| {
    let mut map = c.borrow_mut();
    if map.len() >= MAX_CACHED_REGEXES {
      map.clear();
    }
    map.insert(OwnedKey(source.to_string(), flags.to_string()), re.clone());
  });
  Ok(re)
}
