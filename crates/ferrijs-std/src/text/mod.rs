//! `TextEncoder`, `TextDecoder` and their stream forms.

pub(crate) mod case;
mod text_decoder;
mod text_decoder_stream;
mod text_encoder;
mod text_encoder_stream;

use rquickjs::object::Property;
use rquickjs::{Ctx, Function, Object, Result};

pub(crate) use text_decoder::is_buffer_source;

/// # Errors
///
/// When the engine is out of memory.
pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  text_encoder::install(ctx)?;
  text_decoder::install(ctx)?;
  text_encoder_stream::install(ctx)?;
  text_decoder_stream::install(ctx)
}

/// Name the prototype, and make the class a global.
fn publish<'js>(ctx: &Ctx<'js>, name: &str, prototype: &Object<'js>, class: &Function<'js>) -> Result<()> {
  crate::events::extended::tag(prototype, name)?;
  let class = Property::from(class.clone()).writable().configurable();
  ctx.globals().prop(name, class)
}
