#![allow(clippy::expect_used)]
#![cfg(all(feature = "fetch", feature = "net"))]
//! `WebSocket`, against a server of the script's own on `node:http`. What is expected is
//! what Node 27 answers to the same scripts.

use ferrijs::{Permissions, RunOptions, Runtime};
use serde_json::{Value, json};

/// Echoes, but for a few words it knows.
const SERVER: &str = r"
  const http = require('http'), crypto = require('crypto');
  const frame = (first, payload) => {
    const data = Buffer.from(payload), head = data.length < 126 ? [first, data.length] : [first, 126, data.length >> 8, data.length & 255];
    return Buffer.concat([Buffer.from(head), data]);
  };
  const server = http.createServer((_, response) => response.end('no socket'));
  server.on('upgrade', (request, socket) => {
    if (request.url === '/refused') return socket.end('HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n');
    const key = request.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';
    const accept = request.url === '/wrong' ? 'nonsense' : crypto.createHash('sha1').update(key).digest('base64');
    const protocol = request.headers['sec-websocket-protocol']?.split(',')[0];
    socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ' + accept +
      (protocol ? '\r\nSec-WebSocket-Protocol: ' + protocol : '') + '\r\n\r\n');
    let bytes = Buffer.alloc(0);
    socket.on('error', () => {}).on('data', (chunk) => {
      bytes = Buffer.concat([bytes, chunk]);
      for (;;) {
        if (bytes.length < 6) return;
        let length = bytes[1] & 127, at = 2;
        if (length === 126) { length = bytes.readUInt16BE(2); at = 4 }
        if (bytes.length < at + 4 + length) return;
        const mask = bytes.subarray(at, at + 4), payload = Buffer.from(bytes.subarray(at + 4, at + 4 + length)), kind = bytes[0];
        bytes = bytes.subarray(at + 4 + length);
        payload.forEach((byte, index) => { payload[index] = byte ^ mask[index % 4] });
        const word = String(payload);
        if (kind === 0x88) { socket.write(frame(0x88, payload)); return socket.end() }
        if (word === 'parts') socket.write(Buffer.concat([frame(1, 'he'), frame(0x89, 'ping'), frame(0x80, 'llo')]));
        else if (word === 'bye') socket.write(frame(0x88, Buffer.concat([Buffer.from([0x0f, 0xa1]), Buffer.from('gone')])));
        else if (word === 'drop') socket.destroy();
        else if (word === 'bad') socket.write(frame(0x81, Buffer.from([255])));
        else if (kind !== 0x8a) socket.write(frame(kind, payload));
      }
    });
  });
  await new Promise((go) => server.listen(0, '127.0.0.1', go));
  const address = 'ws://127.0.0.1:' + server.address().port;
  const open = (path = '/', ...more) => new Promise((go) => {
    const socket = new WebSocket(address + path, ...more), log = [];
    socket.closed = new Promise((done) => { socket.onclose = (event) => done([...log, event.code, event.reason, event.wasClean, socket.readyState]) });
    socket.next = () => new Promise((done) => { socket.onmessage = (event) => done(event.data) });
    socket.ask = (data) => { const next = socket.next(); socket.send(data); return next };
    socket.onerror = () => { log.push('error'); go(socket) };
    socket.onopen = () => go(socket);
  });
";

async fn eval(source: &str) -> Value {
  let realm = Runtime::builder()
    .permissions(Permissions::all())
    .build()
    .await
    .expect("a realm");
  let source = format!("{SERVER}{source}");
  let run = realm.eval_script(&source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test]
async fn messages_go_both_ways() {
  let source = r"
    const socket = await open('/?q', ['one', 'two']);
    const seen = [socket.readyState, socket.protocol, socket.url.endsWith('/?q'), socket instanceof EventTarget];
    seen.push(await socket.ask('h\u00e9llo'), await socket.ask('parts'), await socket.ask('x\ud800y'));
    const blob = await socket.ask(new Uint8Array([1, 2, 3]).subarray(1));
    seen.push([blob.constructor.name, blob.size]);
    socket.binaryType = 'arraybuffer';
    for (const length of [0, 125, 126, 60001]) {
      const sent = Uint8Array.from({ length }, (_, index) => index * 7), next = socket.ask(sent), counted = socket.bufferedAmount;
      const came = new Uint8Array(await next);
      seen.push([counted, came.length === length && came.every((byte, index) => byte === sent[index]), socket.bufferedAmount]);
    }
    socket.close(3001, 'done'); seen.push(socket.readyState, await socket.closed);
    server.close(); return seen";
  assert_eq!(
    eval(source).await,
    json!([
      1,
      "one",
      true,
      true,
      "h\u{e9}llo",
      "hello",
      "x\u{fffd}y",
      ["Blob", 2],
      [0, true, 0],
      [125, true, 0],
      [126, true, 0],
      [60001, true, 0],
      2,
      [3001, "done", true, 3]
    ])
  );
}

#[tokio::test]
async fn however_it_ends_the_script_is_told() {
  let source = r"
    const seen = [];
    for (const word of ['bye', 'drop', 'bad']) { const socket = await open(); socket.send(word); seen.push(await socket.closed) }
    for (const path of ['/refused', '/wrong']) seen.push(await (await open(path)).closed);
    const left = new WebSocket(address), closed = new Promise((go) => { left.onclose = (event) => go(event.code) });
    left.onerror = () => {}; left.close(); seen.push(await closed);
    server.close(); return seen";
  assert_eq!(
    eval(source).await,
    json!([
      [4001, "gone", true, 3],
      ["error", 1006, "", false, 3],
      ["error", 1006, "", false, 3],
      ["error", 1006, "", false, 3],
      ["error", 1006, "", false, 3],
      1006
    ])
  );
}

#[tokio::test]
async fn it_connects_where_the_policy_lets_it() {
  let policy = Permissions::none().allow_net(["allowed.example.com"]).expect("a rule");
  let realm = Runtime::builder().permissions(policy).build().await.expect("a realm");
  let source = "
    const said = (address) => { try { new WebSocket(address).onerror = () => {}; return 'connects' } catch (error) { return [error.name, error.code] } };
    return [said('ws://127.0.0.1:1'), said('wss://169.254.169.254/'), said('nonsense')]";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  let denied = json!(["PermissionDeniedError", "ERR_ACCESS_DENIED"]);
  // An address that no grant opens is refused as by `fetch`.
  assert_eq!(
    run.result.expect("runs"),
    json!([denied, ["TypeError", null], ["SyntaxError", 12]])
  );

  let without = Runtime::builder().without_fetch().build().await.expect("a realm");
  let run = without
    .eval_script("return typeof WebSocket", &[], RunOptions::default())
    .await;
  assert_eq!(run.result.expect("runs"), json!("undefined"));
}
