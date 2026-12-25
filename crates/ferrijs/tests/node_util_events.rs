#![allow(clippy::expect_used, clippy::unwrap_used)]
//! `node:util` and `node:events`: the wrappers, the renderer they share
//! with `console`, and the vendored `EventEmitter`.

use ferrijs::{Permissions, RunOptions, Runtime};

async fn runtime() -> Runtime {
  Runtime::builder()
    .permissions(Permissions::none())
    .build()
    .await
    .expect("runtime")
}

async fn run(source: &str, rt: &Runtime) -> serde_json::Value {
  let out = rt
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  match out.result {
    Ok(value) => value,
    Err(error) => panic!("expected ok, got error: {error:?}"),
  }
}

#[tokio::test]
async fn util_formats_wraps_and_classifies() {
  let rt = runtime().await;

  let value = run(
    r"
      import util from 'node:util';

      const readish = (value, cb) => cb(null, `read:${value}`);
      const failing = (cb) => cb(new Error('nope'));
      const promised = util.promisify(readish);
      const failed = util.promisify(failing);

      const asyncish = async (n) => n * 2;
      const backToCallback = util.callbackify(asyncish);
      let callbackResult = null;
      backToCallback(21, (err, v) => { callbackResult = err ? `err:${err.message}` : v; });

      let rejected = null;
      try { await failed(); } catch (e) { rejected = e.message; }

      function Base() {}
      Base.prototype.hello = () => 'hi';
      function Derived() {}
      util.inherits(Derived, Base);

      export default {
        format: util.format('%s has %d items: %j', 'cart', 3, { a: 1 }),
        inspectQuotesStrings: util.inspect('hello'),
        inspectNested: util.inspect({ a: { b: { c: { d: 1 } } } }),
        inspectDeep: util.inspect({ a: { b: { c: { d: 1 } } } }, { depth: null }),
        promisified: await promised('file'),
        rejected,
        callbackResult,
        inherited: new Derived().hello(),
        types: {
          date: util.types.isDate(new Date()),
          notDate: util.types.isDate({}),
          regexp: util.types.isRegExp(/x/),
          map: util.types.isMap(new Map()),
          set: util.types.isSet(new Set()),
          promise: util.types.isPromise(Promise.resolve()),
          typedArray: util.types.isTypedArray(new Uint8Array(1)),
          notTypedArray: util.types.isTypedArray([]),
          nativeError: util.types.isNativeError(new Error('x')),
        },
        deepEqual: util.isDeepStrictEqual({ a: [1, { b: 2 }] }, { a: [1, { b: 2 }] }),
        deepUnequal: util.isDeepStrictEqual({ a: 1 }, { a: '1' }),
        hasTextEncoder: typeof util.TextEncoder === 'function',
        inspectCustomIsSymbol: typeof util.inspect.custom === 'symbol',
      };
    ",
    &rt,
  )
  .await;

  assert_eq!(value["format"], "cart has 3 items: {\"a\":1}");
  // `console.log('hello')` prints it bare; `util.inspect` quotes it.
  assert_eq!(value["inspectQuotesStrings"], "'hello'");
  assert!(
    value["inspectNested"].as_str().is_some_and(|s| s.contains("[Object]")),
    "the default depth of 2 elides deeper objects: {value:?}"
  );
  assert!(
    value["inspectDeep"].as_str().is_some_and(|s| s.contains("d: 1")),
    "depth: null walks further: {value:?}"
  );
  assert_eq!(value["promisified"], "read:file");
  assert_eq!(value["rejected"], "nope");
  assert_eq!(value["callbackResult"], 42);
  assert_eq!(value["inherited"], "hi");
  assert_eq!(value["deepEqual"], serde_json::Value::Bool(true));
  assert_eq!(value["deepUnequal"], serde_json::Value::Bool(false));
  assert_eq!(value["hasTextEncoder"], serde_json::Value::Bool(true));
  assert_eq!(value["inspectCustomIsSymbol"], serde_json::Value::Bool(true));

  let types = &value["types"];
  for key in ["date", "regexp", "map", "set", "promise", "typedArray", "nativeError"] {
    assert_eq!(types[key], serde_json::Value::Bool(true), "types.{key}: {types:?}");
  }
  for key in ["notDate", "notTypedArray"] {
    assert_eq!(types[key], serde_json::Value::Bool(false), "types.{key}: {types:?}");
  }
}

#[tokio::test]
async fn events_exposes_the_emitter_over_import_and_require() {
  let rt = runtime().await;

  let value = run(
    r"
      import { EventEmitter } from 'node:events';
      const Required = require('events');

      const emitter = new EventEmitter();
      const seen = [];
      emitter.on('tick', (n) => seen.push(n));
      emitter.once('tick', (n) => seen.push(`once:${n}`));
      emitter.emit('tick', 1);
      emitter.emit('tick', 2);

      class Bus extends Required {}
      const bus = new Bus();
      let fromSubclass = null;
      bus.on('msg', (v) => { fromSubclass = v; });
      bus.emit('msg', 'hello');

      export default {
        seen,
        sameClass: Required === EventEmitter,
        instanceOfAcrossPaths: bus instanceof EventEmitter,
        fromSubclass,
        listenerCount: emitter.listenerCount('tick'),
        names: emitter.eventNames(),
      };
    ",
    &rt,
  )
  .await;

  assert_eq!(value["seen"], serde_json::json!([1, "once:1", 2]));
  assert_eq!(value["sameClass"], serde_json::Value::Bool(true));
  assert_eq!(
    value["instanceOfAcrossPaths"],
    serde_json::Value::Bool(true),
    "one constructor per context, whichever path reached it first"
  );
  assert_eq!(value["fromSubclass"], "hello");
  assert_eq!(value["listenerCount"], 1);
  assert_eq!(value["names"], serde_json::json!(["tick"]));
}

#[tokio::test]
async fn max_listeners_answer_as_node() {
  // Node 24's output for the same script.
  let rt = runtime().await;
  let run = rt
    .eval_script(
      r#"const E = require("events"); const e = new E();
      const out = [e.getMaxListeners(), e.setMaxListeners(3) === e, e.getMaxListeners(), E.defaultMaxListeners];
      E.defaultMaxListeners = 7; out.push(new E().getMaxListeners());
      try { e.setMaxListeners(-1) } catch (x) { out.push(x.code) }
      try { E.defaultMaxListeners = "x" } catch (x) { out.push(x.code) }
      E.setMaxListeners(5, e); out.push(E.getMaxListeners(e));
      class Sub extends E { constructor() { super(); this.setMaxListeners(30); } }
      out.push(new Sub().getMaxListeners());
      return out;"#,
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    run.result.expect("run"),
    serde_json::json!([10, true, 3, 10, 7, "ERR_OUT_OF_RANGE", "ERR_INVALID_ARG_TYPE", 5, 30])
  );
}

/// `fixtures/emitter.js` as the body of an async function, against what Node 27
/// answered for the same body.
#[tokio::test]
async fn an_emitter_does_what_nodes_does() {
  let realm = ferrijs::Runtime::builder().build().await.expect("realm");
  let run = realm
    .eval_script(include_str!("fixtures/emitter.js"), &[], ferrijs::RunOptions::default())
    .await;
  let ours = run.result.expect("run");
  let node: serde_json::Value = serde_json::from_str(include_str!("fixtures/emitter.node.json")).expect("json");
  let (ours, node) = (ours.as_array().expect("list"), node.as_array().expect("list"));
  for (ours, node) in ours.iter().zip(node) {
    assert_eq!(ours, node);
  }
  assert_eq!(ours.len(), node.len());
}

#[tokio::test]
async fn deep_equality_looks_into_collections_and_buffers() {
  let rt = runtime().await;
  let value = run(
    r"
    import util from 'node:util';
    import assert from 'node:assert';
    const strictly = (a, b) => util.isDeepStrictEqual(a, b);
    const loosely = (a, b) => { try { assert.deepEqual(a, b); return true; } catch { return false; } };
    const cycle = () => { const one = { a: 1 }; one.self = one; return one; };
    export default {
      maps: [strictly(new Map([[1, 2]]), new Map([[1, 3]])), strictly(new Map([[{ a: 1 }, 2]]), new Map([[{ a: 1 }, 2]]))],
      sets: [strictly(new Set([1]), new Set([2])), strictly(new Set([{ a: 1 }, 1]), new Set([1, { a: 1 }]))],
      loose: [loosely(new Set([1, '2']), new Set(['1', 2])), loosely([1], ['1'])],
      bytes: [strictly(new Uint8Array([1]), new Uint8Array([2])), strictly(new Uint8Array([1]).buffer, new Uint8Array([1]).buffer)],
      errors: [strictly(new Error('a'), new Error('b')), strictly(new Error('a'), new Error('a'))],
      dates: strictly(new Date(1), new Date(2)),
      holes: strictly([, 1], [undefined, 1]),
      cycles: strictly(cycle(), cycle()),
      partial: util.isPartialDeepStrictEqual({ a: 1, b: { c: [1, 2, 3] } }, { b: { c: [1, 3] } }),
    };
    ",
    &rt,
  )
  .await;
  assert_eq!(
    value,
    serde_json::json!({
      "maps": [false, true],
      "sets": [false, true],
      "loose": [true, true],
      "bytes": [false, true],
      "errors": [false, true],
      "dates": false,
      "holes": false,
      "cycles": true,
      "partial": true,
    })
  );
}

#[tokio::test]
async fn types_are_told_by_class_and_not_by_tag() {
  let rt = runtime().await;
  let value = run(
    r"
    import { types } from 'node:util';
    const tagged = Object.defineProperty(new Uint8Array(), Symbol.toStringTag, { value: 'Date' });
    async function* both() {}
    export default [
      types.isDate({ [Symbol.toStringTag]: 'Date' }), types.isUint8Array(tagged), types.isDate(tagged),
      types.isGeneratorFunction(both), types.isAsyncFunction(both), types.isGeneratorObject(both()),
      types.isMapIterator(new Map().keys()), types.isArgumentsObject((function () { return arguments; })()),
      types.isBoxedPrimitive(Object(1n)), types.isMap(new Proxy(new Map(), {})),
    ];
    ",
    &rt,
  )
  .await;
  assert_eq!(
    value,
    serde_json::json!([false, true, false, true, true, true, true, true, true, false])
  );
}

#[tokio::test]
async fn wrappers_keep_what_they_wrap() {
  let rt = runtime().await;
  let value = run(
    r"
    import util from 'node:util';
    class Base { constructor(x) { this.x = x; } static of() { return 'of'; } }
    const Old = util.deprecate(Base, 'Base is old', 'DEP_T');
    class Next extends Old {}
    const read = Object.assign((a, done) => done(null, a), { extra: 1 });
    const promised = util.promisify(read);
    const called = util.callbackify(async function read(a) { if (a) return a; throw null; });
    const answered = (...args) => new Promise((resolve) => called(...args, (error, value) => resolve([error?.code ?? null, value ?? null])));
    export default [
      new Old(1).x, new Next(2).x, new Next(2) instanceof Old, Old.of(), Old.length,
      promised.extra, await promised(3), util.promisify(promised) === promised,
      called.name, called.length, await answered(4), await answered(0),
    ];
    ",
    &rt,
  )
  .await;
  assert_eq!(
    value,
    serde_json::json!([
      1,
      2,
      true,
      "of",
      1,
      1,
      3,
      true,
      "readCallbackified",
      2,
      [null, 4],
      ["ERR_FALSY_VALUE_REJECTION", null],
    ])
  );
}

#[tokio::test]
async fn an_expected_rejection_is_the_promises_and_not_the_callers_mistake() {
  let rt = runtime().await;
  let value = run(
    r"
    import assert from 'node:assert';
    const told = (promise) => promise.then(() => 'passed', (error) => error.code ?? error.message);
    export default [
      await told(assert.rejects(() => { throw new Error('mine'); })),
      await told(assert.rejects(() => 1)),
      await told(assert.rejects(1)),
      await told(assert.rejects(async () => { throw new Error('theirs'); })),
      await told(assert.rejects(async () => 1)),
    ];
    ",
    &rt,
  )
  .await;
  assert_eq!(
    value,
    serde_json::json!([
      "mine",
      "ERR_INVALID_RETURN_VALUE",
      "ERR_INVALID_ARG_TYPE",
      "passed",
      "ERR_ASSERTION"
    ])
  );
}
