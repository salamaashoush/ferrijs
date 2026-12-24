// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
//! `TextEncoder` / `TextDecoder` and their stream forms. `format`, `inherits`,
//! `styleText` and `inspect` are `crate::node::util`'s.

pub mod text_decoder;
pub mod text_decoder_stream;
pub mod text_encoder;
pub mod text_encoder_stream;

use crate::stream_web::show;
use rquickjs::{Class, Ctx, Result};

pub use self::text_decoder::TextDecoder;
pub use self::text_decoder_stream::TextDecoderStream;
pub use self::text_encoder::TextEncoder;
pub use self::text_encoder_stream::TextEncoderStream;

pub(crate) use text_decoder::is_buffer_source;

pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();

  Class::<TextEncoder>::define(&globals)?;
  Class::<TextDecoder>::define(&globals)?;
  Class::<TextEncoderStream<'_>>::define(&globals)?;
  Class::<TextDecoderStream<'_>>::define(&globals)?;
  show::wrapper::<TextEncoderStream<'_>>(ctx, |call| {
    show::members(&call, "TextEncoderStream", &["encoding", "readable", "writable"])
  })?;
  show::wrapper::<TextDecoderStream<'_>>(ctx, |call| {
    let members = ["encoding", "fatal", "ignoreBOM", "readable", "writable"];
    show::members(&call, "TextDecoderStream", &members)
  })?;

  Ok(())
}
