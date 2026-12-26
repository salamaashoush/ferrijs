#![cfg(feature = "net")]
#![allow(clippy::expect_used, clippy::panic)]
//! `node:http` against itself on loopback. The expected answers are Node 27's.

use std::time::Duration;

use ferrijs::{Permissions, RunOptions, Runtime};
use serde_json::json;

const START: &str = r"const http = require('http'); const net = require('net'); const { once } = require('events');
  const serve = async (heard, options = {}) => { const server = http.createServer(options, heard).listen(0, '127.0.0.1'); await once(server, 'listening'); return server };
  const text = async (stream) => { let all = ''; for await (const part of stream) all += part; return all };
  const ask = (server, options = {}, body) => new Promise((resolve, reject) => http.request({ port: server.address().port, host: '127.0.0.1', ...options },
    async (answer) => { try { resolve([answer.statusCode, await text(answer), answer]) } catch (e) { reject(e) } }).on('error', reject).end(body));
  const raw = (server, sent) => new Promise((resolve) => { const socket = net.connect(server.address().port, '127.0.0.1'); let all = '';
    socket.on('data', (part) => (all += part)).on('close', () => resolve(all)).on('error', () => {}); socket.write(sent) }); ";

async fn eval(permissions: Permissions, source: &str) -> serde_json::Value {
  let rt = Runtime::builder()
    .permissions(permissions)
    .build()
    .await
    .expect("realm");
  let options = RunOptions {
    timeout: Some(Duration::from_secs(20)),
    ..RunOptions::default().until_idle()
  };
  let run = rt.eval_script(&format!("{START}{source}"), &[], options).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

fn loopback() -> Permissions {
  Permissions::none().allow_net(["127.0.0.1"]).expect("rule")
}

#[tokio::test]
async fn a_request_is_answered_with_its_headers_and_body() {
  let out = eval(
    loopback(),
    "const server = await serve(async (request, response) => { response.setHeader('Set-Cookie', ['a=1', 'b=2']); response.statusCode = 201;
       response.end(`${request.method} ${request.url} ${await text(request)}`) });
     const [status, body, answer] = await ask(server, { method: 'POST', path: '/x?y=1' }, 'sent'); server.close();
     return [status, body, answer.headers['set-cookie'], answer.headers['content-length'], answer.statusMessage, answer.complete]",
  )
  .await;
  assert_eq!(
    out,
    json!([201, "POST /x?y=1 sent", ["a=1", "b=2"], "16", "Created", true])
  );
}

#[tokio::test]
async fn a_body_of_unknown_length_goes_in_chunks() {
  let out = eval(
    loopback(),
    "const server = await serve((request, response) => { response.write('one '); response.addTrailers({ 'X-End': 'yes' }); setTimeout(() => response.end('two'), 2) });
     const [, body, answer] = await ask(server); server.close(); return [body, answer.headers['transfer-encoding'], answer.trailers]",
  )
  .await;
  assert_eq!(out, json!(["one two", "chunked", { "x-end": "yes" }]));
}

#[tokio::test]
async fn an_agent_keeps_connections_and_limits_them() {
  let out = eval(
    loopback(),
    "let made = 0, live = 0, most = 0; const server = await serve((request, response) => {
       most = Math.max(most, ++live); setTimeout(() => { live--; response.end('k') }, 2) }); server.on('connection', () => made++);
     const agent = new http.Agent({ keepAlive: true, maxSockets: 2 });
     await Promise.all([1, 2, 3, 4, 5].map(() => ask(server, { agent }))); agent.destroy(); server.close(); return [made, most]",
  )
  .await;
  assert_eq!(out, json!([2, 2]));
}

#[tokio::test]
async fn a_connection_lost_midway_is_an_error() {
  let out = eval(
    loopback(),
    "const failed = (server) => new Promise((resolve) => http.get({ port: server.address().port, host: '127.0.0.1', agent: false },
       (answer) => answer.resume().on('error', (e) => resolve([e.code, e.message]))).on('error', (e) => resolve([e.code, e.message])));
     const never = await serve((request) => request.socket.destroy()); const before = await failed(never); never.close();
     const part = await serve((request, response) => { response.setHeader('content-length', 10); response.write('abc'); setTimeout(() => request.socket.destroy(), 5) });
     const during = await failed(part); part.close(); return [before, during]",
  )
  .await;
  assert_eq!(
    out,
    json!([["ECONNRESET", "socket hang up"], ["ECONNRESET", "aborted"]])
  );
}

#[tokio::test]
async fn an_ambiguous_message_reaches_no_handler() {
  let out = eval(
    loopback(),
    r"const post = 'POST / HTTP/1.1\r\nHost: a\r\n'; const get = 'GET / HTTP/1.1\r\nHost: a\r\n'; const answers = [];
     for (const message of [post + 'Content-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n', post + 'Content-Length: 3\r\nContent-Length: 4\r\n\r\nabcd',
       post + 'Content-Length: +3\r\n\r\nabc', post + 'Transfer-Encoding: chunked, gzip\r\n\r\n', get + 'A: b\r\n c\r\n\r\n', get + 'A : b\r\n\r\n',
       'GET / HTTP/1.1\nHost: a\n\n', 'GET / HTTP/1.1\r\n\r\n', get + 'A: ' + 'x'.repeat(20000) + '\r\n\r\n']) {
       let heard = 0; const server = await serve((request, response) => { heard++; response.end() });
       answers.push([heard, (await raw(server, message)).split(' ')[1]]); server.close() }
     return answers",
  )
  .await;
  let bad = json!([0, "400"]);
  assert_eq!(out, json!([bad, bad, bad, bad, bad, bad, bad, bad, [0, "431"]]));
}

#[tokio::test]
async fn a_script_cannot_write_lines_of_its_own_into_a_head() {
  let out = eval(
    loopback(),
    r"const code = (options) => { try { http.request(options).on('error', () => {}).destroy(); return 'sent' } catch (e) { return e.code } };
     const server = await serve((request, response) => { let code; try { response.setHeader('a', 'b\r\nc: d') } catch (e) { code = e.code } response.end(code) });
     const [, answered] = await ask(server); server.close();
     return [code({ path: '/a\r\nX: 1' }), code({ headers: { a: 'b\r\nc' } }), code({ headers: { 'a b': 1 } }), code({ method: 'G T' }), answered]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      "ERR_UNESCAPED_CHARACTERS",
      "ERR_INVALID_CHAR",
      "ERR_INVALID_HTTP_TOKEN",
      "ERR_INVALID_HTTP_TOKEN",
      "ERR_INVALID_CHAR"
    ])
  );
}

#[tokio::test]
async fn a_request_needs_the_net_grant() {
  let out = eval(
    loopback(),
    "const code = (host) => new Promise((resolve) => { try { http.get({ host }).on('error', (e) => resolve(e.code)) } catch (e) { resolve(e.code) } });
     return [await code('other.test'), await code('169.254.169.254')]",
  )
  .await;
  assert_eq!(out, json!(["ERR_ACCESS_DENIED", "ERR_ACCESS_DENIED"]));
}

#[tokio::test]
async fn an_optional_buffer_argument_may_be_undefined() {
  let out = eval(
    Permissions::none(),
    "const none = undefined; const bytes = Buffer.from('hello');
     return [Buffer.byteLength('\\u00e9', none), bytes.toString(none, 1, none), bytes.subarray(1, none).length, Buffer.alloc(2, none, none).length,
       bytes.copy(Buffer.alloc(5), none, none, none), Buffer.concat([bytes], none).length, bytes.readUInt8(none)]",
  )
  .await;
  assert_eq!(out, json!([2, "ello", 4, 2, 5, 5, 104]));
}

#[tokio::test]
async fn a_connection_serves_on_through_every_kind_of_answer() {
  let out = eval(
    loopback(),
    r"let handled = 0; const server = await serve(async (request, response) => { handled++;
         if (request.url === '/socket') return response.end(request.socket.remoteAddress + request.socket.encrypted);
         if (request.url === '/events') { const said = []; response.on('finish', () => said.push('finish')).on('close', () => { said.push('close'); server.said = said }); return response.end('e') }
         if (request.url === '/head') { response.writeHead(201, 'Fine', { a: 1 }); return response.end('h') }
         if (request.url === '/parts') { response.write('a'); await null; return response.end('b') }
         if (request.url === '/late') return setTimeout(() => response.end('l'), 2);
         if (request.url === '/own') { const { writeHead } = response; response.writeHead = function (...args) { this.setHeader('own', 1); return writeHead.apply(this, args) }; return response.end('o') }
         response.end(await text(request)) });
       const agent = new http.Agent({ keepAlive: true, maxSockets: 1 }); const answers = [];
       for (const path of ['/socket', '/events', '/head', '/parts', '/late', '/own']) { const [status, body, answer] = await ask(server, { path, agent }); answers.push([status, body, answer.headers.own ?? answer.headers.a ?? null]) }
       answers.push((await ask(server, { method: 'POST', agent }, 'x'.repeat(200000)))[1].length); agent.destroy(); server.close(); return [answers, server.said, handled]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      [
        [200, "127.0.0.1undefined", null],
        [200, "e", null],
        [201, "h", "1"],
        [200, "ab", null],
        [200, "l", null],
        [200, "o", "1"],
        200_000
      ],
      ["finish", "close"],
      7
    ])
  );
}

#[tokio::test]
async fn a_client_that_leaves_aborts_its_request() {
  let out = eval(
    loopback(),
    r"const said = []; let heard; const over = new Promise((done) => (heard = done));
       const server = await serve((request, response) => { request.on('aborted', () => said.push('aborted')); response.on('close', () => { said.push('close'); heard() }) });
       const socket = net.connect(server.address().port, '127.0.0.1'); socket.write('GET / HTTP/1.1\r\nHost: a\r\n\r\n'); setTimeout(() => socket.destroy(), 10);
       await over; server.close(); return said",
  )
  .await;
  assert_eq!(out, json!(["aborted", "close"]));
}

/// What a module of `fixtures` comes to here and came to in Node 27:
///
/// ```sh
/// node --input-type=module -e "import r from './http_wire.mjs'; console.log(JSON.stringify(r)); process.exit()" > http_wire.node.json
/// ```
async fn ours_and_node(source: &str, node: &str) -> [serde_json::Map<String, serde_json::Value>; 2] {
  let realm = Runtime::builder().permissions(loopback()).build().await.expect("realm");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  let ours: serde_json::Value = run.result.unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack));
  let node: serde_json::Value = serde_json::from_str(node).expect("json");
  [ours, node].map(|seen| seen.as_object().expect("cases").clone())
}

#[tokio::test]
async fn the_bytes_and_the_order_of_events_are_those_of_node() {
  for (source, node) in [
    (
      include_str!("fixtures/http_wire.mjs"),
      include_str!("fixtures/http_wire.node.json"),
    ),
    (
      include_str!("fixtures/http_order.mjs"),
      include_str!("fixtures/http_order.node.json"),
    ),
  ] {
    let [ours, node] = ours_and_node(source, node).await;
    assert_eq!(ours.len(), node.len());
    for (name, node) in node {
      assert_eq!(ours[&name], node, "{name}");
    }
  }
}

/// Nothing gets through that Node turns away. A few things that it lets by are
/// turned away here: HTTP/2.0 in the words of 1.1, and a head without a version.
#[tokio::test]
async fn what_node_refuses_is_refused() {
  let [ours, node] = ours_and_node(
    include_str!("fixtures/http_refused.mjs"),
    include_str!("fixtures/http_refused.node.json"),
  )
  .await;
  assert!(node.len() > 30);
  for (name, node) in node {
    let strict = ["http 2.0", "no version"].iter().any(|one| name.ends_with(one));
    let expected = if strict { serde_json::json!([]) } else { node };
    assert_eq!(ours[&name], expected, "{name}");
  }
}

#[tokio::test]
async fn an_object_that_looks_like_a_url_brings_no_options_along() {
  let out = eval(
    loopback(),
    "const server = await serve((request, response) => response.end(`${request.method} ${request.url} ${request.headers['x-own']}`));
     const { port } = server.address();
     const like = { href: 'http://127.0.0.1/', protocol: 'http:', hostname: '127.0.0.1', pathname: '/seen', search: '', hash: '', username: '',
       password: '', port: String(port), socketPath: '/nowhere.sock', method: 'POST', headers: { 'x-own': 'smuggled' } };
     const fetched = (url) => new Promise((resolve, reject) => http.get(url, async (answer) => resolve(await text(answer))).on('error', reject));
     const own = Object.assign(new URL(`http://127.0.0.1:${port}/own`), { headers: { 'x-own': 'added' } });
     const heard = [await fetched(like), await fetched(own)]; http.globalAgent.destroy(); server.close(); return heard",
  )
  .await;
  assert_eq!(out, json!(["GET /seen undefined", "GET /own added"]));
}

/// Wherever the network cuts it, a request is the same one: also in the middle of
/// a body whose handler has yet to answer, where what is left of it is not the
/// next request.
#[tokio::test]
async fn a_request_may_arrive_in_any_two_pieces() {
  let out = eval(
    loopback(),
    r"const server = await serve(async (request, response) => { await new Promise(setImmediate); response.end(`${request.headers.a}:${await text(request)}`) });
     const whole = 'POST / HTTP/1.1\r\nHost: acme\r\nA: b\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\nT: u\r\n\r\n';
     const inPieces = (at) => new Promise((resolve) => { const socket = net.connect(server.address().port, '127.0.0.1'); let all = '';
       socket.setNoDelay(true).on('data', (part) => (all += part)).on('close', () => resolve(all.split('\r\n\r\n')[1])).on('error', () => {});
       socket.write(whole.slice(0, at)); setTimeout(() => socket.write(whole.slice(at)), 3) });
     const heard = new Set(await Promise.all(Array.from({ length: whole.length - 1 }, (_, at) => inPieces(at + 1))));
     server.close(); return [...heard]",
  )
  .await;
  assert_eq!(out, json!(["b:abcde"]));
}

/// A handler may ask for the socket only to look at it, or use it as the stream it
/// is, before, during and after its answer.
#[tokio::test]
async fn a_handler_may_use_the_socket_of_its_request() {
  let out = eval(
    loopback(),
    r"const heard = []; const uses = {
        '/look': (q, r) => r.end(q.socket.remoteAddress),
        '/late': (q, r) => { r.end('x'); r.on('finish', () => heard.push('finish')).on('close', () => heard.push('close')) },
        '/cork': (q, r) => { q.socket.cork(); r.write('a'); r.end('b'); q.socket.uncork() },
        '/data': (q, r) => { const all = []; q.socket.on('data', (part) => all.push(part)); q.on('end', () => r.end(`${Buffer.concat(all)}`)).resume() },
        '/fail': (q, r) => { q.socket.on('error', () => {}).emit('error', new Error('made up')) },
        '/pause': (q, r) => { q.socket.pause(); setImmediate(() => { q.socket.resume(); r.end(String(q.socket.parser !== null)) }) } };
      const server = await serve((q, r) => uses[q.url](q, r));
      const send = async (path, body = '') => (await raw(server, `POST ${path} HTTP/1.1\r\nHost: a\r\nContent-Length: ${body.length}\r\nConnection: close\r\n\r\n${body}`)).split('\r\n\r\n').slice(1).join('|');
      const out = []; for (const path of Object.keys(uses)) out.push([path, await send(path, 'body')]);
      // And the connection serves on after each of them.
      const twice = await raw(server, ['/cork', '/look', '/pause'].map((path) => `GET ${path} HTTP/1.1\r\nHost: a\r\n\r\n`).join('') + 'GET /look HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n');
      server.close(); return [out, heard, twice.match(/200 OK/g).length]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      [
        ["/look", "127.0.0.1"],
        ["/late", "x"],
        ["/cork", "1\r\na\r\n1\r\nb\r\n0|"],
        ["/data", ""],
        ["/fail", ""],
        ["/pause", "true"]
      ],
      ["finish", "close"],
      4
    ])
  );
}

/// What arrives where it should not: bytes behind an answer, more of what is no
/// request, a reset, nothing at all, and half a request behind a whole one.
#[tokio::test]
async fn a_connection_that_goes_wrong_ends_as_in_node() {
  let out = eval(loopback(), include_str!("fixtures/http_on_the_wire.js")).await;
  let wrong = json!(["HPE_INVALID_METHOD", "*", 1]);
  assert_eq!(
    out,
    json!([
      [["1", "own"], ["2", "own"], ["3", "own"]],
      [wrong, wrong, wrong],
      "ECONNRESET",
      "closed",
      ["HTTP/1.1 200 OK", "HTTP/1.1 408 Request Timeout"],
    ])
  );
}

/// A handler that takes each part of a large body before it asks for the next is not kept
/// at the few bytes that a small request needs.
#[tokio::test]
async fn a_large_body_that_is_paused_comes_in_large_parts() {
  let out = eval(
    loopback(),
    "const size = 8 * 1024 * 1024; const parts = [];
     const server = await serve((request, response) => {
       request.on('data', (part) => { parts.push(part.length); request.pause(); setImmediate(() => request.resume()) });
       request.on('end', () => response.end('done')) });
     const [, body] = await ask(server, { method: 'POST' }, Buffer.alloc(size, 65)); server.close();
     return [body, parts.reduce((all, one) => all + one, 0) === size, parts.length < 8 * 1024 / 16]",
  )
  .await;
  assert_eq!(out, json!(["done", true, true]));
}
