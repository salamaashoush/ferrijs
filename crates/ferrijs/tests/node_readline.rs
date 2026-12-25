#![allow(clippy::expect_used)]
//! `node:readline`, held to what Node 27 answers to the same scripts.

use ferrijs::{Permissions, RunOptions, Runtime};
use serde_json::{Value, json};

async fn eval(source: &str) -> Value {
  let realm = Runtime::builder()
    .permissions(Permissions::all())
    .build()
    .await
    .expect("a realm");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test]
async fn lines_are_cut_as_in_node() {
  let source = r"
    const readline = require('readline'), { Readable } = require('stream');
    const lines = async (...chunks) => {
      const all = [];
      for await (const line of readline.createInterface({ input: Readable.from(chunks), crlfDelay: Infinity })) all.push(line);
      return all;
    };
    return [await lines('a\r', '\nb\u2028c\r\rd', 'e'), await lines(Buffer.from([0xe2, 0x98]), Buffer.from([0x83, 10, 0xff, 10])),
      await lines(), await lines('\n\n'), (await lines('x\n'.repeat(5000))).length]";
  let expected = json!([["a", "b", "c", "", "de"], ["\u{2603}", "\u{fffd}"], [], ["", ""], 5000]);
  assert_eq!(eval(source).await, expected);
}

#[tokio::test]
async fn questions_are_asked_and_taken_back() {
  let source = r"
    const readline = require('readline'), { PassThrough } = require('stream');
    const input = new PassThrough(), output = new PassThrough(); let shown = '';
    output.on('data', (data) => shown += data);
    const rl = require('readline/promises').createInterface({ input, output });
    const answer = rl.question('name? '); input.write('acme\n');
    const seen = [await answer];
    const control = new AbortController(), refused = rl.question('again? ', { signal: control.signal });
    control.abort('why');
    seen.push(await refused.catch((error) => [error.name, error.code, error.cause]), shown);
    rl.close();
    try { rl.pause() } catch (error) { seen.push([error.code, error.message]) }
    seen.push(await rl.question('x').catch((error) => error.code));
    const old = readline.createInterface(input, output);
    const promised = require('util').promisify(old.question).call(old, 'p? '); input.write('ok\n');
    seen.push(await promised, old.getPrompt(), old instanceof require('events'));
    let closed = 0; old.on('close', () => closed++); input.end('last'); old.on('line', (line) => seen.push(line));
    await new Promise((go) => old.on('close', go)); old.close();
    return [...seen, closed]";
  let expected = json!([
    "acme",
    ["AbortError", "ABORT_ERR", "why"],
    "name? again? \r\n",
    ["ERR_USE_AFTER_CLOSE", "readline was closed"],
    "ERR_USE_AFTER_CLOSE",
    "ok",
    "> ",
    true,
    "last",
    1
  ]);
  assert_eq!(eval(source).await, expected);
}

#[tokio::test]
async fn the_cursor_is_moved() {
  let source = r"
    const { cursorTo, moveCursor, clearLine, clearScreenDown } = require('readline'), { Readline } = require('readline/promises');
    let out = ''; const stream = new (require('stream').Writable)({ write(data, _, done) { out += data; done() } });
    const said = (body) => { try { body(); return 'nothing' } catch (error) { return error.code } };
    cursorTo(stream, 1, 2); cursorTo(stream, 3); moveCursor(stream, -1, 2); moveCursor(stream, 0, 0); clearLine(stream, -1); clearScreenDown(stream);
    const plain = JSON.stringify(out); out = '';
    const later = new Readline(stream); later.clearLine(0).cursorTo(0, 0); const before = out; await later.commit();
    return [plain, before, JSON.stringify(out), said(() => cursorTo(stream, undefined, 1)), said(() => cursorTo(stream, NaN)),
      said(() => new Readline({})), said(() => later.clearLine(2))]";
  let expected = json!([
    r#""\u001b[3;2H\u001b[4G\u001b[1D\u001b[2B\u001b[1K\u001b[0J""#,
    "",
    r#""\u001b[2K\u001b[1;1H""#,
    "ERR_INVALID_CURSOR_POS",
    "ERR_INVALID_ARG_VALUE",
    "ERR_INVALID_ARG_TYPE",
    "ERR_OUT_OF_RANGE"
  ]);
  assert_eq!(eval(source).await, expected);
}
