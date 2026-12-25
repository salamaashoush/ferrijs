//! Streams for Rust: sources and transformers written in it, and reading.

use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;

use rquickjs::class::{Trace, Tracer};
use rquickjs::{Ctx, FromJs, IntoJs, JsLifetime, Object, Result, Value};

use super::react::{Step, later};
use super::readable::{self, Algorithm, BYTES, DISTURBED, STARTED, Status};
use super::reader::{self, Direct, DirectState, Request};
use super::{P, Stream, W, bytes, tee, transform, within};
use crate::utils::raw::{Own, Ref};

/// What a [`Source`] did when it was asked for a chunk.
pub enum Pulled {
  /// It has given what it will give for now.
  Now,
  /// It is at it, and will call [`Feed::pulled`].
  Later,
}

/// Where the chunks of a stream come from. It can hold no JavaScript value: the
/// collector would not see it.
pub trait Source: 'static {
  /// Someone wants a chunk. It is not asked again before it is done.
  ///
  /// # Errors
  ///
  /// What it fails with, the stream does.
  fn pull<'js>(&self, ctx: &Ctx<'js>, feed: &Feed<'js>) -> Result<Pulled>;

  /// Nobody wants any more.
  fn cancel(&self) {}
}

/// What a [`Source`] gives its chunks to.
#[derive(Clone)]
pub struct Feed<'js> {
  ctx: Ctx<'js>,
  stream: Value<'js>,
}

impl<'js> Feed<'js> {
  pub(super) fn new(ctx: &Ctx<'js>, stream: Ref<'_, '_>) -> Self {
    Self {
      ctx: ctx.clone(),
      stream: stream.to_value(ctx),
    }
  }

  fn with(&self, body: impl for<'a> FnOnce(W<'a, 'js>, &Stream<'a>) -> Result<()>) -> Result<()> {
    within(&self.ctx, |w| match w.readable(Ref::of(&self.stream)) {
      Some(stream) => body(w, &stream),
      None => Ok(()),
    })
  }

  /// Give a chunk, unless the stream is over.
  ///
  /// # Errors
  ///
  /// When the engine is out of memory.
  pub fn chunk(&self, chunk: &Value<'js>) -> Result<()> {
    self.with(|w, stream| {
      if stream.is_open() {
        readable::enqueue(w, stream, w.own(Ref::of(chunk)))?;
      }
      Ok(())
    })
  }

  /// Give bytes, as the `Uint8Array` a script will see.
  ///
  /// # Errors
  ///
  /// As [`Self::chunk`].
  pub fn bytes(&self, chunk: Vec<u8>) -> Result<()> {
    let array = rquickjs::TypedArray::<u8>::new(self.ctx.clone(), chunk)?.into_value();
    self.with(|w, stream| {
      if !stream.is_open() {
        return Ok(());
      }
      if stream.is_bytes() {
        let view = super::views::wanted(w, Ref::of(&array), "chunk")?;
        return bytes::give(w, stream, view.buffer, view.offset, view.length);
      }
      readable::enqueue(w, stream, w.own(Ref::of(&array)))
    })
  }

  /// There is no more.
  ///
  /// # Errors
  ///
  /// As [`Self::chunk`].
  pub fn close(&self) -> Result<()> {
    self.with(|w, stream| {
      if !stream.is_open() {
        return Ok(());
      }
      if !stream.is_bytes() {
        return readable::request_close(w, stream);
      }
      bytes::request_close(w, stream)?;
      if stream.bytes.is_wanted() {
        // Whoever waits with memory of their own gets it back.
        bytes::respond(w, stream, 0)?;
      }
      Ok(())
    })
  }

  /// The stream fails with `error`.
  ///
  /// # Errors
  ///
  /// As [`Self::chunk`].
  pub fn fail(&self, error: &Value<'js>) -> Result<()> {
    self.with(|w, stream| readable::fail(w, stream, Ref::of(error)))
  }

  /// Done, after [`Pulled::Later`].
  ///
  /// # Errors
  ///
  /// As [`Self::chunk`].
  pub fn pulled(&self) -> Result<()> {
    self.with(|w, stream| later(w, stream.object(), Step::Pulled, Ok(w.undefined())))
  }
}

/// What changes the chunks of a transform. Like a [`Source`], it holds no
/// JavaScript value.
pub trait Transformer: 'static {
  /// # Errors
  ///
  /// What it fails with, both sides do.
  fn transform<'js>(&self, ctx: &Ctx<'js>, chunk: Value<'js>, out: &Outlet<'js>) -> Result<()>;

  /// The last chunk has been.
  ///
  /// # Errors
  ///
  /// As [`Self::transform`].
  fn flush<'js>(&self, _: &Ctx<'js>, _: &Outlet<'js>) -> Result<()> {
    Ok(())
  }
}

/// What a [`Transformer`] gives its chunks to.
pub struct Outlet<'js> {
  ctx: Ctx<'js>,
  transform: Value<'js>,
}

impl<'js> Outlet<'js> {
  pub(super) fn new(ctx: &Ctx<'js>, transform: Ref<'_, '_>) -> Self {
    Self {
      ctx: ctx.clone(),
      transform: transform.to_value(ctx),
    }
  }

  /// Give a chunk to the readable side.
  ///
  /// # Errors
  ///
  /// When that side is over.
  pub fn chunk(&self, chunk: &Value<'js>) -> Result<()> {
    within(&self.ctx, |w| {
      let on = transform::of(w, Ref::of(&self.transform))?;
      transform::enqueue(w, &on, w.own(Ref::of(chunk)))
    })
  }
}

/// The two sides of a transform that `transformer` does the work of.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn transform_stream<'js>(ctx: &Ctx<'js>, transformer: impl Transformer) -> Result<(Value<'js>, Value<'js>)> {
  within(ctx, |w| {
    let (readable, writable) = transform::native(w, Rc::new(transformer))?;
    Ok((readable.into_value(ctx), writable.into_value(ctx)))
  })
}

/// A script's `ReadableStream`.
#[derive(Clone, JsLifetime)]
pub struct ReadableStream<'js>(Value<'js>);

impl<'js> Trace<'js> for ReadableStream<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    self.0.trace(tracer);
  }
}

impl<'js> IntoJs<'js> for ReadableStream<'js> {
  fn into_js(self, _: &Ctx<'js>) -> Result<Value<'js>> {
    Ok(self.0)
  }
}

impl<'js> FromJs<'js> for ReadableStream<'js> {
  fn from_js(_: &Ctx<'js>, value: Value<'js>) -> Result<Self> {
    let kind = value.type_name();
    Self::of(&value).ok_or_else(|| rquickjs::Error::new_from_js(kind, "ReadableStream"))
  }
}

impl<'js> ReadableStream<'js> {
  /// `value`, if that is what it is.
  #[must_use]
  pub fn of(value: &Value<'js>) -> Option<Self> {
    if !value.is_object() {
      return None;
    }
    let is_one = within(value.ctx(), |w| Ok(w.readable(Ref::of(value)).is_some()));
    is_one.unwrap_or(false).then(|| Self(value.clone()))
  }

  /// A stream over `source`, which is asked as it is read. With `bytes` it is
  /// one of `type: 'bytes'`.
  ///
  /// # Errors
  ///
  /// When the engine is out of memory.
  pub fn new(ctx: &Ctx<'js>, source: impl Source, bytes: bool) -> Result<Self> {
    within(ctx, |w| {
      let algorithm = Algorithm::Native(Rc::new(source));
      let stream = readable::create(w, w.prototype(P::Readable), algorithm, 0.0)?;
      stream.flags.set(STARTED);
      if bytes {
        stream.flags.set(BYTES);
      }
      Ok(Self(stream.into_object().into_value(ctx)))
    })
  }

  #[must_use]
  pub fn as_value(&self) -> &Value<'js> {
    &self.0
  }

  #[must_use]
  pub fn as_object(&self) -> Option<&Object<'js>> {
    self.0.as_object()
  }

  fn look(&self, body: impl for<'a> FnOnce(&Stream<'a>) -> bool) -> bool {
    within(self.0.ctx(), |w| {
      Ok(w.readable(Ref::of(&self.0)).is_some_and(|stream| body(&stream)))
    })
    .unwrap_or(false)
  }

  /// Whether someone has a reader on it.
  #[must_use]
  pub fn is_locked(&self) -> bool {
    self.look(|stream| stream.is_locked())
  }

  /// Whether it was ever read from or canceled.
  #[must_use]
  pub fn is_disturbed(&self) -> bool {
    self.look(|stream| stream.flags.has(DISTURBED))
  }

  /// `tee()`
  ///
  /// # Errors
  ///
  /// When it is locked.
  pub fn tee(&self) -> Result<(Self, Self)> {
    let ctx = self.0.ctx();
    within(ctx, |w| {
      let (first, second) = tee::tee(w, &w.this_readable(Ref::of(&self.0))?)?;
      let own = |stream: Stream<'_>| Self(stream.into_object().into_value(ctx));
      Ok((own(first), own(second)))
    })
  }

  /// Cancel it, whoever holds its lock.
  ///
  /// # Errors
  ///
  /// When the engine is out of memory.
  pub fn end(&self) -> Result<()> {
    within(self.0.ctx(), |w| {
      let stream = w.this_readable(Ref::of(&self.0))?;
      readable::cancel(w, &stream, w.undefined().by_ref())?
        .by_ref()
        .mark_handled();
      Ok(())
    })
  }

  /// Read all there is, as bytes, up to `most` of them.
  ///
  /// # Errors
  ///
  /// When it is locked, what it fails with, a chunk that is no bytes and no text,
  /// or one too many. The stream is cancelled for the last two.
  pub async fn read_to_end(&self, most: usize) -> Result<Vec<u8>> {
    let (ctx, reader) = (self.0.ctx(), self.reader()?);
    let mut all = Vec::new();
    while let Some(chunk) = reader.next().await? {
      let failed = match chunk_bytes(ctx, &chunk) {
        Ok(bytes) if bytes.len() <= most - all.len() => {
          if all.is_empty() {
            all = bytes;
          } else {
            all.extend_from_slice(&bytes);
          }
          continue;
        },
        Ok(_) => {
          let message = format!("body exceeded {most} bytes");
          rquickjs::Exception::throw_type(ctx, &message)
        },
        Err(error) => error,
      };
      let reason = ctx.catch();
      reader.cancel(&reason)?;
      return Err(if failed.is_exception() {
        ctx.throw(reason)
      } else {
        failed
      });
    }
    Ok(all)
  }

  /// Lock it, to read from Rust.
  ///
  /// # Errors
  ///
  /// When it is locked.
  pub fn reader(&self) -> Result<Reader<'js>> {
    let ctx = self.0.ctx();
    within(ctx, |w| {
      let stream = w.this_readable(Ref::of(&self.0))?;
      let reader = reader::acquire(w, &stream, false, w.prototype(P::DefaultReader))?;
      Ok(Reader {
        ctx: ctx.clone(),
        reader: reader.into_object().into_value(ctx),
      })
    })
  }
}

/// The bytes of a chunk: a view, a buffer, or text.
///
/// # Errors
///
/// A `TypeError` for anything else, which would be missing from what is read.
pub fn chunk_bytes(ctx: &Ctx<'_>, chunk: &Value<'_>) -> Result<Vec<u8>> {
  if chunk.is_string() {
    return crate::utils::bytes::get_lossy_string(chunk.clone()).map(String::into_bytes);
  }
  // What nearly every one is.
  if let Some(bytes) = Ref::of(chunk).bytes() {
    return Ok(bytes.to_vec());
  }
  crate::node::bytes::buffer_source_bytes(ctx, chunk).map_err(|_| {
    let _ = ctx.catch();
    let message = "a chunk of a body must be a string, an ArrayBuffer or a view of one";
    rquickjs::Exception::throw_type(ctx, message)
  })
}

/// A lock on a stream, which reads it without a promise for each chunk.
pub struct Reader<'js> {
  ctx: Ctx<'js>,
  reader: Value<'js>,
}

/// A read that is under way. What comes after it is dropped is let go of.
struct Asked<'js> {
  ctx: Ctx<'js>,
  direct: Rc<Direct>,
}

impl Asked<'_> {
  fn take(&self) -> Option<Result<Option<Own<'_>>>> {
    let engine = crate::utils::raw::Engine::new(&self.ctx);
    let state = self.direct.state.get();
    if state == DirectState::Open {
      return None;
    }
    let value = self.direct.value.take(engine);
    Some(match state {
      DirectState::Chunk => Ok(Some(value)),
      DirectState::Failed => Err(self.ctx.throw(value.into_value(&self.ctx))),
      _ => Ok(None),
    })
  }
}

impl Drop for Asked<'_> {
  fn drop(&mut self) {
    self.direct.gone.set(true);
    self.direct.value.clear(crate::utils::raw::Engine::new(&self.ctx));
  }
}

impl<'js> Reader<'js> {
  /// The next chunk, `None` at the end.
  ///
  /// # Errors
  ///
  /// What the stream fails with, thrown.
  pub async fn next(&self) -> Result<Option<Value<'js>>> {
    let asked = Asked {
      ctx: self.ctx.clone(),
      direct: Rc::new(Direct::default()),
    };
    let ready = within(&self.ctx, |w| {
      let Some(reader) = w.s.readers.of(w.own(Ref::of(&self.reader))) else {
        return Ok(Some(None));
      };
      let stream = w.read_by(&reader)?;
      if stream.status.get() == Status::Readable && stream.has_chunks() {
        stream.flags.set(DISTURBED);
        let chunk = readable::take_chunk(w, &stream)?;
        return Ok(Some(Some(chunk.into_value(&self.ctx))));
      }
      reader::read(w, &reader, &stream, Request::Direct(Rc::clone(&asked.direct)))?;
      Ok(None)
    })?;
    if let Some(ready) = ready {
      return Ok(ready);
    }

    poll_fn(|context| {
      if let Some(answer) = asked.take() {
        Poll::Ready(answer.map(|chunk| chunk.map(|chunk| chunk.into_value(&self.ctx))))
      } else {
        asked.direct.waker.set(Some(context.waker().clone()));
        Poll::Pending
      }
    })
    .await
  }

  /// Let go of the stream, and have its source stop.
  ///
  /// # Errors
  ///
  /// When the engine is out of memory.
  pub fn cancel(&self, reason: &Value<'js>) -> Result<()> {
    within(&self.ctx, |w| {
      if let Some(reader) = w.s.readers.of(w.own(Ref::of(&self.reader)))
        && let Ok(stream) = w.read_by(&reader)
      {
        readable::cancel(w, &stream, Ref::of(reason))?.by_ref().mark_handled();
        reader::release(w, &reader)?;
      }
      Ok(())
    })
  }
}
