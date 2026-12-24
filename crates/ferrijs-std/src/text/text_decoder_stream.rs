// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use std::cell::RefCell;

use crate::stream_web::{Outlet, Transformer, transform_stream};
use rquickjs::{Ctx, Object, Result, Value, atom::PredefinedAtom, function::Opt};

use crate::text::text_decoder::TextDecoder;

#[rquickjs::class]
#[derive(rquickjs::class::Trace, rquickjs::JsLifetime)]
pub struct TextDecoderStream<'js> {
  #[qjs(skip_trace)]
  encoding: String,
  #[qjs(skip_trace)]
  fatal: bool,
  #[qjs(skip_trace)]
  ignore_bom: bool,
  readable: Value<'js>,
  writable: Value<'js>,
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> TextDecoderStream<'js> {
  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'js>, label: Opt<Value<'js>>, options: Opt<Value<'js>>) -> Result<Self> {
    let decoder = TextDecoder::new(ctx.clone(), label, options)?;
    let encoding = decoder.encoding().to_owned();
    let fatal = decoder.fatal();
    let ignore_bom = decoder.ignore_bom();
    let (readable, writable) = transform_stream(&ctx, Decoding(RefCell::new(decoder)))?;

    Ok(Self {
      encoding,
      fatal,
      ignore_bom,
      readable,
      writable,
    })
  }

  #[qjs(get)]
  fn encoding(&self) -> &str {
    &self.encoding
  }

  #[qjs(get, rename = "fatal")]
  fn fatal(&self) -> bool {
    self.fatal
  }

  #[qjs(get, rename = "ignoreBOM")]
  fn ignore_bom(&self) -> bool {
    self.ignore_bom
  }

  #[qjs(get)]
  fn readable(&self) -> Value<'js> {
    self.readable.clone()
  }

  #[qjs(get)]
  fn writable(&self) -> Value<'js> {
    self.writable.clone()
  }

  #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
  #[must_use]
  pub fn to_string_tag() -> &'static str {
    stringify!(TextDecoderStream)
  }
}

struct Decoding(RefCell<TextDecoder>);

impl Transformer for Decoding {
  fn transform<'js>(&self, ctx: &Ctx<'js>, chunk: Value<'js>, out: &Outlet<'js>) -> Result<()> {
    if chunk.is_undefined() {
      let expected = "an instance of ArrayBuffer or ArrayBufferView";
      return Err(crate::node::check::invalid_type(ctx, "chunk", expected, &chunk));
    }
    let options = Object::new(ctx.clone())?;
    options.set("stream", true)?;
    let text = self
      .0
      .borrow_mut()
      .decode(ctx.clone(), Opt(Some(chunk)), Opt(Some(options.into_value())))?;
    give(ctx, &text, out)
  }

  fn flush<'js>(&self, ctx: &Ctx<'js>, out: &Outlet<'js>) -> Result<()> {
    let text = self.0.borrow_mut().decode(ctx.clone(), Opt(None), Opt(None))?;
    give(ctx, &text, out)
  }
}

fn give<'js>(ctx: &Ctx<'js>, text: &str, out: &Outlet<'js>) -> Result<()> {
  if text.is_empty() {
    return Ok(());
  }
  out.chunk(&rquickjs::String::from_str(ctx.clone(), text)?.into_value())
}
