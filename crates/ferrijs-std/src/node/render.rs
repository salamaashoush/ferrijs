//! How a value looks: Node's `util.inspect`, after its own
//! `lib/internal/util/inspect.js`.
//!
//! Each value becomes a list of entries, which go on one line when they are
//! short and shallow enough and on a line each when they are not. Arrays of
//! more than six are set in columns.

use std::borrow::Cow;
use std::ffi::c_void;
use std::fmt::Write as _;

use rquickjs::atom::PredefinedAtom;
use rquickjs::function::This;
use rquickjs::{Ctx, Function, JsLifetime, Object, Result, Value, qjs};

use super::async_context::behind;
use super::inspect::strip_ansi;

/// How deep a value is followed when a script asks for all of it. Every level
/// takes native stack, which a script must not be able to run out of.
const DEEPEST: usize = 50;
/// The most a rendering may come to. What is left after that is only named.
const LONGEST: usize = 1 << 24;
/// Arrays longer than this are not searched for named properties: the engine
/// lists every index to find them.
const SEARCHED: usize = 1 << 16;

/// `util.inspect`'s `compact`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Compact {
  /// This many inner levels share a line, if it is short enough.
  Levels(usize),
  Always,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Getters {
  Named,
  All,
  WithoutSetter,
  WithSetter,
}

#[allow(clippy::struct_excessive_bools)] // One for each of Node's options.
#[derive(Clone)]
pub(crate) struct Options<'js> {
  pub depth: usize,
  /// Whether not even the value itself is opened, which a negative depth asks.
  pub closed: bool,
  pub colors: bool,
  /// Drop the escape sequences in text the script supplied, where it would
  /// reach a terminal as it stands.
  pub sanitize: bool,
  pub custom: bool,
  pub show_hidden: bool,
  pub show_proxy: bool,
  pub max_array: usize,
  pub max_string: usize,
  pub break_length: usize,
  pub compact: Compact,
  pub sorted: bool,
  pub compare: Option<Function<'js>>,
  pub getters: Getters,
  pub separators: bool,
}

impl Default for Options<'_> {
  fn default() -> Self {
    Self {
      depth: 2,
      closed: false,
      colors: false,
      sanitize: false,
      custom: true,
      show_hidden: false,
      show_proxy: false,
      max_array: 100,
      max_string: 10_000,
      break_length: 80,
      compact: Compact::Levels(3),
      sorted: false,
      compare: None,
      getters: Getters::Named,
      separators: false,
    }
  }
}

impl<'js> Options<'js> {
  /// What a script passed to `util.inspect`, over the defaults.
  pub(crate) fn read(given: &Object<'js>) -> Result<Self> {
    let mut options = Self::default();
    // `null` and `Infinity` both mean no limit; anything negative means none
    // at all.
    let limit = |name: &str, default: usize| -> Result<usize> {
      let value: Value<'js> = given.get(name)?;
      if value.is_null() {
        return Ok(usize::MAX);
      }
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Saturates, as wanted.
      Ok(value.as_number().map_or(default, |n| n.max(0.0) as usize))
    };
    let flag = |name: &str, default: bool| -> Result<bool> {
      let value: Value<'js> = given.get(name)?;
      if value.is_undefined() {
        return Ok(default);
      }
      Ok(value.get::<rquickjs::Coerced<bool>>()?.0)
    };
    options.depth = limit("depth", options.depth)?;
    options.closed = given
      .get::<_, Value<'js>>("depth")?
      .as_number()
      .is_some_and(|depth| depth < 0.0);
    options.max_array = limit("maxArrayLength", options.max_array)?;
    options.max_string = limit("maxStringLength", options.max_string)?;
    options.break_length = limit("breakLength", options.break_length)?;
    options.colors = flag("colors", options.colors)?;
    options.custom = flag("customInspect", options.custom)?;
    options.show_hidden = flag("showHidden", options.show_hidden)?;
    options.show_proxy = flag("showProxy", options.show_proxy)?;
    options.separators = flag("numericSeparator", options.separators)?;
    let compact: Value<'js> = given.get("compact")?;
    options.compact = match (compact.as_bool(), compact.as_number()) {
      (Some(true), _) => Compact::Always,
      (Some(false), _) => Compact::Levels(0),
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Saturates.
      (_, Some(levels)) => Compact::Levels(levels.max(0.0) as usize),
      _ => options.compact,
    };
    let sorted: Value<'js> = given.get("sorted")?;
    options.compare = sorted.as_function().cloned();
    options.sorted = options.compare.is_some() || sorted.as_bool().unwrap_or(false);
    let getters: Value<'js> = given.get("getters")?;
    options.getters = match getters.as_string().map(rquickjs::String::to_string).transpose()? {
      Some(which) if which == "get" => Getters::WithoutSetter,
      Some(which) if which == "set" => Getters::WithSetter,
      _ if getters.as_bool().unwrap_or(false) => Getters::All,
      _ => Getters::Named,
    };
    Ok(options)
  }

  /// The options as a custom inspector is given them.
  fn to_object(&self, ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;
    #[allow(clippy::cast_precision_loss)] // No limit worth setting is that large.
    let number = |limit: usize| {
      if limit == usize::MAX {
        f64::INFINITY
      } else {
        limit as f64
      }
    };
    object.set("showHidden", self.show_hidden)?;
    object.set("depth", if self.closed { -1.0 } else { number(self.depth) })?;
    object.set("colors", self.colors)?;
    object.set("customInspect", self.custom)?;
    object.set("showProxy", self.show_proxy)?;
    object.set("maxArrayLength", number(self.max_array))?;
    object.set("maxStringLength", number(self.max_string))?;
    object.set("breakLength", number(self.break_length))?;
    match self.compact {
      Compact::Always => object.set("compact", true)?,
      Compact::Levels(0) => object.set("compact", false)?,
      Compact::Levels(levels) => object.set("compact", levels)?,
    }
    match &self.compare {
      Some(compare) => object.set("sorted", compare.clone())?,
      None => object.set("sorted", self.sorted)?,
    }
    match self.getters {
      Getters::Named => object.set("getters", false)?,
      Getters::All => object.set("getters", true)?,
      Getters::WithoutSetter => object.set("getters", "get")?,
      Getters::WithSetter => object.set("getters", "set")?,
    }
    object.set("numericSeparator", self.separators)?;
    let colors = self.colors;
    object.set(
      "stylize",
      Function::new(ctx.clone(), move |text: rquickjs::Coerced<String>, style: String| {
        let style = STYLES.iter().find(|(name, _)| *name == style);
        paint(colors, style.map(|(_, style)| *style), text.0)
      })?,
    )?;
    Ok(object)
  }
}

/// The codes that start and end a style.
pub(crate) type Style = (u8, u8);
const NUMBER: Style = (33, 39);
const STRING: Style = (32, 39);
const SPECIAL: Style = (36, 39);
const UNDEFINED: Style = (90, 39);
const NULL: Style = (1, 22);
const DATE: Style = (35, 39);
const REGEXP: Style = (31, 39);

/// `util.inspect.styles`, by the names a custom inspector uses.
const STYLES: &[(&str, Style)] = &[
  ("special", SPECIAL),
  ("number", NUMBER),
  ("bigint", NUMBER),
  ("boolean", NUMBER),
  ("undefined", UNDEFINED),
  ("null", NULL),
  ("string", STRING),
  ("symbol", STRING),
  ("date", DATE),
  ("regexp", REGEXP),
  ("module", (4, 24)),
];

fn paint(colors: bool, style: Option<Style>, text: String) -> String {
  match style {
    Some((start, end)) if colors => format!("\u{1b}[{start}m{text}\u{1b}[{end}m"),
    _ => text,
  }
}

/// How many columns `text` takes, its colours aside.
pub(super) fn width(text: &str) -> usize {
  strip_ansi(text)
    .chars()
    .map(|c| match u32::from(c) {
      0x300..=0x36f | 0x200b..=0x200f | 0xfe00..=0xfe0f => 0,
      0x1100..=0x115f
      | 0x2e80..=0xa4cf
      | 0xac00..=0xd7a3
      | 0xf900..=0xfaff
      | 0xfe30..=0xfe6f
      | 0xff00..=0xff60
      | 0xffe0..=0xffe6
      | 0x1f300..=0x1f64f
      | 0x1f900..=0x1f9ff
      | 0x20000..=0x3fffd => 2,
      _ => 1,
    })
    .sum()
}

fn more(count: usize, what: &str) -> String {
  format!("{count} more {what}{}", if count > 1 { "s" } else { "" })
}

fn own_atom(name: PredefinedAtom) -> qjs::JSAtom {
  name as qjs::JSAtom
}

/// An own property as it is defined, read without calling a getter.
struct Slot<'js> {
  value: Value<'js>,
  getter: Value<'js>,
  setter: Value<'js>,
  enumerable: bool,
  writable: bool,
}

#[allow(unsafe_code)]
fn slot<'js>(object: &Object<'js>, atom: qjs::JSAtom) -> Result<Option<Slot<'js>>> {
  let ctx = object.ctx();
  let mut slot = std::mem::MaybeUninit::<qjs::JSPropertyDescriptor>::zeroed();
  // SAFETY: the object is live in this context. The descriptor is filled in,
  // and its values are the caller's to free, when the call answers 1.
  unsafe {
    match qjs::JS_GetOwnProperty(ctx.as_raw().as_ptr(), slot.as_mut_ptr(), object.as_raw(), atom) {
      0 => Ok(None),
      1 => {
        let slot = slot.assume_init();
        let flag = |flag: u32| slot.flags & flag.cast_signed() != 0;
        Ok(Some(Slot {
          value: Value::from_raw(ctx.clone(), slot.value),
          getter: Value::from_raw(ctx.clone(), slot.getter),
          setter: Value::from_raw(ctx.clone(), slot.setter),
          enumerable: flag(qjs::JS_PROP_ENUMERABLE),
          writable: flag(qjs::JS_PROP_WRITABLE),
        }))
      },
      _ => Err(rquickjs::Error::Exception),
    }
  }
}

/// The names of an object's own properties.
struct Keys<'js> {
  ctx: Ctx<'js>,
  table: *mut qjs::JSPropertyEnum,
  count: u32,
  /// Which of them to show, in order.
  shown: Vec<qjs::JSAtom>,
}

impl<'js> Keys<'js> {
  #[allow(unsafe_code)]
  fn of(object: &Object<'js>, hidden: bool, indices: bool) -> Result<Self> {
    let ctx = object.ctx().clone();
    let mut flags = qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_SYMBOL_MASK;
    if !hidden {
      flags |= qjs::JS_GPN_ENUM_ONLY;
    }
    let mut table = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: a live object; the table is freed with the atoms in it on drop.
    let atoms = unsafe {
      let raw = ctx.as_raw().as_ptr();
      if qjs::JS_GetOwnPropertyNames(
        raw,
        &raw mut table,
        &raw mut count,
        object.as_raw(),
        flags.cast_signed(),
      ) < 0
      {
        return Err(rquickjs::Error::Exception);
      }
      if count == 0 {
        &[]
      } else {
        std::slice::from_raw_parts(table, count as usize)
      }
    };
    // An index is kept in the atom itself, marked by its top bit.
    let shown = atoms
      .iter()
      .map(|key| key.atom)
      .filter(|atom| indices || atom >> 31 == 0)
      .collect();
    Ok(Self {
      ctx,
      table,
      count,
      shown,
    })
  }

  fn none(ctx: &Ctx<'js>) -> Self {
    Self {
      ctx: ctx.clone(),
      table: std::ptr::null_mut(),
      count: 0,
      shown: Vec::new(),
    }
  }

  fn hide(&mut self, atom: PredefinedAtom) {
    self.shown.retain(|shown| *shown != own_atom(atom));
  }
}

impl Drop for Keys<'_> {
  #[allow(unsafe_code)]
  fn drop(&mut self) {
    if !self.table.is_null() {
      // SAFETY: the table and count the engine gave, freed once.
      unsafe { qjs::JS_FreePropertyEnum(self.ctx.as_raw().as_ptr(), self.table, self.count) };
    }
  }
}

/// The bytes the engine gives for a string. A surrogate with no partner comes
/// as the three bytes it would take, which is not UTF-8.
#[allow(unsafe_code)]
pub(crate) fn with_text<R>(value: &Value<'_>, read: impl FnOnce(&[u8]) -> R) -> Result<R> {
  let raw = value.ctx().as_raw().as_ptr();
  let mut length: qjs::size_t = 0;
  // SAFETY: a live value; the buffer is freed once `read` is done with it.
  unsafe {
    let text = qjs::JS_ToCStringLen2(raw, &raw mut length, value.as_raw(), false);
    if text.is_null() {
      return Err(rquickjs::Error::Exception);
    }
    let bytes = std::slice::from_raw_parts(text.cast::<u8>(), usize::try_from(length).unwrap_or(0));
    let answer = read(bytes);
    qjs::JS_FreeCString(raw, text);
    Ok(answer)
  }
}

fn hex(bytes: &[u8], most: usize) -> String {
  let mut text = String::with_capacity(bytes.len().min(most) * 3);
  for (index, byte) in bytes.iter().take(most).enumerate() {
    let _ = write!(text, "{}{byte:02x}", if index > 0 { " " } else { "" });
  }
  if bytes.len() > most {
    let _ = write!(text, " ... {}", more(bytes.len() - most, "byte"));
  }
  text
}

/// `<Buffer 68 69>`
pub(crate) fn buffer_text<'js>(ctx: &Ctx<'js>, buffer: &Value<'js>) -> Result<String> {
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It is no less than zero.
  let most = buffer_bytes_shown(ctx) as usize;
  let bytes = crate::utils::bytes::ObjectBytes::from(ctx, buffer)?;
  Ok(format!("<Buffer {}>", hex(bytes.as_bytes(ctx)?, most)))
}

/// `buffer.INSPECT_MAX_BYTES`, where a script changed it.
#[derive(Clone, Copy)]
struct MostBytes(f64);

// SAFETY: a number.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for MostBytes {
  type Changed<'to> = MostBytes;
}

pub(crate) fn buffer_bytes_shown(ctx: &Ctx<'_>) -> f64 {
  ctx.userdata::<MostBytes>().map_or(50.0, |most| most.0)
}

pub(crate) fn show_buffer_bytes(ctx: &Ctx<'_>, most: f64) {
  crate::utils::userdata::keep(ctx, MostBytes(most));
}

pub(crate) fn text_of(value: &Value<'_>) -> Result<String> {
  with_text(value, |bytes| String::from_utf8_lossy(bytes).into_owned())
}

#[allow(unsafe_code)]
fn atom_value<'js>(ctx: &Ctx<'js>, atom: qjs::JSAtom) -> Value<'js> {
  // SAFETY: an atom of this runtime; the call makes a value of its own.
  unsafe { Value::from_raw(ctx.clone(), qjs::JS_AtomToValue(ctx.as_raw().as_ptr(), atom)) }
}

/// Put a string in the quotes that need the least escaping, and escape the
/// rest.
pub(crate) fn quote(bytes: &[u8]) -> String {
  let has = |wanted: &[u8]| bytes.windows(wanted.len()).any(|found| found == wanted);
  let quote = if !has(b"'") {
    '\''
  } else if !has(b"\"") {
    '"'
  } else if !has(b"`") && !has(b"${") {
    '`'
  } else {
    '\''
  };
  let mut out = String::with_capacity(bytes.len() + 2);
  out.push(quote);
  let mut rest = bytes;
  while !rest.is_empty() {
    let (valid, invalid) = match std::str::from_utf8(rest) {
      Ok(text) => (text, &[][..]),
      Err(error) => {
        let (valid, invalid) = rest.split_at(error.valid_up_to());
        (std::str::from_utf8(valid).unwrap_or_default(), invalid)
      },
    };
    for c in valid.chars() {
      match c {
        '\\' => out.push_str("\\\\"),
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        '\u{8}' => out.push_str("\\b"),
        '\u{c}' => out.push_str("\\f"),
        c if c == quote => {
          out.push('\\');
          out.push(c);
        },
        '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}' => {
          let _ = write!(out, "\\x{:02X}", u32::from(c));
        },
        c => out.push(c),
      }
    }
    rest = match invalid {
      [] => &[],
      [0xed, high, low, rest @ ..] => {
        let unit = 0xd000 | (u32::from(high & 0x3f) << 6) | u32::from(low & 0x3f);
        let _ = write!(out, "\\u{unit:x}");
        rest
      },
      [_, rest @ ..] => {
        out.push(char::REPLACEMENT_CHARACTER);
        rest
      },
    };
  }
  out.push(quote);
  out
}

/// A number as JavaScript writes it, but for the sign of zero.
pub(crate) fn number_text(value: &Value<'_>) -> Result<String> {
  if let Some(int) = value.as_int() {
    return Ok(int.to_string());
  }
  if value
    .as_float()
    .is_some_and(|number| number == 0.0 && number.is_sign_negative())
  {
    return Ok("-0".to_owned());
  }
  text_of(value)
}

/// Underscores between the thousands, from the point outwards.
fn separated(number: &str) -> String {
  if number.contains(['e', 'N', 'I']) {
    return number.to_owned();
  }
  let (sign, digits) = number.strip_prefix('-').map_or(("", number), |digits| ("-", digits));
  let (whole, fraction) = digits.split_once('.').map_or((digits, None), |(w, f)| (w, Some(f)));
  let mut out = sign.to_owned();
  for (at, digit) in whole.chars().enumerate() {
    if at > 0 && (whole.len() - at).is_multiple_of(3) {
      out.push('_');
    }
    out.push(digit);
  }
  if let Some(fraction) = fraction {
    out.push('.');
    for (at, digit) in fraction.chars().enumerate() {
      if at > 0 && at.is_multiple_of(3) {
        out.push('_');
      }
      out.push(digit);
    }
  }
  out
}

/// `Foo(2) [Tag] `: what stands in front of the brace.
fn prefix(constructor: Option<&str>, tag: &str, fallback: &str, size: &str) -> String {
  match constructor {
    None if !tag.is_empty() && fallback != tag => format!("[{fallback}{size}: null prototype] [{tag}] "),
    None => format!("[{fallback}{size}: null prototype] "),
    Some(name) if tag.is_empty() || tag.rsplit('.').next() == Some(name) => {
      format!("{}{size} ", if tag.is_empty() { name } else { tag })
    },
    Some(name) => format!("{name}{size} [{tag}] "),
  }
}

/// What entries belong to: an array's may be set in columns.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
  Object,
  Array,
}

/// A value taken apart, before it is put on lines.
struct Parts<'js> {
  base: String,
  open: String,
  close: &'static str,
  entries: Vec<String>,
  keys: Keys<'js>,
  shape: Shape,
  /// Whether every element is a number, which lines them up on the right.
  numbers: bool,
}

pub(crate) struct Printer<'js> {
  ctx: Ctx<'js>,
  options: Options<'js>,
  /// The objects being rendered, outermost first.
  seen: Vec<*mut c_void>,
  /// Those met again inside themselves.
  circular: Vec<*mut c_void>,
  indent: usize,
  /// The innermost level reached so far.
  deepest: usize,
  written: usize,
  /// `util.inspect.custom`, looked for on every object.
  custom: Option<rquickjs::Symbol<'js>>,
}

impl<'js> Printer<'js> {
  pub(crate) fn new(ctx: &Ctx<'js>, options: Options<'js>) -> Self {
    Self {
      ctx: ctx.clone(),
      options,
      seen: Vec::new(),
      circular: Vec::new(),
      indent: 0,
      deepest: 0,
      written: 0,
      custom: None,
    }
  }

  fn style(&self, style: Style, text: impl Into<String>) -> String {
    paint(self.options.colors, Some(style), text.into())
  }

  /// Text a script supplied, shown as it is.
  fn supplied(&self, text: String) -> String {
    if self.options.sanitize && text.contains('\u{1b}') {
      strip_ansi(&text).into_owned()
    } else {
      text
    }
  }

  fn too_deep(&self, level: usize) -> bool {
    self.options.closed || level > self.options.depth.min(DEEPEST) || self.written > LONGEST
  }

  pub(crate) fn print(&mut self, value: &Value<'js>, level: usize) -> Result<String> {
    let printed = match value.as_object() {
      Some(object) => self.object(object, level)?,
      None => self.primitive(value)?,
    };
    self.written = self.written.saturating_add(printed.len());
    Ok(printed)
  }

  fn primitive(&self, value: &Value<'js>) -> Result<String> {
    use rquickjs::Type;

    let number = |text: String| {
      if self.options.separators {
        separated(&text)
      } else {
        text
      }
    };
    Ok(match value.type_of() {
      Type::String => return self.string(value),
      Type::Int | Type::Float => self.style(NUMBER, number(number_text(value)?)),
      Type::BigInt => self.style(NUMBER, number(text_of(value)?) + "n"),
      Type::Bool => self.style(NUMBER, if value.as_bool() == Some(true) { "true" } else { "false" }),
      Type::Null => self.style(NULL, "null"),
      Type::Symbol => self.style(STRING, self.symbol(value)?),
      _ => self.style(UNDEFINED, "undefined"),
    })
  }

  fn symbol(&self, value: &Value<'js>) -> Result<String> {
    let Some(symbol) = value.as_symbol() else {
      return Ok(String::new());
    };
    let description = symbol.description()?;
    let description = if description.is_undefined() {
      String::new()
    } else {
      text_of(&description)?
    };
    // Escaped as in quotes, without the quotes.
    let quoted = quote(description.as_bytes());
    Ok(format!("Symbol({})", &quoted[1..quoted.len() - 1]))
  }

  fn string(&self, value: &Value<'js>) -> Result<String> {
    with_text(value, |bytes| {
      let mut bytes = bytes;
      let mut trailer = String::new();
      if bytes.len() > self.options.max_string {
        let text = String::from_utf8_lossy(bytes);
        let length = text.chars().count();
        if length > self.options.max_string {
          let kept: usize = text.chars().take(self.options.max_string).map(char::len_utf8).sum();
          bytes = &bytes[..kept.min(bytes.len())];
          trailer = format!("... {}", more(length - self.options.max_string, "character"));
        }
      }
      let room = self.options.break_length.saturating_sub(self.indent + 4);
      if self.options.compact != Compact::Always && bytes.len() > 16 && bytes.len() > room {
        let lines: Vec<String> = bytes
          .split_inclusive(|byte| *byte == b'\n')
          .map(|line| self.style(STRING, quote(line)))
          .collect();
        return lines.join(&format!(" +\n{}", " ".repeat(self.indent + 2))) + &trailer;
      }
      self.style(STRING, quote(bytes)) + &trailer
    })
  }

  #[allow(unsafe_code)]
  fn object(&mut self, given: &Object<'js>, level: usize) -> Result<String> {
    let mut object = given.clone();
    let mut proxies = 0;
    // Looked through before anything is read, or its traps would run.
    // SAFETY: a live object; each call answers a value of its own.
    while unsafe { qjs::JS_IsProxy(object.as_raw()) } {
      let raw = self.ctx.as_raw().as_ptr();
      let target = unsafe { Value::from_raw(self.ctx.clone(), qjs::JS_GetProxyTarget(raw, object.as_raw())) };
      let Some(target) = target.as_object().cloned() else {
        // Asking a revoked one throws.
        let _ = self.ctx.catch();
        return Ok(self.style(SPECIAL, "<Revoked Proxy>"));
      };
      if self.options.show_proxy {
        if self.too_deep(level) {
          return Ok(self.style(SPECIAL, "Proxy [Array]"));
        }
        let handler = unsafe { Value::from_raw(self.ctx.clone(), qjs::JS_GetProxyHandler(raw, object.as_raw())) };
        self.indent += 2;
        let entries = vec![
          self.print(target.as_value(), level + 1)?,
          self.print(&handler, level + 1)?,
        ];
        self.indent -= 2;
        return Ok(self.lines(entries, "", "Proxy [", "]", Shape::Array, false, level + 1));
      }
      object = target;
      proxies += 1;
    }

    if self.options.custom
      && let Some(custom) = self.customized(given, &object, level)?
    {
      return Ok(custom);
    }

    let mut printed = self.unless_circular(&object, level)?;
    for _ in 0..proxies {
      printed = format!("{}{printed}{}", self.style(SPECIAL, "Proxy("), self.style(SPECIAL, ")"));
    }
    Ok(printed)
  }

  /// What the object's own `[util.inspect.custom]` makes of it.
  fn customized(&mut self, given: &Object<'js>, object: &Object<'js>, level: usize) -> Result<Option<String>> {
    let symbol = match &self.custom {
      Some(symbol) => symbol.clone(),
      None => self
        .custom
        .insert(rquickjs::Symbol::new_global(
          self.ctx.clone(),
          "nodejs.util.inspect.custom",
        )?)
        .clone(),
    };
    let Some(custom) = object.get::<_, Value<'js>>(symbol)?.into_function() else {
      return Ok(None);
    };
    // A class's prototype has the method too, and nothing to call it on.
    if let Some(constructor) = slot(object, own_atom(PredefinedAtom::Constructor))?
      && let Some(constructor) = constructor.value.as_object()
      && constructor.get::<_, Value<'js>>(PredefinedAtom::Prototype)? == *object.as_value()
    {
      return Ok(None);
    }
    let options = self.options.to_object(&self.ctx)?;
    let inspect: Value<'js> = super::util::util_object(&self.ctx)?.get("inspect")?;
    // Below zero it means the object is deeper than asked for.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_wrap)] // Small, or no limit at all.
    let left = if self.options.closed {
      -1.0
    } else if self.options.depth == usize::MAX {
      f64::INFINITY
    } else {
      self.options.depth as f64 - level as f64
    };
    let made: Value<'js> = custom.call((This(given.clone()), left, options, inspect))?;
    if made == *given.as_value() {
      return Ok(None);
    }
    if !made.is_string() {
      return self.print(&made, level).map(Some);
    }
    let text = self.supplied(text_of(&made)?);
    Ok(Some(text.replace('\n', &format!("\n{}", " ".repeat(self.indent)))))
  }

  #[allow(unsafe_code)]
  fn unless_circular(&mut self, object: &Object<'js>, level: usize) -> Result<String> {
    // SAFETY: only the address is used, to tell objects apart.
    let address = unsafe { qjs::JS_VALUE_GET_PTR(object.as_raw()) };
    if self.seen.contains(&address) {
      let index = self.circular.iter().position(|known| *known == address);
      let index = index.unwrap_or_else(|| {
        self.circular.push(address);
        self.circular.len() - 1
      });
      return Ok(self.style(SPECIAL, format!("[Circular *{}]", index + 1)));
    }

    let mut class = self.class_of(object);
    let constructor = self.constructor_of(object, &class)?;
    // Node asks whether it is an instance of `Error`, which a `DOMException` is too.
    if matches!(&*class, "Object" | "RustClass")
      && !matches!(constructor.as_deref(), None | Some("Object"))
      && self.is_error(object)?
    {
      class = "Error".into();
    }
    let constructor = constructor.as_deref();
    let tag = self.tag_of(object, constructor)?;
    self.seen.push(address);
    let parts = self.parts(object, &class, constructor, &tag, level);
    self.seen.pop();
    let mut parts = match parts? {
      Ok(parts) => parts,
      Err(whole) => return Ok(whole),
    };

    if self.options.sorted {
      self.sort(&mut parts)?;
    }
    if let Some(index) = self.circular.iter().position(|known| *known == address) {
      let reference = self.style(SPECIAL, format!("<ref *{}>", index + 1));
      if self.options.compact == Compact::Always {
        parts.open = format!("{reference} {}", parts.open);
      } else if parts.base.is_empty() {
        parts.base = reference;
      } else {
        parts.base = format!("{reference} {}", parts.base);
      }
    }
    Ok(self.lines(
      parts.entries,
      &parts.base,
      &parts.open,
      parts.close,
      parts.shape,
      parts.numbers,
      level + 1,
    ))
  }

  /// The engine's own name for what kind of object this is, whatever the
  /// script has done to its prototype.
  #[allow(unsafe_code)]
  fn class_of(&self, object: &Object<'js>) -> Cow<'static, str> {
    if object.is_array() {
      return Cow::Borrowed("Array");
    }
    // SAFETY: a live object of this runtime, and an atom the call hands over.
    unsafe {
      let class = qjs::JS_GetClassID(object.as_raw());
      // An ordinary object, the first class there is.
      if class == 1 {
        return Cow::Borrowed("Object");
      }
      let raw = self.ctx.as_raw().as_ptr();
      let atom = qjs::JS_GetClassName(qjs::JS_GetRuntime(raw), class);
      let name = text_of(&atom_value(&self.ctx, atom));
      qjs::JS_FreeAtom(raw, atom);
      name.map_or(Cow::Borrowed("Object"), Cow::Owned)
    }
  }

  /// The name of what made the object, or `None` for one with no prototype.
  #[allow(unsafe_code)]
  fn constructor_of(&self, object: &Object<'js>, class: &str) -> Result<Option<Cow<'static, str>>> {
    let raw = self.ctx.as_raw().as_ptr();
    // Nearly every object is a plain one or an array, made by what its class
    // says unless it has a `constructor` of its own.
    if matches!(class, "Object" | "Array") && slot(object, own_atom(PredefinedAtom::Constructor))?.is_none() {
      // SAFETY: a live object. Each prototype is handed over and freed, and
      // only the addresses are compared.
      let plain = unsafe {
        let made = qjs::JS_GetPrototype(raw, object.as_raw());
        let usual = qjs::JS_GetClassProto(raw, qjs::JS_GetClassID(object.as_raw()));
        let same = qjs::JS_IsStrictEqual(raw, made, usual);
        qjs::JS_FreeValue(raw, made);
        qjs::JS_FreeValue(raw, usual);
        same
      };
      if plain {
        return Ok(Some(Cow::Borrowed(if class == "Array" { "Array" } else { "Object" })));
      }
    }
    let mut holder = Some(object.clone());
    while let Some(current) = holder {
      if let Some(constructor) = slot(&current, own_atom(PredefinedAtom::Constructor))?
        && let class = behind(&constructor.getter).unwrap_or(constructor.value)
        && let Some(function) = class.as_function()
      {
        let name: Value<'js> = function.as_object().map_or_else(
          || Ok(Value::new_undefined(self.ctx.clone())),
          |function| function.get(PredefinedAtom::Name),
        )?;
        // SAFETY: two live values.
        let made = unsafe { qjs::JS_IsInstanceOf(raw, object.as_raw(), function.as_raw()) };
        if made < 0 {
          let _ = self.ctx.catch();
        }
        if made == 1 && name.is_string() {
          let name = text_of(&name)?;
          if !name.is_empty() {
            return Ok(Some(Cow::Owned(self.supplied(name))));
          }
        }
      }
      holder = current.get_prototype();
    }
    Ok(object.get_prototype().map(|_| {
      let class = if class == "Function" { "Function" } else { "Object" };
      Cow::Owned(format!("{class} <[Object: null prototype] {{}}>"))
    }))
  }

  fn tag_of(&self, object: &Object<'js>, constructor: Option<&str>) -> Result<String> {
    let tag: Value<'js> = object.get(PredefinedAtom::SymbolToStringTag).unwrap_or_else(|_| {
      let _ = self.ctx.catch();
      Value::new_undefined(self.ctx.clone())
    });
    if !tag.is_string() {
      return Ok(String::new());
    }
    // One that shows among the properties would be there twice.
    let own = slot(object, own_atom(PredefinedAtom::SymbolToStringTag))?;
    if own.is_some_and(|own| own.enumerable || self.options.show_hidden) {
      return Ok(String::new());
    }
    let tag = self.supplied(text_of(&tag)?);
    Ok(if constructor == Some(tag.as_str()) {
      String::new()
    } else {
      tag
    })
  }

  /// Take the object apart, or answer the whole of it when there is nothing
  /// inside to show.
  #[allow(clippy::too_many_lines)] // One arm for each kind of object.
  fn parts(
    &mut self,
    object: &Object<'js>,
    class: &str,
    constructor: Option<&str>,
    tag: &str,
    level: usize,
  ) -> Result<std::result::Result<Parts<'js>, String>> {
    let hidden = self.options.show_hidden;
    let mut parts = Parts {
      base: String::new(),
      open: "{".to_owned(),
      close: "}",
      entries: Vec::new(),
      keys: Keys::none(&self.ctx),
      shape: Shape::Object,
      numbers: false,
    };
    let deep = self.too_deep(level);
    let named = |fallback: &str| {
      let mut name = prefix(constructor, tag, fallback, "");
      name.pop();
      if constructor.is_some() {
        format!("[{name}]")
      } else {
        name
      }
    };

    let typed = class.ends_with("Array") && class != "Array";
    if class == "Array" || typed {
      let length: usize = object.get(PredefinedAtom::Length)?;
      if typed && self.options.custom && constructor == Some("Buffer") {
        return Ok(Err(buffer_text(&self.ctx, object.as_value())?));
      }
      let start = if typed || constructor != Some("Array") || !tag.is_empty() {
        prefix(constructor, tag, class, &format!("({length})"))
      } else {
        String::new()
      };
      if hidden || length <= SEARCHED {
        parts.keys = Keys::of(object, hidden, false)?;
      }
      if length == 0 && parts.keys.shown.is_empty() {
        return Ok(Err(format!("{start}[]")));
      }
      if deep {
        return Ok(Err(self.style(SPECIAL, named(class))));
      }
      (parts.open, parts.close, parts.shape) = (format!("{start}["), "]", Shape::Array);
      self.elements(&mut parts, object, length, typed, level)?;
    } else if matches!(class, "Map" | "Set") {
      let size: usize = object.get("size").unwrap_or_default();
      let start = prefix(constructor, tag, class, &format!("({size})"));
      parts.keys = Keys::of(object, hidden, true)?;
      if size == 0 && parts.keys.shown.is_empty() {
        return Ok(Err(format!("{start}{{}}")));
      }
      if deep {
        return Ok(Err(self.style(SPECIAL, named(class))));
      }
      parts.open = format!("{start}{{");
      parts.entries = self.collection(object, class == "Map", size, level)?;
    } else {
      parts.keys = Keys::of(object, hidden, class != "String")?;
      let mut whole = None;
      match class {
        _ if object.is_function() => {
          parts.base = self.function(object, class, constructor, tag)?;
          whole = Some(self.style(SPECIAL, parts.base.clone()));
        },
        "RegExp" => {
          let source: Value<'js> = object.get("source")?;
          let flags: Value<'js> = object.get("flags")?;
          let mut text = self.supplied(format!("/{}/{}", text_of(&source)?, text_of(&flags)?));
          if constructor != Some("RegExp") || !tag.is_empty() {
            text = prefix(constructor, tag, "RegExp", "") + &text;
          }
          parts.base = self.style(REGEXP, text);
          whole = Some(parts.base.clone());
        },
        "Date" => {
          let iso: Function<'js> = self.primordial("Date", "toISOString")?;
          let mut text = iso.call::<_, String>((This(object.clone()),)).unwrap_or_else(|_| {
            let _ = self.ctx.catch();
            "Invalid Date".to_owned()
          });
          if constructor != Some("Date") || !tag.is_empty() {
            text = prefix(constructor, tag, "Date", "") + &text;
          }
          whole = Some(self.style(DATE, text.clone()));
          parts.base = text;
        },
        "Error" => {
          parts.base = self.error(object, constructor, tag, &mut parts.keys)?;
          whole = Some(parts.base.clone());
        },
        "Number" | "String" | "Boolean" | "Symbol" | "BigInt" => {
          let value_of: Function<'js> = self.primordial(class, "valueOf")?;
          let inner: Value<'js> = value_of.call((This(object.clone()),))?;
          let mut plain = Self::new(
            &self.ctx,
            Options {
              colors: false,
              ..self.options.clone()
            },
          );
          let inner = plain.print(&inner, 0)?;
          let kind = match constructor {
            Some(name) if name == class => class.to_owned(),
            Some(name) => format!("{class} ({name})"),
            None => format!("{class} (null prototype)"),
          };
          parts.base = format!("[{kind}: {inner}]");
          if !tag.is_empty() {
            let _ = write!(parts.base, " [{tag}]");
          }
          let style = if class == "String" || class == "Symbol" {
            STRING
          } else {
            NUMBER
          };
          whole = Some(self.style(style, parts.base.clone()));
        },
        "Arguments" => {
          parts.open = "[Arguments] {".into();
          whole = Some("[Arguments] {}".to_owned());
        },
        "ArrayBuffer" | "SharedArrayBuffer" => {
          parts.open = prefix(constructor, tag, class, "") + "{";
          if !deep {
            parts.entries = self.array_buffer(object)?;
          }
        },
        "DataView" => {
          parts.open = prefix(constructor, tag, class, "") + "{";
          if !deep {
            for name in ["byteLength", "byteOffset", "buffer"] {
              let value: Value<'js> = object.get(name)?;
              let value = self.indented(2, |printer| printer.print(&value, level + 1))?;
              let name = self.style(STRING, format!("[{name}]"));
              parts.entries.push(format!("{name}: {value}"));
            }
          }
        },
        "Promise" => {
          parts.open = prefix(constructor, tag, class, "") + "{";
          if !deep {
            parts.entries.push(self.promise(object, level)?);
          }
        },
        "WeakSet" | "WeakMap" => {
          parts.open = prefix(constructor, tag, class, "") + "{";
          parts.entries.push(self.style(SPECIAL, "<items unknown>"));
        },
        _ => {
          let fallback = if tag == "Module" { "Module" } else { "Object" };
          if constructor != Some("Object") || !tag.is_empty() {
            parts.open = prefix(constructor, tag, fallback, "") + "{";
          }
          let ctx = object.ctx();
          if let Some(left) = crate::url::url_search_params::left(ctx, object.as_value(), self.options.max_array)? {
            if deep {
              return Ok(Err(self.style(SPECIAL, "[Object]")));
            }
            parts.open = format!("{tag} {{");
            for item in left {
              parts
                .entries
                .push(self.indented(2, |printer| printer.print(&item, level + 1))?);
            }
          } else if let Some(shown) = self.web(object, constructor)? {
            if deep && constructor == Some("URLSearchParams") {
              return Ok(Err(self.style(SPECIAL, "[Object]")));
            }
            if deep {
              return Ok(Err(self.style(SPECIAL, named(fallback))));
            }
            for (name, value) in shown {
              // A key takes a level for itself when it prints what it has.
              let own = level + if constructor == Some("CryptoKey") { 2 } else { 1 };
              let value = self.indented(2, |printer| printer.print(&value, own))?;
              let between = if constructor == Some("URLSearchParams") {
                " =>"
              } else {
                ":"
              };
              parts.entries.push(format!("{name}{between} {value}"));
            }
          } else {
            whole = Some(format!("{}}}", parts.open));
          }
        },
      }
      if parts.keys.shown.is_empty()
        && let Some(whole) = whole
      {
        return Ok(Err(whole));
      }
      if deep {
        return Ok(Err(
          self.style(SPECIAL, named(if tag == "Module" { "Module" } else { "Object" })),
        ));
      }
    }

    self.deepest = level + 1;
    for index in 0..parts.keys.shown.len() {
      let entry = self.property(object, parts.keys.shown[index], level + 1)?;
      if self.written > LONGEST {
        parts
          .entries
          .push(format!("... {}", more(parts.keys.shown.len() - index, "property")));
        break;
      }
      parts.entries.push(entry);
    }
    Ok(Ok(parts))
  }

  fn indented<R>(&mut self, by: usize, print: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
    self.indent += by;
    let printed = print(self);
    self.indent -= by;
    printed
  }

  /// A method of a built-in, wherever the script has moved the object since.
  fn primordial(&self, class: &str, method: &str) -> Result<Function<'js>> {
    let class: Object<'js> = self.ctx.globals().get(class)?;
    class.get::<_, Object<'js>>(PredefinedAtom::Prototype)?.get(method)
  }

  fn elements(
    &mut self,
    parts: &mut Parts<'js>,
    object: &Object<'js>,
    length: usize,
    typed: bool,
    level: usize,
  ) -> Result<()> {
    self.deepest = level + 1;
    parts.numbers = true;
    let shown = length.min(self.options.max_array);
    let mut index = 0;
    // A run of holes is one entry, as in Node.
    while index < length && parts.entries.len() < shown {
      let at = u32::try_from(index).unwrap_or(u32::MAX);
      let value = if typed {
        Some(object.get(at)?)
      } else {
        self.element(object, at)?
      };
      if let Some(value) = value {
        parts.numbers &= value.is_number() || value.type_of() == rquickjs::Type::BigInt;
        let printed = self.indented(2, |printer| printer.print(&value, level + 1))?;
        parts.entries.push(printed);
        index += 1;
      } else {
        parts.numbers = false;
        let start = index;
        while index < length
          && self
            .element(object, u32::try_from(index).unwrap_or(u32::MAX))?
            .is_none()
        {
          index += 1;
          // Finding the end of a hole in a sparse array takes a look each.
          if index - start > SEARCHED {
            index = length;
          }
        }
        let holes = index - start;
        let items = if holes > 1 { "items" } else { "item" };
        parts
          .entries
          .push(self.style(UNDEFINED, format!("<{holes} empty {items}>")));
      }
      if self.written > LONGEST {
        break;
      }
    }
    if index < length {
      parts.entries.push(format!("... {}", more(length - index, "item")));
    }
    Ok(())
  }

  /// An element, or `None` for a hole. A getter in an array is as rare as it
  /// sounds, and is called.
  #[allow(unsafe_code)]
  fn element(&self, object: &Object<'js>, index: u32) -> Result<Option<Value<'js>>> {
    let value: Value<'js> = object.get(index)?;
    if !value.is_undefined() {
      return Ok(Some(value));
    }
    // SAFETY: a live object, and an atom freed after its one use.
    let present = unsafe {
      let raw = self.ctx.as_raw().as_ptr();
      let atom = qjs::JS_NewAtomUInt32(raw, index);
      let present = qjs::JS_HasProperty(raw, object.as_raw(), atom);
      qjs::JS_FreeAtom(raw, atom);
      present
    };
    Ok((present != 0).then_some(value))
  }

  fn collection(&mut self, object: &Object<'js>, map: bool, size: usize, level: usize) -> Result<Vec<String>> {
    self.deepest = level + 1;
    let entries: Function<'js> =
      self.primordial(if map { "Map" } else { "Set" }, if map { "entries" } else { "values" })?;
    let iterator: Object<'js> = entries.call((This(object.clone()),))?;
    let next: Function<'js> = iterator.get("next")?;
    let mut printed = Vec::with_capacity(size.min(self.options.max_array));
    self.indent += 2;
    while printed.len() < self.options.max_array && self.written <= LONGEST {
      let step: Object<'js> = next.call((This(iterator.clone()),))?;
      if step.get::<_, bool>("done")? {
        break;
      }
      let entry: Value<'js> = step.get("value")?;
      printed.push(match entry.as_array().filter(|_| map) {
        Some(pair) => {
          let key = self.print(&pair.get(0)?, level + 1)?;
          format!("{key} => {}", self.print(&pair.get(1)?, level + 1)?)
        },
        None => self.print(&entry, level + 1)?,
      });
    }
    self.indent -= 2;
    if printed.len() < size {
      printed.push(format!("... {}", more(size - printed.len(), "item")));
    }
    Ok(printed)
  }

  fn promise(&mut self, object: &Object<'js>, level: usize) -> Result<String> {
    use rquickjs::promise::PromiseState;

    let Some(promise) = object.as_value().as_promise() else {
      return Ok(String::new());
    };
    let state = promise.state();
    // Not by `Promise::result`, after which nobody hears that it was refused.
    let result = match crate::utils::raw::Ref::of(object.as_value()).outcome() {
      None => return Ok(self.style(SPECIAL, "<pending>")),
      Some(Ok(value) | Err(value)) => value.into_value(&self.ctx),
    };
    let printed = self.indented(2, |printer| printer.print(&result, level + 1))?;
    Ok(if state == PromiseState::Rejected {
      format!("{} {printed}", self.style(SPECIAL, "<rejected>"))
    } else {
      printed
    })
  }

  fn array_buffer(&self, object: &Object<'js>) -> Result<Vec<String>> {
    let contents = self.style(SPECIAL, "[Uint8Contents]");
    let Ok(bytes) = crate::utils::bytes::ObjectBytes::from(&self.ctx, object.as_value()) else {
      let _ = self.ctx.catch();
      return Ok(vec![self.style(SPECIAL, "(detached)")]);
    };
    let bytes = bytes.as_bytes(&self.ctx)?;
    let length = self.style(NUMBER, bytes.len().to_string());
    Ok(vec![
      format!("{contents}: <{}>", hex(bytes, self.options.max_array)),
      format!("{}: {length}", self.style(STRING, "[byteLength]")),
    ])
  }

  /// What the web classes made here show. Their state is behind getters on the
  /// prototype, where nothing would look for it.
  fn web(&self, object: &Object<'js>, constructor: Option<&str>) -> Result<Option<Vec<(String, Value<'js>)>>> {
    let names: &[&str] = match constructor {
      Some("URL") => &[
        "href",
        "origin",
        "protocol",
        "username",
        "password",
        "host",
        "hostname",
        "port",
        "pathname",
        "search",
        "searchParams",
        "hash",
      ],
      Some("AbortSignal") => &["aborted"],
      Some("AbortController") => &["signal"],
      Some("Blob") => &["size", "type"],
      Some("CryptoKey") => &["type", "extractable", "algorithm", "usages"],
      Some("File") => &["size", "type", "name", "lastModified"],
      Some("Headers" | "URLSearchParams" | "FormData") => {
        let quoted = constructor == Some("URLSearchParams");
        let entries: Function<'js> = object.get("entries")?;
        let iterator: Object<'js> = entries.call((This(object.clone()),))?;
        let next: Function<'js> = iterator.get("next")?;
        let mut shown = Vec::new();
        while shown.len() < self.options.max_array {
          let step: Object<'js> = next.call((This(iterator.clone()),))?;
          if step.get::<_, bool>("done")? {
            break;
          }
          let pair: rquickjs::Array<'js> = step.get("value")?;
          let name = text_of(&pair.get(0)?)?;
          let plain = !quoted && is_identifier(&name);
          shown.push((if plain { name } else { quote(name.as_bytes()) }, pair.get(1)?));
        }
        return Ok(Some(shown));
      },
      _ => return Ok(None),
    };
    let mut shown = Vec::with_capacity(names.len());
    for name in names {
      shown.push(((*name).to_owned(), object.get(*name)?));
    }
    Ok(Some(shown))
  }

  fn function(&self, object: &Object<'js>, class: &str, constructor: Option<&str>, tag: &str) -> Result<String> {
    let name: Value<'js> = object.get(PredefinedAtom::Name)?;
    let name = if name.is_string() {
      self.supplied(text_of(&name)?)
    } else {
      String::new()
    };
    let tagged = |mut base: String| {
      if !tag.is_empty() {
        let _ = write!(base, " [{tag}]");
      }
      base
    };
    // A class cannot have its `prototype` replaced and a function can. The
    // built-in constructors are the exception, and are what they are called.
    let fixed = slot(object, own_atom(PredefinedAtom::Prototype))?.is_some_and(|prototype| !prototype.writable);
    if fixed
      && !class.contains("Generator")
      && self.ctx.globals().get::<_, Value<'js>>(name.as_str())? != *object.as_value()
    {
      let mut base = format!("class {}", if name.is_empty() { "(anonymous)" } else { &name });
      if let Some(constructor) = constructor.filter(|constructor| *constructor != "Function") {
        let _ = write!(base, " [{constructor}]");
      }
      base = tagged(base);
      match object.get_prototype() {
        Some(parent) => {
          let parent: Value<'js> = parent.get(PredefinedAtom::Name)?;
          if parent.is_string() {
            let parent = self.supplied(text_of(&parent)?);
            if !parent.is_empty() {
              let _ = write!(base, " extends {parent}");
            }
          }
        },
        None => base.push_str(" extends [null prototype]"),
      }
      return Ok(format!("[{base}]"));
    }
    let kind = match class {
      "AsyncFunction" | "GeneratorFunction" | "AsyncGeneratorFunction" => class,
      _ => "Function",
    };
    let mut base = format!("[{kind}");
    if constructor.is_none() {
      base.push_str(" (null prototype)");
    }
    if name.is_empty() {
      base.push_str(" (anonymous)");
    } else {
      let _ = write!(base, ": {name}");
    }
    base.push(']');
    if let Some(constructor) = constructor.filter(|constructor| *constructor != kind && *constructor != "Function") {
      let _ = write!(base, " {constructor}");
    }
    Ok(if tag == kind { base } else { tagged(base) })
  }

  fn is_error(&self, object: &Object<'js>) -> Result<bool> {
    let class: Object<'js> = self.ctx.globals().get("Error")?;
    let wanted: Value<'js> = class.get(PredefinedAtom::Prototype)?;
    let mut line = object.get_prototype();
    while let Some(one) = line {
      if one.as_value() == &wanted {
        return Ok(true);
      }
      line = one.get_prototype();
    }
    Ok(false)
  }

  /// An error as its stack, which the engine keeps without the first line.
  fn error(&self, object: &Object<'js>, constructor: Option<&str>, tag: &str, keys: &mut Keys<'js>) -> Result<String> {
    let text = |name: PredefinedAtom| -> Result<Option<String>> {
      let value: Value<'js> = object.get(name).unwrap_or_else(|_| {
        let _ = self.ctx.catch();
        Value::new_undefined(self.ctx.clone())
      });
      if value.is_undefined() {
        return Ok(None);
      }
      text_of(&value).map(Some)
    };
    let name = text(PredefinedAtom::Name)?.unwrap_or_else(|| "Error".to_owned());
    let message = text(PredefinedAtom::Message)?.unwrap_or_default();
    let stack = text(PredefinedAtom::Stack)?.unwrap_or_default();

    let mut title = name.clone();
    // A class that kept the name of what it extends goes by its own.
    let own = constructor.map_or_else(
      || prefix(None, tag, "Error", "").trim_end().to_owned(),
      |constructor| prefix(Some(constructor), tag, "Error", "").trim_end().to_owned(),
    );
    if constructor.is_none() || (name.ends_with("Error") && name != own) {
      title = if own.contains(&name) {
        own
      } else {
        format!("{own} [{name}]")
      };
    }
    if !message.is_empty() {
      if !title.is_empty() {
        title.push_str(": ");
      }
      title.push_str(&message);
    }

    if !self.options.show_hidden {
      keys.hide(PredefinedAtom::Stack);
      keys.hide(PredefinedAtom::Message);
      if title.contains(&name) {
        keys.hide(PredefinedAtom::Name);
      }
    }
    for name in ["cause", "errors", "error", "suppressed"] {
      self.show_own(object, name, keys)?;
    }

    // A stack a script wrote may have the first line already.
    let stack = stack.trim_end();
    let mut printed = if stack.is_empty() {
      format!("[{title}]")
    } else if !stack.trim_start().starts_with("at ") {
      if stack.contains("\n    at") {
        stack.to_owned()
      } else {
        format!("[{stack}]")
      }
    } else {
      format!("{title}\n{stack}")
    };
    printed = self.supplied(printed);
    if self.indent > 0 {
      printed = printed.replace('\n', &format!("\n{}", " ".repeat(self.indent)));
    }
    Ok(printed)
  }

  /// Add an own property that is not enumerable to those shown.
  #[allow(unsafe_code)]
  fn show_own(&self, object: &Object<'js>, name: &str, keys: &mut Keys<'js>) -> Result<()> {
    // SAFETY: the name outlives the call. The atom stays valid after it is
    // freed for as long as the object has a property of that name.
    let atom = unsafe {
      let raw = self.ctx.as_raw().as_ptr();
      let atom = qjs::JS_NewAtomLen(raw, name.as_ptr().cast(), name.len() as _);
      qjs::JS_FreeAtom(raw, atom);
      atom
    };
    if !keys.shown.contains(&atom) && slot(object, atom)?.is_some() {
      keys.shown.push(atom);
    }
    Ok(())
  }

  fn property(&mut self, object: &Object<'js>, atom: qjs::JSAtom, level: usize) -> Result<String> {
    let key = atom_value(&self.ctx, atom);
    let Some(slot) = slot(object, atom)? else {
      // Gone since the list was made: something shown before it saw to that.
      return Ok(String::new());
    };
    let mut gap = " ".to_owned();
    let value = if !slot.getter.is_undefined() {
      self.getter(object, &slot, level)?
    } else if !slot.setter.is_undefined() {
      self.style(SPECIAL, "[Setter]")
    } else {
      let by = if self.options.compact == Compact::Always { 3 } else { 2 };
      let printed = self.indented(by, |printer| printer.print(&slot.value, level))?;
      if by == 3 && self.options.break_length < width(&printed) {
        gap = format!("\n{}", " ".repeat(self.indent + by));
      }
      printed
    };
    let name = if key.is_symbol() {
      self.style(STRING, self.symbol(&key)?)
    } else {
      let name = text_of(&key)?;
      if name == "__proto__" {
        "['__proto__']".to_owned()
      } else if is_identifier(&name) {
        name
      } else {
        self.style(STRING, with_text(&key, quote)?)
      }
    };
    let name = if slot.enumerable { name } else { format!("[{name}]") };
    Ok(format!("{name}:{gap}{value}"))
  }

  fn getter(&mut self, object: &Object<'js>, slot: &Slot<'js>, level: usize) -> Result<String> {
    let settable = !slot.setter.is_undefined();
    let label = if settable { "Getter/Setter" } else { "Getter" };
    let called = match self.options.getters {
      Getters::Named => false,
      Getters::All => true,
      Getters::WithoutSetter => !settable,
      Getters::WithSetter => settable,
    };
    let Some(getter) = slot.getter.as_function().filter(|_| called) else {
      return Ok(self.style(SPECIAL, format!("[{label}]")));
    };
    let (value, threw) = match getter.call::<_, Value<'js>>((This(object.clone()),)) {
      Ok(value) => (value, false),
      Err(rquickjs::Error::Exception) => (self.ctx.catch(), true),
      Err(error) => return Err(error),
    };
    let printed = self.indented(2, |printer| printer.print(&value, level))?;
    let (open, close) = (self.style(SPECIAL, format!("[{label}:")), self.style(SPECIAL, "]"));
    Ok(if threw {
      format!("{open} <Inspection threw ({printed})>{close}")
    } else if value.is_object() {
      format!("{} {printed}", self.style(SPECIAL, format!("[{label}]")))
    } else {
      format!("{open} {printed}{close}")
    })
  }

  /// Entries in order, but for an array's elements.
  fn sort(&self, parts: &mut Parts<'js>) -> Result<()> {
    let from = match parts.shape {
      Shape::Object => 0,
      Shape::Array => parts.entries.len().saturating_sub(parts.keys.shown.len()),
    };
    let Some(compare) = &self.options.compare else {
      parts.entries[from..].sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
      return Ok(());
    };
    let mut failed = None;
    parts.entries[from..].sort_by(|a, b| {
      let order = compare
        .call::<_, f64>((a.as_str(), b.as_str()))
        .unwrap_or_else(|error| {
          failed.get_or_insert(error);
          0.0
        });
      order.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
    });
    failed.map_or(Ok(()), Err)
  }

  #[allow(clippy::too_many_arguments)] // Node's `reduceToSingleString`.
  fn lines(
    &self,
    entries: Vec<String>,
    base: &str,
    open: &str,
    close: &str,
    shape: Shape,
    numbers: bool,
    level: usize,
  ) -> String {
    let indentation = " ".repeat(self.indent);
    let lead = if base.is_empty() {
      String::new()
    } else {
      format!("{base} ")
    };
    let Compact::Levels(levels) = self.options.compact else {
      if self.fits(&entries, 0, base) {
        let base = if base.is_empty() {
          String::new()
        } else {
          format!(" {base}")
        };
        return format!("{open}{base} {} {close}", entries.join(", "));
      }
      let start = if base.is_empty() && open.len() == 1 {
        " ".to_owned()
      } else {
        format!(
          "{}\n{indentation}  ",
          if base.is_empty() {
            String::new()
          } else {
            format!(" {base}")
          }
        )
      };
      return format!("{open}{start}{} {close}", entries.join(&format!(",\n{indentation}  ")));
    };
    let mut entries = entries;
    if levels >= 1 {
      let count = entries.len();
      if shape == Shape::Array && count > 6 {
        entries = self.columns(entries, numbers, levels);
      }
      if self.deepest.saturating_sub(level) < levels && count == entries.len() {
        // Ten for whatever else will share the line.
        let start = entries.len() + self.indent + open.chars().count() + base.chars().count() + 10;
        if self.fits(&entries, start, base) {
          let joined = entries.join(", ");
          if !joined.contains('\n') {
            return format!("{lead}{open} {joined} {close}");
          }
        }
      }
    }
    format!(
      "{lead}{open}\n{indentation}  {}\n{indentation}{close}",
      entries.join(&format!(",\n{indentation}  "))
    )
  }

  fn fits(&self, entries: &[String], start: usize, base: &str) -> bool {
    if self.options.break_length == usize::MAX {
      return !base.contains('\n') && !entries.iter().any(|entry| entry.contains('\n'));
    }
    let mut total = entries.len() + start;
    if total + entries.len() > self.options.break_length {
      return false;
    }
    for entry in entries {
      let entry = if self.options.colors {
        strip_ansi(entry)
      } else {
        Cow::Borrowed(entry.as_str())
      };
      total += entry.encode_utf16().count();
      if total > self.options.break_length {
        return false;
      }
    }
    !base.contains('\n')
  }

  /// Set short entries in columns, about as wide as they are high.
  #[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
  )] // Small counts, and a square root of them.
  fn columns(&self, entries: Vec<String>, numbers: bool, levels: usize) -> Vec<String> {
    const GAP: usize = 2;
    let summary = self.options.max_array < entries.len();
    let count = entries.len() - usize::from(summary);
    let widths: Vec<usize> = entries[..count].iter().map(|entry| width(entry)).collect();
    let total: usize = widths.iter().map(|width| width + GAP).sum();
    let widest = widths.iter().copied().max().unwrap_or(0);
    let cell = widest + GAP;
    if cell * 3 + self.indent >= self.options.break_length || (total as f64 / cell as f64 <= 5.0 && widest > 6) {
      return entries;
    }
    let bias = (cell as f64 - total as f64 / entries.len() as f64).sqrt();
    let biased = (cell as f64 - 3.0 - bias).max(1.0);
    let columns = ((2.5 * biased * count as f64).sqrt() / biased + 0.5)
      .floor()
      .min(((self.options.break_length - self.indent) / cell) as f64)
      .min((levels.saturating_mul(4)) as f64)
      .min(15.0) as usize;
    if columns <= 1 {
      return entries;
    }
    let column_widths: Vec<usize> = (0..columns)
      .map(|column| widths.iter().skip(column).step_by(columns).copied().max().unwrap_or(0) + GAP)
      .collect();
    let mut rows = Vec::with_capacity(count / columns + 2);
    for (row, chunk) in entries[..count].chunks(columns).enumerate() {
      let mut line = String::new();
      for (column, entry) in chunk.iter().enumerate() {
        let last = column + 1 == chunk.len();
        let room = column_widths[column] - widths[row * columns + column] - GAP;
        if numbers {
          line.push_str(&" ".repeat(room));
        }
        line.push_str(entry);
        if !last {
          line.push_str(", ");
          if !numbers {
            line.push_str(&" ".repeat(room));
          }
        }
      }
      rows.push(line);
    }
    if summary {
      rows.extend(entries.into_iter().next_back());
    }
    rows
  }
}

fn is_identifier(name: &str) -> bool {
  let mut chars = name.chars();
  chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
