#![allow(clippy::expect_used, clippy::unwrap_used)]
//! `createHash('blake2b512')` and `createHash('blake2s256')`, held to
//! Node: each scenario logs what it sees and the log must be what Node 24
//! logged for the same module. That covers the names and their spellings,
//! the input and output encodings, the finalized-hash errors and
//! `outputLength`, which Node accepts only at the digest's own length.
//!
//! Recorded with:
//!
//! ```sh
//! node --input-type=module -e "import r from './crypto_blake2.mjs'; console.log(JSON.stringify(r))" > crypto_blake2.node.json
//! ```

use ferrijs::{RunOptions, Runtime};

#[tokio::test]
async fn every_scenario_logs_what_node_logs() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_module_source(
      "entry.mjs",
      include_str!("fixtures/crypto_blake2.mjs"),
      &[],
      RunOptions::default(),
    )
    .await;
  let ours = run.result.unwrap_or_else(|e| panic!("{e}\n{:?}", e.stack));
  let node: serde_json::Value = serde_json::from_str(include_str!("fixtures/crypto_blake2.node.json")).unwrap();
  let (ours, node) = (ours.as_array().unwrap(), node.as_array().unwrap());
  assert_eq!(ours.len(), node.len());
  for (ours, node) in ours.iter().zip(node) {
    assert_eq!(ours, node);
  }
}
