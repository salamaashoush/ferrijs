#![allow(clippy::expect_used, clippy::panic)]
//! `util.inspect` and `util.format`. The expected texts are Node 27's own.

use ferrijs::{RunOptions, Runtime};
use serde_json::json;

async fn eval(source: &str) -> serde_json::Value {
  let rt = Runtime::builder().build().await.expect("realm");
  let source = format!("const {{ inspect, format }} = require('util'); {source}");
  let run = rt.eval_script(&source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test]
async fn numbers_and_strings_read_as_javascript_writes_them() {
  let out = eval(
    r#"return [Infinity, 1e21, 1e-7, -0, 2n ** 70n, 'it\'s', `a'"b`, '\u0000\u007f', '\ud83d', Symbol('a b')].map((v) => inspect(v))"#,
  )
  .await;
  assert_eq!(
    out,
    json!([
      "Infinity",
      "1e+21",
      "1e-7",
      "-0",
      "1180591620717411303424n",
      "\"it's\"",
      "`a'\"b`",
      "'\\x00\\x7F'",
      "'\\ud83d'",
      "Symbol(a b)"
    ])
  );
}

#[tokio::test]
async fn objects_say_what_they_are() {
  let out = eval(
    "class Foo { a = 1 } class Bar extends Foo {}
     return [new Foo(), Bar, class {}, Map, async () => {}, Object.create(null), new Map([['a', { b: 1 }]]), new Set([1]),
       Buffer.from('ab'), new Uint8Array(2), new Date(0), Object.assign(/x/g, { p: 1 }), new String('abc'),
       new Proxy({ a: 1 }, {}), Promise.resolve(4), new URLSearchParams('a=1'), new (class A { get [Symbol.toStringTag]() { return 'T' } })()]
       .map((v) => inspect(v))",
  )
  .await;
  assert_eq!(
    out,
    json!([
      "Foo { a: 1 }",
      "[class Bar extends Foo]",
      "[class (anonymous)]",
      "[Function: Map]",
      "[AsyncFunction (anonymous)]",
      "[Object: null prototype] {}",
      "Map(1) { 'a' => { b: 1 } }",
      "Set(1) { 1 }",
      "<Buffer 61 62>",
      "Uint8Array(2) [ 0, 0 ]",
      "1970-01-01T00:00:00.000Z",
      "/x/g { p: 1 }",
      "[String: 'abc']",
      "Proxy({ a: 1 })",
      "Promise { 4 }",
      "URLSearchParams { 'a' => '1' }",
      "A [T] {}"
    ])
  );
}

#[tokio::test]
async fn properties_show_without_being_called() {
  let out = eval(
    "let called = 0; const seen = { get a() { called++; return 1 }, set b(x) {}, 'c-d': 1, [Symbol('s')]: 2 };
     return [inspect(seen), called, inspect([1, , 3]), inspect(Object.assign([1], { x: 2 })), inspect({ get a() { return 1 } }, { getters: true }),
       inspect(Object.defineProperty({}, 'h', { value: 1 }), { showHidden: true })]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      "{ a: [Getter], b: [Setter], 'c-d': 1, Symbol(s): 2 }",
      0,
      "[ 1, <1 empty item>, 3 ]",
      "[ 1, x: 2 ]",
      "{ a: [Getter: 1] }",
      "{ [h]: 1 }"
    ])
  );
}

#[tokio::test]
async fn what_contains_itself_is_named_once() {
  let out = eval("const o = { a: 1, in: {} }; o.self = o; o.in.up = o.in; return inspect(o)").await;
  assert_eq!(
    out,
    json!("<ref *2> {\n  a: 1,\n  in: <ref *1> { up: [Circular *1] },\n  self: [Circular *2]\n}")
  );
}

#[tokio::test]
async fn long_and_deep_values_take_more_lines() {
  let out = eval(
    "return [inspect({ a: 'x'.repeat(60), b: 1 }), inspect(Array.from({ length: 12 }, (_, i) => i * 50)),
       inspect({ a: { b: { c: { d: 1 } } } }), inspect({ a: { b: { c: 1 } } }, { compact: false, depth: 0 }),
       inspect({ b: 1, a: [3, 1] }, { sorted: true }), inspect([1, 2, 3], { maxArrayLength: 1 }), inspect('abcdef', { maxStringLength: 2 })]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      format!("{{\n  a: '{}',\n  b: 1\n}}", "x".repeat(60)),
      "[\n    0,  50, 100, 150,\n  200, 250, 300, 350,\n  400, 450, 500, 550\n]",
      "{ a: { b: { c: [Object] } } }",
      "{\n  a: [Object]\n}",
      "{ a: [ 3, 1 ], b: 1 }",
      "[ 1, ... 2 more items ]",
      "'ab'... 4 more characters"
    ])
  );
}

#[tokio::test]
async fn a_class_may_draw_itself() {
  let out = eval(
    "const shape = { [inspect.custom](depth, options, again) { return [depth, options.stylize('x', 'number'), again === inspect] } };
     return [inspect(shape), inspect({ in: { [inspect.custom]: () => 'two\\nlines' } }), inspect({ [inspect.custom]: (_, o) => o.stylize('x', 'number') }, { colors: true }) === '\\x1b[33mx\\x1b[39m\']",
  )
  .await;
  assert_eq!(out, json!(["[ 2, 'x', true ]", "{\n  in: two\n  lines\n}", true]));
}

#[tokio::test]
async fn errors_show_their_title_stack_and_cause() {
  let out = eval(
    "class ValidationError extends Error {} const e = new ValidationError('bad', { cause: 'why' }); const lines = inspect(e).split('\\n');
     const bare = new Error('gone'); bare.stack = ''; return [lines[0], lines[1].startsWith('    at '), lines.at(-2), inspect(bare)]",
  )
  .await;
  assert_eq!(
    out,
    json!(["ValidationError: bad", true, "  [cause]: 'why'", "[Error: gone]"])
  );
}

#[tokio::test]
async fn format_converts_as_node_does() {
  let out = eval(
    "const loop = {}; loop.loop = loop;
     return [format('%s|%s|%s', { a: { b: 1 } }, { toString: () => 'own' }, () => 1), format('%d %i %f %j', '4', '5.9', '1.5x', loop),
       format('%% %s'), format('%%', 1), format('a', { b: 1 }), format('\\x1b[31m%s', 'red')]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      "{ a: [Object] }|own|() => 1",
      "4 5 1.5 [Circular]",
      "%% %s",
      "% 1",
      "a { b: 1 }",
      "\u{1b}[31mred"
    ])
  );
}

#[tokio::test]
async fn a_value_without_end_is_cut_short() {
  let out = eval(
    "let deep = {}; for (let i = 0; i < 100000; i++) deep = { deep }; const wide = Array.from({ length: 90 }, () => 1);
     let grown = wide; for (let i = 0; i < 12; i++) grown = Array(90).fill(grown);
     return [inspect(deep, { depth: null }).includes('[Object]'), inspect(grown, { depth: null }).length < 1e8]",
  )
  .await;
  assert_eq!(out, json!([true, true]));
}

/// What inherits from `Error` is shown as one, also where the engine has it for
/// an ordinary object.
#[tokio::test]
async fn a_dom_exception_is_shown_as_the_error_it_is() {
  let realm = ferrijs::Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_script(
      "const { inspect } = require('util'); const first = (value) => inspect(value).split('\\n')[0];
       const written = Object.assign(Object.create(Error.prototype), { stack: 'written\\n    at one' });
       return [first(new DOMException('gone', 'AbortError')), first(new DOMException('gone')),
         inspect({ e: new DOMException('gone', 'Own') }).includes('e: Own: gone'), inspect(Object.create(Error.prototype)),
         inspect(written), inspect(new (class A { x = 1 })())]",
      &[],
      ferrijs::RunOptions::default(),
    )
    .await;
  let expected = serde_json::json!([
    "DOMException [AbortError]: gone",
    "DOMException [Error]: gone",
    true,
    "[Error]",
    "written\n    at one",
    "A { x: 1 }"
  ]);
  assert_eq!(run.result.expect("run"), expected);
}
