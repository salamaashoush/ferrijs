#![allow(clippy::expect_used)]
#![cfg(feature = "fetch")]
//! Streams of a script's over what a host reads and writes.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use ferrijs::js::{Ctx, Function, Result, Value};
use ferrijs::{FnExtension, RunOptions, Runtime, node, web};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Gives `left` bytes, counts what was asked of it and says when it is dropped.
struct Endless {
  left: usize,
  given: Arc<AtomicUsize>,
  dropped: Arc<AtomicUsize>,
}

impl Drop for Endless {
  fn drop(&mut self) {
    self.dropped.fetch_add(1, Ordering::Relaxed);
  }
}

impl AsyncRead for Endless {
  fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, room: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
    let count = room.remaining().min(self.left);
    room.initialize_unfilled_to(count).fill(b'x');
    room.advance(count);
    self.left -= count;
    self.given.fetch_add(count, Ordering::Relaxed);
    Poll::Ready(Ok(()))
  }
}

struct Failing;

impl AsyncRead for Failing {
  fn poll_read(self: Pin<&mut Self>, _: &mut Context<'_>, _: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Err(io::Error::other("the disk is on fire")))
  }
}

impl AsyncWrite for Failing {
  fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
    let disk_is_full = if cfg!(windows) { 112 } else { 28 };
    Poll::Ready(Err(io::Error::from_raw_os_error(disk_is_full)))
  }

  fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }
}

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>, Arc<AtomicUsize>);

impl AsyncWrite for Sink {
  fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
    self.0.lock().expect("no panic").extend_from_slice(bytes);
    Poll::Ready(Ok(bytes.len()))
  }

  fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.1.fetch_add(1, Ordering::Relaxed);
    Poll::Ready(Ok(()))
  }
}

#[derive(Clone, Default)]
struct Seen {
  given: Arc<AtomicUsize>,
  dropped: Arc<AtomicUsize>,
  sink: Sink,
}

async fn eval(seen: &Seen, source: &str) -> serde_json::Value {
  let seen = seen.clone();
  let streams = FnExtension::new("streams", move |ctx: &Ctx<'_>| {
    fn install<'js>(ctx: &Ctx<'js>, seen: &Seen) -> Result<()> {
      let globals = ctx.globals();
      let endless = |seen: &Seen, left| Endless {
        left,
        given: Arc::clone(&seen.given),
        dropped: Arc::clone(&seen.dropped),
      };
      let own = seen.clone();
      let read = move |ctx: Ctx<'js>, left: usize| node::readable(&ctx, endless(&own, left));
      globals.set("read", Function::new(ctx.clone(), read)?)?;
      let own = seen.clone();
      let web = move |ctx: Ctx<'js>, left: usize| web::readable(&ctx, endless(&own, left));
      globals.set("web", Function::new(ctx.clone(), web)?)?;
      let own = seen.sink.clone();
      let write = move |ctx: Ctx<'js>| node::writable(&ctx, own.clone());
      globals.set("write", Function::new(ctx.clone(), write)?)?;
      let failing = |ctx: Ctx<'js>| -> Result<Vec<Value<'js>>> {
        let web = web::readable(&ctx, Failing)?.as_value().clone();
        Ok(vec![
          node::readable(&ctx, Failing)?.into_value(),
          node::writable(&ctx, Failing)?.into_value(),
          web,
        ])
      };
      globals.set("failing", Function::new(ctx.clone(), failing)?)
    }
    install(ctx, &seen)
  });
  let realm = Runtime::builder().extension(streams).build().await.expect("a realm");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test]
async fn a_script_reads_what_the_host_does() {
  let seen = Seen::default();
  let source = "
    const { Readable } = require('stream');
    let node = 0, kinds = new Set(); const stream = read(1e6);
    for await (const chunk of stream) { node += chunk.length; kinds.add(Buffer.isBuffer(chunk)) }
    let own = 0; for await (const chunk of web(1e6)) own += chunk.length;
    return [stream instanceof Readable, node, [...kinds], stream.destroyed, own, (await new Response(web(1000)).text()).length]";
  assert_eq!(
    eval(&seen, source).await,
    json!([true, 1_000_000, [true], true, 1_000_000, 1000])
  );
  assert_eq!(seen.dropped.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn no_more_is_read_than_is_wanted() {
  let seen = Seen::default();
  let source = "
    const wait = () => new Promise((go) => setTimeout(go, 20));
    const stream = read(1e9); await new Promise((go) => stream.once('data', () => { stream.pause(); go() })); await wait();
    stream.destroy(); await wait();
    const reader = web(1e9).getReader(); await reader.read(); await wait(); await reader.cancel(); await wait();
    return stream.destroyed";
  assert_eq!(eval(&seen, source).await, json!(true));
  assert!(seen.given.load(Ordering::Relaxed) < 1 << 20);
  assert_eq!(seen.dropped.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn a_script_writes_to_the_host() {
  let seen = Seen::default();
  let source = "
    const { pipeline } = require('stream/promises');
    await pipeline(read(300000), write());
    const stream = write(); stream.write('a'); stream.write(new Uint8Array([98])); stream.end('c');
    await new Promise((go) => stream.on('finish', go)); return stream.writableFinished";
  assert_eq!(eval(&seen, source).await, json!(true));
  let written = seen.sink.0.lock().expect("no panic");
  assert_eq!(written.len(), 300_003);
  assert_eq!(&written[300_000..], b"abc");
  assert_eq!(seen.sink.1.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn a_failure_reaches_the_script() {
  let source = "
    const [reads, writes, own] = failing();
    const failed = (stream) => new Promise((go) => stream.on('error', (error) => go([error.message, error.code ?? null])));
    const read = failed(reads); reads.resume(); const write = failed(writes); writes.write('a');
    return [await read, await write, await own.getReader().read().catch((error) => error.message)]";
  assert_eq!(
    eval(&Seen::default(), source).await,
    json!([
      ["the disk is on fire", null],
      ["ENOSPC: no space left on device, write", "ENOSPC"],
      "the disk is on fire"
    ])
  );
}
