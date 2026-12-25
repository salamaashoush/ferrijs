//! `TextEncoderStream`, after the Encoding Standard and Node 27.

use std::cell::Cell;

use rquickjs::{Class, Coerced, Ctx, FromJs as _, Result, Value};

use crate::node::check;
use crate::stream_web::{Outlet, Transformer, show, transform_stream};
use crate::utils::chars::Units;
use crate::utils::instance::instance;
use crate::utils::native::{Call, class, getter};
use crate::utils::raw::Ref;

const NAME: &str = "TextEncoderStream";

/// What a `TextEncoderStream` is, below its prototype.
#[derive(rquickjs::class::Trace, rquickjs::JsLifetime)]
#[rquickjs::class]
struct TextEncoderStream<'js> {
  readable: Value<'js>,
  writable: Value<'js>,
}

fn on<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, TextEncoderStream<'js>>> {
  instance(&call.this()).ok_or_else(|| check::invalid_this(call.ctx(), NAME))
}

pub(super) fn install(ctx: &Ctx<'_>) -> Result<()> {
  let Some(prototype) = Class::<TextEncoderStream<'_>>::prototype(ctx)? else {
    return Ok(());
  };
  getter(&prototype, true, "encoding", |call| {
    on(&call)?;
    call.answer("utf-8")
  })?;
  getter(&prototype, true, "readable", |call| {
    Ok(on(&call)?.borrow().readable.clone())
  })?;
  getter(&prototype, true, "writable", |call| {
    Ok(on(&call)?.borrow().writable.clone())
  })?;
  show::wrapper::<TextEncoderStream<'_>>(ctx, |call| {
    show::members(&call, NAME, &["encoding", "readable", "writable"])
  })?;
  let made = class(ctx, NAME, 0, &prototype, &[], |call| {
    call.needs_new(NAME)?;
    let (readable, writable) = transform_stream(call.ctx(), Encoding::default())?;
    call.instance(NAME, TextEncoderStream { readable, writable })
  })?;
  super::publish(ctx, NAME, &prototype, &made)
}

/// The first half of a surrogate pair may end one chunk and its other begin the
/// next, so it is kept back.
#[derive(Default)]
struct Encoding(Cell<Option<u16>>);

impl Transformer for Encoding {
  fn transform<'js>(&self, ctx: &Ctx<'js>, chunk: Value<'js>, out: &Outlet<'js>) -> Result<()> {
    let text = Coerced::<rquickjs::String<'js>>::from_js(ctx, chunk)?.0;
    let mut units: Vec<u16> = self.0.take().into_iter().collect();
    units.extend_from_slice(Units::of(Ref::of(text.as_value()))?.all());
    if let Some(last) = units.last().copied()
      && last & 0xFC00 == 0xD800
    {
      units.pop();
      self.0.set(Some(last));
    }
    give(ctx, String::from_utf16_lossy(&units), out)
  }

  fn flush<'js>(&self, ctx: &Ctx<'js>, out: &Outlet<'js>) -> Result<()> {
    match self.0.take() {
      Some(_) => give(ctx, char::REPLACEMENT_CHARACTER.to_string(), out),
      None => Ok(()),
    }
  }
}

fn give<'js>(ctx: &Ctx<'js>, text: String, out: &Outlet<'js>) -> Result<()> {
  if text.is_empty() {
    return Ok(());
  }
  out.chunk(&crate::utils::weight::view(ctx, text.into_bytes())?.into_value())
}
