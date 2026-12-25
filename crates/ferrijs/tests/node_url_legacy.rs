#![allow(clippy::expect_used, clippy::panic)]
//! `url.parse`, `url.resolve` and `url.format`, held to Node 27, which made
//! `fixtures/url_legacy.node.json` of the same module:
//!
//! ```sh
//! node --input-type=module -e "import r from './url_legacy.mjs'; console.log(JSON.stringify(r))" > url_legacy.node.json
//! ```

use ferrijs::{RunOptions, Runtime};

#[tokio::test]
async fn every_url_comes_apart_as_it_does_in_node() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let source = include_str!("fixtures/url_legacy.mjs");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  let ours: serde_json::Value = run.result.unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack));
  let node: serde_json::Value = serde_json::from_str(include_str!("fixtures/url_legacy.node.json")).expect("json");
  let (ours, node) = (ours.as_object().expect("cases"), node.as_object().expect("cases"));
  assert_eq!(ours.len(), node.len());
  for (name, node) in node {
    assert_eq!(&ours[name], node, "{name}");
  }
}
