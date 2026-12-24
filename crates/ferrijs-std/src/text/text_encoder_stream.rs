// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use std::cell::Cell;

use rquickjs::{Coerced, Ctx, FromJs as _, Result, TypedArray, Value, atom::PredefinedAtom};

use crate::stream_web::{Outlet, Transformer, transform_stream};

#[rquickjs::class]
#[derive(rquickjs::class::Trace, rquickjs::JsLifetime)]
pub struct TextEncoderStream<'js> {
  readable: Value<'js>,
  writable: Value<'js>,
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> TextEncoderStream<'js> {
  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'js>) -> Result<Self> {
    let (readable, writable) = transform_stream(&ctx, Encoding::default())?;

    Ok(Self { readable, writable })
  }

  #[qjs(get)]
  fn encoding(&self) -> &'static str {
    "utf-8"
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
    stringify!(TextEncoderStream)
  }
}

/// The first half of a surrogate pair may end one chunk and its other begin the
/// next, so it is kept back.
#[derive(Default)]
struct Encoding(Cell<Option<u16>>);

impl Transformer for Encoding {
  fn transform<'js>(&self, ctx: &Ctx<'js>, chunk: Value<'js>, out: &Outlet<'js>) -> Result<()> {
    let text = Coerced::<rquickjs::String<'js>>::from_js(ctx, chunk)?.0;
    let mut units = self.0.take().into_iter().collect::<Vec<u16>>();
    units.extend(utf16_of(text.as_value())?);
    if let Some(last) = units.last().copied()
      && (0xD800..0xDC00).contains(&last)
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
  out.chunk(&TypedArray::new(ctx.clone(), text.into_bytes())?.into_value())
}

/// A string's code units. The engine writes out half of a surrogate pair as three
/// bytes, which is no UTF-8.
fn utf16_of(text: &Value<'_>) -> Result<Vec<u16>> {
  crate::node::render::with_text(text, |bytes| {
    if let Ok(text) = std::str::from_utf8(bytes) {
      return text.encode_utf16().collect();
    }
    let mut units = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(first) = bytes.get(at).copied() {
      let length = match first {
        0..0x80 => 1,
        0x80..0xE0 => 2,
        0xE0..0xF0 => 3,
        _ => 4,
      };
      let mut point = u32::from(first) & (0xFF >> if length == 1 { 0 } else { length + 1 });
      for more in bytes.iter().skip(at + 1).take(length - 1) {
        point = point << 6 | u32::from(more & 0x3F);
      }
      match char::from_u32(point) {
        Some(whole) => units.extend_from_slice(whole.encode_utf16(&mut [0; 2])),
        None => units.push(u16::try_from(point).unwrap_or(0xFFFD)),
      }
      at += length;
    }
    units
  })
}
