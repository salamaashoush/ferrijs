#![cfg(feature = "net")]
#![allow(clippy::expect_used, clippy::panic)]
//! `node:net` against itself on loopback, and what it may not reach.

use std::time::Duration;

use ferrijs::{Permissions, RunOptions, Runtime};
use serde_json::json;

const START: &str = "const net = require('net'); const { once } = require('events');
  const serve = async (options, heard) => {
    const server = net.createServer(options, heard).listen(0, '127.0.0.1'); await once(server, 'listening'); return server };
  const text = async (socket) => { let all = ''; socket.setEncoding('utf8'); for await (const part of socket) all += part; return all };
  const refused = (options) => new Promise((resolve) => {
    try { net.connect(options).on('error', (e) => resolve(e.code)).on('connect', () => resolve('connected')) } catch (e) { resolve(e.code) } }); ";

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
async fn a_server_answers_and_both_sides_close() {
  let out = eval(
    loopback(),
    "const server = await serve({}, (socket) => socket.pipe(socket));
     const socket = net.connect(server.address().port, '127.0.0.1'); socket.write('hello '); socket.end('world');
     const answer = await text(socket); await new Promise((done) => server.close(done));
     return [answer, socket.bytesRead, socket.bytesWritten, socket.destroyed, server.listening]",
  )
  .await;
  assert_eq!(out, json!(["hello world", 11, 11, true, false]));
}

#[tokio::test]
async fn a_slow_reader_holds_the_sender_back() {
  let out = eval(
    loopback(),
    "const server = await serve({}, (socket) => { let sent = 0;
       const go = () => { while (sent < 400) { sent++; if (!socket.write(Buffer.alloc(65536))) return socket.once('drain', go) } socket.end() }; go() });
     const socket = net.connect(server.address().port, '127.0.0.1').pause(); await once(socket, 'connect');
     await new Promise((done) => setTimeout(done, 50)); const held = socket.readableLength <= 1 << 20;
     let read = 0; socket.on('data', (part) => (read += part.length)).resume(); await once(socket, 'end'); server.close(); return [held, read]",
  )
  .await;
  assert_eq!(out, json!([true, 400 * 65536]));
}

#[tokio::test]
async fn failures_carry_the_fields_nodes_do() {
  let out = eval(
    loopback(),
    "const taken = await serve(); const { port } = taken.address();
     const [inUse] = await once(net.createServer().listen(port, '127.0.0.1'), 'error'); taken.close(); await once(taken, 'close');
     const failed = await new Promise((resolve) => net.connect(port, '127.0.0.1').on('error', resolve));
     return [inUse.code, inUse.syscall, failed.code, failed.syscall, failed.address, failed.port === port, failed.errno < 0]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      "EADDRINUSE",
      "listen",
      "ECONNREFUSED",
      "connect",
      "127.0.0.1",
      true,
      true
    ])
  );
}

#[tokio::test]
async fn an_unreferenced_socket_does_not_hold_the_realm() {
  let rt = Runtime::builder().permissions(loopback()).build().await.expect("realm");
  let options = RunOptions {
    timeout: Some(Duration::from_secs(20)),
    ..RunOptions::default().until_idle()
  };
  let source = format!(
    "{START} const server = (await serve({{}}, (socket) => socket.unref())).unref();
     const socket = net.connect(server.address().port, '127.0.0.1').unref(); await once(socket, 'connect'); return 'left'"
  );
  let run = rt.eval_script(&source, &[], options).await;
  assert!(run.duration_ms < 5000);
  assert_eq!(run.result.expect("run"), json!("left"));
}

#[tokio::test]
async fn the_grant_covers_connecting_looking_up_and_listening() {
  let denied = "ERR_ACCESS_DENIED";
  let permissions = Permissions::none()
    .allow_net(["allowed.test", "127.0.0.1"])
    .expect("rule");
  let out = eval(
    permissions,
    "const as = (address) => (host, options, done) => done(null, address, 4);
     let listening; try { net.createServer().listen(0, '0.0.0.0') } catch (e) { listening = e.code }
     let anywhere; try { net.createServer().listen(0) } catch (e) { anywhere = e.code }
     return [await refused({ host: 'other.test', port: 80 }), await refused({ host: '10.1.2.3', port: 80 }),
       await refused({ host: 'allowed.test', port: 80, lookup: as('10.1.2.3') }), listening, anywhere]",
  )
  .await;
  assert_eq!(out, json!([denied, denied, denied, denied, denied]));
  let none = eval(
    Permissions::none(),
    "return await refused({ host: '127.0.0.1', port: 80 })",
  )
  .await;
  assert_eq!(none, json!(denied));
}

#[tokio::test]
async fn the_metadata_address_is_out_of_reach_whatever_the_grant() {
  let out = eval(
    Permissions::all(),
    "const as = (address) => (host, options, done) => done(null, address, 4);
     return [await refused({ host: '169.254.169.254', port: 80 }), await refused({ host: '::ffff:169.254.169.254', port: 80 }),
       await refused({ host: 'named.test', port: 80, lookup: as('169.254.169.254') })]",
  )
  .await;
  assert_eq!(out, json!(["EACCES", "EACCES", "EACCES"]));
}

#[tokio::test]
async fn a_write_just_before_a_destroy_still_arrives() {
  let out = eval(
    loopback(),
    "const server = await serve({}, (socket) => { socket.write('last words'); socket.destroy() }); const heard = [];
     for (let i = 0; i < 20; i++) heard.push(await text(net.connect(server.address().port, '127.0.0.1'))); server.close();
     return heard.every((words) => words === 'last words')",
  )
  .await;
  assert_eq!(out, json!(true));
}

/// Windows takes two seconds to say that nobody listens, so an attempt is given longer.
#[tokio::test]
async fn several_addresses_are_tried_until_one_answers() {
  let out = eval(
    Permissions::none().allow_net(["named.test", "127.0.0.1", "::1"]).expect("rule"),
    "const server = await serve({}, (socket) => socket.end('hello'));
     const lookup = (host, options, done) => done(null, options.all ? [{ address: '::1', family: 6 }, { address: '127.0.0.1', family: 4 }] : '::1', 6);
     const { port } = server.address(); const events = [];
     const socket = net.connect({ host: 'named.test', port, lookup, autoSelectFamilyAttemptTimeout: 10000 });
     socket.on('connectionAttempt', (address) => events.push(address)).on('connectionAttemptFailed', (...of) => events.push(of[3].code));
     const answer = await text(socket); const tried = socket.autoSelectFamilyAttemptedAddresses.length; server.close();
     const gone = net.connect({ host: 'named.test', port, lookup }); const [error] = await once(gone, 'error');
     return [answer, events, tried, error.constructor.name, error.code, error.errors.length]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      "hello",
      ["::1", "ECONNREFUSED", "127.0.0.1"],
      2,
      "AggregateError",
      "ECONNREFUSED",
      2
    ])
  );
}

#[cfg(unix)]
#[tokio::test]
async fn a_socket_that_is_a_file_takes_the_grants_of_one() {
  let dir = tempfile::tempdir().expect("dir");
  let path = dir.path().canonicalize().expect("path").join("s");
  let source = format!(
    "const path = {path:?};
     const server = net.createServer((socket) => socket.pipe(socket)).listen(path); await once(server, 'listening');
     const socket = net.connect(path); socket.end('hello'); const answer = await text(socket);
     const name = server.address(); server.close(); await once(server, 'close');
     return [answer, name === path, socket.remoteAddress ?? null, require('fs').existsSync(path)]"
  );
  let files = Permissions::none()
    .allow_read([dir.path().canonicalize().expect("path")])
    .allow_write([dir.path().canonicalize().expect("path")]);
  assert_eq!(eval(files, &source).await, json!(["hello", true, null, false]));

  let denied = format!(
    "const path = {path:?}; let listening; try {{ net.createServer().listen(path) }} catch (e) {{ listening = e.code }}
     return [listening, await refused({{ path }})]"
  );
  let read_only = Permissions::none().allow_read([dir.path().canonicalize().expect("path")]);
  for permissions in [read_only, Permissions::none().allow_net(["*"]).expect("rule")] {
    assert_eq!(
      eval(permissions, &denied).await,
      json!(["ERR_ACCESS_DENIED", "ERR_ACCESS_DENIED"])
    );
  }
}

#[tokio::test]
async fn a_socket_reads_into_memory_the_script_brought() {
  let out = eval(
    loopback(),
    "const server = await serve({}, (socket) => socket.end('hello world')); const buffer = Buffer.alloc(4); const parts = [];
     const socket = net.connect({ port: server.address().port, host: '127.0.0.1',
       onread: { buffer, callback(count, own) { parts.push(own.toString('utf8', 0, count), own === buffer) } } });
     await once(socket, 'end'); server.close(); return parts",
  )
  .await;
  assert_eq!(out, json!(["hell", true, "o wo", true, "rld", true]));
}

#[tokio::test]
async fn a_server_is_iterated_limited_and_blocks() {
  let out = eval(
    loopback(),
    "const server = await serve({}); const { port } = server.address(); const seen = [];
     const connect = () => net.connect(port, '127.0.0.1').on('error', () => {});
     connect(); for await (const socket of server) { seen.push(socket instanceof net.Socket); socket.destroy(); break }
     server.maxConnections = 0; const dropped = once(server, 'drop'); connect(); seen.push((await dropped)[0].remoteAddress);
     server.close(); const blockList = new net.BlockList(); blockList.addSubnet('127.0.0.0', 8);
     const shut = await serve({ blockList }, () => seen.push('let in')); const one = net.connect(shut.address().port, '127.0.0.1').on('error', () => {});
     await once(one, 'close'); shut.close();
     seen.push(blockList.check('::ffff:127.0.0.1', 'ipv6'), blockList.check('128.0.0.1'), blockList.rules[0],
       await refused({ host: '127.0.0.1', port, blockList }));
     return seen",
  )
  .await;
  assert_eq!(
    out,
    json!([
      true,
      "127.0.0.1",
      true,
      false,
      "Subnet: IPv4 127.0.0.0/8",
      "ERR_IP_BLOCKED"
    ])
  );
}
