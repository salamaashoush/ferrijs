#![allow(clippy::expect_used, clippy::panic)]
//! What goes over a `MessagePort`: it is the same on the other side, and a buffer that is
//! given away is not copied. The answers are those of Node 27.

use ferrijs::{Limits, Permissions, RunOptions, Runtime};
use serde_json::{Value, json};

const HEAD: &str = "const { MessageChannel, BroadcastChannel, receiveMessageOnPort } = require('worker_threads'); const util = require('util');
  const { port1, port2 } = new MessageChannel();
  const send = (value, given) => { port1.postMessage(value, given); return receiveMessageOnPort(port2).message };
  const show = (value) => util.inspect(value, { depth: 9, breakLength: Infinity });
  const code = (call) => { try { return call() } catch (e) { return `${e.name} ${e.message}` } };";

async fn eval_within(limits: Limits, source: &str) -> Result<Value, ferrijs::ScriptError> {
  let rt = Runtime::builder()
    .permissions(Permissions::none())
    .limits(limits)
    .build()
    .await
    .expect("realm");
  let run = rt
    .eval_script(&format!("{HEAD} {source}"), &[], RunOptions::default())
    .await;
  run.result
}

async fn eval(source: &str) -> Value {
  let result = eval_within(Limits::default(), source).await;
  result.unwrap_or_else(|error| panic!("{source}\n{error}"))
}

/// Plain data takes a way of its own, and anything else the other: both are to agree.
#[tokio::test]
async fn values_come_out_as_they_went_in() {
  let cases = [
    "[1, false, 'up', ['abc'], 'up', 'abc', 'up']",
    "[1, 2.5, -0, 's', 3, null, undefined, NaN, 2 ** 31, -(2 ** 31), 1e300]",
    "[]",
    "[[], [[]], {}]",
    "[1, , 3]",
    "new Array(3)",
    "Object.assign([1, 2], { k: 1 })",
    "{ 1: 'a', b: 2, '\\u00e9': '\\u00e9t\\u00e9', '\\u65e5': '\\u8a9e', gone: undefined }",
    "{ ['__proto__']: 7 }",
    "Object.fromEntries(Array.from({ length: 40 }, (_, i) => ['k' + i, i]))",
    "Array.from({ length: 300 }, (_, i) => ({ ['n' + i]: i }))",
    "Array.from({ length: 50 }, (_, i) => ({ id: i, name: 'item ' + i, tags: ['a', 'b'], in: { id: i } }))",
    "Array.from({ length: 300 }, (_, i) => (i % 7 ? i * 1e9 : i % 3 ? 's' + i : i / 3))",
    "[{ a: 1, b: 2 }, { b: 1, a: 2 }, { a: 1 }, { a: 3, b: 4 }]",
    "[{ a: 1 }, new Map([[{ q: 1 }, new Set([1, 'a'])]]), { a: 2 }, new Date(5), /x/g, 5n, { a: 3 }]",
    "[new Uint8Array([1, 2]), 'a', 'a', 'a']",
  ];
  for case in cases {
    let same = format!("const value = {case}; return [show(send(value)), show(send([value, value])[1]), show(value)]");
    let answers = eval(&same).await;
    assert_eq!(answers[0], answers[2], "{case}");
    assert_eq!(answers[1], answers[2], "{case}");
  }
}

#[tokio::test]
async fn an_object_that_is_there_twice_still_is() {
  let source = "const in_ = { x: 1 }; const value = { a: in_, list: [in_, in_], b: in_ }; value.self = value; value.list.push(value.list);
     const got = send(value); const one = { x: 1 }; const other = send([{ get a() { return this.b }, b: one }])[0];
     return [got.a === got.b, got.list[0] === got.a, got.list[1] === got.a, got.self === got, got.list[2] === got.list, got.a !== in_,
       other.a === other.b]";
  assert_eq!(eval(source).await, json!([true, true, true, true, true, true, true]));
}

/// A getter may change what is still to be written.
#[tokio::test]
async fn getters_run_once_and_as_they_come() {
  let source = "let ran = 0; const value = { get a() { ran++; delete this.b; return 1 }, b: 2 }; const first = show(send([{ z: 1 }, value]));
     const list = [{ get x() { list.length = 1; return 1 } }, 1, 'a', 3]; const calls = [];
     const thrown = { a: { b: 1 }, get c() { calls.push('c'); throw new RangeError('no') } };
     return [first, ran, show(send(list)), code(() => send(thrown)), calls,
       code(() => send({ a: 1, f() {} })), code(() => send([Symbol('s')])), code(() => send(new Proxy({}, {})))]";
  assert_eq!(
    eval(source).await,
    json!([
      "[ { z: 1 }, { a: 1 } ]",
      1,
      "[ { x: 1 }, <3 empty items> ]",
      "RangeError no",
      ["c"],
      "DataCloneError f() {} could not be cloned.",
      "DataCloneError Symbol(s) could not be cloned.",
      "DataCloneError #<Object> could not be cloned."
    ])
  );
}

/// Of each kind of memory a buffer can have, below and above the size it is moved from.
#[tokio::test]
async fn a_buffer_that_is_given_away_is_gone_here_and_whole_there() {
  let source = "const sum = (bytes) => bytes.reduce((all, byte) => (all * 31 + byte) >>> 0, 7); const out = [];
     const kinds = [(n) => new Uint8Array(n).map((_, i) => i * 7), (n) => new TextEncoder().encode('ab'.repeat(n / 2)),
       (n) => Buffer.alloc(n, 3), (n) => new Uint8Array(new ArrayBuffer(n, { maxByteLength: n * 2 })).fill(4)];
     for (const make of kinds) for (const n of [10, 16382, 16384, 200000]) {
       const bytes = make(n); const before = sum(bytes); const whole = bytes.buffer.byteLength; const from = bytes.buffer;
       const got = send({ bytes, again: bytes }, [from]); const back = send(got.bytes, [got.bytes.buffer]);
       back[0] ^= 1; back[0] ^= 1; const kept = send(back);
       out.push(from.detached && bytes.length === 0 && got.bytes.length === 0 && back.buffer.byteLength === whole
         && sum(back) === before && sum(kept) === before && kept.buffer !== back.buffer && back.buffer.resizable === from.resizable) }
     return out";
  assert_eq!(eval(source).await, json!(vec![true; 16]));
}

/// The memory outlives the realm it was made in, and counts for the one that has it.
#[tokio::test]
async fn memory_that_went_back_and_forth_is_let_go_of() {
  let limits = Limits {
    memory: 32 * 1024 * 1024,
    ..Limits::default()
  };
  let source = "for (let i = 0; i < 200; i++) { let bytes = new Uint8Array(4 << 20); for (let n = 0; n < 4; n++) bytes = send(bytes, [bytes.buffer]) }
     for (let i = 0; i < 50; i++) port1.postMessage(1, [new ArrayBuffer(100000)]); return 'done'";
  assert_eq!(eval_within(limits, source).await.expect("fits"), json!("done"));
}

/// Messages nobody reads are held against the same limit as the rest.
#[tokio::test]
async fn what_waits_has_a_limit() {
  let limits = Limits {
    memory: 32 * 1024 * 1024,
    ..Limits::default()
  };
  let source = "const text = 'x'.repeat(1 << 20); for (let i = 0; i < 1000; i++) port1.postMessage(text)";
  assert!(eval_within(limits, source).await.is_err());
}

#[tokio::test]
async fn ports_go_over_ports() {
  let source = "const { port1: a, port2: b } = new MessageChannel(); const there = send({ b }, [b]).b; const heard = [];
     there.on('message', (value) => { heard.push(value); if (value === 2) there.close() }); a.postMessage(1); a.postMessage(2);
     await new Promise((done) => a.on('close', done));
     const one = new BroadcastChannel('room'); const other = new BroadcastChannel('room'); const elsewhere = new BroadcastChannel('else');
     const told = new Promise((done) => { other.onmessage = (event) => done(event.data) }); elsewhere.onmessage = () => heard.push('wrong');
     one.onmessage = () => heard.push('own'); one.postMessage({ hello: 1 }); const got = await told; one.close(); other.close(); elsewhere.close();
     return [heard, got, code(() => port1.postMessage({ p: new MessageChannel().port1 }))]";
  assert_eq!(
    eval(source).await,
    json!([
      [1, 2],
      { "hello": 1 },
      "DataCloneError Object that needs transfer was found in message but not listed in transferList"
    ])
  );
}

/// However many wait, a timer that is due is not kept from its turn until the last.
#[tokio::test]
async fn a_flood_of_messages_leaves_room_for_timers() {
  let source = "let heard = 0, at; const spin = () => { const end = performance.now() + 0.2; while (performance.now() < end); };
     setTimeout(() => { at = heard }, 5); const all = new Promise((done) => port2.on('message', () => { spin(); if (++heard === 1000) done() }));
     for (let i = 0; i < 1000; i++) port1.postMessage(i); await all; port1.close(); return at > 0 && at < 500";
  assert_eq!(eval(source).await, json!(true));
}

/// A layout that is posted often is told of by its number: whatever became of the objects
/// that had it, and of others like it, the names stay the right ones.
#[tokio::test]
async fn a_layout_that_is_common_is_still_the_right_one() {
  let source = "const kinds = [(i) => ({ id: i, ok: true }), (i) => ({ ok: i, id: false }), (i) => { const o = { id: i, gone: 1, ok: 2 }; delete o.gone; return o },
       (i) => { const o = { id: i }; Object.defineProperty(o, 'hidden', { value: 1 }); o.ok = i; return o }, (i) => ({ id: i, in: { id: i, ok: null } }),
       (i) => Object.assign(Object.create({ id: 9 }), { ok: i }), (i) => ({ ['k' + (i % 50)]: i }), () => ({})];
     let wrong = 0; for (let i = 0; i < 4000; i++) { const value = kinds[i % kinds.length](i); const got = send(i % 3 ? value : [value, value]);
       if (JSON.stringify(got) !== JSON.stringify(i % 3 ? value : [value, value])) wrong++; if (i % 500 === 0) { let junk = []; for (let n = 0; n < 5000; n++) junk.push({ n }) } }
     return wrong";
  assert_eq!(eval(source).await, json!(0));
}
