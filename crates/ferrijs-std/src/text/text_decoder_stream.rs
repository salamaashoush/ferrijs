//! `TextDecoderStream`, after the Encoding Standard and Node 27.

use std::cell::RefCell;

use rquickjs::{Class, Ctx, Result, Value};

use super::text_decoder::{Decoding, read};
use crate::node::check;
use crate::stream_web::{Outlet, Transformer, show, transform_stream};
use crate::utils::instance::instance;
use crate::utils::native::{Call, class, getter};
use crate::utils::raw::{Engine, Own};

const NAME: &str = "TextDecoderStream";

/// What a `TextDecoderStream` is, below its prototype.
#[derive(rquickjs::class::Trace, rquickjs::JsLifetime)]
#[rquickjs::class]
struct TextDecoderStream<'js> {
  #[qjs(skip_trace)]
  encoding: &'static str,
  #[qjs(skip_trace)]
  fatal: bool,
  #[qjs(skip_trace)]
  ignores_mark: bool,
  readable: Value<'js>,
  writable: Value<'js>,
}

fn on<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, TextDecoderStream<'js>>> {
  instance(&call.this()).ok_or_else(|| check::invalid_this(call.ctx(), NAME))
}

pub(super) fn install(ctx: &Ctx<'_>) -> Result<()> {
  let Some(prototype) = Class::<TextDecoderStream<'_>>::prototype(ctx)? else {
    return Ok(());
  };
  getter(&prototype, true, "encoding", |call| {
    let encoding = on(&call)?.borrow().encoding;
    call.answer(encoding)
  })?;
  getter(&prototype, true, "fatal", |call| {
    let fatal = on(&call)?.borrow().fatal;
    call.answer(fatal)
  })?;
  getter(&prototype, true, "ignoreBOM", |call| {
    let ignores_mark = on(&call)?.borrow().ignores_mark;
    call.answer(ignores_mark)
  })?;
  getter(&prototype, true, "readable", |call| {
    Ok(on(&call)?.borrow().readable.clone())
  })?;
  getter(&prototype, true, "writable", |call| {
    Ok(on(&call)?.borrow().writable.clone())
  })?;
  show::wrapper::<TextDecoderStream<'_>>(ctx, |call| {
    let members = ["encoding", "fatal", "ignoreBOM", "readable", "writable"];
    show::members(&call, NAME, &members)
  })?;
  let made = class(ctx, NAME, 0, &prototype, &[], |call| {
    call.needs_new(NAME)?;
    let decoding = Decoding::asked(&call)?;
    let (encoding, fatal, ignores_mark) = (decoding.encoding(), decoding.fatal, decoding.ignores_mark);
    let (readable, writable) = transform_stream(call.ctx(), Pieces(RefCell::new(decoding)))?;
    let stream = TextDecoderStream {
      encoding,
      fatal,
      ignores_mark,
      readable,
      writable,
    };
    call.instance(NAME, stream)
  })?;
  super::publish(ctx, NAME, &prototype, &made)
}

struct Pieces(RefCell<Decoding>);

impl Transformer for Pieces {
  fn transform<'js>(&self, ctx: &Ctx<'js>, chunk: Value<'js>, out: &Outlet<'js>) -> Result<()> {
    let text = read(ctx, &chunk, "chunk", |bytes| {
      self.0.borrow_mut().decode(ctx, Engine::new(ctx), bytes, true)
    })?;
    give(ctx, text, out)
  }

  fn flush<'js>(&self, ctx: &Ctx<'js>, out: &Outlet<'js>) -> Result<()> {
    let text = self.0.borrow_mut().decode(ctx, Engine::new(ctx), &[], false)?;
    give(ctx, text, out)
  }
}

fn give<'js>(ctx: &Ctx<'js>, text: Own<'_>, out: &Outlet<'js>) -> Result<()> {
  if text.by_ref().is_empty_text() {
    return Ok(());
  }
  out.chunk(&text.into_value(ctx))
}
