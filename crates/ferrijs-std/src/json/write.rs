//! `JSON.stringify`, for objects and lists as scripts write them.
//!
//! It goes the way of the specification step by step, as getters and `toJSON` can tell.
//! What is neither a plain object nor an array (a boxed number, a date, a proxy, a
//! `BigInt`) the engine writes, each by itself.

#![allow(unsafe_code)]
// Values that are only looked at are alive for the call, being held by what they were
// read from or by this. All of it is in one context.

use std::io::Write as _;

use rquickjs::{Ctx, Error, Function, Object, Result, Value, qjs};

use crate::utils::literal::literal;
use crate::utils::raw::{Engine, Id, Own, Ref, Stack};
use crate::utils::weight::check_room;

const NAMES: usize = 64;

/// What is written without asking the realm for room.
const UNASKED: usize = 64 * 1024;

/// The engine's longest string.
const LONGEST: usize = (1 << 30) - 1;

/// A name as it stands before its value, colon included.
struct Known {
  atom: qjs::JSAtom,
  text: Vec<u8>,
}

/// Where a value is, which `toJSON` is told and the engine needs to write one.
#[derive(Clone, Copy)]
enum Place {
  Top,
  Member(Id),
  Element(u32),
}

pub(super) struct Writer<'a, 'js> {
  ctx: &'a Ctx<'js>,
  engine: Engine<'a>,
  /// The engine's own `JSON.stringify`.
  original: &'a Function<'js>,
  out: Vec<u8>,
  gap: &'a [u8],
  depth: usize,
  to_json: Id,
  /// The objects being written, to notice one within itself.
  within: Vec<*mut std::ffi::c_void>,
  names: [Option<Known>; NAMES],
  stack: Stack<'a>,
}

impl Drop for Writer<'_, '_> {
  fn drop(&mut self) {
    for known in self.names.iter().flatten() {
      // SAFETY: the reference taken when it was noted.
      unsafe { qjs::JS_FreeAtom(self.engine.raw(), known.atom) };
    }
  }
}

/// Text of the engine's, for as long as it is looked at.
pub(super) struct Text {
  raw: *mut qjs::JSContext,
  start: *const std::ffi::c_char,
  length: usize,
}

impl Text {
  fn new(raw: *mut qjs::JSContext, read: impl FnOnce(*mut qjs::size_t) -> *const std::ffi::c_char) -> Result<Self> {
    let mut length = 0;
    let start = read(&raw mut length);
    if start.is_null() {
      return Err(Error::Exception);
    }
    Ok(Self {
      raw,
      start,
      length: length as usize,
    })
  }

  pub(super) fn of(value: Ref<'_, '_>) -> Result<Self> {
    let raw = value.engine().raw();
    Self::new(raw, |length| unsafe {
      qjs::JS_ToCStringLen2(raw, length, value.raw(), false)
    })
  }

  pub(super) fn bytes(&self) -> &[u8] {
    // SAFETY: that many bytes, until they are given back.
    unsafe { std::slice::from_raw_parts(self.start.cast(), self.length) }
  }
}

impl Drop for Text {
  fn drop(&mut self) {
    // SAFETY: it is given back once.
    unsafe { qjs::JS_FreeCString(self.raw, self.start) }
  }
}

/// Up to where a string can be copied as it is.
fn plain_length(bytes: &[u8]) -> usize {
  const ONES: u64 = 0x0101_0101_0101_0101;
  const TOPS: u64 = 0x8080_8080_8080_8080;
  let has = |word: u64, byte: u8| {
    let word = word ^ (ONES * u64::from(byte));
    word.wrapping_sub(ONES) & !word & TOPS
  };
  let mut at = 0;
  for eight in bytes.as_chunks::<8>().0 {
    let word = u64::from_ne_bytes(*eight);
    let is_control = word.wrapping_sub(ONES * 0x20) & !word & TOPS;
    if has(word, b'"') | has(word, b'\\') | has(word, 0xED) | is_control != 0 {
      break;
    }
    at += 8;
  }
  at + bytes[at..]
    .iter()
    .take_while(|byte| !matches!(byte, b'"' | b'\\' | 0xED | 0..=0x1F))
    .count()
}

/// Write a string in quotes. Half a character, which the engine has as three bytes that
/// are no UTF-8, is spelled out.
fn quote(out: &mut Vec<u8>, mut text: &[u8]) {
  out.push(b'"');
  loop {
    let length = plain_length(text);
    out.extend_from_slice(&text[..length]);
    text = &text[length..];
    let Some(byte) = text.first() else { break };
    let mut read = 1;
    match byte {
      b'"' | b'\\' => out.extend_from_slice(&[b'\\', *byte]),
      8 => out.extend_from_slice(b"\\b"),
      9 => out.extend_from_slice(b"\\t"),
      10 => out.extend_from_slice(b"\\n"),
      12 => out.extend_from_slice(b"\\f"),
      13 => out.extend_from_slice(b"\\r"),
      0xED => {
        if let [_, second @ 0xA0..=0xBF, third, ..] = text {
          let unit = 0xD000 | (u32::from(second & 0x3F) << 6) | u32::from(third & 0x3F);
          let _ = write!(out, "\\u{unit:04x}");
        } else {
          out.extend_from_slice(&text[..text.len().min(3)]);
        }
        read = text.len().min(3);
      },
      byte => {
        let _ = write!(out, "\\u{byte:04x}");
      },
    }
    text = &text[read..];
  }
  out.push(b'"');
}

/// A whole number. The general way to format one costs more than all else about it.
fn whole(out: &mut Vec<u8>, number: i64) {
  let mut digits = [0u8; 20];
  let mut at = digits.len();
  let mut left = number.unsigned_abs();
  loop {
    at -= 1;
    #[allow(clippy::cast_possible_truncation)] // One digit.
    let digit = (left % 10) as u8;
    digits[at] = b'0' + digit;
    left /= 10;
    if left == 0 {
      break;
    }
  }
  if number < 0 {
    out.push(b'-');
  }
  out.extend_from_slice(&digits[at..]);
}

/// `String(number)`, of a finite one.
pub(super) fn number(out: &mut Vec<u8>, number: f64) {
  if number == 0.0 {
    out.push(b'0');
    return;
  }
  #[allow(clippy::cast_possible_truncation)] // It is whole and small enough.
  if number.fract() == 0.0 && number.abs() < 1e15 {
    whole(out, number as i64);
    return;
  }
  // The shortest digits that mean this number, `d.ddde-x`, which JavaScript lays out in
  // its own way.
  let mut room = [0u8; 32];
  let mut rest = &mut room[..];
  let _ = write!(rest, "{:e}", number.abs());
  let left = rest.len();
  let shown = &room[..room.len() - left];
  let split = shown.iter().position(|byte| *byte == b'e').unwrap_or(shown.len());
  let (mantissa, exponent) = (&shown[..split], &shown[(split + 1).min(shown.len())..]);
  let exponent: i32 = std::str::from_utf8(exponent)
    .ok()
    .and_then(|text| text.parse().ok())
    .unwrap_or(0);
  let mut digits = [0u8; 24];
  let mut count = 0;
  for digit in mantissa.iter().filter(|byte| **byte != b'.') {
    digits[count] = *digit;
    count += 1;
  }
  let digits = &digits[..count];
  if number < 0.0 {
    out.push(b'-');
  }
  // How many digits stand before the point.
  let point = exponent + 1;
  match usize::try_from(point) {
    Ok(point) if (1..=21).contains(&point) => {
      if point >= count {
        out.extend_from_slice(digits);
        out.resize(out.len() + point - count, b'0');
      } else {
        out.extend_from_slice(&digits[..point]);
        out.push(b'.');
        out.extend_from_slice(&digits[point..]);
      }
    },
    _ if (-5..=0).contains(&point) => {
      out.extend_from_slice(b"0.");
      out.resize(out.len() + point.unsigned_abs() as usize, b'0');
      out.extend_from_slice(digits);
    },
    _ => {
      out.push(digits[0]);
      if count > 1 {
        out.push(b'.');
        out.extend_from_slice(&digits[1..]);
      }
      let _ = write!(out, "e{exponent:+}");
    },
  }
}

impl<'a, 'js> Writer<'a, 'js> {
  pub fn new(ctx: &'a Ctx<'js>, original: &'a Function<'js>, gap: &'a [u8]) -> Result<Self> {
    let engine = Engine::new(ctx);
    Ok(Self {
      ctx,
      engine,
      original,
      out: Vec::new(),
      gap,
      depth: 0,
      to_json: literal(ctx, "toJSON")?,
      within: Vec::new(),
      names: [const { None }; NAMES],
      stack: Stack::new(engine),
    })
  }

  /// The text, or `None` for what has none, as a function.
  pub fn write(mut self, value: &Value<'js>) -> Result<Option<Vec<u8>>> {
    let is_written = self.value(Ref::of(value), Place::Top)?;
    Ok(is_written.then(|| std::mem::take(&mut self.out)))
  }

  /// Ask for room before a script makes this take more than it may.
  fn make_room(&mut self, more: usize) -> Result<()> {
    let wanted = self.out.len() + more;
    if wanted <= self.out.capacity() || wanted <= UNASKED {
      return Ok(());
    }
    if wanted > LONGEST {
      let raw = self.engine.raw();
      // SAFETY: a live context, in which this leaves the error pending.
      unsafe { qjs::JS_ThrowOutOfMemory(raw) };
      return Err(Error::Exception);
    }
    let doubled = wanted.max(self.out.capacity() * 2);
    check_room(self.ctx, doubled)?;
    self.out.reserve_exact(doubled - self.out.len());
    Ok(())
  }

  /// Write a value and tell whether there was anything to write.
  fn value(&mut self, value: Ref<'_, '_>, place: Place) -> Result<bool> {
    if value.is_string() {
      let text = Text::of(value)?;
      self.make_room(text.length * 6 + 2)?;
      quote(&mut self.out, text.bytes());
      return Ok(true);
    }
    self.make_room(32)?;
    if value.is_int() {
      whole(&mut self.out, value.int().into());
    } else if let Some(given) = value.as_number() {
      if given.is_finite() {
        number(&mut self.out, given);
      } else {
        self.out.extend_from_slice(b"null");
      }
    } else if value.is_bool() {
      let word: &[u8] = if value.is_true() { b"true" } else { b"false" };
      self.out.extend_from_slice(word);
    } else if value.is_null() {
      self.out.extend_from_slice(b"null");
    } else if value.is_object() {
      return self.object(value, place);
    } else if value.is_undefined() || value.is_symbol() {
      return Ok(false);
    } else {
      return self.exotic(value, place);
    }
    Ok(true)
  }

  fn object(&mut self, value: Ref<'_, '_>, place: Place) -> Result<bool> {
    let is_array = value.is_array();
    if !is_array && !value.is_plain() && !value.is_function() {
      return self.exotic(value, place);
    }
    let own = value.get(self.to_json)?;
    if own.by_ref().is_function() {
      let name = self.name_of(place)?;
      let value = own.by_ref().call(value, &[name.by_ref()])?;
      return self.converted(value.by_ref(), place);
    }
    self.parts(value, is_array)
  }

  /// What `toJSON` answered, which is not asked for another.
  fn converted(&mut self, value: Ref<'_, '_>, place: Place) -> Result<bool> {
    if !value.is_object() {
      return self.value(value, place);
    }
    let is_array = value.is_array();
    let has_parts = is_array || value.is_plain() || value.is_function();
    // The engine would ask that of its own objects, such as a date, which then have none
    // but their members.
    if has_parts || value.get(self.to_json)?.by_ref().is_function() {
      return self.parts(value, is_array);
    }
    self.exotic(value, place)
  }

  fn parts(&mut self, value: Ref<'_, '_>, is_array: bool) -> Result<bool> {
    if value.is_function() {
      return Ok(false);
    }
    let address = value.address();
    if self.within.contains(&address) {
      return Err(rquickjs::Exception::throw_type(self.ctx, "circular reference"));
    }
    self.stack.enter()?;
    self.within.push(address);
    self.depth += 1;
    if is_array {
      self.elements(value)
    } else {
      self.members(value)
    }?;
    self.depth -= 1;
    self.within.pop();
    self.stack.leave();
    Ok(true)
  }

  fn line(&mut self) -> Result<()> {
    if !self.gap.is_empty() {
      self.make_room(self.depth * self.gap.len() + 1)?;
      self.out.push(b'\n');
      for _ in 0..self.depth {
        self.out.extend_from_slice(self.gap);
      }
    }
    Ok(())
  }

  fn close(&mut self, bracket: u8, is_empty: bool) -> Result<()> {
    if !is_empty {
      self.depth -= 1;
      self.line()?;
      self.depth += 1;
    }
    self.make_room(8)?;
    self.out.push(bracket);
    Ok(())
  }

  fn elements(&mut self, array: Ref<'_, '_>) -> Result<()> {
    self.out.push(b'[');
    // Once, as the specification has it: `toJSON` may make it another.
    let count = array.len()?;
    for index in 0..count {
      self.make_room(8)?;
      if index > 0 {
        self.out.push(b',');
      }
      self.line()?;
      let element = array.at(index)?;
      if !self.value(element.by_ref(), Place::Element(index))? {
        self.out.extend_from_slice(b"null");
      }
    }
    self.close(b']', count == 0)
  }

  fn members(&mut self, object: Ref<'_, '_>) -> Result<()> {
    self.out.push(b'{');
    let keys = object.keys(false)?;
    let mut is_empty = true;
    for id in keys.iter() {
      let value = object.get(id)?;
      // It is known only then whether there is a value.
      let before = self.out.len();
      self.make_room(8)?;
      if !is_empty {
        self.out.push(b',');
      }
      self.line()?;
      self.name(id)?;
      if self.value(value.by_ref(), Place::Member(id))? {
        is_empty = false;
      } else {
        self.out.truncate(before);
      }
    }
    self.close(b'}', is_empty)
  }

  fn name(&mut self, id: Id) -> Result<()> {
    let raw = self.engine.raw();
    let place = id.raw() as usize % NAMES;
    if self.names[place].as_ref().is_none_or(|known| known.atom != id.raw()) {
      let name = Text::new(raw, |length| unsafe { qjs::JS_AtomToCStringLen(raw, length, id.raw()) })?;
      if name.length > 256 {
        // Not worth keeping.
        self.make_room(name.length * 6 + 4)?;
        quote(&mut self.out, name.bytes());
        self.out.push(b':');
        if !self.gap.is_empty() {
          self.out.push(b' ');
        }
        return Ok(());
      }
      let mut text = Vec::with_capacity(name.length + 4);
      quote(&mut text, name.bytes());
      text.push(b':');
      if !self.gap.is_empty() {
        text.push(b' ');
      }
      let atom = unsafe { qjs::JS_DupAtom(raw, id.raw()) };
      if let Some(old) = self.names[place].replace(Known { atom, text }) {
        unsafe { qjs::JS_FreeAtom(raw, old.atom) };
      }
    }
    let length = self.names[place].as_ref().map_or(0, |known| known.text.len());
    self.make_room(length)?;
    if let Some(known) = &self.names[place] {
      self.out.extend_from_slice(&known.text);
    }
    Ok(())
  }

  fn name_of(&self, place: Place) -> Result<Own<'a>> {
    let raw = self.engine.raw();
    let text = match place {
      Place::Top => {
        return Ok(Own::from_value(
          rquickjs::String::from_str(self.ctx.clone(), "")?.into_value(),
          self.engine,
        ));
      },
      Place::Member(id) => return Ok(self.engine.plain(unsafe { qjs::JS_AtomToString(raw, id.raw()) })),
      Place::Element(index) => index.to_string(),
    };
    Ok(Own::from_value(
      rquickjs::String::from_str(self.ctx.clone(), &text)?.into_value(),
      self.engine,
    ))
  }

  /// Have the engine write it: by itself, or as the member that it is of its holder.
  fn exotic(&mut self, value: Ref<'_, '_>, place: Place) -> Result<bool> {
    let gap = self.engine.text(self.gap)?;
    let nothing = self.engine.undefined();
    let engines = Ref::of(self.original.as_value());
    if matches!(place, Place::Top) {
      let text = engines.call(nothing.by_ref(), &[value, nothing.by_ref(), gap.by_ref()])?;
      if text.by_ref().is_string() {
        let text = Text::of(text.by_ref())?;
        self.make_room(text.length)?;
        self.out.extend_from_slice(text.bytes());
        return Ok(true);
      }
      return Ok(false);
    }
    let holder = Object::new(self.ctx.clone())?;
    let holder = Ref::of(holder.as_value());
    let name = self.name_of(place)?;
    let name = name.by_ref().key()?;
    holder.define(name.id(), value.to_own())?;
    let text = engines.call(nothing.by_ref(), &[holder, nothing.by_ref(), gap.by_ref()])?;
    let text = Text::of(text.by_ref())?;
    let raw = self.engine.raw();
    let name = Text::new(raw, |length| unsafe {
      qjs::JS_AtomToCStringLen(raw, length, name.id().raw())
    })?;
    let (before, colon, after): (&[u8], &[u8], &[u8]) = if self.gap.is_empty() {
      (b"{", b":", b"}")
    } else {
      (b"{\n", b": ", b"\n}")
    };
    let mut start = before.to_vec();
    start.extend_from_slice(self.gap);
    quote(&mut start, name.bytes());
    start.extend_from_slice(colon);
    let inner = text.bytes().strip_prefix(start.as_slice());
    let Some(inner) = inner.and_then(|inner| inner.strip_suffix(after)) else {
      // `{}`: it has no text.
      return Ok(false);
    };
    // The engine had it one level deep. A line only ends between values.
    for (index, line) in inner.split(|byte| *byte == b'\n').enumerate() {
      self.make_room(line.len() + self.depth * self.gap.len() + 1)?;
      if index > 0 {
        self.out.push(b'\n');
        for _ in 1..self.depth {
          self.out.extend_from_slice(self.gap);
        }
      }
      self.out.extend_from_slice(line);
    }
    Ok(true)
  }
}
