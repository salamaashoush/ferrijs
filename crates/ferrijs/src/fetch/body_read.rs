//! The readers `Request` and `Response` share: the WHATWG `Body` mixin.
//!
//! A reader takes the body out of its object at once and then reads what it took, so the
//! object stays free while the bytes arrive: `response.status` and `response.clone()` work
//! during `response.text()`.

use futures_util::StreamExt as _;
use rquickjs::class::{Class, JsClass};
use rquickjs::function::This;
use rquickjs::promise::Promised;
use rquickjs::{Ctx, Exception, IntoJs as _, Object, Value};

use ferrijs_std::buffer::Blob;
use ferrijs_std::stream_web::ReadableStream;
use ferrijs_std::web::form_data::FormDataJs;

use super::streams::NetBody;
use super::{FETCH_BODY_DRAIN_TIMEOUT, MAX_FETCH_BODY_BYTES, chunk_bytes};
use crate::value::json_to_js;

/// Where the bytes of a body are.
pub(super) enum TakenBody<'js> {
  Stream(Class<'js, ReadableStream<'js>>),
  Net(NetBody),
  Bytes(Vec<u8>),
}

/// What a reader resolves to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BodyKind {
  Text,
  Json,
  ArrayBuffer,
  Bytes,
  Blob,
  FormData,
}

pub(super) trait BodyMixin<'js>: JsClass<'js, Mutable = rquickjs::class::Writable> + Sized {
  /// Take the body and mark it used, or say why it cannot be read.
  fn take_body(&mut self) -> Result<TakenBody<'js>, &'static str>;

  /// The `content-type` header, which types the `Blob` and selects the `FormData` parser.
  fn content_type(&self) -> Option<String>;

  /// Read the body of `this` as `kind`.
  fn read(
    this: &This<Class<'js, Self>>,
    ctx: Ctx<'js>,
    kind: BodyKind,
  ) -> rquickjs::Result<Promised<impl Future<Output = rquickjs::Result<Value<'js>>> + use<'js, Self>>> {
    let mut object = this.try_borrow_mut()?;
    let content_type = object.content_type().unwrap_or_default();
    let taken = if kind == BodyKind::FormData && FormFormat::of(&content_type).is_none() {
      Err(format!(
        "Could not parse content as FormData: unsupported content type {content_type:?}"
      ))
    } else {
      object.take_body().map_err(str::to_owned)
    };
    drop(object);
    Ok(Promised::from(async move {
      let body = taken.map_err(|message| Exception::throw_type(&ctx, &message))?;
      let bytes = body.drain(&ctx).await?;
      convert(&ctx, kind, bytes, content_type)
    }))
  }
}

enum FormFormat {
  Multipart { boundary: String },
  UrlEncoded,
}

impl FormFormat {
  fn of(content_type: &str) -> Option<Self> {
    if let Some(boundary) = ferrijs_fetch::multipart_boundary_of(content_type) {
      return Some(Self::Multipart { boundary });
    }
    let essence = content_type.split(';').next()?.trim();
    essence
      .eq_ignore_ascii_case("application/x-www-form-urlencoded")
      .then_some(Self::UrlEncoded)
  }
}

fn convert<'js>(ctx: &Ctx<'js>, kind: BodyKind, bytes: Vec<u8>, content_type: String) -> rquickjs::Result<Value<'js>> {
  match kind {
    BodyKind::Text => String::from_utf8_lossy(&bytes).into_js(ctx),
    BodyKind::Json => {
      let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| crate::value::throw_error(ctx, "SyntaxError", None, &e.to_string()))?;
      json_to_js(ctx, &value)
    },
    BodyKind::ArrayBuffer => rquickjs::ArrayBuffer::new(ctx.clone(), bytes).map(rquickjs::ArrayBuffer::into_value),
    BodyKind::Bytes => Ok(rquickjs::TypedArray::new(ctx.clone(), bytes)?.into_value()),
    BodyKind::Blob => {
      let blob = Blob::from_bytes(ctx, bytes, Some(content_type))?;
      Ok(Class::instance(ctx.clone(), blob)?.into_value())
    },
    BodyKind::FormData => {
      let form = match FormFormat::of(&content_type) {
        Some(FormFormat::Multipart { boundary }) => {
          super::multipart::form_data_from_fields(&ferrijs_fetch::parse_multipart(&bytes, &boundary))
        },
        _ => FormDataJs::from_urlencoded(&String::from_utf8_lossy(&bytes)),
      };
      Ok(Class::instance(ctx.clone(), form)?.into_value())
    },
  }
}

fn too_large(ctx: &Ctx<'_>) -> rquickjs::Error {
  Exception::throw_type(ctx, &format!("body exceeded {MAX_FETCH_BODY_BYTES} bytes"))
}

impl<'js> TakenBody<'js> {
  async fn drain(self, ctx: &Ctx<'js>) -> rquickjs::Result<Vec<u8>> {
    let reading = async {
      match self {
        Self::Bytes(bytes) => Ok(bytes),
        Self::Stream(stream) => drain_stream(ctx, stream).await,
        Self::Net(net) => drain_net(ctx, &net).await,
      }
    };
    tokio::time::timeout(FETCH_BODY_DRAIN_TIMEOUT, reading)
      .await
      .unwrap_or_else(|_| Err(Exception::throw_type(ctx, "body read timed out")))
  }
}

/// Read a `ReadableStream` to completion through its public JS reader, so a tee'd branch, a
/// user-constructed stream, and a live socket all drain the same way.
async fn drain_stream<'js>(ctx: &Ctx<'js>, stream: Class<'js, ReadableStream<'js>>) -> rquickjs::Result<Vec<u8>> {
  let object = stream
    .into_value()
    .into_object()
    .ok_or_else(|| crate::value::type_error(ctx, "body is not a ReadableStream"))?;
  let reader: Object<'js> = object
    .get::<_, rquickjs::Function<'js>>("getReader")?
    .call((This(object),))?;
  let read: rquickjs::Function<'js> = reader.get("read")?;
  let mut out = Vec::new();
  loop {
    let step: rquickjs::Promise<'js> = read.call((This(reader.clone()),))?;
    let step: Object<'js> = step.into_future().await?;
    if step.get::<_, bool>("done").unwrap_or(false) {
      return Ok(out);
    }
    let chunk = chunk_bytes(&step.get::<_, Value<'js>>("value")?);
    if out.len() + chunk.len() > MAX_FETCH_BODY_BYTES {
      return Err(too_large(ctx));
    }
    out.extend_from_slice(&chunk);
  }
}

async fn drain_net(ctx: &Ctx<'_>, net: &NetBody) -> rquickjs::Result<Vec<u8>> {
  // Taken, not borrowed: the connection is freed however this ends, a timeout included.
  let Some(mut body) = net.lock().await.take() else {
    return Ok(Vec::new());
  };
  let mut out = Vec::new();
  while let Some(chunk) = body.next().await {
    let chunk = chunk.map_err(|e| Exception::throw_type(ctx, &e.to_string()))?;
    if out.len() + chunk.len() > MAX_FETCH_BODY_BYTES {
      return Err(too_large(ctx));
    }
    out.extend_from_slice(&chunk);
  }
  Ok(out)
}
