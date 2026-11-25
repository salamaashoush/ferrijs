//! Removing secret values from what a run writes: every known value, and
//! the forms it travels in (percent-encoded in a URL, base64 in a
//! basic-auth header), is replaced by a marker naming the secret.
//!
//! This is an exact-match pass over text. It cannot find a secret the code
//! under test transformed (hashed, split, re-encoded some other way).

use std::borrow::Cow;

use base64::Engine as _;
use serde_json::Value;

/// Values shorter than this are not redacted: replacing every `1` or `ab`
/// in a trace would destroy it and hide nothing.
pub const MIN_SECRET_LEN: usize = 4;

/// The marker written in place of a secret.
#[must_use]
pub fn secret_marker(name: &str) -> String {
  format!("<secret>{name}</secret>")
}

/// Replaces known secret values in text and JSON.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
  /// `(needle, replacement)`, longest needle first so a value that contains
  /// another is replaced whole.
  needles: Vec<(String, String)>,
  /// `(name, value)` as declared, short values included.
  declared: Vec<(String, String)>,
}

impl Redactor {
  /// A redactor for `secrets` (`(name, value)` pairs) that writes
  /// [`secret_marker`] in their place.
  #[must_use]
  pub fn new(secrets: impl IntoIterator<Item = (String, String)>) -> Self {
    Self::with_marker(secrets, secret_marker)
  }

  /// As [`Self::new`], with the replacement text chosen by `marker`.
  #[must_use]
  pub fn with_marker(secrets: impl IntoIterator<Item = (String, String)>, marker: impl Fn(&str) -> String) -> Self {
    let declared: Vec<(String, String)> = secrets.into_iter().filter(|(_, value)| !value.is_empty()).collect();
    let mut needles = Vec::new();
    for (name, value) in &declared {
      if value.len() < MIN_SECRET_LEN {
        continue;
      }
      let replacement = marker(name);
      for form in forms(value) {
        if !needles.iter().any(|(needle, _)| needle == &form) {
          needles.push((form, replacement.clone()));
        }
      }
    }
    needles.sort_by_key(|(needle, _)| std::cmp::Reverse(needle.len()));
    Self { needles, declared }
  }

  /// Whether no secret was declared at all; empty values are not secrets.
  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.declared.is_empty()
  }

  /// The declared name of an exactly-matching secret value.
  #[must_use]
  pub fn name_for(&self, value: &str) -> Option<&str> {
    self
      .declared
      .iter()
      .find(|(_, secret)| secret == value)
      .map(|(name, _)| name.as_str())
  }

  #[must_use]
  pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
    if !self.needles.iter().any(|(needle, _)| text.contains(needle.as_str())) {
      return Cow::Borrowed(text);
    }
    let mut out = text.to_owned();
    for (needle, replacement) in &self.needles {
      if out.contains(needle.as_str()) {
        out = out.replace(needle.as_str(), replacement);
      }
    }
    Cow::Owned(out)
  }

  /// Bytes that may or may not be text, every spelling of a secret replaced
  /// wherever its bytes appear: a body that is not UTF-8 (another charset,
  /// or a binary format carrying text) holds a secret's bytes just the same.
  #[must_use]
  pub fn redact_bytes<'a>(&self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
    if let Ok(text) = std::str::from_utf8(bytes) {
      return match self.redact(text) {
        Cow::Borrowed(_) => Cow::Borrowed(bytes),
        Cow::Owned(text) => Cow::Owned(text.into_bytes()),
      };
    }
    let mut out: Cow<'a, [u8]> = Cow::Borrowed(bytes);
    for (needle, replacement) in &self.needles {
      if let Some(replaced) = replace_bytes(&out, needle.as_bytes(), replacement.as_bytes()) {
        out = Cow::Owned(replaced);
      }
    }
    out
  }

  /// Every string and object key in `value`, in place.
  pub fn redact_json(&self, value: &mut Value) {
    if self.is_empty() {
      return;
    }
    match value {
      Value::String(text) => {
        if let Cow::Owned(redacted) = self.redact(text) {
          *text = redacted;
        }
      },
      Value::Array(items) => items.iter_mut().for_each(|item| self.redact_json(item)),
      Value::Object(map) => {
        let keys: Vec<String> = map.keys().cloned().collect();
        for key in keys {
          let Some(mut child) = map.remove(&key) else { continue };
          self.redact_json(&mut child);
          map.insert(self.redact(&key).into_owned(), child);
        }
      },
      _ => {},
    }
  }
}

/// Bytes left as they are by `encodeURIComponent`, by a form body
/// (`application/x-www-form-urlencoded`, `URLSearchParams`), and by RFC 3986
/// percent-encoding of everything but the unreserved set.
const KEPT: [&[u8]; 3] = [b"-_.!~*'()", b"-_.*", b"-_.~"];

/// The spellings a value travels in: as is; percent-encoded the ways URLs
/// and form bodies carry it, with either case of hex digit and a space as
/// `%20` or `+`; escaped as a JSON string; and base64 in both alphabets
/// (basic auth, data URLs, tokens).
fn forms(value: &str) -> Vec<String> {
  let mut forms = vec![value.to_owned()];
  for kept in KEPT {
    for upper in [true, false] {
      let encoded = percent_encode(value, kept, upper);
      forms.push(encoded.replace("%20", "+"));
      forms.push(encoded);
    }
  }
  if let Ok(quoted) = serde_json::to_string(value) {
    let escaped = quoted
      .strip_prefix('"')
      .and_then(|quoted| quoted.strip_suffix('"'))
      .unwrap_or_default();
    forms.push(escaped.to_owned());
    forms.push(escaped.replace('/', "\\/"));
    let ascii = ascii_json(escaped);
    forms.push(ascii.replace('/', "\\/"));
    forms.push(ascii);
  }
  for engine in [
    &base64::engine::general_purpose::STANDARD,
    &base64::engine::general_purpose::STANDARD_NO_PAD,
    &base64::engine::general_purpose::URL_SAFE,
    &base64::engine::general_purpose::URL_SAFE_NO_PAD,
  ] {
    forms.push(engine.encode(value));
  }
  let mut seen = rustc_hash::FxHashSet::default();
  forms.retain(|form| seen.insert(form.clone()));
  forms
}

fn percent_encode(value: &str, kept: &[u8], upper: bool) -> String {
  use std::fmt::Write as _;
  let mut out = String::with_capacity(value.len());
  for byte in value.bytes() {
    if byte.is_ascii_alphanumeric() || kept.contains(&byte) {
      out.push(char::from(byte));
    } else if upper {
      let _ = write!(out, "%{byte:02X}");
    } else {
      let _ = write!(out, "%{byte:02x}");
    }
  }
  out
}

/// A JSON string body with every character beyond ASCII written as a
/// `\u` escape, as serializers that keep their output ASCII write it.
fn ascii_json(escaped: &str) -> String {
  use std::fmt::Write as _;
  let mut out = String::with_capacity(escaped.len());
  for c in escaped.chars() {
    if c.is_ascii() {
      out.push(c);
    } else {
      let mut units = [0_u16; 2];
      for unit in c.encode_utf16(&mut units) {
        let _ = write!(out, "\\u{unit:04x}");
      }
    }
  }
  out
}

/// `haystack` with every `needle` replaced, or `None` when it holds none.
fn replace_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Option<Vec<u8>> {
  if needle.is_empty() || !haystack.windows(needle.len()).any(|window| window == needle) {
    return None;
  }
  let mut out = Vec::with_capacity(haystack.len());
  let mut at = 0;
  while at < haystack.len() {
    if haystack[at..].starts_with(needle) {
      out.extend_from_slice(replacement);
      at += needle.len();
    } else {
      out.push(haystack[at]);
      at += 1;
    }
  }
  Some(out)
}
