//! Streams that Rust gives chunks to and reads, and what becomes of them.

use std::cell::Cell;
use std::rc::Rc;

use rquickjs::{Ctx, Result, Value};

use crate::stream_web::{Feed, Outlet, Pulled, ReadableStream, Source, Transformer, transform_stream};
use crate::test::test_async_with;

/// Counts up to `last`, and says when it is let go of.
struct Counting {
  next: Cell<u8>,
  last: u8,
  dropped: Rc<Cell<bool>>,
}

impl Drop for Counting {
  fn drop(&mut self) {
    self.dropped.set(true);
  }
}

impl Source for Counting {
  fn pull<'js>(&self, _: &Ctx<'js>, feed: &Feed<'js>) -> Result<Pulled> {
    let next = self.next.replace(self.next.get() + 1);
    if next == self.last {
      feed.close()?;
    } else {
      feed.bytes(vec![next])?;
    }
    Ok(Pulled::Now)
  }
}

fn counting<'js>(ctx: &Ctx<'js>, last: u8, bytes: bool) -> (ReadableStream<'js>, Rc<Cell<bool>>) {
  let dropped = Rc::new(Cell::new(false));
  let source = Counting {
    next: Cell::new(0),
    last,
    dropped: Rc::clone(&dropped),
  };
  (ReadableStream::new(ctx, source, bytes).unwrap(), dropped)
}

#[tokio::test]
async fn rust_reads_what_rust_gives() {
  test_async_with(|ctx| {
    crate::stream_web::init(&ctx).unwrap();
    Box::pin(async move {
      for bytes in [false, true] {
        let (stream, dropped) = counting(&ctx, 3, bytes);
        assert!(!stream.is_disturbed());
        let reader = stream.reader().unwrap();
        assert!(stream.is_locked());
        assert!(stream.reader().is_err(), "it is locked");
        ctx.catch();
        let mut read = Vec::new();
        while let Some(chunk) = reader.next().await.unwrap() {
          read.push(chunk.as_object().unwrap().get::<_, u8>(0).unwrap());
        }
        assert_eq!(read, [0, 1, 2]);
        assert!(stream.is_disturbed());
        assert!(dropped.get(), "a stream at its end lets go of its source");
      }
    })
  })
  .await;
}

#[tokio::test]
async fn an_abandoned_stream_is_collected_with_its_source() {
  test_async_with(|ctx| {
    crate::stream_web::init(&ctx).unwrap();
    Box::pin(async move {
      let (stream, dropped) = counting(&ctx, 200, false);
      // A reader, an open `closed` and an iterator all lead back to the stream.
      ctx.globals().set("stream", stream).unwrap();
      ctx
        .eval::<(), _>("{ const it = stream.values(); it.next(); it.stream = stream; stream = null }")
        .unwrap();
      ctx.drain_jobs().unwrap();
      ctx.run_gc();
      assert!(dropped.get());
    })
  })
  .await;
}

#[tokio::test]
async fn an_abandoned_pull_does_not_keep_its_stream() {
  test_async_with(|ctx| {
    crate::stream_web::init(&ctx).unwrap();
    Box::pin(async move {
      ctx
        .eval::<(), _>(
          "globalThis.gone = 0;
           globalThis.registry = new FinalizationRegistry(() => { gone++ });
           for (let i = 0; i < 10; i++) {
             const source = { pull() { return new Promise(() => {}) } };
             registry.register(source, 0);
             new ReadableStream(source).getReader().read();
           }",
        )
        .unwrap();
      ctx.drain_jobs().unwrap();
      ctx.run_gc();
      ctx.drain_jobs().unwrap();
      assert_eq!(ctx.eval::<i32, _>("gone").unwrap(), 10);
    })
  })
  .await;
}

struct Doubling;

impl Transformer for Doubling {
  fn transform<'js>(&self, ctx: &Ctx<'js>, chunk: Value<'js>, out: &Outlet<'js>) -> Result<()> {
    let number: i32 = chunk.get()?;
    if number < 0 {
      return Err(rquickjs::Exception::throw_range(ctx, "negative"));
    }
    out.chunk(&Value::new_int(ctx.clone(), number * 2))
  }

  fn flush<'js>(&self, ctx: &Ctx<'js>, out: &Outlet<'js>) -> Result<()> {
    out.chunk(&Value::new_int(ctx.clone(), 0))
  }
}

#[tokio::test]
async fn a_transformer_in_rust_gives_chunks_and_fails_both_sides() {
  test_async_with(|ctx| {
    crate::stream_web::init(&ctx).unwrap();
    Box::pin(async move {
      let run = |script: &str| -> rquickjs::Promise<'_> {
        let (readable, writable) = transform_stream(&ctx, Doubling).unwrap();
        ctx.globals().set("readable", readable).unwrap();
        ctx.globals().set("writable", writable).unwrap();
        ctx.eval(format!("(async () => {{ {script} }})()")).unwrap()
      };
      let read = "const writer = writable.getWriter(); writer.write(1); writer.write(2); writer.close();
                  const all = []; for await (const chunk of readable) all.push(chunk); return all.join()";
      assert_eq!(run(read).into_future::<String>().await.unwrap(), "2,4,0");
      let fail = "const failed = []; const note = (error) => failed.push(error.message);
                  const reading = readable.getReader().read().catch(note);
                  await writable.getWriter().write(-1).catch(note); await reading; return failed.join()";
      assert_eq!(run(fail).into_future::<String>().await.unwrap(), "negative,negative");
    })
  })
  .await;
}
