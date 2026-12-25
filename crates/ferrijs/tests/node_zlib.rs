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
