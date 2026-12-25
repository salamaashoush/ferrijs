//! `node:stream/consumers`: a whole stream, Node's or the web's, as one value.

use rquickjs::{ArrayBuffer, Ctx, IntoJs as _, Object, Result, Value};

use super::bundled::bundled_module;
use super::render::{text_of, with_text};
use super::{coded, path::received};
use crate::buffer::Buffer;
use crate::utils::bytes::ObjectBytes;
use crate::utils::iterate::Iterated;
use crate::utils::native::methods;
use crate::utils::routine;

/// What the chunks are wanted as, which decides what may be one.
#[derive(Clone, Copy, PartialEq)]
enum Wanted {
  /// The parts of a `Blob`, where whatever is not bytes is its text.
  Bytes,
  /// The input of a `TextDecoder`, which takes nothing else.
  Text,
}

/// Everything a stream has to say, as bytes. A string counts as its UTF-8.
async fn collect<'js>(ctx: &Ctx<'js>, stream: Value<'js>, wanted: Wanted) -> Result<Vec<u8>> {
  let mut chunks = Iterated::of(ctx, &stream)?;
  let (mut all, mut count) = (Vec::new(), 0);
  while let Some(chunk) = chunks.next().await? {
    add(ctx, &chunk, wanted, count, &mut all)?;
    count += 1;
  }
  Ok(all)
}

fn add<'js>(ctx: &Ctx<'js>, chunk: &Value<'js>, wanted: Wanted, at: usize, all: &mut Vec<u8>) -> Result<()> {
  if chunk.is_string() {
    return with_text(chunk, |text| all.extend_from_slice(text));
  }
  let refuse = |message: &str| coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", message);
  if let Some(object) = chunk.as_object()
    && let Some(bytes) = ObjectBytes::from_array_buffer(object)?
  {
    if wanted == Wanted::Bytes {
      let buffer: Option<Object<'js>> = object.get("buffer")?;
      let backing = buffer.as_ref().unwrap_or(object);
      if backing.contains_key("growable")? {
        return Err(refuse(&if buffer.is_some() {
          format!("sources[{at}] is a view on a SharedArrayBuffer, which is not allowed.")
        } else {
          format!("sources[{at}] is not instance of ArrayBuffer, Buffer, TypedArray, or DataView.")
        }));
      }
      if backing.get::<_, Option<bool>>("resizable")? == Some(true) {
        return Err(refuse(&format!(
          "sources[{at}] is backed by a resizable ArrayBuffer, which is not allowed."
        )));
      }
    }
    // One whose memory was given away has none.
    all.extend_from_slice(bytes.as_bytes_opt().unwrap_or_default());
    return Ok(());
  }
  if wanted == Wanted::Bytes {
    all.extend_from_slice(text_of(chunk)?.as_bytes());
  } else if !chunk.is_undefined() {
    return Err(refuse(&format!(
      "The \"input\" argument must be an instance of ArrayBuffer or ArrayBufferView. Received {}",
      received(ctx, chunk)
    )));
  }
  Ok(())
}

async fn text<'js>(ctx: Ctx<'js>, stream: Value<'js>) -> Result<String> {
  let bytes = collect(&ctx, stream, Wanted::Text).await?;
  // As a `TextDecoder` does, which takes a byte order mark for no part of it.
  let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
  Ok(String::from_utf8_lossy(bytes).into_owned())
}

async fn json<'js>(ctx: Ctx<'js>, stream: Value<'js>) -> Result<Value<'js>> {
  let text = text(ctx.clone(), stream).await?;
  crate::json::parse(&ctx, text.as_bytes())
}

async fn array_buffer<'js>(ctx: Ctx<'js>, stream: Value<'js>) -> Result<ArrayBuffer<'js>> {
  let bytes = collect(&ctx, stream, Wanted::Bytes).await?;
  crate::utils::weight::buffer(&ctx, bytes)
}

async fn bytes<'js>(ctx: Ctx<'js>, stream: Value<'js>) -> Result<rquickjs::TypedArray<'js, u8>> {
  let bytes = collect(&ctx, stream, Wanted::Bytes).await?;
  crate::utils::weight::view(&ctx, bytes)
}

async fn buffer<'js>(ctx: Ctx<'js>, stream: Value<'js>) -> Result<Value<'js>> {
  let bytes = collect(&ctx, stream, Wanted::Bytes).await?;
  Buffer(bytes).into_js(&ctx)
}

async fn blob<'js>(ctx: Ctx<'js>, stream: Value<'js>) -> Result<Value<'js>> {
  let buffer = array_buffer(ctx.clone(), stream).await?;
  let blob: rquickjs::function::Constructor<'js> = ctx.globals().get("Blob")?;
  blob.construct((vec![buffer],))
}

/// The block of one of them, run on the engine's own microtasks.
macro_rules! consumer {
  ($take:path) => {
    |call| {
      let (ctx, stream) = (call.ctx().clone(), call.arg(0));
      routine::promise(
        call.ctx(),
        async move { $take(ctx.clone(), stream).await?.into_js(&ctx) },
      )
    }
  };
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let exports = Object::new(ctx.clone())?;
  methods(
    &exports,
    true,
    &[
      ("arrayBuffer", 1, consumer!(array_buffer)),
      ("blob", 1, consumer!(blob)),
      ("buffer", 1, consumer!(buffer)),
      ("bytes", 1, consumer!(bytes)),
      ("json", 1, consumer!(json)),
      ("text", 1, consumer!(text)),
    ],
  )?;
  Ok(exports)
}

bundled_module!(
  /// `import { text } from 'node:stream/consumers'`.
  StreamConsumersModule,
  build,
  ["arrayBuffer", "blob", "buffer", "bytes", "json", "text"]
);
