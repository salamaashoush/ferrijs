#![allow(clippy::expect_used, clippy::unwrap_used)]
//! What a realm's `JSON` must do, checked against what Node answers: every
//! expectation is the literal output of Node 22 for the same input. The
//! engine's own `JSON` passed. Ours, which hands it what is unusual, has to.

use ferrijs::{RunOptions, Runtime};

async fn realm() -> Runtime {
  Runtime::builder().build().await.expect("runtime")
}

/// `(what, script, what Node prints)`.
const CASES: &[(&str, &str, &str)] = &[
  (
    "an undefined or function array element is null, not a hole",
    "return JSON.stringify([undefined, function () {}, 1])",
    "[null,null,1]",
  ),
  ("a hole is null", "return JSON.stringify([1, , 3])", "[1,null,3]"),
  ("negative zero serialises as zero", "return JSON.stringify(-0)", "0"),
  (
    "large numbers take ToString's exponent form",
    "return JSON.stringify(1e21)",
    "1e+21",
  ),
  (
    "boxed primitives unwrap",
    "return JSON.stringify({ a: new Number(5), b: new String('x'), c: new Boolean(true) })",
    "{\"a\":5,\"b\":\"x\",\"c\":true}",
  ),
  (
    "parse applies its reviver",
    "return JSON.stringify(JSON.parse('{\"a\":1,\"b\":2}', (k, v) => typeof v === 'number' ? v + 1 : v))",
    "{\"a\":2,\"b\":3}",
  ),
  (
    "a __proto__ key parses to an own property and does not retarget the prototype",
    "const o = JSON.parse('{\"__proto__\":{\"polluted\":1}}');
     return JSON.stringify([Object.keys(o), Object.getPrototypeOf(o) === Object.prototype, o.polluted ?? null])",
    "[[\"__proto__\"],true,null]",
  ),
  (
    "a long list of rows has each row with what is its own",
    "const rows = Array.from({ length: 200 }, (_, i) => i % 50 === 49 ? { b: i, a: 0 } : { a: i, 7: 'n', b: [{ x: i }], c: null });
     const text = JSON.stringify(rows);
     const read = JSON.parse(text);
     delete read[60].a; read[61].z = 1;
     return JSON.stringify([JSON.stringify(JSON.parse(text)) === text, Object.keys(read[59]), Object.keys(read[60]), Object.keys(read[61]), read[62].a, Object.keys(read[199])])",
    "[true,[\"7\",\"a\",\"b\",\"c\"],[\"7\",\"b\",\"c\"],[\"7\",\"a\",\"b\",\"c\",\"z\"],62,[\"b\",\"a\"]]",
  ),
  (
    "rows that name a member twice, or __proto__, are read as one is",
    "const row = '{\"a\":1,\"b\":2,\"a\":3,\"__proto__\":4}';
     const read = JSON.parse(`[${Array(100).fill(row).join()}]`);
     return JSON.stringify([read[0], read[99], Object.getPrototypeOf(read[99]) === Object.prototype, read.length])",
    "[{\"a\":3,\"b\":2,\"__proto__\":4},{\"a\":3,\"b\":2,\"__proto__\":4},true,100]",
  ),
  (
    "parse preserves negative zero",
    "return String(Object.is(JSON.parse('-0'), -0))",
    "true",
  ),
  // --- and the surface those eight sit in ----------------------------
  (
    "an array replacer keeps the named object keys",
    "return JSON.stringify({ a: 1, b: 2, c: 3 }, ['a', 'c'])",
    "{\"a\":1,\"c\":3}",
  ),
  (
    "an array replacer does not filter array elements by index",
    "return JSON.stringify({ a: [10, 20, 30] }, ['a'])",
    "{\"a\":[10,20,30]}",
  ),
  (
    "a function replacer maps every value",
    "return JSON.stringify({ a: 1, b: 2 }, (k, v) => typeof v === 'number' ? v * 10 : v)",
    "{\"a\":10,\"b\":20}",
  ),
  (
    "a null replacer with a numeric space still indents",
    "return JSON.stringify({ a: [1, 2] }, null, 2)",
    "{\n  \"a\": [\n    1,\n    2\n  ]\n}",
  ),
  (
    "space is clamped to ten",
    "return String(JSON.stringify({ a: 1 }, null, 20).length)",
    "20",
  ),
  (
    "a non-callable toJSON is a plain property, not an error",
    "return JSON.stringify({ toJSON: 'x', a: 1 })",
    "{\"toJSON\":\"x\",\"a\":1}",
  ),
  (
    "a callable toJSON replaces the value",
    "return JSON.stringify({ toJSON() { return { z: 9 }; } })",
    "{\"z\":9}",
  ),
  (
    "a Date serialises through its toJSON",
    "return JSON.stringify({ d: new Date(86400000) })",
    "{\"d\":\"1970-01-02T00:00:00.000Z\"}",
  ),
  (
    "undefined, functions and symbol keys drop out of objects",
    "return JSON.stringify({ a: undefined, f() {}, [Symbol('s')]: 1, b: 1 })",
    "{\"b\":1}",
  ),
  (
    "non-finite numbers are null",
    "return JSON.stringify({ a: NaN, b: Infinity, c: -Infinity })",
    "{\"a\":null,\"b\":null,\"c\":null}",
  ),
  (
    "control characters are escaped",
    "return JSON.stringify(String.fromCharCode(0) + String.fromCharCode(31) + String.fromCharCode(10))",
    "\"\\u0000\\u001f\\n\"",
  ),
  (
    "a lone surrogate is escaped rather than emitted",
    "return JSON.stringify('\\ud800')",
    "\"\\ud800\"",
  ),
  (
    "integer keys come before string keys, in insertion order",
    "return JSON.stringify({ b: 1, a: 2, 1: 3, 0: 4 })",
    "{\"0\":4,\"1\":3,\"b\":1,\"a\":2}",
  ),
  (
    "a surrogate pair parses to one code point",
    "return JSON.parse('\"\\\\ud83d\\\\ude00\"')",
    "\u{1F600}",
  ),
  (
    "the last duplicate key wins",
    "return JSON.stringify(JSON.parse('{\"a\":1,\"a\":2}'))",
    "{\"a\":2}",
  ),
];

/// Inputs `JSON.parse` must reject.
const REJECTED: &[&str] = &[
  "{\"a\":1,}",
  "{'a':1}",
  "NaN",
  "undefined",
  "",
  "01",
  "{\"a\":1} // trailing",
];

#[tokio::test]
async fn json_matches_node() {
  let rt = realm().await;
  let mut failures = Vec::new();
  for (what, script, expected) in CASES {
    let run = rt.eval_script(script, &[], RunOptions::default()).await;
    match run.result {
      Ok(serde_json::Value::String(got)) if got == *expected => {},
      Ok(other) => failures.push(format!("{what}\n  expected {expected:?}\n  got      {other}")),
      Err(e) => failures.push(format!("{what}\n  expected {expected:?}\n  threw    {e}")),
    }
  }
  assert!(
    failures.is_empty(),
    "JSON diverged from Node:\n\n{}",
    failures.join("\n\n")
  );
}

#[tokio::test]
async fn json_stringify_refuses_what_it_cannot_represent() {
  let rt = realm().await;
  for (what, script) in [
    ("a cycle", "const o = {}; o.self = o; return JSON.stringify(o)"),
    ("a BigInt", "return JSON.stringify({ a: 1n })"),
  ] {
    let run = rt.eval_script(script, &[], RunOptions::default()).await;
    let err = run.err().unwrap_or_else(|| panic!("{what} should have thrown"));
    assert_eq!(err.name.as_deref(), Some("TypeError"), "{what}: {err}");
  }
}

#[tokio::test]
async fn json_parse_rejects_what_is_not_json() {
  let rt = realm().await;
  for text in REJECTED {
    let script = format!("return JSON.parse({})", serde_json::Value::String((*text).to_string()));
    let run = rt.eval_script(&script, &[], RunOptions::default()).await;
    let err = run.err().unwrap_or_else(|| panic!("`{text}` should not have parsed"));
    assert_eq!(err.name.as_deref(), Some("SyntaxError"), "`{text}`: {err}");
  }
}

#[tokio::test]
async fn top_level_primitives_round_trip() {
  let rt = realm().await;
  let run = rt
    .eval_script(
      "return [JSON.stringify(1), JSON.stringify('s'), JSON.stringify(null),
               JSON.stringify(true), String(JSON.stringify(undefined))].join('|')",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    run.result.expect("run"),
    serde_json::json!("1|\"s\"|null|true|undefined")
  );
}

/// What a script can bring about on purpose ends as an error of its own, and the realm
/// goes on.
#[tokio::test]
async fn hostile_values_end_in_an_error() {
  let limits = ferrijs::Limits {
    memory: 64 << 20,
    ..ferrijs::Limits::default()
  };
  let realm = Runtime::builder().limits(limits).build().await.expect("runtime");
  let source = "
    const said = (body) => { try { return typeof body() } catch (error) { return error.name } };
    const itself = { a: [] }; itself.a.push(itself);
    let deep = []; for (let level = 0; level < 1e5; level++) deep = [deep];
    const grows = [1, 2]; grows[0] = { toJSON() { grows.length = 0; return 'gone' } };
    const throws = { get a() { throw new RangeError('no') } };
    return [said(() => JSON.stringify(itself)), said(() => JSON.stringify(deep)), said(() => JSON.parse('['.repeat(1e5))),
      said(() => JSON.parse('['.repeat(1e5) + ']'.repeat(1e5))), said(() => JSON.stringify(throws)), said(() => JSON.stringify(1n)),
      JSON.stringify(grows), JSON.stringify({ a: 1 })]";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  let expected = serde_json::json!([
    "TypeError",
    "RangeError",
    "RangeError",
    "RangeError",
    "RangeError",
    "TypeError",
    "[\"gone\",null]",
    "{\"a\":1}"
  ]);
  assert_eq!(run.result.expect("runs"), expected);

  // Sixteen billion characters out of a few objects: more than the realm may have.
  let source = "let wide = ['x'.repeat(1000)]; for (let level = 0; level < 24; level++) wide = [wide, wide];
    return JSON.stringify(wide).length";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  let error = run.result.expect_err("there is no room for it");
  assert!(error.message.contains("memory"), "{}", error.message);
}

#[tokio::test]
async fn case_is_changed_as_by_the_engine() {
  let realm = Runtime::builder().build().await.expect("a realm");
  let source = r"
    const texts = ['', 'a', 'Hello World 123 [z]`{@', 'stra\u00dfe', '\u0130i', 'O\u03a3', '\u03a3', '\ud801\udc28', '\ud800a', '\ufb01x', 'a\0b'];
    const thrown = (run) => { try { return run() } catch (error) { return error.name } };
    const { toUpperCase: up, toLowerCase: low } = String.prototype;
    return [texts.map((text) => escape(text.toUpperCase())), texts.map((text) => escape(text.toLowerCase())),
      up.call(12), low.call(new String('AB')), up.call({ toString: () => 'x' }), low.call(true), thrown(() => up.call(null)), thrown(() => low.call(Symbol())),
      [up.name, up.length, low.name, Object.keys(String.prototype).length], up.toString().includes('[native code]')];";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  let node = serde_json::json!([
    [
      "",
      "A",
      "HELLO%20WORLD%20123%20%5BZ%5D%60%7B@",
      "STRASSE",
      "%u0130I",
      "O%u03A3",
      "%u03A3",
      "%uD801%uDC00",
      "%uD800A",
      "FIX",
      "A%00B"
    ],
    [
      "",
      "a",
      "hello%20world%20123%20%5Bz%5D%60%7B@",
      "stra%DFe",
      "i%u0307i",
      "o%u03C2",
      "%u03C3",
      "%uD801%uDC28",
      "%uD800a",
      "%uFB01x",
      "a%00b"
    ],
    "12",
    "ab",
    "X",
    "true",
    "TypeError",
    "TypeError",
    ["toUpperCase", 0, "toLowerCase", 0],
    true
  ]);
  assert_eq!(run.result.expect("the script runs"), node);
}
