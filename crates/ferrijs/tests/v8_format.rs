#![allow(clippy::expect_used, clippy::panic)]
//! `v8.serialize` and its like. The bytes are the ones that Node 27 writes.

use ferrijs::{Permissions, RunOptions, Runtime};
use serde_json::{Value, json};

async fn eval(source: &str) -> Value {
  let rt = Runtime::builder()
    .permissions(Permissions::none())
    .build()
    .await
    .expect("realm");
  let source = format!(
    "const v8 = require('v8'); const util = require('util'); const code = (call) => {{ try {{ return call() }} catch (e) {{ return e.name + ' ' + (e.code ?? '') + ' ' + e.message }} }};
     const hex = (value) => code(() => v8.serialize(value).toString('hex')); const show = (value) => util.inspect(value, {{ depth: 9, breakLength: Infinity }}); {source}"
  );
  let run = rt.eval_script(&source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

/// Each value, and what is written for it, or how that starts.
#[tokio::test]
async fn values_are_written_as_node_writes_them() {
  let cases = [
    ("undefined", "5f"),
    ("[null, true, false]", "4103305446240003"),
    ("-5", "4909"),
    ("-0", "4e0000000000000080"),
    ("2 ** 31", "4e000000000000e041"),
    ("NaN", "4e000000000000f87f"),
    ("'\\u00e9t\\u00e9'", "2203e974e9"),
    ("'\\u20ac uro'", "630aac202000750072006f00"),
    ("'\\ud800x'", "630400d87800"),
    (
      "-(2n ** 200n) + 7n",
      "5a41f9ffffffffffffffffffffffffffffffffffffffffffffffff00000000000000",
    ),
    ("0n", "5a00"),
    (
      "({ a: 1, b: 'two', 3: 'three' })",
      "6f4906220574687265652201614902220162220374776f7b03",
    ),
    ("[1, , 3]", "61034900490249044906400203"),
    ("Object.assign([1], { x: 1 })", "410149022201784902240101"),
    (
      "(() => { const o = { a: 1 }; o.self = o; return o })()",
      "6f22016149022204",
    ),
    ("new Date(12345)", "4400000000801cc840"),
    ("/a\\/b/gimsuyd", "522204615c2f62bf01"),
    ("new Map([[1, { a: 1 }]])", "3b49026f22016149027b013a02"),
    ("new Set([1, 'a'])", "2749022201612c02"),
    (
      "[Object(1), Object('s'), Object(true), Object(5n)]",
      "41046e000000000000f03f73220173797a100500000000000000240004",
    ),
    ("new Uint8Array([1, 2, 3])", "5c0103010203"),
    ("Buffer.from('abc')", "5c0a03616263"),
    ("new Float64Array([1.5])", "5c0808000000000000f83f"),
    ("new BigInt64Array([-1n])", "5c0b08ffffffffffffffff"),
    ("new Uint8Array([1, 2, 3]).buffer", "4203010203"),
    ("JSON.parse('{\"__proto__\": 5}')", "6f22095f5f70726f746f5f5f490a7b01"),
  ];
  let source: Vec<String> = cases.iter().map(|(value, _)| format!("[{value}]")).collect();
  let source = format!(
    "return [{}].map(([value]) => [hex(value), show(v8.deserialize(v8.serialize(value))) === show(value)])",
    source.join(", ")
  );
  let out = eval(&source).await;
  for ((value, bytes), seen) in cases.iter().zip(out.as_array().expect("list")) {
    let written = seen[0].as_str().expect("hex");
    let bytes = format!("ff10{}", bytes.replace(' ', ""));
    assert!(written.starts_with(&bytes), "{value}: {written}");
    assert_eq!(seen[1], json!(true), "{value}");
  }
}

#[tokio::test]
async fn an_error_keeps_its_kind_its_stack_and_its_cause() {
  let out = eval(
    "const error = new RangeError('bad', { cause: { s: 1 } }); error.stack = 'STACK'; const read = v8.deserialize(v8.serialize(error));
     return [hex(error), read instanceof RangeError, read.message, read.stack, read.cause, Object.keys(read)]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      "ff1072526d2203626164732205535441434b636f22017349027b012e",
      true,
      "bad",
      "STACK",
      { "s": 1 },
      []
    ])
  );
}

#[tokio::test]
async fn what_has_no_form_is_refused_and_bytes_are_not_believed() {
  let out = eval(
    "const read = (text) => code(() => show(v8.deserialize(Buffer.from(text, 'hex'))));
     let deep = {}; for (let i = 0; i < 100000; i++) deep = { deep }; const ab = new ArrayBuffer(2); structuredClone(ab, { transfer: [ab] });
     return [[() => 1, Symbol('s'), new Proxy({}, {}), new WeakMap(), new WeakRef({}), Promise.resolve(), ab, new SharedArrayBuffer(4)].map(hex), code(() => v8.serialize(deep)).split(' ')[0],
       ['', 'ff', 'ff11', 'ff0c30', 'ff1049', 'ff1041ffffffff0f', 'ff1042ffffffff0f', 'ff105e05', 'ff105a0905', 'ff107e0402aabb', 'ff104204aabbccdd5642010400', 'ff104204aabbccdd5657010200', 'ff10610a4906490240010b', 'ff103b49023a01'].map((text) => read(text).slice(0, 46)),
       read('ff104103490249042d240003'), read('ff0d6f2203666f6f5e007b01'), read('ff10' + '4101'.repeat(100000)).split(' ')[0]]",
  )
  .await;
  let wrong = "Error  Unable to deserialize cloned data.";
  let version = "Error  Unable to deserialize cloned data due t";
  assert_eq!(
    out,
    json!([
      [
        "Error  () => 1 could not be cloned.",
        "Error  Symbol(s) could not be cloned.",
        "Error  #<Object> could not be cloned.",
        "Error  #<WeakMap> could not be cloned.",
        "Error  #<WeakRef> could not be cloned.",
        "Error  #<Promise> could not be cloned.",
        "Error  An ArrayBuffer is detached and could not be cloned.",
        "Error  #<SharedArrayBuffer> could not be cloned."
      ],
      "RangeError",
      [
        version, version, version, version, wrong, wrong, wrong, wrong, wrong, wrong, wrong, wrong, wrong, wrong
      ],
      "[ 1, 2, <1 empty item> ]",
      "<ref *1> { foo: [Circular *1] }",
      "RangeError"
    ])
  );
}

#[tokio::test]
async fn a_script_says_what_becomes_of_a_host_object() {
  let out = eval(
    "class Mine extends v8.Serializer {
       _writeHostObject(view) { this.writeUint32(77); this.writeValue({ in: view.byteLength, same: this.kept }) }
       _getDataCloneError(message) { return new RangeError('mine: ' + message) }
       _getSharedArrayBufferId() { return 9 }
     }
     class Read extends v8.Deserializer { _readHostObject() { return { n: this.readUint32(), v: this.readValue() } } }
     const mine = new Mine(); mine.writeHeader(); mine._setTreatArrayBufferViewsAsHostObjects(true); mine.kept = { k: 1 };
     const said = [mine.writeValue([mine.kept, new Uint8Array(3), mine.kept]), mine.writeValue(new SharedArrayBuffer(1)), code(() => mine.writeValue(() => {}))];
     const written = mine.releaseBuffer(); const back = new Read(written); back.readHeader(); const list = back.readValue();
     class Takes extends v8.Serializer { _writeHostObject() { this.releaseBuffer(); this.writeUint32(1) } }
     const takes = new Takes(); takes._setTreatArrayBufferViewsAsHostObjects(true); takes.writeValue([{ abc: 1 }, new Uint8Array(1), { abc: 2 }]);
     return [said, written.toString('hex'), list, list[0] === list[2], list[1].v.same === list[0], takes.releaseBuffer().toString('hex'),
       code(() => v8.Serializer()), code(() => new v8.Deserializer('x')), v8.DefaultSerializer.prototype instanceof v8.Serializer]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      [true, true, "RangeError  mine: () => {} could not be cloned."],
      "ff1041036f22016b49027b015c4d6f2202696e4906220473616d655e017b025e012400037509",
      [{ "k": 1 }, { "n": 77, "v": { "in": 3, "same": { "k": 1 } } }, { "k": 1 }],
      true,
      true,
      "016f220361626349047b01240003",
      "TypeError ERR_CONSTRUCT_CALL_REQUIRED Class constructor Serializer cannot be invoked without 'new'",
      "TypeError ERR_INVALID_ARG_TYPE buffer must be a TypedArray or a DataView",
      true
    ])
  );
}

#[tokio::test]
async fn the_pieces_are_written_and_read_by_themselves() {
  let out = eval(
    "const s = new v8.Serializer(); s.writeUint32(-1); s.writeUint64(1, 2); s.writeDouble(-0.25); s.writeRawBytes(Buffer.from('raw')); const sent = new ArrayBuffer(2);
     s.transferArrayBuffer(4, sent); s.writeValue([sent, sent]); const all = s.releaseBuffer(); const d = new v8.Deserializer(all); const other = new ArrayBuffer(5); d.transferArrayBuffer(4, other);
     const read = [d.readUint32(), d.readUint64(), d.readDouble(), d.readRawBytes(3).toString(), d.readValue().every((one) => one === other)];
     return [all.toString('hex'), read, code(() => d.readUint32()), code(() => d.readDouble()), code(() => d.readRawBytes(1)), s.releaseBuffer().length]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      "ffffffff0f8280808010000000000000d0bf726177410274045e01240002",
      [4_294_967_295_u32, [1, 2], -0.25, "raw", true],
      "Error  ReadUint32() failed",
      "Error  ReadDouble() failed",
      "Error  ReadRawBytes() failed",
      0
    ])
  );
}

/// One long text named a hundred thousand times is nothing in the script and a hundred
/// gigabytes in the bytes.
#[tokio::test]
async fn what_is_written_counts_against_the_memory_of_the_realm() {
  let rt = Runtime::builder().build().await.expect("realm");
  let source = "require('v8').serialize(Array(1e5).fill('x'.repeat(1 << 20)))";
  let run = rt.eval_script(source, &[], RunOptions::default()).await;
  let error = run.result.expect_err("no room");
  assert_eq!(error.kind, ferrijs::ScriptErrorKind::MemoryLimit, "{error}");
}
