#![allow(clippy::expect_used)]
//! `node:zlib` held to Node: each line of the fixture says what came of a call or a
//! stream, or what it failed with. How long something is once packed is not among
//! them, since that is the compressor's own affair. Recorded in Node 27 with:
//!
//! ```sh
//! node --input-type=module -e "import r from './zlib.mjs'; console.log(JSON.stringify(r))" > zlib.node.json
//! ```

use ferrijs::{RunOptions, Runtime};

#[tokio::test]
async fn every_format_does_as_in_node() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let source = include_str!("fixtures/zlib.mjs");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  let ours = run.result.unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack));
  let node: serde_json::Value = serde_json::from_str(include_str!("fixtures/zlib.node.json")).expect("json");
  let (ours, node) = (ours.as_array().expect("lines"), node.as_array().expect("lines"));
  assert_eq!(ours.len(), node.len());
  for (ours, node) in ours.iter().zip(node) {
    assert_eq!(ours, node);
  }
}

/// Whole, cut short, damaged at each part, and with more behind it.
#[tokio::test]
async fn a_gzip_file_is_read_whichever_way_is_taken() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_script(include_str!("fixtures/gzip_kinds.js"), &[], RunOptions::default())
    .await;
  let node: serde_json::Value = serde_json::from_str(include_str!("fixtures/gzip_kinds.node.json")).expect("json");
  assert_eq!(run.result.expect("the script runs"), node);
}

/// As `pngjs` does it, on Node's own handle.
#[tokio::test]
async fn a_stream_is_worked_by_hand() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let script = r#"
    const zlib = require("zlib");
    const text = "hello ".repeat(20000);
    const packed = zlib.deflateSync(text);
    function Inflate(options) { zlib.Inflate.call(this, options); }
    require("util").inherits(Inflate, zlib.Inflate);
    const stream = new Inflate({ chunkSize: 1000 });
    const parts = [];
    let [start, left, room] = [0, packed.length, 0];
    while (room === 0) {
      const out = stream._outBuffer;
      const before = left;
      [left, room] = stream._handle.writeSync(zlib.constants.Z_SYNC_FLUSH, packed, start, left, out, stream._outOffset, 1000);
      start += before - left;
      parts.push(Buffer.from(out.subarray(0, 1000 - room)));
    }
    const said = [Buffer.concat(parts).toString() === text, left, stream._outBuffer === stream._outBuffer];
    const attempt = (run) => { try { return run(); } catch (error) { return `${error.name} ${error.code}`; } };
    const out = Buffer.alloc(10);
    said.push(attempt(() => stream._handle.writeSync(2, packed, 0, packed.length + 1, out, 0, 10)));
    said.push(attempt(() => stream._handle.writeSync(2, packed, 0, 1, out, 9, 2)));
    said.push(attempt(() => stream._handle.writeSync(2, null, 0, 0, out, 0, 10)));
    said.push(attempt(() => new zlib.Inflate()._handle.writeSync(2, Buffer.from("garbage"), 0, 7, out, 0, 10)));
    const shared = Buffer.concat([zlib.deflateSync("abc"), Buffer.alloc(10)]);
    const own = new zlib.Inflate();
    own._handle.writeSync(2, shared, 0, shared.length - 10, shared, 0, shared.length);
    said.push(shared.toString("latin1", 0, 3));
    stream._handle.close();
    said.push(attempt(() => stream._handle.writeSync(2, packed, 0, 1, out, 0, 10)));
    return said;
  "#;
  let run = realm.eval_script(script, &[], RunOptions::default()).await;
  let expected = serde_json::json!([
    true,
    0,
    true,
    "RangeError undefined",
    "RangeError undefined",
    [0, 10],
    "Error Z_DATA_ERROR",
    "abc",
    "Error ERR_INTERNAL_ASSERTION"
  ]);
  assert_eq!(run.result.expect("the script runs"), expected);
}
