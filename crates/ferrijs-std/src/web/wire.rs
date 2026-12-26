//! A script's values as bytes, in the format of V8's `ValueSerializer`.
//!
//! What `node:v8` writes, a program that was forked with `serialization: 'advanced'`
//! is sent, and one realm posts to another. It is version 16 of the format, and all since
//! version 13 can be read, as well as what has no version. The bytes may come from
//! anywhere: no length in them is believed before it is held against what is left.
//!
//! What stays in this process has a shorter form for what there is most of: a layout that
//! objects share is there once, and numbers in a row are as they are in memory.

use std::rc::Rc;

use rquickjs::atom::PredefinedAtom;
use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{ArrayBuffer, Ctx, Error, Function, Object, Result, Value, qjs};
use rustc_hash::FxHashMap;

use super::common;
use crate::node::render::text_of;
use crate::node::util::types::{Class as Kind, class_of};
use crate::utils::chars::Text;
use crate::utils::layout::Layouts;
use crate::utils::raw::{Engine, Id, Key, Name, Own, Pile, Ref, Stack};

const VERSION: u32 = 16;
/// The first that V8 still reads.
const OLDEST: u32 = 13;

/// What each value starts with.
pub(super) mod tag {
  pub const VERSION: u8 = 0xff;
  pub const PADDING: u8 = 0;
  pub const COUNT: u8 = b'?';
  /// Only within a process: an array in runs, the layout that objects are of from then
  /// on, and an object of one.
  pub const RUNS: u8 = 1;
  pub const LAYOUT: u8 = 2;
  pub const LAID_OUT: u8 = 3;
  /// A string that is there again, and one that will be.
  pub const TEXT_AGAIN: u8 = 4;
  pub const KEPT_TEXT: u8 = 5;
  /// A string of letters that are a byte each in UTF-8 too, as most are.
  pub const PLAIN_TEXT: u8 = 6;
  /// A layout with a number, that may be known from a message before.
  pub const COMMON_LAYOUT: u8 = 7;
  pub const HOLE: u8 = b'-';
  pub const UNDEFINED: u8 = b'_';
  pub const NULL: u8 = b'0';
  pub const TRUE: u8 = b'T';
  pub const FALSE: u8 = b'F';
  pub const INT: u8 = b'I';
  pub const UINT: u8 = b'U';
  pub const DOUBLE: u8 = b'N';
  pub const BIG_INT: u8 = b'Z';
  pub const UTF8: u8 = b'S';
  pub const ONE_BYTE: u8 = b'"';
  pub const TWO_BYTE: u8 = b'c';
  pub const AGAIN: u8 = b'^';
  pub const OBJECT: u8 = b'o';
  pub const OBJECT_END: u8 = b'{';
  pub const SPARSE: u8 = b'a';
  pub const SPARSE_END: u8 = b'@';
  pub const DENSE: u8 = b'A';
  pub const DENSE_END: u8 = b'$';
  pub const DATE: u8 = b'D';
  pub const TRUE_OBJECT: u8 = b'y';
  pub const FALSE_OBJECT: u8 = b'x';
  pub const NUMBER_OBJECT: u8 = b'n';
  pub const BIG_INT_OBJECT: u8 = b'z';
  pub const STRING_OBJECT: u8 = b's';
  pub const REG_EXP: u8 = b'R';
  pub const MAP: u8 = b';';
  pub const MAP_END: u8 = b':';
  pub const SET: u8 = b'\'';
  pub const SET_END: u8 = b',';
  pub const BUFFER: u8 = b'B';
  pub const FIXED_BUFFER: u8 = b'C';
  pub const GROWING_BUFFER: u8 = b'~';
  pub const TRANSFERRED: u8 = b't';
  pub const VIEW: u8 = b'V';
  pub const SHARED: u8 = b'u';
  pub const HOST: u8 = b'\\';
  pub const ERROR: u8 = b'r';
}

/// Each kind of view: its letter, how wide an element is, and its class.
const VIEWS: &[(u8, usize, Kind)] = &[
  (b'b', 1, Kind::Int8Array),
  (b'B', 1, Kind::Uint8Array),
  (b'C', 1, Kind::Uint8ClampedArray),
  (b'w', 2, Kind::Int16Array),
  (b'W', 2, Kind::Uint16Array),
  (b'd', 4, Kind::Int32Array),
  (b'D', 4, Kind::Uint32Array),
  (b'h', 2, Kind::Float16Array),
  (b'f', 4, Kind::Float32Array),
  (b'F', 8, Kind::Float64Array),
  (b'q', 8, Kind::BigInt64Array),
  (b'Q', 8, Kind::BigUint64Array),
  (b'?', 1, Kind::DataView),
];

const ERRORS: &[(u8, &str)] = &[
  (b'E', "EvalError"),
  (b'R', "RangeError"),
  (b'F', "ReferenceError"),
  (b'S', "SyntaxError"),
  (b'T', "TypeError"),
  (b'U', "URIError"),
];

const FLAGS: &[(char, u32)] = &[
  ('d', 128),
  ('g', 1),
  ('i', 2),
  ('m', 4),
  ('s', 32),
  ('u', 16),
  ('v', 256),
  ('y', 8),
];

/// The view keeps to the end of a buffer that may grow.
const FOLLOWS: u32 = 1;
/// The buffer under the view may grow.
const GROWS: u32 = 2;

/// What a run of an array is of.
pub(super) mod run {
  pub const INTS: u8 = 0;
  pub const DOUBLES: u8 = 1;
  pub const VALUES: u8 = 2;
}

/// The most names in a layout, and the most layouts, that are remembered. An object used
/// as a table has a layout that no other has.
pub(super) const LAYOUT_NAMES: usize = 32;
pub(super) const LAYOUTS: usize = 256;

/// For a layout whose steps are kept already, however often it is there.
const IS_HELD: usize = usize::MAX;

/// How many items of an array there have to be for their size to matter.
const MANY: u32 = 1024;

/// What has been written so far, between one value and the next.
#[derive(Default)]
pub(crate) struct Written {
  pub bytes: Vec<u8>,
  /// The number of each object that was written, by where it is.
  numbers: FxHashMap<usize, u32>,
  /// How many objects were written.
  pub(super) count: u32,
  /// Buffers that go another way, by where they are, and what each is called there.
  pub transfers: FxHashMap<usize, u32>,
  /// Have the host write views, and not the buffers under them.
  pub views_are_hosts: bool,
  /// Whether it is read in this process, by this version of it.
  is_near: bool,
  /// Whether any object was mentioned again.
  pub has_repeats: bool,
}

impl Written {
  /// To be read by [`Unread::near`].
  pub fn near() -> Self {
    Self {
      is_near: true,
      ..Self::default()
    }
  }

  /// Make room for `more` bytes. How many there will be is up to the script: it may name
  /// one long string a thousand times.
  #[inline]
  pub fn room(&mut self, ctx: &Ctx<'_>, more: usize) -> Result<()> {
    if self.bytes.capacity() - self.bytes.len() >= more {
      return Ok(());
    }
    self.grow(ctx, more)
  }

  #[cold]
  fn grow(&mut self, ctx: &Ctx<'_>, more: usize) -> Result<()> {
    let wanted = self.bytes.len().saturating_add(more);
    let wanted = wanted.max(self.bytes.capacity().saturating_mul(2)).max(64);
    crate::utils::weight::check_room(ctx, wanted)?;
    let more = wanted - self.bytes.len();
    self.bytes.try_reserve_exact(more).map_err(|_| no_memory(ctx))
  }

  pub fn header(&mut self, ctx: &Ctx<'_>) -> Result<()> {
    self.room(ctx, 2)?;
    self.bytes.push(tag::VERSION);
    self.number(ctx, u64::from(VERSION))
  }

  /// Seven bits a byte, the lowest first, and the top bit where more follow.
  #[inline]
  pub fn number(&mut self, ctx: &Ctx<'_>, mut number: u64) -> Result<()> {
    self.room(ctx, 10)?;
    #[allow(clippy::cast_possible_truncation)] // Seven bits of it at a time.
    while number >= 0x80 {
      self.bytes.push(number as u8 | 0x80);
      number >>= 7;
    }
    #[allow(clippy::cast_possible_truncation)]
    self.bytes.push(number as u8);
    Ok(())
  }

  pub fn double(&mut self, ctx: &Ctx<'_>, number: f64) -> Result<()> {
    let number = if number.is_nan() { f64::NAN } else { number };
    self.raw(ctx, &number.to_ne_bytes())
  }

  pub fn raw(&mut self, ctx: &Ctx<'_>, bytes: &[u8]) -> Result<()> {
    self.room(ctx, bytes.len())?;
    self.bytes.extend_from_slice(bytes);
    Ok(())
  }

  /// The number of the object that is there, if it was written before. It has one from
  /// now on.
  pub(super) fn know(&mut self, address: usize) -> Option<u32> {
    match self.numbers.entry(address) {
      std::collections::hash_map::Entry::Occupied(known) => {
        self.has_repeats = true;
        Some(*known.get())
      },
      std::collections::hash_map::Entry::Vacant(place) => {
        place.insert(self.count);
        self.count += 1;
        None
      },
    }
  }

  /// Be as before anything was written, but for what is transferred.
  pub(super) fn forget(&mut self) {
    self.bytes.clear();
    self.numbers.clear();
    self.count = 0;
    self.has_repeats = false;
  }

  /// Start a run of an array. The answer is for [`Self::end_run`].
  pub(super) fn begin_run(&mut self, ctx: &Ctx<'_>, kind: u8) -> Result<usize> {
    self.room(ctx, 5)?;
    self.bytes.push(kind);
    self.bytes.extend_from_slice(&[0; 4]);
    Ok(self.bytes.len() - 4)
  }

  pub(super) fn end_run(&mut self, place: usize, count: u32) {
    self.bytes[place..place + 4].copy_from_slice(&count.to_ne_bytes());
  }

  /// One item of a run, with room for all of the `left` when there is none for it.
  pub(super) fn item(&mut self, ctx: &Ctx<'_>, bytes: &[u8], left: u32) -> Result<()> {
    if self.bytes.capacity() - self.bytes.len() < bytes.len() {
      self.room(ctx, bytes.len() * left as usize)?;
    }
    self.bytes.extend_from_slice(bytes);
    Ok(())
  }

  #[inline]
  pub(super) fn plain_number(&mut self, ctx: &Ctx<'_>, number: f64) -> Result<()> {
    self.room(ctx, 11)?;
    if let Some(whole) = small(number) {
      self.bytes.push(tag::INT);
      // The sign at the lowest bit, so that what is near zero is short.
      let folded = (whole.cast_unsigned() << 1) ^ (whole >> 31).cast_unsigned();
      return self.number(ctx, u64::from(folded));
    }
    self.bytes.push(tag::DOUBLE);
    self.double(ctx, number)
  }

  #[inline]
  pub(super) fn tag(&mut self, ctx: &Ctx<'_>, tag: u8) -> Result<()> {
    self.room(ctx, 1)?;
    self.bytes.push(tag);
    Ok(())
  }

  /// A string, from the UTF-8 the engine answers with.
  pub fn text(&mut self, ctx: &Ctx<'_>, text: &[u8]) -> Result<()> {
    if text.is_ascii() {
      if self.is_near {
        self.room(ctx, text.len() + 11)?;
        self.bytes.push(tag::PLAIN_TEXT);
        if let Ok(length @ ..0x80) = u8::try_from(text.len()) {
          self.bytes.push(length);
        } else {
          self.number(ctx, text.len() as u64)?;
        }
        self.bytes.extend_from_slice(text);
        return Ok(());
      }
      self.tag(ctx, tag::ONE_BYTE)?;
      self.number(ctx, text.len() as u64)?;
      return self.raw(ctx, text);
    }
    // No more units than bytes, and it is let go of again at once.
    crate::utils::weight::check_room(ctx, text.len().saturating_mul(2))?;
    let units = units_of(text);
    if units.iter().all(|unit| *unit < 0x100) {
      self.tag(ctx, tag::ONE_BYTE)?;
      self.number(ctx, units.len() as u64)?;
      self.room(ctx, units.len())?;
      #[allow(clippy::cast_possible_truncation)] // Every one of them fits.
      self.bytes.extend(units.iter().map(|unit| *unit as u8));
      return Ok(());
    }
    let length = units.len() * 2;
    self.room(ctx, length + 12)?;
    // V8 reads the units where they are, which are to be at an even place.
    let digits = (64 - (length as u64 | 1).leading_zeros()).div_ceil(7) as usize;
    if (self.bytes.len() + 1 + digits) % 2 == 1 {
      self.bytes.push(tag::PADDING);
    }
    self.bytes.push(tag::TWO_BYTE);
    self.number(ctx, length as u64)?;
    self.bytes.extend(units.iter().flat_map(|unit| unit.to_ne_bytes()));
    Ok(())
  }
}

fn no_memory(ctx: &Ctx<'_>) -> Error {
  // SAFETY: a live context, in which this leaves the error pending.
  #[allow(unsafe_code)]
  unsafe {
    qjs::JS_ThrowOutOfMemory(ctx.as_raw().as_ptr());
  }
  Error::Exception
}

/// The units of UTF-16 of what is UTF-8 but for halves of characters, each of which is
/// three bytes.
fn units_of(text: &[u8]) -> Vec<u16> {
  let mut units = Vec::with_capacity(text.len());
  for part in text.utf8_chunks() {
    units.extend(part.valid().encode_utf16());
    // The bytes of a half are reported one at a time, or two.
    for byte in part.invalid() {
      units.push(u16::from(*byte));
    }
  }
  if units.len() < 3 || !units.contains(&0xed) {
    return units;
  }
  join_halves(&units)
}

/// Put halves of characters together that came as three bytes each.
fn join_halves(units: &[u16]) -> Vec<u16> {
  let mut joined = Vec::with_capacity(units.len());
  let mut at = 0;
  while at < units.len() {
    if let [0xed, second @ 0xa0..=0xbf, third @ 0x80..=0xbf, ..] = units[at..] {
      joined.push(0xd000 | (second & 0x3f) << 6 | (third & 0x3f));
      at += 3;
    } else {
      joined.push(units[at]);
      at += 1;
    }
  }
  joined
}

/// What a host makes of the objects that the format has nothing for.
pub(crate) trait WriteHost<'js> {
  /// Whether an object of no special class is one of the host's all the same.
  fn is_host(&mut self, _value: &Value<'js>) -> Result<bool> {
    Ok(false)
  }

  /// Write `value`, of which the tag is there.
  fn write(&mut self, ctx: &Ctx<'js>, to: &mut Written, value: &Value<'js>) -> Result<()>;

  /// The number that shared memory goes by, or `None` where it cannot be shared.
  fn shared(&mut self, _ctx: &Ctx<'js>, _value: &Value<'js>) -> Result<Option<u32>> {
    Ok(None)
  }

  /// The number that a buffer of `length` bytes goes by, for a host that sends it beside
  /// the rest.
  fn beside(&mut self, _ctx: &Ctx<'js>, _value: &Value<'js>, _length: usize) -> Result<Option<u32>> {
    Ok(None)
  }

  /// The error for what cannot be written.
  fn refuse(&mut self, ctx: &Ctx<'js>, message: String) -> Error;
}

/// Writes one value, and all in it.
struct Writer<'c, 'js, 'h> {
  ctx: &'c Ctx<'js>,
  engine: Engine<'c>,
  to: &'h mut Written,
  /// What was written, so that its place stays its own.
  kept: &'h mut Vec<Own<'c>>,
  stack: Stack<'c>,
  host: &'h mut dyn WriteHost<'js>,
  /// Where the names last written are, each at its atom's place: the objects of a list
  /// mostly have the same ones.
  names: [Option<(Key<'c>, usize, usize)>; NAMES],
  /// The layouts there are so far, each by its names.
  layouts: Vec<Box<[Key<'c>]>>,
  by_names: FxHashMap<Box<[u32]>, usize>,
  /// The one last used, which mostly is the next as well.
  last: usize,
}

/// How many names are remembered.
const NAMES: usize = 32;

/// Write `value` for this process alone. What is plain data needs no host.
pub(crate) fn write_near<'js>(
  ctx: &Ctx<'js>,
  to: &mut Written,
  value: &Value<'js>,
  host: &mut dyn WriteHost<'js>,
) -> Result<()> {
  if super::near::write(ctx, to, value)? {
    return Ok(());
  }
  write(ctx, to, value, host, &mut Vec::new())
}

/// Write `value`. Every object in it goes to `kept`, where it is to stay for as long as
/// more is written to the same place.
pub(crate) fn write<'c, 'js>(
  ctx: &'c Ctx<'js>,
  to: &mut Written,
  value: &Value<'js>,
  host: &mut dyn WriteHost<'js>,
  kept: &mut Vec<Own<'c>>,
) -> Result<()> {
  let engine = Engine::new(ctx);
  let mut writer = Writer {
    ctx,
    engine,
    to,
    kept,
    stack: Stack::new(engine),
    host,
    names: [const { None }; NAMES],
    layouts: Vec::new(),
    by_names: FxHashMap::default(),
    last: 0,
  };
  // SAFETY: the value outlives the call.
  #[allow(unsafe_code)]
  let value = unsafe { Ref::from_raw(engine, value.as_raw()) };
  writer.value(value)
}

/// The whole number that `number` is, unless it is a zero below zero.
pub(super) fn small(number: f64) -> Option<i32> {
  #[allow(clippy::cast_possible_truncation)] // It is held against the number itself.
  let whole = number as i32;
  (f64::from(whole).to_bits() == number.to_bits()).then_some(whole)
}

impl<'c, 'js> Writer<'c, 'js, '_> {
  fn tag(&mut self, tag: u8) -> Result<()> {
    self.to.tag(self.ctx, tag)
  }

  fn count(&mut self, count: usize) -> Result<()> {
    self.to.number(self.ctx, count as u64)
  }

  fn refused<T>(&mut self, value: Ref<'_, 'c>) -> Result<T> {
    let message = format!("{} could not be cloned.", shown(self.ctx, &value.to_value(self.ctx)));
    Err(self.host.refuse(self.ctx, message))
  }

  fn value(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    if let Some(number) = value.as_number() {
      return self.plain_number(number);
    }
    if value.is_string() {
      let text = Text::of(value)?;
      return self.to.text(self.ctx, text.bytes());
    }
    if value.is_object() {
      return self.object(value);
    }
    if value.is_undefined() {
      return self.tag(tag::UNDEFINED);
    }
    if value.is_null() {
      return self.tag(tag::NULL);
    }
    if value.is_bool() {
      return self.tag(if value.is_true() { tag::TRUE } else { tag::FALSE });
    }
    if value.is_big_int() {
      self.tag(tag::BIG_INT)?;
      return self.big_int(value);
    }
    self.refused(value)
  }

  fn plain_number(&mut self, number: f64) -> Result<()> {
    self.to.plain_number(self.ctx, number)
  }

  /// How long it is and its sign, then the digits, of 64 bits each.
  fn big_int(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    let text = value.invoke(Id::known(PredefinedAtom::ToString), &[self.engine.int(16).by_ref()])?;
    let text = Text::of(text.by_ref())?;
    let (is_negative, digits) = match text.bytes() {
      [b'-', digits @ ..] => (true, digits),
      digits => (false, digits),
    };
    let digits = if digits == b"0" { &[] } else { digits };
    let length = digits.len().div_ceil(16) * 8;
    self.count(length << 1 | usize::from(is_negative))?;
    self.to.room(self.ctx, length)?;
    for part in digits.rchunks(16) {
      let digit = std::str::from_utf8(part)
        .ok()
        .and_then(|part| u64::from_str_radix(part, 16).ok());
      self
        .to
        .bytes
        .extend_from_slice(&digit.ok_or(Error::Unknown)?.to_ne_bytes());
    }
    Ok(())
  }

  /// Whether an object was written before, which then is a mention of it.
  fn mention(&mut self, value: Ref<'_, 'c>) -> Result<bool> {
    if let Some(known) = self.to.know(value.address() as usize) {
      self.tag(tag::AGAIN)?;
      self.count(known as usize)?;
      return Ok(true);
    }
    self.kept.push(value.to_own());
    Ok(false)
  }

  fn object(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    let kind = class_of(self.ctx, value.raw());
    if kind.view().is_some() && !self.to.views_are_hosts && !self.to.numbers.contains_key(&(value.address() as usize)) {
      let buffer = value.get(Name::new(self.ctx, "buffer")?.id())?;
      self.object(buffer.by_ref())?;
    }
    if self.mention(value)? {
      return Ok(());
    }
    if value.is_function() {
      return self.refused(value);
    }
    self.stack.enter()?;
    let written = self.new_object(value, kind);
    self.stack.leave();
    written
  }

  fn new_object(&mut self, value: Ref<'_, 'c>, kind: Kind) -> Result<()> {
    if value.is_array() && kind != Kind::Proxy {
      return self.array(value);
    }
    match kind {
      Kind::Object | Kind::Arguments | Kind::Namespace => {
        if self.host.is_host(&value.to_value(self.ctx))? {
          return self.host_object(value);
        }
        if self.to.is_near && self.laid_out(value)? {
          return Ok(());
        }
        self.tag(tag::OBJECT)?;
        let count = self.properties(value, 0)?;
        self.tag(tag::OBJECT_END)?;
        self.count(count)
      },
      Kind::Map | Kind::Set => self.collection(value, kind == Kind::Map),
      Kind::Error => {
        if self.host.is_host(&value.to_value(self.ctx))? {
          return self.host_object(value);
        }
        self.error(value)
      },
      Kind::Date => {
        let time = value.invoke(Id::known(PredefinedAtom::ValueOf), &[])?;
        self.tag(tag::DATE)?;
        let time = time.by_ref().as_number().unwrap_or(f64::NAN);
        self.to.double(self.ctx, time)
      },
      Kind::RegExp => self.reg_exp(value),
      Kind::Boolean | Kind::Number | Kind::String | Kind::BigInt => self.boxed(value, kind),
      Kind::ArrayBuffer => self.buffer(value),
      Kind::SharedArrayBuffer => match self.host.shared(self.ctx, &value.to_value(self.ctx))? {
        Some(number) => {
          self.tag(tag::SHARED)?;
          self.count(number as usize)
        },
        None => self.refused(value),
      },
      Kind::Other => self.host_object(value),
      kind if kind.view().is_some() => {
        if self.to.views_are_hosts {
          return self.host_object(value);
        }
        self.view(value, kind)
      },
      _ => self.refused(value),
    }
  }

  fn host_object(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    self.tag(tag::HOST)?;
    let value = value.to_value(self.ctx);
    // A script that has the bytes in between may take them away.
    self.names = [const { None }; NAMES];
    self.host.write(self.ctx, self.to, &value)
  }

  /// Every enumerable property of its own that has a text for a name, after the first
  /// `skip`. The answer is how many.
  fn properties(&mut self, value: Ref<'_, 'c>, skip: usize) -> Result<usize> {
    let keys = value.keys(false)?;
    let mut count = 0;
    for at in skip..keys.len() {
      let id = keys.at(at);
      let property = value.get(id)?;
      // A getter may have taken it away since.
      if property.by_ref().is_undefined() && value.own(id)?.is_none() {
        continue;
      }
      if id.is_index() {
        self.plain_number(f64::from(id.index()))?;
      } else {
        self.name(id)?;
      }
      self.value(property.by_ref())?;
      count += 1;
    }
    Ok(count)
  }

  fn name(&mut self, id: Id) -> Result<()> {
    let place = id.raw() as usize % NAMES;
    if let Some((known, start, end)) = &self.names[place]
      && known.id().raw() == id.raw()
    {
      let (start, end) = (*start, *end);
      self.to.room(self.ctx, end - start)?;
      self.to.bytes.extend_from_within(start..end);
      return Ok(());
    }
    let raw = self.engine.raw();
    // SAFETY: a name in use.
    #[allow(unsafe_code)]
    let name = Text::new(raw, |length| unsafe { qjs::JS_AtomToCStringLen(raw, length, id.raw()) })?;
    let start = self.to.bytes.len();
    self.to.text(self.ctx, name.bytes())?;
    // One of wide characters may have to be moved to an even place.
    if name.bytes().is_ascii() {
      self.names[place] = Some((id.hold(self.engine), start, self.to.bytes.len()));
    }
    Ok(())
  }

  /// An object by its layout, where that is one to remember.
  fn laid_out(&mut self, value: Ref<'_, 'c>) -> Result<bool> {
    let keys = value.keys(false)?;
    if keys.is_empty() || keys.len() > LAYOUT_NAMES || keys.iter().any(Id::is_index) {
      return Ok(false);
    }
    let is_last = self.layouts.get(self.last).is_some_and(|names| {
      names.len() == keys.len() && names.iter().zip(keys.iter()).all(|(name, id)| name.id() == id)
    });
    if !is_last {
      let names: Box<[u32]> = keys.iter().map(Id::raw).collect();
      if let Some(known) = self.by_names.get(&names) {
        self.last = *known;
      } else {
        if self.layouts.len() == LAYOUTS {
          return Ok(false);
        }
        self.tag(tag::LAYOUT)?;
        self.count(keys.len())?;
        for id in keys.iter() {
          self.name(id)?;
        }
        self.last = self.layouts.len();
        self.by_names.insert(names, self.last);
        self.layouts.push(keys.iter().map(|id| id.hold(self.engine)).collect());
      }
    }
    self.tag(tag::LAID_OUT)?;
    self.count(self.last)?;
    for id in keys.iter() {
      let property = value.get(id)?;
      if property.by_ref().is_undefined() && value.own(id)?.is_none() {
        self.tag(tag::HOLE)?;
      } else {
        self.value(property.by_ref())?;
      }
    }
    Ok(true)
  }

  /// The items of an array that has them all, in runs of a kind. The answer is whether
  /// anything but numbers was among them.
  fn runs(&mut self, value: Ref<'_, 'c>, length: u32) -> Result<bool> {
    let mut has_values = false;
    let mut at = 0;
    let mut next = if length > 0 { Some(value.at(0)?) } else { None };
    while let Some(first) = next.take() {
      let number = first.by_ref().as_number();
      let kind = match number {
        Some(number) if small(number).is_some() => run::INTS,
        Some(_) => run::DOUBLES,
        None => run::VALUES,
      };
      let place = self.to.begin_run(self.ctx, kind)?;
      let start = at;
      let mut item = first;
      loop {
        let is_of_it = match (kind, item.by_ref().as_number()) {
          (run::VALUES, None) => {
            has_values = true;
            // One that a getter took away since.
            if item.by_ref().is_undefined() && value.len()? <= at {
              self.tag(tag::HOLE)?;
            } else {
              self.value(item.by_ref())?;
            }
            true
          },
          (run::INTS, Some(number)) => match small(number) {
            Some(whole) => {
              self.to.item(self.ctx, &whole.to_ne_bytes(), length - at)?;
              true
            },
            None => false,
          },
          (run::DOUBLES, Some(number)) => {
            self.to.item(self.ctx, &number.to_ne_bytes(), length - at)?;
            true
          },
          _ => false,
        };
        if !is_of_it {
          next = Some(item);
          break;
        }
        at += 1;
        if at == length {
          break;
        }
        item = value.at(at)?;
      }
      self.to.end_run(place, at - start);
    }
    Ok(has_values)
  }

  fn array(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    let length = value.len()?;
    let (indices, all) = {
      let keys = value.keys(false)?;
      (keys.iter().take_while(|id| id.is_index()).count(), keys.len())
    };
    let is_dense = indices == length as usize;
    if is_dense && self.to.is_near {
      self.tag(tag::RUNS)?;
      self.count(length as usize)?;
      let has_values = self.runs(value, length)?;
      // Nothing ran that could have changed it where all are numbers.
      let count = if all == indices && !has_values {
        0
      } else {
        let still = {
          let keys = value.keys(false)?;
          keys.iter().take_while(|id| id.is_index()).count()
        };
        self.properties(value, still)?
      };
      self.tag(tag::DENSE_END)?;
      return self.count(count);
    }
    self.tag(if is_dense { tag::DENSE } else { tag::SPARSE })?;
    self.count(length as usize)?;
    let count = if is_dense {
      for at in 0..length {
        let item = value.at(at)?;
        if item.by_ref().is_undefined() && value.len()? <= at {
          self.tag(tag::HOLE)?;
        } else {
          self.value(item.by_ref())?;
        }
      }
      let still = {
        let keys = value.keys(false)?;
        keys.iter().take_while(|id| id.is_index()).count()
      };
      self.properties(value, still)?
    } else {
      self.properties(value, 0)?
    };
    self.tag(if is_dense { tag::DENSE_END } else { tag::SPARSE_END })?;
    self.count(count)?;
    self.count(length as usize)
  }

  fn collection(&mut self, value: Ref<'_, 'c>, is_map: bool) -> Result<()> {
    // All of it is read first: a getter further in could change it.
    let entries = entries(&value.to_value(self.ctx), is_map)?;
    self.tag(if is_map { tag::MAP } else { tag::SET })?;
    for entry in &entries {
      let entry = Own::from_value(entry.clone(), self.engine);
      self.value(entry.by_ref())?;
    }
    self.tag(if is_map { tag::MAP_END } else { tag::SET_END })?;
    self.count(entries.len())
  }

  fn error(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    let ctx = self.ctx;
    let (message, cause) = (Id::known(PredefinedAtom::Message), Name::new(ctx, "cause")?);
    let (has_message, has_cause) = (value.own(message)?.is_some(), value.own(cause.id())?.is_some());
    self.tag(tag::ERROR)?;
    let name = value.get(Id::known(PredefinedAtom::Name))?;
    let name = text_of(&name.into_value(ctx))?;
    if let Some((letter, _)) = ERRORS.iter().find(|(_, known)| *known == name) {
      self.tag(*letter)?;
    }
    if has_message {
      let message = value.get(message)?;
      let message = Text::of(message.by_ref())?;
      self.tag(b'm')?;
      self.to.text(ctx, message.bytes())?;
    }
    let stack = value.get(Name::new(ctx, "stack")?.id())?;
    if stack.by_ref().is_string() {
      let stack = Text::of(stack.by_ref())?;
      self.tag(b's')?;
      self.to.text(ctx, stack.bytes())?;
    }
    if has_cause {
      self.tag(b'c')?;
      let cause = value.get(cause.id())?;
      self.value(cause.by_ref())?;
    }
    self.tag(b'.')
  }

  fn reg_exp(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    self.tag(tag::REG_EXP)?;
    let source = value.get(Id::known(PredefinedAtom::Source))?;
    self.to.text(self.ctx, Text::of(source.by_ref())?.bytes())?;
    let flags = value.get(Id::known(PredefinedAtom::Flags))?;
    let flags = text_of(&flags.into_value(self.ctx))?;
    let known = |flag| FLAGS.iter().find(|(name, _)| *name == flag).map_or(0, |(_, bit)| *bit);
    let bits = flags.chars().fold(0, |bits, flag| bits | known(flag));
    self.count(bits as usize)
  }

  fn boxed(&mut self, value: Ref<'_, 'c>, kind: Kind) -> Result<()> {
    let inside = value.invoke(Id::known(PredefinedAtom::ValueOf), &[])?;
    let inside = inside.by_ref();
    match kind {
      Kind::Boolean => self.tag(if inside.is_true() {
        tag::TRUE_OBJECT
      } else {
        tag::FALSE_OBJECT
      }),
      Kind::Number => {
        self.tag(tag::NUMBER_OBJECT)?;
        self.to.double(self.ctx, inside.as_number().unwrap_or(f64::NAN))
      },
      Kind::BigInt => {
        self.tag(tag::BIG_INT_OBJECT)?;
        self.big_int(inside)
      },
      _ => {
        self.tag(tag::STRING_OBJECT)?;
        self.to.text(self.ctx, Text::of(inside)?.bytes())
      },
    }
  }

  fn buffer(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    if let Some(number) = self.to.transfers.get(&(value.address() as usize)).copied() {
      self.tag(tag::TRANSFERRED)?;
      return self.count(number as usize);
    }
    let object: Object<'js> = value.to_value(self.ctx).get()?;
    if object.get("detached")? {
      let message = "An ArrayBuffer is detached and could not be cloned.".to_owned();
      return Err(self.host.refuse(self.ctx, message));
    }
    let limit = if object.get("resizable")? {
      Some(object.get::<_, usize>("maxByteLength")?)
    } else {
      None
    };
    // SAFETY: a live value, of which a mark is read.
    #[allow(unsafe_code)]
    let is_fixed = unsafe { qjs::JS_IsImmutableArrayBuffer(value.raw()) } > 0;
    let buffer = ArrayBuffer::from_object(object).ok_or(Error::Unknown)?;
    if limit.is_none()
      && !is_fixed
      && let Some(number) = self.host.beside(self.ctx, &value.to_value(self.ctx), buffer.len())?
    {
      self.tag(tag::TRANSFERRED)?;
      return self.count(number as usize);
    }
    self.tag(match limit {
      Some(_) => tag::GROWING_BUFFER,
      None if is_fixed => tag::FIXED_BUFFER,
      None => tag::BUFFER,
    })?;
    self.count(buffer.len())?;
    if let Some(limit) = limit {
      self.count(limit)?;
    }
    // Room first: making it may collect, but this buffer is held.
    self.to.room(self.ctx, buffer.len())?;
    // SAFETY: the memory of a live buffer, which nothing touches before it is copied.
    #[allow(unsafe_code)]
    let bytes = unsafe { buffer.as_bytes() }.unwrap_or_default();
    self.to.raw(self.ctx, bytes)
  }

  fn view(&mut self, value: Ref<'_, 'c>, kind: Kind) -> Result<()> {
    let object: Object<'js> = value.to_value(self.ctx).get()?;
    let buffer: Object<'js> = object.get("buffer")?;
    let grows = buffer.get::<_, Option<bool>>("resizable")?.unwrap_or(false);
    let Some((letter, width, _)) = VIEWS.iter().find(|(.., known)| *known == kind) else {
      return self.refused(value);
    };
    let place = (
      object.get::<_, usize>("byteOffset"),
      object.get::<_, usize>("byteLength"),
    );
    let (Ok(offset), Ok(length)) = place else {
      // A `DataView` that a smaller buffer left behind.
      self.ctx.catch();
      return self.refused(value);
    };
    let mut flags = if grows { GROWS } else { 0 };
    // The engine does not say whether the view was given a length. One that goes to the
    // end mostly was not.
    let follows = grows && buffer.get::<_, usize>("byteLength")? - offset - length < *width;
    if follows {
      flags |= FOLLOWS;
    }
    self.tag(tag::VIEW)?;
    self.tag(*letter)?;
    self.count(offset)?;
    self.count(if follows { 0 } else { length })?;
    self.count(flags as usize)
  }
}

/// An `ArrayBuffer` of these bytes that may grow as far as `limit`.
pub(crate) fn growing<'js>(ctx: &Ctx<'js>, bytes: &[u8], limit: usize) -> Result<Value<'js>> {
  let class: Constructor<'js> = ctx.globals().get("ArrayBuffer")?;
  let options = Object::new(ctx.clone())?;
  #[allow(clippy::cast_precision_loss)] // One past 2^53 is refused all the same.
  options.set("maxByteLength", limit as f64)?;
  let made: Object<'js> = class.construct((bytes.len(), options))?;
  fill(&made, bytes);
  Ok(made.into_value())
}

/// Fill the memory of a buffer of just that length.
fn fill(buffer: &Object<'_>, bytes: &[u8]) {
  if let Some(buffer) = ArrayBuffer::from_object(buffer.clone())
    && let Some(raw) = buffer.as_raw()
    && raw.len() == bytes.len()
  {
    // SAFETY: the memory of a live buffer, that long, which nothing else touches now.
    #[allow(unsafe_code)]
    unsafe {
      std::ptr::copy_nonoverlapping(bytes.as_ptr(), raw.cast::<u8>().as_ptr(), bytes.len());
    }
  }
}

/// What is in a `Map`, each key before its value, or in a `Set`.
pub(crate) fn entries<'js>(value: &Value<'js>, is_map: bool) -> Result<Vec<Value<'js>>> {
  // The engine goes over its own collections without an object for every step.
  let from: Function<'js> = value.ctx().globals().get::<_, Object<'js>>("Array")?.get("from")?;
  let list: rquickjs::Array<'js> = from.call((value.clone(),))?;
  if !is_map {
    return list.iter().collect();
  }
  let mut found = Vec::with_capacity(list.len() * 2);
  for pair in list.iter::<rquickjs::Array<'js>>() {
    let pair = pair?;
    found.push(pair.get(0)?);
    found.push(pair.get(1)?);
  }
  Ok(found)
}

/// How V8 names a value that it cannot clone.
pub(crate) fn shown<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> String {
  if value.is_symbol() || value.is_function() {
    let shown = ctx
      .globals()
      .get::<_, Function<'js>>("String")
      .and_then(|string| string.call::<_, Value<'js>>((value.clone(),)))
      .and_then(|shown| text_of(&shown));
    return shown.unwrap_or_else(|_| {
      ctx.catch();
      "The value".to_owned()
    });
  }
  let name = value.as_object().and_then(|object| {
    let class = crate::node::async_context::constructor_of(object).ok()?.into_object()?;
    class.get::<_, String>(PredefinedAtom::Name).ok()
  });
  if name.is_none() {
    ctx.catch();
  }
  format!("#<{}>", name.as_deref().unwrap_or("Object"))
}

/// What is there to be read, and how far that has come.
pub(crate) struct Unread {
  pub bytes: Vec<u8>,
  at: usize,
  pub version: u32,
  /// How many objects there have been.
  count: u32,
  /// Read a view as version 13 may have it, which was wrong for a while.
  is_broken: bool,
  /// Whether it was written by [`Written::near`].
  is_near: bool,
  /// Whether an object may be mentioned again, and is to be found then.
  has_repeats: bool,
}

impl Unread {
  /// What [`Written::near`] has become in another realm.
  pub fn near(bytes: Vec<u8>, has_repeats: bool) -> Self {
    Self {
      version: VERSION,
      is_near: true,
      has_repeats,
      ..Self::new(bytes)
    }
  }

  pub fn new(bytes: Vec<u8>) -> Self {
    Self {
      bytes,
      at: 0,
      version: 0,
      count: 0,
      is_broken: false,
      is_near: false,
      has_repeats: true,
    }
  }

  fn left(&self) -> usize {
    self.bytes.len() - self.at
  }

  /// Whether what is there is of a version that is known.
  pub fn header(&mut self) -> bool {
    if self.bytes.get(self.at) != Some(&tag::VERSION) {
      return false;
    }
    self.at += 1;
    match self.number() {
      Some(version) if (u64::from(OLDEST)..=u64::from(VERSION)).contains(&version) => {
        self.version = u32::try_from(version).unwrap_or(0);
        true
      },
      _ => false,
    }
  }

  #[inline]
  pub fn number(&mut self) -> Option<u64> {
    if let Some(byte @ ..0x80) = self.bytes.get(self.at) {
      self.at += 1;
      return Some(u64::from(*byte));
    }
    let (mut number, mut shift) = (0, 0);
    loop {
      let byte = *self.bytes.get(self.at)?;
      if shift >= 64 {
        return Some(number);
      }
      self.at += 1;
      number |= u64::from(byte & 0x7f) << shift;
      shift += 7;
      if byte & 0x80 == 0 {
        return Some(number);
      }
    }
  }

  /// One of 32 bits, of which any more are left out.
  #[allow(clippy::cast_possible_truncation)]
  pub fn small(&mut self) -> Option<u32> {
    self.number().map(|number| number as u32)
  }

  fn size(&mut self) -> Option<usize> {
    self.number().and_then(|size| usize::try_from(size).ok())
  }

  pub fn double(&mut self) -> Option<f64> {
    let at = self.skip(8)?;
    let bytes = self.bytes[at..at + 8].try_into().ok()?;
    Some(f64::from_ne_bytes(bytes))
  }

  /// Go on by `length` bytes. The answer is where they start.
  pub fn skip(&mut self, length: usize) -> Option<usize> {
    if length > self.left() {
      return None;
    }
    self.at += length;
    Some(self.at - length)
  }

  fn tag(&mut self) -> Option<u8> {
    loop {
      let tag = *self.bytes.get(self.at)?;
      self.at += 1;
      if tag != tag::PADDING {
        return Some(tag);
      }
    }
  }

  fn peek(&self) -> Option<u8> {
    self.bytes[self.at..].iter().find(|tag| **tag != tag::PADDING).copied()
  }
}

/// What makes the objects that the format has nothing for.
pub(crate) trait ReadHost<'js> {
  /// Read an object that [`WriteHost::write`] wrote.
  fn read(&mut self, ctx: &Ctx<'js>, from: &mut Unread) -> Result<Value<'js>>;

  /// The shared memory that goes by this number.
  fn shared(&mut self, _ctx: &Ctx<'js>, _number: u32) -> Result<Option<Value<'js>>> {
    Ok(None)
  }

  /// The buffer that came another way.
  fn transferred(&mut self, _ctx: &Ctx<'js>, _number: u32) -> Result<Option<Value<'js>>> {
    Ok(None)
  }
}

/// Reads one value, and all in it.
struct Reader<'c, 'js, 'h> {
  ctx: &'c Ctx<'js>,
  engine: Engine<'c>,
  from: &'h mut Unread,
  /// Every object by its number, in an array of the engine's: what a host reads in the
  /// middle of this counts on.
  objects: Own<'c>,
  stack: Stack<'c>,
  host: &'h mut dyn ReadHost<'js>,
  /// The names of each layout, and how often there was an object of it.
  layouts: Vec<(Rc<[Id]>, usize)>,
  /// What keeps the names in use that are of this message alone.
  names: Vec<Key<'c>>,
  held: Layouts,
  texts: Vec<Own<'c>>,
  pile: Pile<'c>,
}

/// Read the next value. `objects` is an array for those in it, which is to be the same
/// for all that is read of `from`.
pub(crate) fn read<'js>(
  ctx: &Ctx<'js>,
  from: &mut Unread,
  objects: &Value<'js>,
  host: &mut dyn ReadHost<'js>,
) -> Result<Value<'js>> {
  let engine = Engine::new(ctx);
  let start = (from.at, from.count);
  let mut reader = Reader {
    ctx,
    engine,
    from,
    objects: Own::from_value(objects.clone(), engine),
    stack: Stack::new(engine),
    host,
    layouts: Vec::new(),
    names: Vec::new(),
    // SAFETY: the context outlives the call.
    #[allow(unsafe_code)]
    held: unsafe { Layouts::new(engine.raw()) },
    texts: Vec::new(),
    pile: Pile::new(engine),
  };
  let mut read = reader.value();
  if matches!(read, Err(Error::Unknown)) && reader.from.version == 13 && !reader.from.is_broken {
    (reader.from.at, reader.from.count) = start;
    reader.from.is_broken = true;
    read = reader.value();
  }
  match read {
    Ok(value) => Ok(value.into_value(ctx)),
    Err(Error::Unknown) => Err(unreadable(ctx, "Unable to deserialize cloned data.")),
    Err(error) => Err(error),
  }
}

pub(crate) fn unreadable(ctx: &Ctx<'_>, message: &str) -> Error {
  rquickjs::Exception::throw_message(ctx, message)
}

/// For bytes that are not what they should be. It is told apart from what a script
/// throws, and never leaves this module.
#[inline]
fn wrong<T>(value: Option<T>) -> Result<T> {
  // To have an error at hand is to let go of it each time that there is none.
  match value {
    Some(value) => Ok(value),
    None => Err(Error::Unknown),
  }
}

impl<'c, 'js> Reader<'c, 'js, '_> {
  /// The next object's number, in the order they were written in.
  fn next(&mut self) -> u32 {
    self.from.count += 1;
    self.from.count - 1
  }

  fn remember(&self, number: u32, object: Ref<'_, 'c>) -> Result<()> {
    if !self.from.has_repeats {
      return Ok(());
    }
    self.objects.by_ref().put(number, object.to_own())
  }

  fn global(&self, name: &str) -> Result<Own<'c>> {
    let class: Value<'js> = self.ctx.globals().get(name)?;
    Ok(Own::from_value(class, self.engine))
  }

  fn value(&mut self) -> Result<Own<'c>> {
    self.stack.enter()?;
    let read = self.any();
    self.stack.leave();
    let read = read?;
    if read.by_ref().is_object()
      && self.from.peek() == Some(tag::VIEW)
      && matches!(
        class_of(self.ctx, read.by_ref().raw()),
        Kind::ArrayBuffer | Kind::SharedArrayBuffer
      )
    {
      self.from.tag();
      return self.view(read.by_ref());
    }
    Ok(read)
  }

  fn any(&mut self) -> Result<Own<'c>> {
    let engine = self.engine;
    let tag = wrong(self.from.tag())?;
    Ok(match tag {
      tag::COUNT => {
        wrong(self.from.number())?;
        return self.value();
      },
      tag::UNDEFINED => engine.undefined(),
      tag::NULL => engine.null(),
      tag::TRUE => engine.bool(true),
      tag::FALSE => engine.bool(false),
      tag::INT => {
        let folded = wrong(self.from.small())?;
        engine.int((folded >> 1).cast_signed() ^ -((folded & 1).cast_signed()))
      },
      tag::UINT => engine.number(f64::from(wrong(self.from.small())?)),
      tag::DOUBLE => engine.number(wrong(self.from.double())?),
      tag::BIG_INT => return self.big_int(),
      tag::UTF8 | tag::ONE_BYTE | tag::TWO_BYTE => return self.text(tag),
      tag::AGAIN => {
        let number = wrong(self.from.small())?;
        if number >= self.from.count {
          return Err(Error::Unknown);
        }
        let object = self.objects.by_ref().at(number)?;
        if !object.by_ref().is_object() {
          return Err(Error::Unknown);
        }
        object
      },
      tag::OBJECT => {
        let object = engine.plain(new_object(engine));
        let number = self.next();
        self.remember(number, object.by_ref())?;
        let count = self.properties(object.by_ref(), tag::OBJECT_END)?;
        if wrong(self.from.small())? != count {
          return Err(Error::Unknown);
        }
        object
      },
      tag::RUNS if self.from.is_near => return self.runs(),
      tag::LAYOUT if self.from.is_near => {
        self.layout()?;
        return self.any();
      },
      tag::COMMON_LAYOUT if self.from.is_near => {
        let (number, size) = (wrong(self.from.small())?, wrong(self.from.size())?);
        if let Some(ids) = common::come(self.ctx, number) {
          wrong(self.from.skip(size))?;
          self.layouts.push((ids, IS_HELD));
        } else {
          self.layout()?;
          if let Some((ids, _)) = self.layouts.last() {
            common::keep(self.ctx, number, ids)?;
          }
        }
        return self.any();
      },
      tag::LAID_OUT if self.from.is_near => return self.laid_out(),
      tag::PLAIN_TEXT if self.from.is_near => {
        let length = wrong(self.from.size())?;
        let at = wrong(self.from.skip(length))?;
        engine.text(&self.from.bytes[at..at + length])?
      },
      tag::TEXT_AGAIN if self.from.is_near => {
        let number = wrong(self.from.size())?;
        wrong(self.texts.get(number))?.by_ref().to_own()
      },
      tag::KEPT_TEXT if self.from.is_near => {
        let text = self.any()?;
        self.texts.push(text.by_ref().to_own());
        text
      },
      tag::SPARSE | tag::DENSE => return self.array(tag == tag::DENSE),
      tag::DATE => {
        let time = wrong(self.from.double())?;
        // SAFETY: a live context.
        #[allow(unsafe_code)]
        let date = engine.plain(unsafe { qjs::JS_NewDate(engine.raw(), time) });
        self.numbered(date)?
      },
      tag::TRUE_OBJECT | tag::FALSE_OBJECT | tag::NUMBER_OBJECT | tag::BIG_INT_OBJECT | tag::STRING_OBJECT => {
        let number = self.next();
        let inside = match tag {
          tag::TRUE_OBJECT => engine.bool(true),
          tag::FALSE_OBJECT => engine.bool(false),
          tag::NUMBER_OBJECT => engine.number(wrong(self.from.double())?),
          tag::BIG_INT_OBJECT => self.big_int()?,
          _ => self.string()?,
        };
        let class = self.global("Object")?;
        let undefined = engine.undefined();
        let boxed = class.by_ref().call(undefined.by_ref(), &[inside.by_ref()])?;
        self.remember(number, boxed.by_ref())?;
        boxed
      },
      tag::REG_EXP => return self.reg_exp(),
      tag::MAP | tag::SET => return self.collection(tag == tag::MAP),
      tag::BUFFER | tag::FIXED_BUFFER | tag::GROWING_BUFFER => return self.buffer(tag),
      tag::TRANSFERRED | tag::SHARED => {
        let number = self.next();
        let name = wrong(self.from.small())?;
        let buffer = if tag == tag::SHARED {
          self.host.shared(self.ctx, name)?
        } else {
          self.host.transferred(self.ctx, name)?
        };
        let buffer = Own::from_value(wrong(buffer)?, engine);
        self.remember(number, buffer.by_ref())?;
        buffer
      },
      tag::ERROR => return self.error(),
      tag::HOST => return self.host_object(),
      // Before they had a tag, whatever was not known was the host's.
      _ if self.from.version < 13 => {
        self.from.at -= 1;
        return self.host_object();
      },
      _ => return Err(Error::Unknown),
    })
  }

  fn numbered(&mut self, object: Own<'c>) -> Result<Own<'c>> {
    let number = self.next();
    self.remember(number, object.by_ref())?;
    Ok(object)
  }

  fn host_object(&mut self) -> Result<Own<'c>> {
    let number = self.next();
    let object = Own::from_value(self.host.read(self.ctx, self.from)?, self.engine);
    self.remember(number, object.by_ref())?;
    Ok(object)
  }

  fn text(&mut self, tag: u8) -> Result<Own<'c>> {
    let length = wrong(self.from.small())? as usize;
    let at = wrong(self.from.skip(length))?;
    let bytes = &self.from.bytes[at..at + length];
    match tag {
      tag::TWO_BYTE => {
        if length % 2 == 1 {
          return Err(Error::Unknown);
        }
        crate::utils::weight::check_room(self.ctx, length)?;
        let bytes = &self.from.bytes[at..at + length];
        let (units, _) = bytes.as_chunks();
        let units: Vec<u16> = units.iter().map(|unit| u16::from_ne_bytes(*unit)).collect();
        self.engine.units(&units)
      },
      tag::ONE_BYTE if !bytes.is_ascii() => {
        crate::utils::weight::check_room(self.ctx, length * 2)?;
        let bytes = &self.from.bytes[at..at + length];
        let units: Vec<u16> = bytes.iter().map(|byte| u16::from(*byte)).collect();
        self.engine.units(&units)
      },
      tag::UTF8 => crate::buffer::coding::utf8_text(self.engine, bytes),
      _ => self.engine.text(bytes),
    }
  }

  /// A string within something else, which once had no tag.
  fn string(&mut self) -> Result<Own<'c>> {
    if self.from.version < 12 {
      return self.text(tag::UTF8);
    }
    let text = self.value()?;
    if text.by_ref().is_string() {
      Ok(text)
    } else {
      Err(Error::Unknown)
    }
  }

  fn big_int(&mut self) -> Result<Own<'c>> {
    let shape = wrong(self.from.small())?;
    let length = (shape >> 1) as usize;
    let at = wrong(self.from.skip(length))?;
    let is_negative = shape & 1 == 1;
    if length <= 8 {
      let mut digit = [0; 8];
      digit[..length].copy_from_slice(&self.from.bytes[at..at + length]);
      let digit = u64::from_ne_bytes(digit);
      if !is_negative {
        // SAFETY: a live context.
        #[allow(unsafe_code)]
        return Ok(
          self
            .engine
            .plain(unsafe { qjs::JS_NewBigUint64(self.engine.raw(), digit) }),
        );
      }
    }
    // The digits as text, and what is below zero as what it is short of a power of two.
    let mut digits: Vec<u64> = self.from.bytes[at..at + length]
      .chunks(8)
      .map(|part| {
        let mut digit = [0; 8];
        digit[..part.len()].copy_from_slice(part);
        u64::from_ne_bytes(digit)
      })
      .collect();
    if is_negative {
      digits.push(0);
      let mut carry = true;
      for digit in &mut digits {
        (*digit, carry) = (!*digit).overflowing_add(u64::from(carry));
      }
    }
    let mut text = String::with_capacity(2 + digits.len() * 16);
    text.push_str("0x");
    if digits.is_empty() {
      text.push('0');
    }
    for digit in digits.iter().rev() {
      use std::fmt::Write as _;
      let _ = write!(text, "{digit:016x}");
    }
    let class = self.global("BigInt")?;
    let (undefined, text) = (self.engine.undefined(), self.engine.text(text.as_bytes())?);
    let number = class.by_ref().call(undefined.by_ref(), &[text.by_ref()])?;
    if !is_negative {
      return Ok(number);
    }
    #[allow(clippy::cast_precision_loss)] // No number of bits is past 2^53.
    let width = self.engine.number(digits.len() as f64 * 64.0);
    let name = Name::new(self.ctx, "asIntN")?;
    class.by_ref().invoke(name.id(), &[width.by_ref(), number.by_ref()])
  }

  /// Names and values up to `end`. The answer is how many.
  fn properties(&mut self, object: Ref<'_, 'c>, end: u8) -> Result<u32> {
    let mut count = 0;
    loop {
      let tag = wrong(self.from.peek())?;
      if tag == end {
        self.from.tag();
        return Ok(count);
      }
      let key = if let Some(key) = self.plain_key()? {
        key
      } else {
        let name = self.value()?;
        let name = name.by_ref();
        if !name.is_string() && !name.is_number() {
          return Err(Error::Unknown);
        }
        name.key()?
      };
      let value = self.value()?;
      object.define(key.id(), value)?;
      count += 1;
    }
  }

  /// The name that is next, where it is of plain letters, as most are: it need not be a
  /// string first.
  fn plain_key(&mut self) -> Result<Option<Key<'c>>> {
    let start = self.from.at;
    if matches!(self.from.tag(), Some(tag::ONE_BYTE | tag::PLAIN_TEXT)) {
      let length = wrong(self.from.small())? as usize;
      let at = wrong(self.from.skip(length))?;
      if let Ok(name) = std::str::from_utf8(&self.from.bytes[at..at + length])
        && name.is_ascii()
      {
        return self.engine.key(name).map(Some);
      }
    }
    self.from.at = start;
    Ok(None)
  }

  fn layout(&mut self) -> Result<()> {
    let count = wrong(self.from.size())?;
    let first = self.names.len();
    for _ in 0..count {
      let name = match self.plain_key()? {
        Some(key) => key,
        None => self.value()?.by_ref().key()?,
      };
      self.names.push(name);
    }
    self
      .layouts
      .push((self.names[first..].iter().map(Key::id).collect(), 0));
    Ok(())
  }

  fn laid_out(&mut self) -> Result<Own<'c>> {
    let layout = wrong(self.from.size())?;
    let (names, seen) = wrong(self.layouts.get_mut(layout))?;
    let count = names.len();
    *seen = seen.saturating_add(1);
    if *seen == count * 2 && self.held.pays(count, *seen) {
      let names: Vec<_> = names.iter().map(|name| name.raw()).collect();
      // SAFETY: names that are held for as long as this reads.
      #[allow(unsafe_code)]
      unsafe {
        self.held.hold(&names);
      }
    }
    let object = self.engine.plain(new_object(self.engine));
    let number = self.next();
    self.remember(number, object.by_ref())?;
    for at in 0..count {
      if self.from.bytes.get(self.from.at) == Some(&tag::HOLE) {
        self.from.at += 1;
        continue;
      }
      let value = self.value()?;
      object.by_ref().define(self.layouts[layout].0[at], value)?;
    }
    Ok(object)
  }

  /// The numbers of a run, as an array.
  fn numbers(&mut self, kind: u8, count: usize) -> Result<Own<'c>> {
    let width = if kind == run::DOUBLES { 8 } else { 4 };
    let at = wrong(self.from.skip(wrong(count.checked_mul(width))?))?;
    crate::utils::weight::check_room(self.ctx, count.saturating_mul(size_of::<qjs::JSValue>()))?;
    let bytes = &self.from.bytes[at..at + count * width];
    if kind == run::DOUBLES {
      let (numbers, _) = bytes.as_chunks();
      self
        .engine
        .number_list(numbers.iter().map(|number| f64::from_ne_bytes(*number)))
    } else {
      let (numbers, _) = bytes.as_chunks();
      self
        .engine
        .number_list(numbers.iter().map(|number| f64::from(i32::from_ne_bytes(*number))))
    }
  }

  /// An array that is one run of values. They are all made before it is, where nothing in
  /// them can mean it, and then are put there at once. The answer has how many were before
  /// the first that is missing.
  fn row(&mut self, length: u32) -> Result<Option<(Own<'c>, u32)>> {
    let start = self.from.at;
    let Some(head) = self.from.bytes.get(start..start + 5) else {
      return Ok(None);
    };
    if head[0] != run::VALUES || head[1..] != length.to_ne_bytes() {
      return Ok(None);
    }
    self.from.at += 5;
    // Each is a byte at least.
    if length as usize > self.from.left() {
      return Err(Error::Unknown);
    }
    if length > MANY {
      let size = (length as usize).saturating_mul(size_of::<qjs::JSValue>());
      crate::utils::weight::check_room(self.ctx, size)?;
    }
    let below = self.pile.len();
    let mut first = 0;
    while first < length && self.from.bytes.get(self.from.at) != Some(&tag::HOLE) {
      let item = self.value()?;
      self.pile.put(item);
      first += 1;
    }
    let list = self.pile.list(below)?;
    self.items(list.by_ref(), first..length)?;
    Ok(Some((list, first)))
  }

  /// Items of an array that are put there one at a time, but for those that are none.
  fn items(&mut self, list: Ref<'_, 'c>, places: std::ops::Range<u32>) -> Result<()> {
    for at in places {
      if self.from.bytes.get(self.from.at) == Some(&tag::HOLE) {
        self.from.at += 1;
      } else {
        let item = self.value()?;
        list.put(at, item)?;
      }
    }
    Ok(())
  }

  fn runs(&mut self) -> Result<Own<'c>> {
    let length = wrong(self.from.small())?;
    let number = self.next();
    let mut array = None;
    let mut at = 0;
    let mut is_whole = false;
    if !self.from.has_repeats
      && let Some((list, count)) = self.row(length)?
    {
      is_whole = count == length;
      (array, at) = (Some(list), length);
    }
    while at < length {
      let head = wrong(self.from.skip(5))?;
      let kind = self.from.bytes[head];
      let count = u32::from_ne_bytes(wrong(self.from.bytes[head + 1..head + 5].try_into().ok())?);
      if count == 0 || count > length - at {
        return Err(Error::Unknown);
      }
      if kind == run::VALUES {
        let list = match &array {
          Some(array) => array,
          None => array.insert(self.engine.list(&[])?),
        };
        if at == 0 {
          self.remember(number, list.by_ref())?;
        }
        self.items(list.by_ref(), at..at + count)?;
      } else {
        let numbers = self.numbers(kind, count as usize)?;
        if let Some(list) = &array {
          for item in 0..count {
            list.by_ref().put(at + item, numbers.by_ref().at(item)?)?;
          }
        } else {
          self.remember(number, numbers.by_ref())?;
          array = Some(numbers);
        }
      }
      at += count;
    }
    let array = if let Some(array) = array {
      array
    } else {
      let array = self.engine.list(&[])?;
      self.remember(number, array.by_ref())?;
      array
    };
    let list = array.by_ref();
    if !is_whole && list.len()? != length {
      list.cut(length)?;
    }
    if self.from.bytes.get(self.from.at..self.from.at + 2) == Some(&[tag::DENSE_END, 0]) {
      self.from.at += 2;
      return Ok(array);
    }
    let count = self.properties(list, tag::DENSE_END)?;
    if wrong(self.from.small())? == count {
      Ok(array)
    } else {
      Err(Error::Unknown)
    }
  }

  fn array(&mut self, is_dense: bool) -> Result<Own<'c>> {
    let length = wrong(self.from.small())?;
    // Each item takes a byte at least.
    if is_dense && length as usize > self.from.left() {
      return Err(Error::Unknown);
    }
    let array = self.engine.list(&[])?;
    let list = array.by_ref();
    let number = self.next();
    self.remember(number, list)?;
    if is_dense {
      for at in 0..length {
        if self.from.peek() == Some(tag::HOLE) {
          self.from.tag();
          continue;
        }
        let item = self.value()?;
        if self.from.version >= 11 || !item.by_ref().is_undefined() {
          list.put(at, item)?;
        }
      }
    }
    if list.len()? != length {
      list.cut(length)?;
    }
    let count = self.properties(list, if is_dense { tag::DENSE_END } else { tag::SPARSE_END })?;
    if wrong(self.from.small())? != count || wrong(self.from.small())? != length {
      return Err(Error::Unknown);
    }
    Ok(array)
  }

  fn reg_exp(&mut self) -> Result<Own<'c>> {
    let number = self.next();
    let source = self.string()?;
    let bits = wrong(self.from.small())?;
    if FLAGS.iter().fold(bits, |bits, (_, bit)| bits & !bit) != 0 || bits & (16 | 256) == 16 | 256 {
      return Err(Error::Unknown);
    }
    let flags = FLAGS.iter().filter(|(_, bit)| bits & bit != 0);
    let flags: String = flags.map(|(flag, _)| *flag).collect();
    let flags = self.engine.text(flags.as_bytes())?;
    let class = self.global("RegExp")?;
    let made = class.by_ref().construct(&[source.by_ref(), flags.by_ref()])?;
    self.remember(number, made.by_ref())?;
    Ok(made)
  }

  fn collection(&mut self, is_map: bool) -> Result<Own<'c>> {
    let made = self
      .global(if is_map { "Map" } else { "Set" })?
      .by_ref()
      .construct(&[])?;
    let number = self.next();
    self.remember(number, made.by_ref())?;
    let add = made
      .by_ref()
      .get(Name::new(self.ctx, if is_map { "set" } else { "add" })?.id())?;
    let mut count = 0;
    loop {
      if wrong(self.from.peek())? == if is_map { tag::MAP_END } else { tag::SET_END } {
        self.from.tag();
        break;
      }
      let key = self.value()?;
      if is_map {
        let item = self.value()?;
        add.by_ref().call(made.by_ref(), &[key.by_ref(), item.by_ref()])?;
        count += 2;
      } else {
        add.by_ref().call(made.by_ref(), &[key.by_ref()])?;
        count += 1;
      }
    }
    if wrong(self.from.small())? == count {
      Ok(made)
    } else {
      Err(Error::Unknown)
    }
  }

  fn buffer(&mut self, tag: u8) -> Result<Own<'c>> {
    let number = self.next();
    let length = wrong(self.from.size())?;
    let limit = match tag {
      tag::GROWING_BUFFER => Some(wrong(self.from.size().filter(|limit| *limit >= length))?),
      _ => None,
    };
    let at = wrong(self.from.skip(length))?;
    let bytes = &self.from.bytes[at..at + length];
    let made = if let Some(limit) = limit {
      growing(self.ctx, bytes, limit)?
    } else {
      ArrayBuffer::new_copy(self.ctx.clone(), bytes)?.into_value()
    };
    let made = Own::from_value(made, self.engine);
    if tag == tag::FIXED_BUFFER {
      // SAFETY: a live buffer, that nobody has written to yet.
      #[allow(unsafe_code)]
      unsafe {
        qjs::JS_SetImmutableArrayBuffer(made.by_ref().raw(), true);
      }
    }
    self.remember(number, made.by_ref())?;
    Ok(made)
  }

  fn view(&mut self, buffer: Ref<'_, 'c>) -> Result<Own<'c>> {
    let object: Object<'js> = buffer.to_value(self.ctx).get()?;
    let whole: usize = object.get("byteLength")?;
    let grows = object.get::<_, Option<bool>>("resizable")?.unwrap_or(false);
    let letter = wrong(self.from.small())?;
    let (offset, length) = (wrong(self.from.size())?, wrong(self.from.size())?);
    if offset > whole || length > whole - offset {
      return Err(Error::Unknown);
    }
    let flags = if self.from.version >= 14 || self.from.is_broken {
      wrong(self.from.small())?
    } else {
      0
    };
    let number = self.next();
    let known = VIEWS.iter().find(|(known, ..)| u32::from(*known) == letter);
    let (_, width, kind) = wrong(known)?;
    let is_apart = offset % width != 0 || length % width != 0;
    if is_apart || (flags & (FOLLOWS | GROWS) != 0) != grows {
      return Err(Error::Unknown);
    }
    let class = self.global(wrong(kind.view())?)?;
    #[allow(clippy::cast_precision_loss)] // Both are within a buffer.
    let (offset, length) = (
      self.engine.number(offset as f64),
      self.engine.number((length / width) as f64),
    );
    let made = if flags & FOLLOWS != 0 {
      class.by_ref().construct(&[buffer, offset.by_ref()])?
    } else {
      class.by_ref().construct(&[buffer, offset.by_ref(), length.by_ref()])?
    };
    self.remember(number, made.by_ref())?;
    Ok(made)
  }

  fn error(&mut self) -> Result<Own<'c>> {
    let number = self.next();
    let next = |reader: &mut Self| wrong(reader.from.small());
    let mut part = next(self)?;
    let class = ERRORS.iter().find(|(letter, _)| u32::from(*letter) == part);
    let class = match class {
      Some((_, name)) => {
        part = next(self)?;
        name
      },
      None => "Error",
    };
    let mut texts = [None, None];
    for (letter, text) in b"ms".iter().copied().zip(&mut texts) {
      if part == u32::from(letter) {
        *text = Some(self.string()?.into_value(self.ctx));
        part = next(self)?;
      }
    }
    let error = self.global(class)?.by_ref().construct(&[])?;
    self.remember(number, error.by_ref())?;
    let object: Object<'js> = error.by_ref().to_value(self.ctx).get()?;
    let hidden = |value: Value<'js>| Property::from(value).writable().configurable();
    let [message, stack] = texts;
    if let Some(message) = message {
      object.prop("message", hidden(message))?;
    }
    let stack = stack.unwrap_or_else(|| Value::new_undefined(self.ctx.clone()));
    object.prop("stack", hidden(stack))?;
    if part == u32::from(b'c') {
      let cause = self.value()?.into_value(self.ctx);
      object.prop("cause", hidden(cause))?;
      part = next(self)?;
    }
    if part == u32::from(b'.') {
      Ok(error)
    } else {
      Err(Error::Unknown)
    }
  }
}

fn new_object(engine: Engine<'_>) -> qjs::JSValue {
  // SAFETY: a live context. That it may be an exception is seen when it is written to.
  #[allow(unsafe_code)]
  unsafe {
    qjs::JS_NewObject(engine.raw())
  }
}
