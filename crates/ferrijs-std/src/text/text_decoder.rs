//! `TextDecoder`, after the Encoding Standard and Node 27.

use std::cell::RefCell;

use rquickjs::{Class, Coerced, Ctx, FromJs as _, Object, Result, Value};

use crate::buffer::coding::utf8_text;
use crate::node::check::{self, truthy};
use crate::node::coded;
use crate::utils::instance::instance;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, class, getter, methods};
use crate::utils::raw::{Engine, Own};

const NAME: &str = "TextDecoder";

/// What a label stands for. The other encodings of the standard are tables of hundreds of
/// kilobytes, which no host has asked for.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
  Utf8,
  Utf16Le,
  Utf16Be,
  /// Latin-1, but for punctuation from 0x80 to 0x9F.
  Windows1252,
}

/// What `windows-1252` has from 0x80 on. A byte that has nothing there stands for itself.
const PUNCTUATION: [char; 32] = [
  '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{02C6}',
  '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}',
  '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}',
  '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

impl Kind {
  fn labelled(label: &str) -> Option<Self> {
    let label = label.trim_matches(['\t', '\n', '\x0C', '\r', ' ']);
    Some(match label.to_ascii_lowercase().as_str() {
      "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8" | "x-unicode20utf8" => Self::Utf8,
      "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819" | "csisolatin1" | "ibm819" | "iso-8859-1" | "iso-ir-100"
      | "iso8859-1" | "iso88591" | "iso_8859-1" | "iso_8859-1:1987" | "l1" | "latin1" | "us-ascii" | "windows-1252"
      | "x-cp1252" => Self::Windows1252,
      "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" | "utf-16" | "utf-16le" => Self::Utf16Le,
      "unicodefffe" | "utf-16be" => Self::Utf16Be,
      _ => return None,
    })
  }

  fn name(self) -> &'static str {
    match self {
      Self::Utf8 => "utf-8",
      Self::Utf16Le => "utf-16le",
      Self::Utf16Be => "utf-16be",
      Self::Windows1252 => "windows-1252",
    }
  }

  /// The bytes that say which of them a text is in.
  fn mark(self) -> &'static [u8] {
    match self {
      Self::Utf8 => &[0xEF, 0xBB, 0xBF],
      Self::Utf16Le => &[0xFF, 0xFE],
      Self::Utf16Be => &[0xFE, 0xFF],
      Self::Windows1252 => &[],
    }
  }

  fn unit(self, bytes: [u8; 2]) -> u16 {
    if self == Self::Utf16Be {
      u16::from_be_bytes(bytes)
    } else {
      u16::from_le_bytes(bytes)
    }
  }

  /// How many bytes at the end are the beginning of a character.
  fn unfinished(self, bytes: &[u8]) -> usize {
    match self {
      Self::Windows1252 => 0,
      Self::Utf8 => {
        let from = bytes.len().saturating_sub(3);
        let Some(back) = bytes[from..].iter().rposition(|byte| byte & 0xC0 != 0x80) else {
          return 0;
        };
        let tail = &bytes[from + back..];
        // Without a length, what is wrong is that it stops there.
        let is_open = std::str::from_utf8(tail).is_err_and(|error| error.error_len().is_none());
        if is_open { tail.len() } else { 0 }
      },
      Self::Utf16Le | Self::Utf16Be => {
        let odd = bytes.len() % 2;
        let is_half = bytes[..bytes.len() - odd]
          .last_chunk::<2>()
          .is_some_and(|last| self.unit(*last) & 0xFC00 == 0xD800);
        odd + 2 * usize::from(is_half)
      },
    }
  }
}

/// Bytes that come in pieces, on their way to text.
pub(super) struct Decoding {
  kind: Kind,
  pub fatal: bool,
  pub ignores_mark: bool,
  held: Vec<u8>,
  /// Whether the text has begun, and what it begins with was looked at.
  has_begun: bool,
}

impl Decoding {
  /// Of the arguments of `new TextDecoder(label, options)`.
  pub fn asked<'js>(call: &Call<'_, 'js>) -> Result<Self> {
    let ctx = call.ctx();
    let label = call.arg(0);
    let kind = if label.is_undefined() {
      Kind::Utf8
    } else {
      let label = Coerced::<String>::from_js(ctx, label)?.0;
      Kind::labelled(&label).ok_or_else(|| {
        let message = format!("The \"{label}\" encoding is not supported");
        coded(ctx, "RangeError", "ERR_ENCODING_NOT_SUPPORTED", &message)
      })?
    };
    let options = options(ctx, &call.arg(1))?;
    let flag = |name| match &options {
      Some(options) => truthy(&options.read::<Value<'js>>(name)?),
      None => Ok(false),
    };
    Ok(Self {
      kind,
      fatal: flag("fatal")?,
      ignores_mark: flag("ignoreBOM")?,
      held: Vec::new(),
      has_begun: false,
    })
  }

  pub fn encoding(&self) -> &'static str {
    self.kind.name()
  }

  pub fn decode<'c>(&mut self, ctx: &Ctx<'_>, engine: Engine<'c>, bytes: &[u8], goes_on: bool) -> Result<Own<'c>> {
    let joined;
    let mut bytes = if self.held.is_empty() {
      bytes
    } else {
      joined = [std::mem::take(&mut self.held).as_slice(), bytes].concat();
      &joined
    };
    if !self.has_begun && !self.ignores_mark {
      let mark = self.kind.mark();
      if goes_on && bytes.len() < mark.len() && mark.starts_with(bytes) {
        self.held = bytes.to_vec();
        return engine.text(b"");
      }
      bytes = bytes.strip_prefix(mark).unwrap_or(bytes);
    }
    self.has_begun = goes_on;
    if goes_on {
      let (ready, rest) = bytes.split_at(bytes.len() - self.kind.unfinished(bytes));
      self.held.extend_from_slice(rest);
      bytes = ready;
    }
    if let Some(text) = self.text(engine, bytes)? {
      return Ok(text);
    }
    self.held.clear();
    let message = format!("The encoded data was not valid for encoding {}", self.encoding());
    Err(coded(ctx, "TypeError", "ERR_ENCODING_INVALID_ENCODED_DATA", &message))
  }

  /// `None` for what is no text, where that matters.
  fn text<'c>(&self, engine: Engine<'c>, bytes: &[u8]) -> Result<Option<Own<'c>>> {
    match self.kind {
      Kind::Utf8 => {
        if self.fatal && std::str::from_utf8(bytes).is_err() {
          return Ok(None);
        }
        utf8_text(engine, bytes).map(Some)
      },
      Kind::Windows1252 => {
        if bytes.is_ascii() {
          return engine.text(bytes).map(Some);
        }
        let character = |byte: &u8| match byte {
          0x80..=0x9F => PUNCTUATION[usize::from(byte - 0x80)],
          byte => char::from(*byte),
        };
        let text: String = bytes.iter().map(character).collect();
        engine.text(text.as_bytes()).map(Some)
      },
      Kind::Utf16Le | Kind::Utf16Be => {
        let (pairs, rest) = bytes.as_chunks::<2>();
        let units = pairs.iter().map(|pair| self.kind.unit(*pair));
        let mut text = Vec::with_capacity(pairs.len() + rest.len());
        for character in char::decode_utf16(units) {
          match character {
            Ok(character) => text.extend_from_slice(character.encode_utf16(&mut [0; 2])),
            Err(_) if self.fatal => return Ok(None),
            Err(_) => text.push(0xFFFD),
          }
        }
        if !rest.is_empty() {
          if self.fatal {
            return Ok(None);
          }
          text.push(0xFFFD);
        }
        engine.units(&text).map(Some)
      },
    }
  }
}

/// Of both the constructor and `decode`: an object, or nothing.
fn options<'js>(ctx: &Ctx<'js>, options: &Value<'js>) -> Result<Option<Object<'js>>> {
  if options.is_undefined() || options.is_null() {
    return Ok(None);
  }
  match options.as_object() {
    Some(options) => Ok(Some(options.clone())),
    None => Err(check::invalid_type(ctx, "options", "of type object", options)),
  }
}

/// The text of `input`, in the engine's own memory while it is read.
fn decode_input<'c>(
  call: &'c Call<'_, '_>,
  decoding: &RefCell<Decoding>,
  input: &Value<'_>,
  goes_on: bool,
) -> Result<Own<'c>> {
  let mut decoding = decoding.borrow_mut();
  read(call.ctx(), input, "input", |bytes| {
    decoding.decode(call.ctx(), call.engine(), bytes, goes_on)
  })
}

/// Do something with the bytes of an argument, which must not run a script.
#[allow(unsafe_code)]
pub(super) fn read<T>(
  ctx: &Ctx<'_>,
  input: &Value<'_>,
  name: &str,
  body: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<T> {
  let Some(found) = crate::buffer::any_bytes(input)? else {
    let expected = "an instance of ArrayBuffer or ArrayBufferView";
    return Err(check::invalid_type(ctx, name, expected, input));
  };
  // SAFETY: the body runs no script, which alone could give the memory away.
  body(unsafe { crate::buffer::coding::memory(found) })
}

/// What a `TextDecoder` is, below its prototype.
#[derive(rquickjs::class::Trace, rquickjs::JsLifetime)]
#[rquickjs::class]
struct TextDecoder {
  #[qjs(skip_trace)]
  decoding: RefCell<Decoding>,
}

fn on<T>(call: &Call<'_, '_>, body: impl FnOnce(&RefCell<Decoding>) -> Result<T>) -> Result<T> {
  let this = instance::<TextDecoder>(&call.this()).ok_or_else(|| check::invalid_this(call.ctx(), NAME))?;
  body(&this.borrow().decoding)
}

const NEW: Native = |call| {
  call.needs_new(NAME)?;
  let decoding = RefCell::new(Decoding::asked(&call)?);
  call.instance(NAME, TextDecoder { decoding })
};

const DECODE: Native = |call| {
  let text = on(&call, |decoding| {
    let (input, goes_on) = (call.arg(0), options(call.ctx(), &call.arg(1))?);
    let goes_on = match goes_on {
      Some(options) => truthy(&options.read::<Value<'_>>("stream")?)?,
      None => false,
    };
    if input.is_undefined() {
      return decoding.borrow_mut().decode(call.ctx(), call.engine(), &[], goes_on);
    }
    decode_input(&call, decoding, &input, goes_on)
  })?;
  Ok(call.give(text))
};

pub(super) fn install(ctx: &Ctx<'_>) -> Result<()> {
  let Some(prototype) = Class::<TextDecoder>::prototype(ctx)? else {
    return Ok(());
  };
  getter(&prototype, true, "encoding", |call| {
    on(&call, |decoding| call.answer(decoding.borrow().encoding()))
  })?;
  getter(&prototype, true, "fatal", |call| {
    on(&call, |decoding| call.answer(decoding.borrow().fatal))
  })?;
  getter(&prototype, true, "ignoreBOM", |call| {
    on(&call, |decoding| call.answer(decoding.borrow().ignores_mark))
  })?;
  methods(&prototype, true, &[("decode", 0, DECODE)])?;
  super::publish(ctx, NAME, &prototype, &class(ctx, NAME, 0, &prototype, &[], NEW)?)
}

/// An `ArrayBuffer`, a shared one, or a view of either.
#[allow(unsafe_code)]
pub(crate) fn is_buffer_source(chunk: &Value<'_>) -> bool {
  // SAFETY: a live value, whose class is all that is looked at.
  let is_memory = unsafe {
    rquickjs::qjs::JS_IsArrayBuffer(chunk.as_raw()) || rquickjs::qjs::JS_GetTypedArrayType(chunk.as_raw()) >= 0
  };
  is_memory
    || chunk.as_object().is_some_and(|object| {
      let view: Result<rquickjs::function::Constructor<'_>> = chunk.ctx().globals().get("DataView");
      view.is_ok_and(|view| object.is_instance_of(&view))
    })
}
