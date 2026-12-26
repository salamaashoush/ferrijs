#![allow(clippy::expect_used)]
//! A realm that is dropped is freed, whatever its script did. A host that makes
//! one for every request or test would otherwise grow without end.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ferrijs::extension::FnExtension;
use ferrijs::{Permissions, RunOptions, Runtime};
use rquickjs::Ctx;
use rquickjs::function::Func;

/// Whether what a function of the realm holds is let go of once the realm is
/// dropped, which it only is with everything else.
async fn is_freed_after(source: &str) -> bool {
  let held = Arc::new(());
  let own = Arc::clone(&held);
  let holds = FnExtension::new("holds", move |ctx: &Ctx<'_>| {
    let own = Arc::clone(&own);
    let counts = Func::from(move || Arc::strong_count(&own));
    ctx.globals().set("hold", counts)
  });
  let realm = Runtime::builder()
    .permissions(Permissions::all())
    .extension(holds)
    .build()
    .await
    .expect("runtime");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{source}\n{error}"));
  assert!(Arc::strong_count(&held) > 1);
  drop(realm);
  let dropped = Instant::now();
  while Arc::strong_count(&held) > 1 && dropped.elapsed() < Duration::from_secs(5) {
    tokio::time::sleep(Duration::from_millis(1)).await;
  }
  Arc::strong_count(&held) == 1
}

#[tokio::test]
async fn whatever_its_script_did() {
  for source in [
    "return 1",
    // Globals that are made when they are first read.
    "process; URL; performance; TextDecoder; ReadableStream; Blob; fetch; crypto.subtle",
    "Buffer.from('a')",
    "process.on('x', () => hold())",
    "globalThis.kept = () => hold()",
    "setInterval(() => hold(), 1000)",
    "AbortSignal.timeout(5000).addEventListener('abort', () => hold())",
    "(async () => { await new Promise(() => {}); hold() })()",
    "process.on('unhandledRejection', () => hold()); Promise.reject(1)",
    "await new Response('x').text()",
    "new CompressionStream('gzip').writable.getWriter().write(new Uint8Array(9))",
    "await crypto.subtle.digest('SHA-256', new Uint8Array(1))",
    "const { port1, port2 } = new MessageChannel(); port1.onmessage = () => hold(); port2.onmessage = () => hold();
     const room = new BroadcastChannel('room'); room.onmessage = () => hold(); const { port1: a, port2: b } = new MessageChannel();
     a.postMessage({ b }, [b]); port1.postMessage(1); Atomics.waitAsync(new Int32Array(new SharedArrayBuffer(4)), 0, 0).value.then(() => hold())",
    "for (const name of ['assert', 'async_hooks', 'child_process', 'crypto', 'diagnostics_channel', 'dns', 'events',
       'fs', 'http', 'https', 'net', 'os', 'perf_hooks', 'stream', 'timers/promises', 'tls', 'url', 'util', 'zlib',
       'http2', 'v8', 'worker_threads'])
       require(name)",
    "const { pipeline } = require('stream');
     const endless = { [Symbol.asyncIterator]: () => ({ next: () => new Promise(() => hold()) }) };
     pipeline(endless, new WritableStream(), () => hold());
     pipeline(new ReadableStream(), new WritableStream(), () => hold());
     await new Promise((done) => setTimeout(done, 5))",
    "const fs = require('fs'); const dir = fs.mkdtempSync(require('path').join(require('os').tmpdir(), 'ferrijs-freed-'));
     const put = (name, text) => fs.writeFileSync(`${dir}/${name}`, text);
     put('a.mjs', `import { b } from './b.mjs'; import c from './c.cjs'; import d from './d.json' with { type: 'json' };
       export const a = () => [b, c, d, hold()]; export const later = import('./e.mjs'); export const url = import.meta.resolve`);
     put('b.mjs', `import { a } from './a.mjs'; export const b = () => [a, hold()]`);
     put('c.cjs', `module.exports = { c: () => hold(), all: () => import('./a.mjs') }`);
     put('d.json', `{}`);
     put('e.mjs', `await null; export const e = () => hold()`);
     put('f.mjs', `export const f = () => hold(); throw f`);
     const load = require('module').createRequire(`${dir}/`); const loaded = load('./a.mjs');
     try { load('./f.mjs') } catch (error) { globalThis.failed = error }
     await loaded.later; await load('./c.cjs').all(); fs.rmSync(dir, { recursive: true })",
    "const { createCipheriv } = require('crypto');
     createCipheriv('aes-128-cbc', Buffer.alloc(16), Buffer.alloc(16)).on('data', () => hold()).write('x')",
    "const http = require('http');
     const server = http.createServer((request, response) => response.end(String(hold())));
     await new Promise((done) => server.listen(0, '127.0.0.1', done));
     await new Promise((done) => http.get({ port: server.address().port, host: '127.0.0.1' }, (response) =>
       response.resume().on('end', done)));",
  ] {
    assert!(is_freed_after(source).await, "{source}");
  }
}
