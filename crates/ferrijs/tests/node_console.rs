#![allow(clippy::expect_used)]
//! `console.Console` and `console.table`, held to what Node 27 writes.

use ferrijs::{RunOptions, Runtime};
use serde_json::{Value, json};

async fn eval(source: &str) -> Value {
  let realm = Runtime::builder().build().await.expect("a realm");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test]
async fn a_script_makes_a_console_over_its_streams() {
  let source = r"
    const { Console } = require('console'), { Writable } = require('stream');
    const sink = () => { const lines = [], stream = new Writable({ write(data, _, done) { lines.push(String(data)); done() } }); stream.lines = lines; return stream };
    const said = (body) => { try { return typeof body() } catch (error) { return [error.name, error.code ?? null, error.message] } };
    const out = sink(), errors = sink(), own = new Console(out, errors);
    own.log('a %d', 1, { b: 2 }); own.info('i'); own.debug('d'); own.warn('w'); own.error('e');
    own.group('g'); own.log('in\nside'); own.groupEnd(); own.count(); own.count('x'); own.countReset('x'); own.count(['x']);
    own.assert(false, 'no'); own.assert(true); own.dir({ a: { b: 1 } }); own.table([{ a: 1 }]); own.log('\x1b[31mred\x1b[0m');
    const { log } = own; log('free');
    class Mine extends Console { log(...args) { super.log('mine', ...args) } }
    const other = sink(); new Mine(other).log(1); const wide = sink(), indented = Console({ stdout: wide, groupIndentation: 4, colorMode: true });
    indented.group(); indented.error({ a: 1 });
    return [out.lines, errors.lines, other.lines, wide.lines, own instanceof Console, console instanceof Console, ({}) instanceof Console,
      console.Console === Console, Object.keys(own), String(own), console.log.name]";
  assert_eq!(
    eval(source).await,
    json!([
      [
        "a 1 { b: 2 }\n",
        "i\n",
        "d\n",
        "g\n",
        "  in\n  side\n",
        "default: 1\n",
        "x: 1\n",
        "x: 1\n",
        "{ a: { b: 1 } }\n",
        "┌─────────┬───┐\n│ (index) │ a │\n├─────────┼───┤\n│ 0       │ 1 │\n└─────────┴───┘\n",
        "\u{1b}[31mred\u{1b}[0m\n",
        "free\n"
      ],
      ["w\n", "e\n", "Assertion failed: no\n"],
      ["mine 1\n"],
      ["    { a: \u{1b}[33m1\u{1b}[39m }\n"],
      true,
      true,
      false,
      true,
      [
        "log",
        "info",
        "debug",
        "warn",
        "error",
        "dir",
        "time",
        "timeEnd",
        "timeLog",
        "trace",
        "assert",
        "clear",
        "count",
        "countReset",
        "group",
        "groupEnd",
        "table",
        "dirxml",
        "groupCollapsed"
      ],
      "[object console]",
      "log"
    ])
  );
}

#[tokio::test]
async fn a_console_says_what_is_wrong_with_its_options() {
  let source = r"
    const { Console } = require('console'), { Writable } = require('stream');
    const sink = () => { const lines = [], stream = new Writable({ write(data, _, done) { lines.push(String(data)); done() } }); stream.lines = lines; return stream };
    const said = (body) => { try { return typeof body() } catch (error) { return [error.name, error.code ?? null, error.message] } };
    const full = new Writable({ write(data, _, done) { done(new Error('full')) } }), own = new Console(full); own.log(1); own.log(2);
    const throws = new Writable({ write() { throw new Error('sync') } }); new Console(throws).log(1);
    await new Promise((go) => setTimeout(go, 5));
    return [said(() => new Console()), said(() => new Console({ stdout: sink(), stderr: 1 })), said(() => new Console({ stdout: sink(), colorMode: 'x' })),
      said(() => new Console({ stdout: sink(), groupIndentation: -1 })), said(() => new Console({ stdout: sink(), groupIndentation: 'a' })),
      said(() => new Console({ stdout: sink(), inspectOptions: 1 })), said(() => new Console({ stdout: throws, ignoreErrors: false }).log(1)),
      said(() => console.table([], false))]";
  assert_eq!(
    eval(source).await,
    json!([
      [
        "TypeError",
        "ERR_CONSOLE_WRITABLE_STREAM",
        "Console expects a writable stream instance for stdout"
      ],
      [
        "TypeError",
        "ERR_CONSOLE_WRITABLE_STREAM",
        "Console expects a writable stream instance for stderr"
      ],
      [
        "TypeError",
        "ERR_INVALID_ARG_VALUE",
        "The argument 'colorMode' must be one of: 'auto', true, false. Received 'x'"
      ],
      [
        "RangeError",
        "ERR_OUT_OF_RANGE",
        "The value of \"groupIndentation\" is out of range. It must be >= 0 && <= 1000. Received -1"
      ],
      [
        "TypeError",
        "ERR_INVALID_ARG_TYPE",
        "The \"groupIndentation\" argument must be of type number. Received type string ('a')"
      ],
      [
        "TypeError",
        "ERR_INVALID_ARG_TYPE",
        "The \"options.inspectOptions\" property must be of type object. Received type number (1)"
      ],
      "undefined",
      [
        "TypeError",
        "ERR_INVALID_ARG_TYPE",
        "The \"properties\" argument must be an instance of Array. Received type boolean (false)"
      ]
    ])
  );
}

#[tokio::test]
async fn a_table_shows_what_node_does() {
  let source = r"
    const { Console } = require('console'), { Writable } = require('stream');
    const sink = () => { const lines = [], stream = new Writable({ write(data, _, done) { lines.push(String(data)); done() } }); stream.lines = lines; return stream };
    const said = (body) => { try { return typeof body() } catch (error) { return [error.name, error.code ?? null, error.message] } };
    const out = sink(), own = new Console(out);
    own.table(new Map([['a', 1], [2, [3]]])); own.table(new Set([1, { a: 2 }])); own.table({ x: [1, 2], y: { a: 1 }, z: 3 }, ['a', 'q']);
    own.table([[1, 2], [3]]); own.table([{ a: '\u00e9', b: '\u4e2d\u6587' }, 5]); own.table([{ a: { b: { c: 1 } } }]); own.table([]); own.table('x');
    return out.lines";
  assert_eq!(
    eval(source).await,
    json!([
      "┌───────────────────┬─────┬────────┐\n│ (iteration index) │ Key │ Values │\n├───────────────────┼─────┼────────┤\n│ 0                 │ 'a' │ 1      │\n│ 1                 │ 2   │ [ 3 ]  │\n└───────────────────┴─────┴────────┘\n",
      "┌───────────────────┬──────────┐\n│ (iteration index) │ Values   │\n├───────────────────┼──────────┤\n│ 0                 │ 1        │\n│ 1                 │ { a: 2 } │\n└───────────────────┴──────────┘\n",
      "┌─────────┬───┬───┐\n│ (index) │ a │ q │\n├─────────┼───┼───┤\n│ x       │   │   │\n│ y       │ 1 │   │\n│ z       │   │   │\n└─────────┴───┴───┘\n",
      "┌─────────┬───┬───┐\n│ (index) │ 0 │ 1 │\n├─────────┼───┼───┤\n│ 0       │ 1 │ 2 │\n│ 1       │ 3 │   │\n└─────────┴───┴───┘\n",
      "┌─────────┬─────┬────────┬────────┐\n│ (index) │ a   │ b      │ Values │\n├─────────┼─────┼────────┼────────┤\n│ 0       │ 'é' │ '中文' │        │\n│ 1       │     │        │ 5      │\n└─────────┴─────┴────────┴────────┘\n",
      "┌─────────┬─────────────────┐\n│ (index) │ a               │\n├─────────┼─────────────────┤\n│ 0       │ { b: [Object] } │\n└─────────┴─────────────────┘\n",
      "┌─────────┐\n│ (index) │\n├─────────┤\n└─────────┘\n",
      "x\n"
    ])
  );
}

#[tokio::test]
async fn a_script_reads_what_it_logs_by_the_write_it_puts_in_place() {
  let realm = Runtime::builder().build().await.expect("a realm");
  let source = "const { stdout, stderr } = process; const [out, err] = [stdout.write, stderr.write]; const seen = [];
    stdout.write = function (text) { seen.push([this === stdout, text]); return true };
    stderr.write = (text) => { seen.push(text); return true };
    console.group('g'); console.log('a\\nb'); console.groupEnd(); console.count('k'); console.warn('w'); console.assert(false, 'x');
    stdout.write = () => { throw new Error('ignored') }; console.log('lost');
    stdout.write = out; stderr.write = err; console.log('told');
    return [seen, stdout.write === out];";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  let told: Vec<_> = run.console.iter().map(|entry| entry.message.as_str()).collect();
  assert_eq!(told, ["told"]);
  let expected = serde_json::json!([
    [
      [true, "g\n"],
      [true, "  a\n  b\n"],
      [true, "k: 1\n"],
      "w\n",
      "Assertion failed: x\n"
    ],
    true
  ]);
  assert_eq!(run.result.expect("the script runs"), expected);
}
