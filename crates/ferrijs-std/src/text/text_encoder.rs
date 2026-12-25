//! `TextEncoder`, after the Encoding Standard and Node 27.

use rquickjs::{Class, Ctx, Object, Result, TypedArray};

use crate::buffer::coding::{Coding, encoded, fitting, memory, place};
use crate::node::check;
use crate::utils::instance::instance;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, class, getter, methods};
use crate::utils::raw::Ref;
use crate::utils::weight;

const NAME: &str = "TextEncoder";

/// What a `TextEncoder` is, below its prototype.
#[derive(rquickjs::class::Trace, rquickjs::JsLifetime)]
#[rquickjs::class]
struct TextEncoder {}

fn on(call: &Call<'_, '_>) -> Result<()> {
  match instance::<TextEncoder>(&call.this()) {
    Some(_) => Ok(()),
    None => Err(check::invalid_this(call.ctx(), NAME)),
  }
}

/// A `Uint8Array` of a copy.
fn copied<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<TypedArray<'js, u8>> {
  if bytes.len() < weight::SMALL {
    // The engine has room for so little, and counts it itself.
    return TypedArray::new_copy(ctx.clone(), bytes);
  }
  weight::check_room(ctx, bytes.len())?;
  weight::view(ctx, bytes.to_vec())
}

const ENCODE: Native = |call| {
  on(&call)?;
  let ctx = call.ctx();
  let given = call.arg(0);
  if given.is_undefined() {
    return Ok(copied(ctx, &[])?.into_value());
  }
  let text = if given.is_string() {
    given
  } else {
    given.get::<rquickjs::Coerced<rquickjs::String<'_>>>()?.0.into_value()
  };
  let mut made = None;
  encoded(Ref::of(&text), Coding::Utf8, |bytes| {
    made = Some(copied(ctx, bytes)?);
    Ok(())
  })?;
  call.answer(made)
};

#[allow(unsafe_code)]
const ENCODE_INTO: Native = |call| {
  on(&call)?;
  let ctx = call.ctx();
  let (text, into) = (call.arg(0), call.arg(1));
  check::string(ctx, &text, "src")?;
  let Some(into) = place(Ref::of(&into)) else {
    return Err(check::invalid_type(ctx, "dest", "an instance of Uint8Array", &into));
  };
  let (mut read, mut written) = (0, 0);
  encoded(Ref::of(&text), Coding::Utf8, |bytes| {
    // SAFETY: the engine's memory, which nothing gives away before this is done.
    let into = unsafe { memory(into) };
    written = fitting(bytes, Coding::Utf8, into.len());
    into[..written].copy_from_slice(&bytes[..written]);
    // Two units for a character of four bytes, one for any other.
    let units = |byte: &u8| usize::from(byte & 0xC0 != 0x80) + usize::from(*byte >= 0xF0);
    read = into[..written].iter().map(units).sum();
    Ok(())
  })?;
  let answer = Object::new(ctx.clone())?;
  answer.write("read", read)?;
  answer.write("written", written)?;
  Ok(answer.into_value())
};

pub(super) fn install(ctx: &Ctx<'_>) -> Result<()> {
  let Some(prototype) = Class::<TextEncoder>::prototype(ctx)? else {
    return Ok(());
  };
  getter(&prototype, true, "encoding", |call| {
    on(&call)?;
    call.answer("utf-8")
  })?;
  methods(
    &prototype,
    true,
    &[("encode", 0, ENCODE), ("encodeInto", 2, ENCODE_INTO)],
  )?;
  let made = class(ctx, NAME, 0, &prototype, &[], |call| {
    call.needs_new(NAME)?;
    call.instance(NAME, TextEncoder {})
  })?;
  super::publish(ctx, NAME, &prototype, &made)
}
