#![allow(clippy::expect_used)]
//! `node:assert` held to Node: each line of the fixture says what came of a call,
//! with all that its error has on it but for the frames of the stack. Recorded in
//! Node 27 with:
//!
//! ```sh
//! node --input-type=module -e "import r from './assert.mjs'; console.log(JSON.stringify(r))" > assert.node.json
//! ```

use ferrijs::{RunOptions, Runtime, ScriptError};

async fn run(source: &str) -> Result<serde_json::Value, ScriptError> {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  run.result
}

#[tokio::test]
async fn every_assertion_says_what_it_does_in_node() {
  let ours = run(include_str!("fixtures/assert.mjs"))
    .await
    .unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack));
  let node: serde_json::Value = serde_json::from_str(include_str!("fixtures/assert.node.json")).expect("json");
  let (ours, node) = (ours.as_array().expect("lines"), node.as_array().expect("lines"));
  assert_eq!(ours.len(), node.len());
  for (ours, node) in ours.iter().zip(node) {
    assert_eq!(ours, node);
  }
}

#[tokio::test]
async fn a_stack_says_what_failed_and_begins_where_the_script_called() {
  let stack = run(
    "import assert from 'node:assert';
     function here() { assert.strictEqual('a', 'b') }
     let stack; try { here() } catch (error) { stack = error.stack }
     export default stack.split('\\n').filter((line) => line);",
  )
  .await
  .expect("runs");
  assert_eq!(
    stack[0],
    "AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:"
  );
  assert_eq!(stack[1], "'a' !== 'b'");
  assert!(
    stack[2].as_str().is_some_and(|line| line.contains("at here ")),
    "{stack}"
  );
}

#[tokio::test]
async fn a_host_is_told_the_message_once() {
  let error = run("import assert from 'node:assert'; assert.fail('no such luck');")
    .await
    .expect_err("fails");
  assert_eq!(error.message, "no such luck");
  let stack = error.stack.expect("stack");
  assert!(stack.trim_start().starts_with("at "), "{stack}");
}
