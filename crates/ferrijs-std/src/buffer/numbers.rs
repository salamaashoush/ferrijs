//! `buf.readInt8` and its like, after Node 27's `lib/internal/buffer.js`.
//!
//! They are called for every field of whatever is parsed, so the engine calls them
//! straight, each with a number that says which it is.

#![allow(unsafe_code)]

use std::ffi::{CString, c_int};
use std::ptr::NonNull;

use rquickjs::{Ctx, Error, Function, Object, Result, Value, qjs};

use super::coding::{memory, place};
use super::define;
use crate::node::{check, coded};
use crate::utils::raw::{Engine, Ref};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
  Signed,
  Unsigned,
  Float,
  BigSigned,
  BigUnsigned,
}

/// Which number: what it is, how many bytes it has and in which order. A width of zero is
/// an argument.
#[derive(Clone, Copy)]
struct Form {
  kind: Kind,
  width: usize,
  is_big_end_first: bool,
}

const KINDS: [Kind; 5] = [
  Kind::Signed,
  Kind::Unsigned,
  Kind::Float,
  Kind::BigSigned,
  Kind::BigUnsigned,
];

impl Form {
  fn to_magic(self) -> c_int {
    let kind = KINDS.iter().position(|kind| *kind == self.kind).unwrap_or(0);
    c_int::try_from(kind << 5 | self.width << 1 | usize::from(self.is_big_end_first)).unwrap_or(0)
  }

  fn of_magic(magic: c_int) -> Self {
    let magic = usize::try_from(magic).unwrap_or(0);
    Self {
      kind: KINDS[(magic >> 5).min(KINDS.len() - 1)],
      width: magic >> 1 & 0xF,
      is_big_end_first: magic & 1 != 0,
    }
  }
}

/// `ERR_BUFFER_OUT_OF_BOUNDS`, for the argument `name` or for the buffer itself.
pub(super) fn out_of_bounds(ctx: &Ctx<'_>, name: Option<&str>) -> Error {
  let message = match name {
    Some(name) => format!("\"{name}\" is outside of buffer bounds"),
    None => "Attempt to access memory outside buffer bounds".to_owned(),
  };
  coded(ctx, "RangeError", "ERR_BUFFER_OUT_OF_BOUNDS", &message)
}

/// `boundsError`
fn bounds(ctx: &Ctx<'_>, given: &Value<'_>, most: Option<usize>, name: &str, least: u8) -> Error {
  let Some(number) = given.as_number() else {
    return check::invalid_type(ctx, name, "of type number", given);
  };
  // Not NaN either, but both infinities.
  if number.is_nan() || (number.is_finite() && number.fract() != 0.0) {
    return check::out_of_range(ctx, name, "an integer", given);
  }
  match most {
    None => out_of_bounds(ctx, None),
    Some(most) => check::out_of_range(ctx, name, &format!(">= {least} and <= {most}"), given),
  }
}

/// The arguments of a call, `undefined` where there is none.
struct Given<'a, 'js> {
  ctx: &'a Ctx<'js>,
  this: Ref<'a, 'a>,
  args: &'a [qjs::JSValue],
}

impl<'a> Given<'a, '_> {
  fn arg(&self, index: usize) -> Ref<'a, 'a> {
    let value = self.args.get(index).copied().unwrap_or(qjs::JS_UNDEFINED);
    // SAFETY: the engine keeps the arguments for the length of the call.
    unsafe { Ref::from_raw(Engine::new(self.ctx), value) }
  }

  fn buffer(&self) -> Result<(*mut u8, usize)> {
    place(self.this).ok_or_else(|| {
      let this = self.this.to_value(self.ctx);
      check::invalid_type(self.ctx, "buffer", "an instance of Buffer or Uint8Array", &this)
    })
  }

  /// Where a number of this width begins, which has to be within the buffer.
  fn start(&self, offset: Ref<'_, '_>, width: usize, length: usize) -> Result<usize> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole and not negative.
    let start = if offset.is_int() {
      usize::try_from(offset.int()).ok()
    } else {
      let whole = offset
        .as_number()
        .filter(|offset| offset.fract() == 0.0 && *offset >= 0.0);
      whole.map(|offset| offset as usize)
    };
    let most = length.checked_sub(width);
    match start.zip(most).filter(|(start, most)| start <= most) {
      Some((start, _)) => Ok(start),
      None => Err(bounds(self.ctx, &offset.to_value(self.ctx), most, "offset", 0)),
    }
  }

  /// The width that `readUIntLE` and its like are told.
  fn width(&self, given: Ref<'_, '_>) -> Result<usize> {
    let width = given
      .as_number()
      .filter(|width| width.fract() == 0.0 && (1.0..=6.0).contains(width));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
    match width {
      Some(width) => Ok(width as usize),
      None => Err(bounds(self.ctx, &given.to_value(self.ctx), Some(6), "byteLength", 1)),
    }
  }

  /// An offset that has to be there, or 0 where it need not be.
  fn offset(&self, index: usize, is_needed: bool) -> Result<Ref<'a, 'a>> {
    let offset = self.arg(index);
    if !offset.is_undefined() {
      return Ok(offset);
    }
    if is_needed {
      let offset = offset.to_value(self.ctx);
      return Err(check::invalid_type(self.ctx, "offset", "of type number", &offset));
    }
    // SAFETY: a number is no reference to anything.
    Ok(unsafe { Ref::from_raw(Engine::new(self.ctx), qjs::JS_MKVAL(qjs::JS_TAG_INT, 0)) })
  }
}

fn read(given: &Given<'_, '_>, mut form: Form) -> Result<qjs::JSValue> {
  let raw = given.ctx.as_raw().as_ptr();
  let is_open = form.width == 0;
  let offset = given.offset(0, is_open)?;
  if is_open {
    form.width = given.width(given.arg(1))?;
  }
  let buffer = given.buffer()?;
  let start = given.start(offset, form.width, buffer.1)?;
  // SAFETY: read at once.
  let bytes = &unsafe { memory(buffer) }[start..start + form.width];
  let mut wide = [0u8; 8];
  if form.is_big_end_first {
    wide[8 - form.width..].copy_from_slice(bytes);
    wide.reverse();
  } else {
    wide[..form.width].copy_from_slice(bytes);
  }
  let bits = u64::from_le_bytes(wide);
  let unused = 64 - 8 * form.width as u32;
  let signed = (bits << unused).cast_signed() >> unused;
  // SAFETY: a live context, and values that are references to nothing else.
  #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)] // 48 bits at most are exact.
  let value = unsafe {
    match form.kind {
      Kind::Signed => match i32::try_from(signed) {
        Ok(number) => qjs::JS_MKVAL(qjs::JS_TAG_INT, number),
        Err(_) => qjs::JS_NewFloat64(signed as f64),
      },
      Kind::Unsigned => match i32::try_from(bits) {
        Ok(number) => qjs::JS_MKVAL(qjs::JS_TAG_INT, number),
        Err(_) => qjs::JS_NewFloat64(bits as f64),
      },
      Kind::Float if form.width == 4 => qjs::JS_NewNumber(raw, f64::from(f32::from_bits(bits as u32))),
      Kind::Float => qjs::JS_NewNumber(raw, f64::from_bits(bits)),
      Kind::BigSigned => qjs::JS_NewBigInt64(raw, signed),
      Kind::BigUnsigned => qjs::JS_NewBigUint64(raw, bits),
    }
  };
  // SAFETY: only looked at.
  if unsafe { qjs::JS_IsException(value) } {
    Err(Error::Exception)
  } else {
    Ok(value)
  }
}

/// What a number may be, as Node says it.
fn range(form: Form) -> String {
  let bits = form.width * 8;
  match form.kind {
    Kind::BigSigned => ">= -(2n ** 63n) and < 2n ** 63n".to_owned(),
    Kind::BigUnsigned => ">= 0n and < 2n ** 64n".to_owned(),
    Kind::Signed if form.width > 4 => format!(">= -(2 ** {}) and < 2 ** {}", bits - 1, bits - 1),
    Kind::Signed => format!(">= {} and <= {}", -(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1),
    _ if form.width > 4 => format!(">= 0 and < 2 ** {bits}"),
    _ => format!(">= 0 and <= {}", (1u64 << bits) - 1),
  }
}

/// The bits of a number that is to be written.
fn bits_of(given: &Given<'_, '_>, form: Form) -> Result<u64> {
  let value = given.arg(0);
  let raw = given.ctx.as_raw().as_ptr();
  let out_of_range = |value: &Value<'_>| check::out_of_range(given.ctx, "value", &range(form), value);
  match form.kind {
    Kind::BigSigned | Kind::BigUnsigned => {
      let mut bits = 0i64;
      // SAFETY: a live value; the calls answer with a value or say that they failed.
      unsafe {
        if qjs::JS_ToBigInt64(raw, &raw mut bits, value.raw()) < 0 {
          return Err(Error::Exception);
        }
        // What does not fit comes back as another number.
        let back = if form.kind == Kind::BigSigned {
          qjs::JS_NewBigInt64(raw, bits)
        } else {
          qjs::JS_NewBigUint64(raw, bits.cast_unsigned())
        };
        let back = Engine::new(given.ctx).plain(back);
        if !back.by_ref().is(value) {
          return Err(out_of_range(&value.to_value(given.ctx)));
        }
      }
      Ok(bits.cast_unsigned())
    },
    Kind::Float => {
      let number = value.to_number()?;
      #[allow(clippy::cast_possible_truncation)] // As `Math.fround`.
      Ok(if form.width == 4 {
        u64::from((number as f32).to_bits())
      } else {
        number.to_bits()
      })
    },
    Kind::Signed | Kind::Unsigned => {
      if value.is_int() {
        let number = i64::from(value.int());
        let unused = 64 - 8 * form.width as u32;
        let fits = if form.kind == Kind::Signed {
          number << unused >> unused == number
        } else {
          number >= 0 && (unused == 0 || number.cast_unsigned() >> (64 - unused) == 0)
        };
        if fits {
          return Ok(number.cast_unsigned());
        }
      }
      let number = value.to_number()?;
      let bits = 8 * form.width as i32;
      let (least, most) = if form.kind == Kind::Signed {
        (-2f64.powi(bits - 1), 2f64.powi(bits - 1) - 1.0)
      } else {
        (0.0, 2f64.powi(bits) - 1.0)
      };
      if number > most || number < least {
        return Err(out_of_range(&Value::new_number(given.ctx.clone(), number)));
      }
      // Without its fraction, and nothing for NaN.
      #[allow(clippy::cast_possible_truncation)]
      Ok((number as i64).cast_unsigned())
    },
  }
}

/// What is wrong with any other number for a `BigInt`, or with the place before that.
fn no_big_int(given: &Given<'_, '_>, form: Form, offset: Ref<'_, '_>) -> Error {
  let number = match given.arg(0).to_number() {
    Ok(number) => number,
    Err(error) => return error,
  };
  let (least, most) = if form.kind == Kind::BigSigned {
    (-2f64.powi(63), 2f64.powi(63))
  } else {
    (0.0, 2f64.powi(64))
  };
  if number < least || number >= most {
    return check::out_of_range(given.ctx, "value", &range(form), &given.arg(0).to_value(given.ctx));
  }
  let place = given
    .buffer()
    .and_then(|buffer| given.start(offset, form.width, buffer.1));
  if let Err(error) = place {
    return error;
  }
  let message = "Cannot mix BigInt and other types, use explicit conversions";
  rquickjs::Exception::throw_type(given.ctx, message)
}

fn write(given: &Given<'_, '_>, mut form: Form) -> Result<qjs::JSValue> {
  let is_open = form.width == 0;
  if is_open {
    form.width = given.width(given.arg(2))?;
  }
  if matches!(form.kind, Kind::BigSigned | Kind::BigUnsigned) && !given.arg(0).is_big_int() {
    return Err(no_big_int(given, form, given.offset(1, false)?));
  }
  // First, since it may run a script.
  let bits = bits_of(given, form)?;
  let offset = given.offset(1, is_open)?;
  let buffer = given.buffer()?;
  let start = given.start(offset, form.width, buffer.1)?;
  // SAFETY: written at once.
  let place = &mut unsafe { memory(buffer) }[start..start + form.width];
  let wide = bits.to_le_bytes();
  place.copy_from_slice(&wide[..form.width]);
  if form.is_big_end_first {
    place.reverse();
  }
  #[allow(clippy::cast_precision_loss)] // No buffer is that long.
  Ok(match i32::try_from(start + form.width) {
    Ok(end) => qjs::JS_MKVAL(qjs::JS_TAG_INT, end),
    Err(_) => qjs::JS_NewFloat64((start + form.width) as f64),
  })
}

type Body = fn(&Given<'_, '_>, Form) -> Result<qjs::JSValue>;

unsafe fn enter(
  raw: *mut qjs::JSContext,
  this: qjs::JSValue,
  argc: c_int,
  argv: *mut qjs::JSValue,
  magic: c_int,
  body: Body,
) -> qjs::JSValue {
  let Some(live) = NonNull::new(raw) else {
    return qjs::JS_EXCEPTION;
  };
  // SAFETY: the engine passes a live context and `argc` arguments, which stay for the call.
  let (ctx, args) = unsafe {
    let count = usize::try_from(argc).unwrap_or(0);
    let args = if argv.is_null() {
      &[][..]
    } else {
      std::slice::from_raw_parts(argv, count)
    };
    (Ctx::from_raw(live), args)
  };
  let given = Given {
    ctx: &ctx,
    this: unsafe { Ref::from_raw(Engine::new(&ctx), this) },
    args,
  };
  match body(&given, Form::of_magic(magic)) {
    Ok(value) => value,
    Err(error) => {
      if !error.is_exception() {
        let _ = rquickjs::CaughtError::from_error(&ctx, error).throw(&ctx);
      }
      qjs::JS_EXCEPTION
    },
  }
}

unsafe extern "C" fn enter_read(
  raw: *mut qjs::JSContext,
  this: qjs::JSValue,
  argc: c_int,
  argv: *mut qjs::JSValue,
  magic: c_int,
) -> qjs::JSValue {
  unsafe { enter(raw, this, argc, argv, magic, read) }
}

unsafe extern "C" fn enter_write(
  raw: *mut qjs::JSContext,
  this: qjs::JSValue,
  argc: c_int,
  argv: *mut qjs::JSValue,
  magic: c_int,
) -> qjs::JSValue {
  unsafe { enter(raw, this, argc, argv, magic, write) }
}

type Entry = unsafe extern "C" fn(*mut qjs::JSContext, qjs::JSValue, c_int, *mut qjs::JSValue, c_int) -> qjs::JSValue;

fn function<'js>(ctx: &Ctx<'js>, name: &str, length: c_int, entry: Entry, form: Form) -> Result<Function<'js>> {
  let name = CString::new(name).unwrap_or_default();
  let kind = qjs::JSCFunctionEnum_JS_CFUNC_generic_magic;
  // SAFETY: a function of this kind is called with the number as well, which the type of the
  // one parameter for all kinds does not say.
  let made = unsafe {
    let entry = std::mem::transmute::<Entry, unsafe extern "C" fn(_, _, _, _) -> _>(entry);
    let raw = ctx.as_raw().as_ptr();
    Value::from_raw(
      ctx.clone(),
      qjs::JS_NewCFunction2(raw, Some(entry), name.as_ptr(), length, kind, form.to_magic()),
    )
  };
  made.into_function().ok_or(Error::Exception)
}

/// The names in the middle, what each is, and whether there is another spelling.
const NAMES: &[(&str, Kind, usize)] = &[
  ("BigUInt64", Kind::BigUnsigned, 8),
  ("BigInt64", Kind::BigSigned, 8),
  ("UInt", Kind::Unsigned, 0),
  ("UInt32", Kind::Unsigned, 4),
  ("UInt16", Kind::Unsigned, 2),
  ("Int", Kind::Signed, 0),
  ("Int32", Kind::Signed, 4),
  ("Int16", Kind::Signed, 2),
  ("Float", Kind::Float, 4),
  ("Double", Kind::Float, 8),
];

/// Give `Buffer.prototype` all of them.
pub(super) fn install(prototype: &Object<'_>) -> Result<()> {
  let ctx = prototype.ctx();
  let put = |name: &str, order: &str, form: Form| -> Result<()> {
    let (reads, writes) = if form.width == 0 { (2, 3) } else { (0, 1) };
    for (verb, length, entry) in [("read", reads, enter_read as Entry), ("write", writes, enter_write)] {
      let full = format!("{verb}{name}{order}");
      let made = function(ctx, &full, length, entry, form)?;
      define(prototype, full.as_str(), made.clone())?;
      if name.contains("UInt") {
        define(prototype, full.replace("UInt", "Uint"), made)?;
      }
    }
    Ok(())
  };
  for (name, kind, width) in NAMES {
    for (order, is_big_end_first) in [("LE", false), ("BE", true)] {
      let form = Form {
        kind: *kind,
        width: *width,
        is_big_end_first,
      };
      put(name, order, form)?;
    }
  }
  for (name, kind) in [("UInt8", Kind::Unsigned), ("Int8", Kind::Signed)] {
    let form = Form {
      kind,
      width: 1,
      is_big_end_first: false,
    };
    put(name, "", form)?;
  }
  Ok(())
}
