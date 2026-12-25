//! The body of a request or a response, and the members that read it.
//!
//! It is read once. What is in memory is read without a turn of the event loop; a
//! stream or a connection is read to its end, within [`MAX_BODY_BYTES`] and
//! [`READ_TIMEOUT`].

use std::time::Duration;

use bytes::Bytes;
use ferrijs_std::buffer::Blob;
use ferrijs_std::stream_web::ReadableStream;
use ferrijs_std::utils::native::caught;
use ferrijs_std::utils::raw::{Engine, Ref};
use ferrijs_std::web::form_data::FormDataJs;
use futures_util::StreamExt as _;
use rquickjs::class::{Trace, Tracer};
use rquickjs::promise::Promised;
use rquickjs::{Class, Ctx, Exception, IntoJs, Object, Result, Value};

use super::streams::{self, NetBody};

/// The most that is kept of a body in one piece. The engine's memory limit does not
/// see it, so without this a script that reads an endless answer takes the host's
/// memory. A script that takes the `body` stream reads as much as it wants.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// The longest one body may take. A deadline cannot stop a script that waits, so a
/// server that sends a byte now and then would hold the realm.
const READ_TIMEOUT: Duration = Duration::from_mins(2);

/// A body, or that there is none.
#[derive(Default)]
pub(crate) struct Body<'js> {
  /// What is in memory of it. It stays when there is a stream over it, until either
  /// is read, so that it need not be read back from there.
  bytes: Option<Bytes>,
  /// The connection it is still on.
  net: Option<NetBody>,
  /// What `body` answered with, or what the script passed.
  stream: Option<ReadableStream<'js>>,
  used: bool,
}

super::members::lives!(Body);

/// A body on its way out of its message.
pub(crate) enum Taken<'js> {
  Bytes(Bytes),
  Stream(ReadableStream<'js>),
  Net(NetBody),
}

impl<'js> Trace<'js> for Body<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    self.stream.trace(tracer);
  }
}

impl<'js> Body<'js> {
  pub fn of_bytes(bytes: impl Into<Bytes>) -> Self {
    Self {
      bytes: Some(bytes.into()),
      ..Self::default()
    }
  }

  pub fn of_stream(stream: ReadableStream<'js>) -> Self {
    Self {
      stream: Some(stream),
      ..Self::default()
    }
  }

  pub fn of_net(net: NetBody) -> Self {
    Self {
      net: Some(net),
      ..Self::default()
    }
  }

  pub fn is_null(&self) -> bool {
    !self.used && self.bytes.is_none() && self.net.is_none() && self.stream.is_none()
  }

  /// `bodyUsed`.
  pub fn is_used(&self) -> bool {
    self.used || self.stream.as_ref().is_some_and(ReadableStream::is_disturbed)
  }

  pub fn is_unusable(&self) -> bool {
    self.is_used() || self.stream.as_ref().is_some_and(ReadableStream::is_locked)
  }

  /// Take what is there to read. One that is null can be read again and again.
  pub fn take(&mut self, ctx: &Ctx<'js>) -> Result<Taken<'js>> {
    if self.is_unusable() {
      let message = "Body is unusable: Body has already been read";
      return Err(Exception::throw_type(ctx, message));
    }
    if self.is_null() {
      return Ok(Taken::Bytes(Bytes::new()));
    }
    self.used = true;
    if let Some(bytes) = self.bytes.take() {
      if let Some(stream) = &self.stream {
        stream.reader()?;
      }
      return Ok(Taken::Bytes(bytes));
    }
    Ok(match (self.net.take(), &self.stream) {
      (Some(net), _) => Taken::Net(net),
      (None, Some(stream)) => Taken::Stream(stream.clone()),
      (None, None) => Taken::Bytes(Bytes::new()),
    })
  }

  /// Like [`take`](Self::take), but what is in memory stays, unused.
  pub fn share(&mut self, ctx: &Ctx<'js>) -> Result<Taken<'js>> {
    match &self.bytes {
      Some(bytes) if !self.is_unusable() => Ok(Taken::Bytes(bytes.clone())),
      _ => self.take(ctx),
    }
  }

  /// `body`: the same stream each time.
  pub fn stream(&mut self, ctx: &Ctx<'js>) -> Result<Option<ReadableStream<'js>>> {
    if self.is_null() {
      return Ok(None);
    }
    if self.stream.is_none() {
      let stream = match (&self.bytes, self.net.take()) {
        (_, Some(net)) => streams::from_net(ctx, net)?,
        (Some(bytes), None) => streams::from_bytes(ctx, bytes.clone())?,
        (None, None) => {
          // Somebody read it, and has the only lock there is.
          let stream = streams::from_bytes(ctx, Bytes::new())?;
          stream.reader()?;
          stream
        },
      };
      self.stream = Some(stream);
    }
    Ok(self.stream.clone())
  }

  /// The same body for another message, with neither read for the other.
  pub fn copy(&mut self, ctx: &Ctx<'js>, name: &str) -> Result<Self> {
    if self.is_unusable() {
      let message = format!("{name}.clone: Body has already been consumed.");
      return Err(Exception::throw_type(ctx, &message));
    }
    if let Some(bytes) = &self.bytes {
      return Ok(Self::of_bytes(bytes.clone()));
    }
    let Some(stream) = self.stream(ctx)? else {
      return Ok(Self::default());
    };
    let (own, other) = stream.tee()?;
    self.stream = Some(own);
    Ok(Self::of_stream(other))
  }
}

/// What a reader answers with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
  Text,
  Json,
  ArrayBuffer,
  Bytes,
  Blob,
  FormData,
}

/// Make a promise of what is known already.
pub(super) fn settled<'js>(ctx: &Ctx<'js>, result: Result<Value<'js>>) -> Result<Value<'js>> {
  let (value, kept) = match result {
    Ok(value) => (value, true),
    Err(error) => (caught(ctx, error)?, false),
  };
  let engine = Engine::new(ctx);
  Ok(engine.settled(Ref::of(&value), kept)?.into_value(ctx))
}

/// Read what [`Body::take`] answered with.
pub(super) fn read<'js>(
  ctx: &Ctx<'js>,
  taken: Result<Taken<'js>>,
  content_type: Option<String>,
  kind: Kind,
) -> Result<Value<'js>> {
  let taken = match taken {
    Ok(Taken::Bytes(bytes)) => return settled(ctx, convert(ctx, kind, bytes, content_type)),
    Ok(taken) => taken,
    Err(error) => return settled(ctx, Err(error)),
  };
  let reading = ctx.clone();
  let whole = async move {
    let ctx = reading;
    let whole = async {
      match taken {
        Taken::Bytes(bytes) => Ok(bytes),
        Taken::Stream(stream) => stream.read_to_end(MAX_BODY_BYTES).await.map(Bytes::from),
        Taken::Net(net) => drain(&ctx, &net).await,
      }
    };
    let bytes = tokio::time::timeout(READ_TIMEOUT, whole)
      .await
      .unwrap_or_else(|_| Err(Exception::throw_type(&ctx, "body read timed out")))?;
    convert(&ctx, kind, bytes, content_type)
  };
  Promised::from(whole).into_js(ctx)
}

async fn drain(ctx: &Ctx<'_>, net: &NetBody) -> Result<Bytes> {
  // Taken, not borrowed: the connection is freed however this ends, a timeout included.
  let Some(mut body) = net.lock().await.take() else {
    return Ok(Bytes::new());
  };
  let mut first = None;
  let mut out = Vec::new();
  while let Some(chunk) = body.next().await {
    let chunk = chunk.map_err(|e| Exception::throw_type(ctx, &e.to_string()))?;
    let known = first.as_ref().map_or(0, Bytes::len) + out.len();
    if known + chunk.len() > MAX_BODY_BYTES {
      let message = format!("body exceeded {MAX_BODY_BYTES} bytes");
      return Err(Exception::throw_type(ctx, &message));
    }
    // Most answers are one chunk, which nothing need copy.
    if known == 0 {
      first = Some(chunk);
      continue;
    }
    if let Some(first) = first.take() {
      out.extend_from_slice(&first);
    }
    out.extend_from_slice(&chunk);
  }
  Ok(first.unwrap_or_else(|| Bytes::from(out)))
}

enum Form {
  Multipart { boundary: String },
  UrlEncoded,
}

impl Form {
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

/// Whether there is a form to be read from such a body, which is asked before it is
/// used up.
pub(super) fn check_form(ctx: &Ctx<'_>, content_type: Option<&str>) -> Result<()> {
  let content_type = content_type.unwrap_or_default();
  if Form::of(content_type).is_some() {
    return Ok(());
  }
  let message = format!("Could not parse content as FormData: unsupported content type {content_type:?}");
  Err(Exception::throw_type(ctx, &message))
}

/// UTF-8, without the mark that may be before it.
fn decoded(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
  String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes))
}

fn convert<'js>(ctx: &Ctx<'js>, kind: Kind, bytes: Bytes, content_type: Option<String>) -> Result<Value<'js>> {
  match kind {
    Kind::Text => decoded(&bytes).as_ref().into_js(ctx),
    Kind::Json => ferrijs_std::json::parse(ctx, decoded(&bytes).as_bytes()),
    // Those of the message, unless another one shares them.
    Kind::ArrayBuffer => {
      ferrijs_std::utils::weight::buffer(ctx, Vec::from(bytes)).map(rquickjs::ArrayBuffer::into_value)
    },
    Kind::Bytes => Ok(ferrijs_std::utils::weight::view(ctx, Vec::from(bytes))?.into_value()),
    Kind::Blob => {
      let blob = Blob::from_bytes(ctx, bytes.into(), content_type)?;
      Ok(Class::instance(ctx.clone(), blob)?.into_value())
    },
    Kind::FormData => {
      let form = match Form::of(content_type.as_deref().unwrap_or_default()) {
        Some(Form::Multipart { boundary }) => {
          super::multipart::form_data_from_fields(&ferrijs_fetch::parse_multipart(&bytes, &boundary))
        },
        _ => FormDataJs::from_urlencoded(&String::from_utf8_lossy(&bytes)),
      };
      Ok(Class::instance(ctx.clone(), form)?.into_value())
    },
  }
}

/// `textStream()`.
pub(super) fn text_stream<'js>(ctx: &Ctx<'js>, body: Option<ReadableStream<'js>>) -> Result<Value<'js>> {
  let stream = match body {
    Some(stream) => stream,
    None => streams::from_bytes(ctx, Bytes::new())?,
  };
  let decoder: rquickjs::function::Constructor<'js> = ctx.globals().get("TextDecoderStream")?;
  let decoder: Object<'js> = decoder.construct(())?;
  let object = stream.as_object().ok_or(rquickjs::Error::Unknown)?;
  let pipe: rquickjs::Function<'js> = object.get("pipeThrough")?;
  pipe.call((rquickjs::function::This(object.clone()), decoder))
}

/// The members both classes have, for one that has a `body` and `headers`.
macro_rules! body_members {
  ($class:ident) => {
    fn read_as<'js>(call: &Call<'_, 'js>, kind: message::Kind) -> Result<Value<'js>> {
      let message = match on::<$class<'js>>(call) {
        Ok(message) => message,
        Err(error) => return message::settled(call.ctx(), Err(error)),
      };
      let mut message = message.borrow_mut();
      let content_type = match kind {
        message::Kind::Blob | message::Kind::FormData => message.headers.content_type(),
        _ => None,
      };
      let taken = match kind {
        message::Kind::FormData => message::check_form(call.ctx(), content_type.as_deref()),
        _ => Ok(()),
      };
      let taken = taken.and_then(|()| message.body.take(call.ctx()));
      drop(message);
      message::read(call.ctx(), taken, content_type, kind)
    }

    const BODY_GETTERS: &[(&str, Native)] = &[
      ("headers", |call| {
        let headers = on::<$class<'_>>(&call)?.borrow_mut().headers.object(call.ctx())?;
        Ok(headers.into_value())
      }),
      ("body", |call| {
        let message = on::<$class<'_>>(&call)?;
        let stream = message.borrow_mut().body.stream(call.ctx())?;
        stream.map_or_else(|| call.answer(Null), |stream| Ok(stream.as_value().clone()))
      }),
      ("bodyUsed", |call| {
        let used = on::<$class<'_>>(&call)?.borrow().body.is_used();
        call.answer(used)
      }),
    ];

    const BODY_METHODS: &[(&str, i32, Native)] = &[
      ("blob", 0, |call| read_as(&call, message::Kind::Blob)),
      ("arrayBuffer", 0, |call| read_as(&call, message::Kind::ArrayBuffer)),
      ("text", 0, |call| read_as(&call, message::Kind::Text)),
      ("json", 0, |call| read_as(&call, message::Kind::Json)),
      ("formData", 0, |call| read_as(&call, message::Kind::FormData)),
      ("bytes", 0, |call| read_as(&call, message::Kind::Bytes)),
      ("textStream", 0, |call| {
        let message = on::<$class<'_>>(&call)?;
        let mut message = message.borrow_mut();
        if message.body.is_unusable() {
          let text = "Body is unusable: Body has already been read";
          return Err(Exception::throw_type(call.ctx(), text));
        }
        let stream = message.body.stream(call.ctx())?;
        drop(message);
        message::text_stream(call.ctx(), stream)
      }),
    ];
  };
}

pub(super) use body_members;
