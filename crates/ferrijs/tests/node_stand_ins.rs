#![cfg(feature = "net")]
#![allow(clippy::expect_used, clippy::panic)]
//! `node:http2`, `node:v8` and `node:worker_threads`, which are here for the libraries
//! that load them. The expected answers are Node 27's, but for what is refused.

use ferrijs::{Permissions, RunOptions, Runtime};
use serde_json::{Value, json};

async fn eval(source: &str) -> Value {
  let rt = Runtime::builder()
    .permissions(Permissions::none())
    .build()
    .await
    .expect("realm");
  let source = format!("const code = (call) => {{ try {{ return call() }} catch (e) {{ return e.code }} }}; {source}");
  let run = rt.eval_script(&source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

const UNAVAILABLE: &str = "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM";

#[tokio::test]
async fn http2_has_its_constants_and_refuses_to_connect() {
  let out = eval(
    "const http2 = require('http2'); const { constants } = http2; const imported = await import('node:http2');
     return [Object.keys(constants).length, constants.HTTP2_HEADER_STATUS, constants.HTTP2_HEADER_CONTENT_TYPE, constants.HTTP2_METHOD_VERSION_CONTROL,
       constants.HTTP_STATUS_TEAPOT, constants.NGHTTP2_CANCEL, constants.DEFAULT_SETTINGS_MAX_CONCURRENT_STREAMS, http2.getDefaultSettings().maxConcurrentStreams,
       code(() => http2.connect('http://localhost')), code(() => http2.createServer()), {} instanceof http2.Http2ServerRequest, imported.default === http2]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      240,
      ":status",
      "content-type",
      "VERSION-CONTROL",
      418,
      8,
      4_294_967_295_u32,
      4_294_967_295_u32,
      UNAVAILABLE,
      UNAVAILABLE,
      false,
      true
    ])
  );
}

#[tokio::test]
async fn v8_tells_of_the_heap() {
  let out = eval(
    "const v8 = require('v8'); const heap = v8.getHeapStatistics();
     return [heap.used_heap_size > 0, heap.heap_size_limit >= heap.total_heap_size, Number.isInteger(v8.cachedDataVersionTag()), v8.startupSnapshot.isBuildingSnapshot(),
       code(() => v8.startupSnapshot.addSerializeCallback(() => {})), code(() => v8.setFlagsFromString(1)), v8.isStringOneByteRepresentation('\\u00e9'),
       v8.isStringOneByteRepresentation('\\u20ac'), code(() => v8.writeHeapSnapshot())]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      true,
      true,
      true,
      false,
      "ERR_NOT_BUILDING_SNAPSHOT",
      "ERR_INVALID_ARG_TYPE",
      true,
      false,
      UNAVAILABLE
    ])
  );
}

#[tokio::test]
async fn a_realm_is_the_main_thread_and_keeps_what_was_marked() {
  let out = eval(
    "const w = require('worker_threads'); const { port1, port2 } = new w.MessageChannel(); port1.postMessage({ a: 1 }); port1.postMessage(2);
     const taken = [w.receiveMessageOnPort(port2), w.receiveMessageOnPort(port2), w.receiveMessageOnPort(port2) === undefined, code(() => w.receiveMessageOnPort({}))];
     const kept = { a: 1 }; const buffer = new ArrayBuffer(3); const list = [1]; w.markAsUncloneable(kept); w.markAsUncloneable(list); w.markAsUntransferable(buffer);
     w.setEnvironmentData('a', 1); const data = [w.getEnvironmentData('a')]; w.setEnvironmentData('a'); data.push(w.getEnvironmentData('a') ?? null);
     return [w.isMainThread, w.threadId, w.parentPort, w.workerData, taken, code(() => structuredClone({ kept })), structuredClone(list), structuredClone({ a: 2 }),
       w.isMarkedAsUntransferable(buffer), code(() => structuredClone(buffer, { transfer: [buffer] })), structuredClone(buffer).byteLength, buffer.byteLength, data,
       code(() => new w.Worker()), code(() => new w.Worker('./x.js')), await w.postMessageToThread(0, 1).catch((e) => e.code)]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      true,
      0,
      null,
      null,
      [{ "message": { "a": 1 } }, { "message": 2 }, true, "ERR_INVALID_ARG_TYPE"],
      25,
      [1],
      { "a": 2 },
      true,
      25,
      3,
      3,
      [1, null],
      "ERR_INVALID_ARG_TYPE",
      UNAVAILABLE,
      "ERR_WORKER_MESSAGING_SAME_THREAD"
    ])
  );
}
