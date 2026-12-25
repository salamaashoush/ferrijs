#![allow(clippy::expect_used, clippy::unwrap_used)]
//! `node:stream`, held to Node: each scenario logs the events it sees, in
//! order, and the log must be what Node 24 logged for the same module.
//!
//! Recorded with:
//!
//! ```sh
//! node --input-type=module -e "import r from './stream_scenarios.mjs'; console.log(JSON.stringify(r))" > stream_scenarios.node.json
//! ```

use ferrijs::{RunOptions, Runtime};

async fn module(source: &str) -> serde_json::Value {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  run.result.unwrap_or_else(|e| panic!("{e}\n{:?}", e.stack))
}

#[tokio::test]
async fn every_scenario_logs_what_node_logs() {
  let ours = module(include_str!("fixtures/stream_scenarios.mjs")).await;
  let node: serde_json::Value = serde_json::from_str(include_str!("fixtures/stream_scenarios.node.json")).unwrap();
  for (ours, node) in ours.as_array().unwrap().iter().zip(node.as_array().unwrap()) {
    assert_eq!(ours, node);
  }
}

#[tokio::test]
async fn import_and_require_share_one_instance() {
  let out = module(
    "import Stream, { Readable } from 'node:stream';
     import * as bare from 'stream';
     import { pipeline } from 'node:stream/promises';
     const required = require('stream');
     export default [
       required === Stream,
       bare.default === Stream,
       Stream.Readable === Readable,
       require('node:stream/promises').pipeline === pipeline,
       Stream.promises.pipeline === pipeline,
     ];",
  )
  .await;
  assert_eq!(out, serde_json::json!([true, true, true, true, true]));
}

#[tokio::test]
async fn the_classes_are_reached_through_the_module_not_globals() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_script(
      "return [typeof Readable, typeof require('node:stream').Readable]",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!(["undefined", "function"]));
}

#[tokio::test]
async fn a_stream_has_the_limit_of_listeners_that_its_class_says() {
  let out = module(
    "import { Readable, Writable } from 'node:stream';
     class Few extends Readable {}
     Few.prototype._maxListeners = 4;
     export default [
       new Few().getMaxListeners(),
       new Few({ read() {} }).getMaxListeners(),
       new Readable({ read() {} }).getMaxListeners(),
       new Writable({ captureRejections: true }).getMaxListeners(),
     ];",
  )
  .await;
  assert_eq!(out, serde_json::json!([4, 4, 10, 10]));
}

/// The setting is for those made from then on, and one that was made before keeps its own.
#[tokio::test]
async fn capturing_rejections_by_default_changes_nothing_already_made() {
  let out = module(
    "import EventEmitter from 'node:events';
     import { Readable } from 'node:stream';
     const made = () => [new EventEmitter(), new Readable({ read() {} }), new EventEmitter({ captureRejections: true })];
     const before = made();
     EventEmitter.captureRejections = true;
     const plain = () => { const one = Object.create(EventEmitter.prototype); one.on('error', () => said.push('heard')); one.on('x', async () => { throw new Error('no') }); return one };
     const said = [];
     const settled = () => new Promise((done) => setTimeout(done, 2));
     plain().emit('x'); await settled();
     plain().setMaxListeners(3).emit('x'); await settled();
     const after = made();
     EventEmitter.captureRejections = false;
     process.on('unhandledRejection', () => said.push('lost'));
     for (const emitter of [...before, ...after]) {
       emitter.on('error', () => said.push('heard'));
       emitter.on('x', async () => { throw new Error('no') });
       emitter.emit('x');
       await settled();
     }
     export default said;",
  )
  .await;
  assert_eq!(
    out,
    serde_json::json!(["heard", "heard", "lost", "lost", "heard", "heard", "heard", "heard"])
  );
}
