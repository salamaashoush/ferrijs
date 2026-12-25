//! `JSON.parse`, for text that is JSON.

#![allow(unsafe_code)]
// Every value made here has one reference, which goes to the object it is put in, to
// whoever asked for it, or is let go of with the reader. All of it is in one context.

use rquickjs::{Ctx, qjs};

use crate::utils::layout::Layouts;
use crate::utils::raw::{Engine, Own, Stack};
use crate::utils::weight::check_room;

/// The engine is to have a look: it is no JSON, or something that is only its to make or
/// to refuse. Nothing has happened yet that a script could tell.
pub(super) struct Unusual;

type Read<T> = std::result::Result<T, Unusual>;

/// How many names are remembered. Objects in a list mostly have the same few.
const NAMES: usize = 64;

/// A list has to have been this long before it is taken for a long one of objects alike,
/// and this many times as long as they have members: it may end any time.
const ALIKE: usize = 8;
const ALIKE_EACH: usize = 4;

/// So many values can be waiting before the realm's limit is asked for more room.
const UNASKED: usize = 4096;

#[derive(Clone, Copy)]
struct Known {
  start: usize,
  length: usize,
  atom: qjs::JSAtom,
}

pub(super) struct Reader<'a, 'js> {
  ctx: &'a Ctx<'js>,
  raw: *mut qjs::JSContext,
  text: &'a [u8],
  at: usize,
  /// The elements of the arrays that are being read, those of the innermost last.
  waiting: Vec<qjs::JSValue>,
  names: [Known; NAMES],
  stack: Stack<'a>,
  layouts: Layouts,
}

impl Drop for Reader<'_, '_> {
  fn drop(&mut self) {
    for value in self.waiting.drain(..) {
      // SAFETY: a value of ours that nothing took.
      unsafe { qjs::JS_FreeValue(self.raw, value) };
    }
    for known in self.names.iter().filter(|known| known.atom != qjs::JS_ATOM_NULL) {
      // SAFETY: the reference taken when it was made.
      unsafe { qjs::JS_FreeAtom(self.raw, known.atom) };
    }
  }
}

/// Where a string stops being what it says: at its end, an escape or a control
/// character.
fn plain_length(bytes: &[u8]) -> usize {
  const ONES: u64 = 0x0101_0101_0101_0101;
  const TOPS: u64 = 0x8080_8080_8080_8080;
  let has_zero = |word: u64| word.wrapping_sub(ONES) & !word & TOPS;
  let (eights, _) = bytes.as_chunks::<8>();
  let mut at = 0;
  for eight in eights {
    let word = u64::from_ne_bytes(*eight);
    let is_quote = has_zero(word ^ (ONES * u64::from(b'"')));
    let is_escape = has_zero(word ^ (ONES * u64::from(b'\\')));
    let is_control = word.wrapping_sub(ONES * 0x20) & !word & TOPS;
    if is_quote | is_escape | is_control != 0 {
      break;
    }
    at += 8;
  }
  at + bytes[at..]
    .iter()
    .take_while(|byte| !matches!(byte, b'"' | b'\\' | 0..=0x1F))
    .count()
}

impl<'a, 'js> Reader<'a, 'js> {
  pub fn new(ctx: &'a Ctx<'js>, text: &'a str) -> Self {
    let unknown = Known {
      start: 0,
      length: 0,
      atom: qjs::JS_ATOM_NULL,
    };
    Self {
      ctx,
      raw: ctx.as_raw().as_ptr(),
      text: text.as_bytes(),
      at: 0,
      waiting: Vec::new(),
      names: [unknown; NAMES],
      stack: Stack::new(Engine::new(ctx)),
      // SAFETY: the context that this is in, for as long as this is.
      layouts: unsafe { Layouts::new(ctx.as_raw().as_ptr()) },
    }
  }

  pub fn read(mut self) -> Read<Own<'a>> {
    let value = self.value()?;
    let value = Engine::new(self.ctx).plain(value);
    self.space();
    if self.at == self.text.len() {
      Ok(value)
    } else {
      Err(Unusual)
    }
  }

  fn peek(&self) -> u8 {
    self.text.get(self.at).copied().unwrap_or(0)
  }

  fn space(&mut self) {
    while matches!(self.peek(), b' ' | b'\n' | b'\r' | b'\t') {
      self.at += 1;
    }
  }

  fn made(&self, value: qjs::JSValue) -> Read<qjs::JSValue> {
    // SAFETY: only looked at. An exception is left for the engine to run into again.
    if unsafe { qjs::JS_IsException(value) } {
      unsafe { qjs::JS_FreeValue(self.raw, qjs::JS_GetException(self.raw)) };
      return Err(Unusual);
    }
    Ok(value)
  }

  fn wait(&mut self, value: qjs::JSValue) -> Read<()> {
    let length = self.waiting.len();
    if length == self.waiting.capacity() && length >= UNASKED {
      let more = length * 2 * size_of::<qjs::JSValue>();
      if check_room(self.ctx, more).is_err() {
        unsafe {
          qjs::JS_FreeValue(self.raw, value);
          qjs::JS_FreeValue(self.raw, qjs::JS_GetException(self.raw));
        }
        return Err(Unusual);
      }
    }
    self.waiting.push(value);
    Ok(())
  }

  fn value(&mut self) -> Read<qjs::JSValue> {
    self.space();
    match self.peek() {
      b'"' => self.text(),
      b'{' => self.nested(Self::object),
      b'[' => self.nested(Self::array),
      b'-' | b'0'..=b'9' => self.number(),
      b't' => self.word(b"true", qjs::JS_TRUE),
      b'f' => self.word(b"false", qjs::JS_FALSE),
      b'n' => self.word(b"null", qjs::JS_NULL),
      _ => Err(Unusual),
    }
  }

  fn nested(&mut self, body: fn(&mut Self) -> Read<qjs::JSValue>) -> Read<qjs::JSValue> {
    if self.stack.enter().is_err() {
      unsafe { qjs::JS_FreeValue(self.raw, qjs::JS_GetException(self.raw)) };
      return Err(Unusual);
    }
    let value = body(self);
    self.stack.leave();
    value
  }

  fn word(&mut self, word: &[u8], value: qjs::JSValue) -> Read<qjs::JSValue> {
    if !self.text[self.at..].starts_with(word) {
      return Err(Unusual);
    }
    self.at += word.len();
    Ok(value)
  }

  fn array(&mut self) -> Read<qjs::JSValue> {
    self.at += 1;
    let start = self.waiting.len();
    let begin = self.at;
    self.space();
    if self.peek() == b']' {
      self.at += 1;
    } else {
      loop {
        self.space();
        let is_object = self.peek() == b'{';
        let value = self.value()?;
        self.wait(value)?;
        let count = self.waiting.len() - start;
        if is_object && count >= ALIKE && count.is_power_of_two() {
          self.hold_layout(value, count, begin);
        }
        self.space();
        self.at += 1;
        match self.text.get(self.at - 1) {
          Some(b',') => {},
          Some(b']') => break,
          _ => return Err(Unusual),
        }
      }
    }
    let elements = &self.waiting[start..];
    let count = i32::try_from(elements.len()).map_err(|_| Unusual)?;
    // SAFETY: the engine takes the references of the elements, also when it fails, so
    // they are no longer waiting.
    let array = unsafe {
      let array = qjs::JS_NewArrayFrom(self.raw, count, elements.as_ptr());
      self.waiting.set_len(start);
      array
    };
    self.made(array)
  }

  /// Hold the layout of an object just read, for others like it. `seen` of them came since
  /// `begin`, which tells how many the rest of the text has room for.
  fn hold_layout(&mut self, object: qjs::JSValue, seen: usize, begin: usize) {
    let left = (self.text.len() - self.at) / ((self.at - begin) / seen).max(1);
    if left < ALIKE {
      return;
    }
    let mut table = std::ptr::null_mut();
    let mut count = 0;
    let flags = qjs::JS_GPN_STRING_MASK.cast_signed();
    // SAFETY: a live object, of which the engine says the names and how many there are.
    // They are freed once the layout has them.
    unsafe {
      if qjs::JS_GetOwnPropertyNames(self.raw, &raw mut table, &raw mut count, object, flags) < 0 {
        qjs::JS_FreeValue(self.raw, qjs::JS_GetException(self.raw));
        return;
      }
      let members = count as usize;
      if seen >= members * ALIKE_EACH && self.layouts.pays(members, left) {
        let names: Vec<_> = (0..members).map(|index| (*table.add(index)).atom).collect();
        self.layouts.hold(&names);
      }
      qjs::JS_FreePropertyEnum(self.raw, table, count);
    }
  }

  fn object(&mut self) -> Read<qjs::JSValue> {
    self.at += 1;
    let object = self.made(unsafe { qjs::JS_NewObject(self.raw) })?;
    // Should the rest be unusual, it goes with those that wait.
    self.wait(object)?;
    self.space();
    if self.peek() == b'}' {
      self.at += 1;
    } else {
      loop {
        self.space();
        let name = self.name()?;
        let is_put = self.member().map(|value| {
          let flags = qjs::JS_PROP_C_W_E.cast_signed();
          // SAFETY: the engine takes the reference of the value.
          unsafe { qjs::JS_DefinePropertyValue(self.raw, object, name, value, flags) }
        });
        unsafe { qjs::JS_FreeAtom(self.raw, name) };
        if is_put? < 0 {
          self.made(qjs::JS_EXCEPTION)?;
        }
        self.space();
        self.at += 1;
        match self.text.get(self.at - 1) {
          Some(b',') => {},
          Some(b'}') => break,
          _ => return Err(Unusual),
        }
      }
    }
    self.waiting.pop().ok_or(Unusual)
  }

  /// What comes after a name.
  fn member(&mut self) -> Read<qjs::JSValue> {
    self.space();
    if self.peek() != b':' {
      return Err(Unusual);
    }
    self.at += 1;
    self.value()
  }

  /// The name of a member, for the caller to let go of.
  fn name(&mut self) -> Read<qjs::JSAtom> {
    if self.peek() != b'"' {
      return Err(Unusual);
    }
    let start = self.at + 1;
    let length = plain_length(&self.text[start..]);
    if self.text.get(start + length) != Some(&b'"') {
      let name = self.escaped()?;
      return self.atom(name.as_bytes());
    }
    self.at = start + length + 1;
    let name = &self.text[start..start + length];
    let ends = name.first().zip(name.last()).map_or(0, |(first, last)| {
      usize::from(*first) * 31 + usize::from(*last) * 7 + usize::from(name[length / 2])
    });
    let place = (ends + length) % NAMES;
    let known = self.names[place];
    if known.atom != qjs::JS_ATOM_NULL && self.text[known.start..known.start + known.length] == *name {
      return Ok(unsafe { qjs::JS_DupAtom(self.raw, known.atom) });
    }
    let atom = self.atom(name)?;
    self.names[place] = Known {
      start,
      length,
      atom: unsafe { qjs::JS_DupAtom(self.raw, atom) },
    };
    if known.atom != qjs::JS_ATOM_NULL {
      unsafe { qjs::JS_FreeAtom(self.raw, known.atom) };
    }
    Ok(atom)
  }

  fn atom(&self, name: &[u8]) -> Read<qjs::JSAtom> {
    // SAFETY: the bytes are read for the call.
    let atom = unsafe { qjs::JS_NewAtomLen(self.raw, name.as_ptr().cast(), name.len() as _) };
    if atom == qjs::JS_ATOM_NULL {
      self.made(qjs::JS_EXCEPTION)?;
    }
    Ok(atom)
  }

  fn text(&mut self) -> Read<qjs::JSValue> {
    let start = self.at + 1;
    let length = plain_length(&self.text[start..]);
    let escaped;
    let text = if self.text.get(start + length) == Some(&b'"') {
      self.at = start + length + 1;
      &self.text[start..start + length]
    } else {
      escaped = self.escaped()?;
      escaped.as_bytes()
    };
    // SAFETY: the bytes are read for the call.
    self.made(unsafe { qjs::JS_NewStringLen(self.raw, text.as_ptr().cast(), text.len() as _) })
  }

  /// A string with escapes in it, from its first quote on.
  fn escaped(&mut self) -> Read<String> {
    self.at += 1;
    let mut out = Vec::new();
    loop {
      let length = plain_length(&self.text[self.at..]);
      out.extend_from_slice(&self.text[self.at..self.at + length]);
      self.at += length + 1;
      match self.text.get(self.at - 1) {
        Some(b'"') => return String::from_utf8(out).map_err(|_| Unusual),
        Some(b'\\') => {},
        _ => return Err(Unusual),
      }
      self.at += 1;
      let byte = match self.text.get(self.at - 1) {
        Some(byte @ (b'"' | b'\\' | b'/')) => *byte,
        Some(b'b') => 8,
        Some(b'f') => 12,
        Some(b'n') => b'\n',
        Some(b'r') => b'\r',
        Some(b't') => b'\t',
        Some(b'u') => {
          let char = self.character()?;
          out.extend_from_slice(char.encode_utf8(&mut [0; 4]).as_bytes());
          continue;
        },
        _ => return Err(Unusual),
      };
      out.push(byte);
    }
  }

  /// What `\u` spells, of which the digits are next. Half a character is unusual.
  fn character(&mut self) -> Read<char> {
    let first = self.unit()?;
    if !(0xD800..0xDC00).contains(&first) {
      return char::from_u32(first).ok_or(Unusual);
    }
    if !self.text[self.at..].starts_with(b"\\u") {
      return Err(Unusual);
    }
    self.at += 2;
    let second = self.unit()?;
    if !(0xDC00..0xE000).contains(&second) {
      return Err(Unusual);
    }
    char::from_u32(0x1_0000 + ((first - 0xD800) << 10) + (second - 0xDC00)).ok_or(Unusual)
  }

  fn unit(&mut self) -> Read<u32> {
    let digits = self.text.get(self.at..self.at + 4).ok_or(Unusual)?;
    self.at += 4;
    digits.iter().try_fold(0, |unit, digit| {
      let digit = char::from(*digit).to_digit(16).ok_or(Unusual)?;
      Ok(unit * 16 + digit)
    })
  }

  fn digits(&mut self) -> usize {
    let start = self.at;
    while self.peek().is_ascii_digit() {
      self.at += 1;
    }
    self.at - start
  }

  fn number(&mut self) -> Read<qjs::JSValue> {
    let start = self.at;
    let is_negative = self.peek() == b'-';
    self.at += usize::from(is_negative);
    let is_zero = self.peek() == b'0';
    let whole = self.digits();
    if whole == 0 || (is_zero && whole > 1) {
      return Err(Unusual);
    }
    let mut is_whole = true;
    if self.peek() == b'.' {
      is_whole = false;
      self.at += 1;
      if self.digits() == 0 {
        return Err(Unusual);
      }
    }
    if matches!(self.peek(), b'e' | b'E') {
      is_whole = false;
      self.at += 1;
      self.at += usize::from(matches!(self.peek(), b'+' | b'-'));
      if self.digits() == 0 {
        return Err(Unusual);
      }
    }
    let text = &self.text[start..self.at];
    // Up to here a whole number is exact, whichever way it is added up.
    if is_whole && whole <= 15 && !(is_zero && is_negative) {
      let digits = &text[usize::from(is_negative)..];
      let number = digits
        .iter()
        .fold(0i64, |sum, digit| sum * 10 + i64::from(digit - b'0'));
      let number = if is_negative { -number } else { number };
      return Ok(match i32::try_from(number) {
        Ok(number) => Engine::new(self.ctx).int(number).into_raw(),
        #[allow(clippy::cast_precision_loss)] // 15 digits are exact.
        Err(_) => unsafe { qjs::JS_NewNumber(self.raw, number as f64) },
      });
    }
    // SAFETY: ASCII, as was just seen.
    let text = unsafe { std::str::from_utf8_unchecked(text) };
    let number: f64 = text.parse().map_err(|_| Unusual)?;
    Ok(unsafe { qjs::JS_NewNumber(self.raw, number) })
  }
}
