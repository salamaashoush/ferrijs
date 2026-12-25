//! Streams for a script over what a host reads and writes: a `Readable` over any
//! `AsyncRead`, a `Writable` over any `AsyncWrite`, and a web `ReadableStream`.
//!
//! Nothing is read before the script asks, nor written on before it was told that the
//! last chunk is through, so both ends wait for each other. `destroy()` drops what the
//! host gave, also while it is at work.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::rc::Rc;

use rquickjs::class::Trace;
use rquickjs::function::Constructor;
use rquickjs::{Class, Ctx, JsLifetime, Object, Result, Value};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::Notify;

use super::stream::stream_namespace;
use super::system_error;
use crate::buffer::Buffer;
use crate::stream_web::{Feed, Pulled, ReadableStream, Source};
use crate::utils::instance::instance;
use crate::utils::native::{Call, Native, apply, caught, native};

/// The most that is read at once, and what a `Readable` keeps ready.
const CHUNK: usize = 64 * 1024;

/// What the host gave, which is taken out while something waits for it.
struct Held<T: ?Sized> {
  io: RefCell<Option<Pin<Box<T>>>>,
  is_over: Cell<bool>,
  over: Notify,
}

impl<T: ?Sized> Held<T> {
  fn new(io: Pin<Box<T>>) -> Rc<Self> {
    Rc::new(Self {
      io: RefCell::new(Some(io)),
      is_over: Cell::new(false),
      over: Notify::new(),
    })
  }

  /// Nobody wants it any more.
  fn close(&self) {
    self.is_over.set(true);
    self.io.borrow_mut().take();
    self.over.notify_one();
  }

  /// Do something with it. `None` when it was closed first.
  async fn with<R>(&self, body: impl AsyncFnOnce(&mut Pin<Box<T>>) -> R) -> Option<R> {
    let mut io = self.io.borrow_mut().take()?;
    let done = tokio::select! {
      biased;
      () = self.over.notified() => return None,
      done = body(&mut io) => done,
    };
    if self.is_over.get() {
      return None;
    }
    self.io.replace(Some(io));
    Some(done)
  }
}

async fn chunk_of(from: &mut Pin<Box<dyn AsyncRead>>, size: usize) -> io::Result<Vec<u8>> {
  let mut chunk = Vec::with_capacity(size);
  from.read_buf(&mut chunk).await?;
  // A short chunk that is kept would keep the room for a long one.
  if chunk.len() < size / 2 {
    chunk.shrink_to_fit();
  }
  Ok(chunk)
}

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
struct Reads {
  #[qjs(skip_trace)]
  held: Rc<Held<dyn AsyncRead>>,
}

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
struct Writes {
  #[qjs(skip_trace)]
  held: Rc<Held<dyn AsyncWrite>>,
}

/// The error a script gets for one of the host's: a system error like Node's where the
/// system made it, and otherwise what it says.
fn failure<'js>(ctx: &Ctx<'js>, error: &io::Error, syscall: &str) -> Result<Value<'js>> {
  if error.raw_os_error().is_some() {
    return caught(ctx, system_error::throw_call(ctx, error, syscall));
  }
  super::make_error(ctx, "Error", None, &error.to_string())
}

/// Go on with what the script asked for once it is done, as a turn of the loop.
fn later<'js>(ctx: &Ctx<'js>, work: impl Future<Output = Result<()>> + 'js) {
  let own = ctx.clone();
  ctx.spawn(async move {
    if let Err(error) = work.await {
      crate::uncaught::report_error(&own, &error);
    }
    crate::uncaught::drain(&own);
  });
}

fn method<'js>(stream: &Object<'js>, name: &str, args: &[Value<'js>]) -> Result<()> {
  let method: Value<'js> = stream.get(name)?;
  apply(&method, stream.as_value(), args).map(drop)
}

const READ: Native = |call| {
  let ctx = call.ctx();
  let held = instance::<Reads>(&call.held(0)).map(|reads| Rc::clone(&reads.borrow().held));
  let (Some(held), Some(stream)) = (held, call.this().into_object()) else {
    return call.undefined();
  };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
  let size = call.arg(0).as_number().unwrap_or(0.0).clamp(1024.0, CHUNK as f64) as usize;
  let own = ctx.clone();
  later(ctx, async move {
    let Some(chunk) = held.with(async |io| chunk_of(io, size).await).await else {
      return Ok(());
    };
    match chunk {
      Ok(chunk) if chunk.is_empty() => {
        held.close();
        method(&stream, "push", &[Value::new_null(own)])
      },
      Ok(chunk) => {
        use rquickjs::IntoJs as _;
        method(&stream, "push", &[Buffer(chunk).into_js(&own)?])
      },
      Err(error) => method(&stream, "destroy", &[failure(&own, &error, "read")?]),
    }
  });
  call.undefined()
};

fn writes(call: &Call<'_, '_>) -> Option<Rc<Held<dyn AsyncWrite>>> {
  instance::<Writes>(&call.held(0)).map(|writes| Rc::clone(&writes.borrow().held))
}

/// Tell the stream how it went, through the callback it passed.
fn tell<'js>(ctx: &Ctx<'js>, callback: &Value<'js>, done: io::Result<()>) -> Result<()> {
  let error = match done {
    Ok(()) => Value::new_null(ctx.clone()),
    Err(error) => failure(ctx, &error, "write")?,
  };
  apply(callback, &Value::new_undefined(ctx.clone()), &[error]).map(drop)
}

const WRITE: Native = |call| {
  let ctx = call.ctx();
  let (Some(held), callback) = (writes(&call), call.arg(2)) else {
    return call.undefined();
  };
  let bytes = super::bytes::value_to_bytes(ctx, &call.arg(0), None)?;
  let own = ctx.clone();
  later(ctx, async move {
    match held.with(async |io| io.write_all(&bytes).await).await {
      Some(done) => tell(&own, &callback, done),
      None => Ok(()),
    }
  });
  call.undefined()
};

const FINAL: Native = |call| {
  let ctx = call.ctx();
  let (Some(held), callback) = (writes(&call), call.arg(0)) else {
    return call.undefined();
  };
  let own = ctx.clone();
  later(ctx, async move {
    let done = held.with(async |io| {
      io.flush().await?;
      io.shutdown().await
    });
    match done.await {
      Some(done) => {
        held.close();
        tell(&own, &callback, done)
      },
      None => Ok(()),
    }
  });
  call.undefined()
};

const DESTROY: Native = |call| {
  if let Some(reads) = instance::<Reads>(&call.held(0)) {
    reads.borrow().held.close();
  } else if let Some(writes) = writes(&call) {
    writes.close();
  }
  apply(&call.arg(1), &Value::new_undefined(call.ctx().clone()), &[call.arg(0)])
};

fn made<'js>(ctx: &Ctx<'js>, class: &str, held: &Value<'js>, parts: &[(&str, i32, Native)]) -> Result<Object<'js>> {
  let options = Object::new(ctx.clone())?;
  options.set("highWaterMark", CHUNK)?;
  for (name, length, body) in parts {
    let held = std::slice::from_ref(held);
    options.set(*name, native(ctx, name, *length, held, *body)?)?;
  }
  let class: Constructor<'js> = stream_namespace(ctx)?.get(class)?;
  class.construct((options,))
}

/// A `Readable` of `node:stream` over `from`, whose chunks are `Buffer`s.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn readable<'js>(ctx: &Ctx<'js>, from: impl AsyncRead + 'static) -> Result<Object<'js>> {
  let held = Reads {
    held: Held::new(Box::pin(from)),
  };
  let held = Class::instance(ctx.clone(), held)?.into_value();
  made(ctx, "Readable", &held, &[("read", 1, READ), ("destroy", 2, DESTROY)])
}

/// A `Writable` of `node:stream` over `to`, which is flushed and shut down at its end.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn writable<'js>(ctx: &Ctx<'js>, to: impl AsyncWrite + 'static) -> Result<Object<'js>> {
  let held = Writes {
    held: Held::new(Box::pin(to)),
  };
  let held = Class::instance(ctx.clone(), held)?.into_value();
  let parts = [("write", 3, WRITE), ("final", 1, FINAL), ("destroy", 2, DESTROY)];
  made(ctx, "Writable", &held, &parts)
}

struct Web(Rc<Held<dyn AsyncRead>>);

impl Source for Web {
  fn pull<'js>(&self, ctx: &Ctx<'js>, feed: &Feed<'js>) -> Result<Pulled> {
    let (held, feed, own) = (Rc::clone(&self.0), feed.clone(), ctx.clone());
    later(ctx, async move {
      let Some(chunk) = held.with(async |io| chunk_of(io, CHUNK).await).await else {
        return Ok(());
      };
      match chunk {
        Ok(chunk) if chunk.is_empty() => {
          held.close();
          feed.close()?;
        },
        Ok(chunk) => feed.bytes(chunk)?,
        Err(error) => feed.fail(&failure(&own, &error, "read")?)?,
      }
      feed.pulled()
    });
    Ok(Pulled::Later)
  }

  fn cancel(&self) {
    self.0.close();
  }
}

/// A `ReadableStream` of the web over `from`, whose chunks are `Uint8Array`s.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn web_readable<'js>(ctx: &Ctx<'js>, from: impl AsyncRead + 'static) -> Result<ReadableStream<'js>> {
  ReadableStream::new(ctx, Web(Held::new(Box::pin(from))), true)
}
