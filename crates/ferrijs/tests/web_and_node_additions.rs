#![allow(clippy::expect_used, clippy::unwrap_used)]
//! `URLPattern`, `MessageChannel` and its events, `reportError`, and the
//! small Node modules: `querystring`, `stream/consumers`, `util/types`,
//! `console` and `constants`.

use std::process::Command;

use ferrijs::{Permissions, RunOptions, Runtime};
use serde_json::{Value, json};

async fn eval(source: &str, args: &[Value]) -> Result<Value, String> {
  let rt = Runtime::builder()
    .permissions(Permissions::none())
    .build()
    .await
    .expect("runtime");
  rt.eval_script(source, args, RunOptions::default())
    .await
    .result
    .map_err(|error| error.message)
}

/// What `node` answers for the same body, when there is a `node` to ask.
fn node(source: &str) -> Option<Value> {
  let script = format!("(async () => {{ {source} }})().then((v) => process.stdout.write(JSON.stringify(v)))");
  let out = Command::new("node").args(["-e", &script]).output().ok()?;
  assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
  Some(serde_json::from_slice(&out.stdout).expect("node's answer"))
}

async fn assert_matches_node(source: &str) -> Value {
  let ours = eval(source, &[]).await.expect("script");
  if let Some(theirs) = node(source) {
    assert_eq!(ours, theirs);
  }
  ours
}

/// The Web Platform Tests' own data (`urlpattern/resources/`, BSD-3-Clause),
/// as the `urlpattern` crate carries it, under the comparison its
/// `urlpattern.js` makes.
#[tokio::test]
async fn url_pattern_passes_the_web_platform_tests() {
  let cases: Value = serde_json::from_str(include_str!("fixtures/urlpattern_wpt.json")).expect("test data");
  let out = eval(
    r#"
      const NAMES = ["protocol", "username", "password", "hostname", "port", "pathname", "search", "hash"];
      const EARLIER = {
        protocol: [],
        hostname: ["protocol"],
        port: ["protocol", "hostname"],
        username: [],
        password: [],
        pathname: ["protocol", "hostname", "port"],
        search: ["protocol", "hostname", "port", "pathname"],
        hash: ["protocol", "hostname", "port", "pathname", "search"],
      };
      const failures = [];
      let ran = 0;
      for (const [index, entry] of args[0].entries()) {
        if (entry.skip) continue;
        ran += 1;
        const fail = (what) => failures.push(`#${index} ${JSON.stringify(entry.pattern)}: ${what}`);
        let pattern;
        try {
          pattern = new URLPattern(...entry.pattern);
        } catch (error) {
          if (entry.expected_obj !== "error") fail(`threw ${error}`);
          else if (!(error instanceof TypeError)) fail(`threw a ${error.name}`);
          continue;
        }
        if (entry.expected_obj === "error") { fail("did not throw"); continue; }

        const init = entry.pattern[0];
        for (const name of NAMES) {
          let expected = entry.expected_obj?.[name];
          if (expected === undefined) {
            let base = null;
            if (typeof init === "object" && init.baseURL) base = new URL(init.baseURL);
            else if (typeof entry.pattern[1] === "string") base = new URL(entry.pattern[1]);
            if (entry.exactly_empty_components?.includes(name)) expected = "";
            else if (typeof init === "object" && init[name]) expected = init[name];
            else if (typeof init === "object" && EARLIER[name].some((other) => other in init)) expected = "*";
            else if (base && name !== "username" && name !== "password") {
              expected = base[name];
              if (name === "protocol") expected = expected.slice(0, -1);
              else if (name === "search" || name === "hash") expected = expected.slice(1);
            } else expected = "*";
          }
          if (pattern[name] !== expected) fail(`${name} is '${pattern[name]}', not '${expected}'`);
        }

        if (entry.expected_match === "error") {
          for (const method of ["test", "exec"]) {
            try { pattern[method](...entry.inputs); fail(`${method} did not throw`); }
            catch (error) { if (!(error instanceof TypeError)) fail(`${method} threw ${error}`); }
          }
          continue;
        }
        const matches = Boolean(entry.expected_match);
        if (pattern.test(...entry.inputs) !== matches) fail(`test(${JSON.stringify(entry.inputs)}) is not ${matches}`);
        const result = pattern.exec(...entry.inputs);
        if (!matches) { if (result !== null) fail("exec matched"); continue; }
        if (result === null) { fail("exec did not match"); continue; }
        const inputs = entry.expected_match.inputs ?? entry.inputs;
        const canonical = (list) =>
          JSON.stringify(list.map((v) => (typeof v === "string" ? v : Object.entries(v).sort())));
        if (canonical(result.inputs) !== canonical(inputs)) fail(`inputs ${JSON.stringify(result.inputs)}`);
        for (const name of NAMES) {
          let expected = entry.expected_match[name];
          if (!expected) {
            expected = { input: "", groups: {} };
            if (!entry.exactly_empty_components?.includes(name)) expected.groups["0"] = "";
          }
          const flat = ({ input, groups }) =>
            JSON.stringify([input, Object.entries(groups).map(([k, v]) => [k, v ?? null]).sort()]);
          if (flat(result[name]) !== flat(expected)) fail(`${name} matched ${flat(result[name])}, not ${flat(expected)}`);
        }
      }
      return { ran, failures };
    "#,
    &[cases],
  )
  .await
  .expect("script");
  assert_eq!(out["failures"], json!([]));
  assert!(out["ran"].as_u64() > Some(300), "{}", out["ran"]);
}

/// The crate's own matcher is not an `ECMAScript` one; the realm's is.
#[tokio::test]
async fn url_pattern_groups_are_the_realms_regular_expressions() {
  let out = eval(
    r#"
      const p = new URLPattern({ pathname: "/:id((?!0)\\d+)" });
      let bad;
      try { new URLPattern({ pathname: "/([)" }); } catch (e) { bad = e instanceof TypeError; }
      return [p.test({ pathname: "/12" }), p.test({ pathname: "/01" }), p.hasRegExpGroups, bad,
        new URLPattern({ pathname: "/a" }, { ignoreCase: true }).test({ pathname: "/A" })];
    "#,
    &[],
  )
  .await
  .expect("script");
  assert_eq!(out, json!([true, false, true, true, true]));
}

#[tokio::test]
async fn messages_cross_a_channel_in_order_as_tasks_of_their_own() {
  let out = eval(
    r#"
      const { port1, port2 } = new MessageChannel();
      const log = [];
      const sent = { nested: [1, 2] };
      port1.postMessage(sent);
      port1.postMessage("second");
      const done = new Promise((resolve) => {
        port2.onmessage = (event) => {
          log.push([event.constructor.name, event.data, event.data !== sent]);
          queueMicrotask(() => log.push("microtask"));
          if (event.data === "second") resolve();
        };
      });
      log.push("sync");
      await done;
      await null;
      const buffer = new ArrayBuffer(8);
      const moved = new Promise((resolve) => port1.addEventListener("message", (e) => resolve(e.data.byteLength)));
      port1.start();
      port2.postMessage(buffer, [buffer]);
      const got = [await moved, buffer.byteLength];
      const errors = [];
      for (const attempt of [
        () => port1.postMessage(() => {}),
        () => port2.postMessage(port2, [port2]),
        () => port1.postMessage(1, [new ArrayBuffer(0), buffer]),
        () => new MessagePort(),
        () => port1.postMessage(),
      ]) {
        try { attempt(); errors.push(null); } catch (e) { errors.push(e.name); }
      }
      const closed = new Promise((resolve) => { port2.onclose = () => resolve("closed"); });
      port1.close();
      port1.postMessage("dropped");
      return { log, got, errors, closed: await closed, tag: String(port1) };
    "#,
    &[],
  )
  .await
  .expect("script");
  assert_eq!(
    out,
    json!({
      "log": ["sync", ["MessageEvent", { "nested": [1, 2] }, true], "microtask", ["MessageEvent", "second", true], "microtask"],
      "got": [8, 0],
      "errors": ["DataCloneError", "DataCloneError", "DataCloneError", "TypeError", "TypeError"],
      "closed": "closed",
      "tag": "[object MessagePort]",
    })
  );
}

#[tokio::test]
async fn events_carry_their_init_and_dispatch_as_events() {
  let out = eval(
    r#"
      const error = new RangeError("r");
      const e = new ErrorEvent("error", { message: "m", filename: "f.js", lineno: 3, colno: 4, error, cancelable: true });
      const promise = Promise.resolve();
      const p = new PromiseRejectionEvent("unhandledrejection", { promise, reason: 7 });
      let missing;
      try { new PromiseRejectionEvent("x"); } catch (err) { missing = err.name; }
      const target = new EventTarget();
      let seen;
      target.addEventListener("error", (event) => { seen = event === e && event instanceof Event; });
      target.dispatchEvent(e);
      const m = new MessageEvent("message");
      return [e.message, e.filename, e.lineno, e.colno, e.error === error, e.cancelable, e.type, seen,
        p.promise === promise, p.reason, missing, m.data, m.origin, m.ports.length];
    "#,
    &[],
  )
  .await
  .expect("script");
  assert_eq!(
    out,
    json!([
      "m",
      "f.js",
      3,
      4,
      true,
      true,
      "error",
      true,
      true,
      7,
      "TypeError",
      null,
      "",
      0
    ])
  );
}

#[tokio::test]
async fn report_error_fails_the_run_as_an_uncaught_throw_does() {
  let error = eval("reportError(new TypeError('reported')); return 1", &[])
    .await
    .expect_err("the run fails");
  assert!(error.contains("reported"), "{error}");
}

#[tokio::test]
async fn querystring_matches_node() {
  assert_matches_node(
    r#"
      const qs = require("node:querystring");
      const plain = (o) => Object.entries(o);
      const texts = ["", "a=1", "a=1&a=2&a=3", "a", "=", "=b", "a=", "&&a=1&&", "a=b=c", "a+b=c+d", "%41=%zz", "%E4%BD%A0=x",
        "a=%E4%BD", "a=1;b=2", "__proto__=1", "a[]=1&a[]=2", "%", "+", "a=%2B+", "x=%F0%9F%98%80", "%c3%a9=%e9"];
      const objects = [{}, null, "text", { a: 1, b: "x y", c: true, d: null, e: undefined, f: NaN, g: 10n, h: [1, "2", null] },
        { empty: [], after: 1 }, { "k&": "v=", "é": "ü!'()*-._~" }, { n: {}, i: Infinity }];
      const throws = (f) => { try { return f(); } catch (e) { return e.name; } };
      return {
        parsed: texts.map((t) => plain(qs.parse(t))),
        custom: plain(qs.parse("a:1;b:2", ";", ":")),
        long: plain(qs.parse("a::1;;b::2", ";;", "::")),
        limited: plain(qs.parse("a=1&b=2&c=3", null, null, { maxKeys: 2 })),
        unlimited: qs.parse(Array.from({ length: 1500 }, (_, i) => `k${i}=1`).join("&"), null, null, { maxKeys: 0 }).k1499,
        capped: Object.keys(qs.parse(Array.from({ length: 1500 }, (_, i) => `k${i}=1`).join("&"))).length,
        decoder: plain(qs.parse("a=b+c%20d", null, null, { decodeURIComponent: (s) => `<${s}>` })),
        throwing: plain(qs.parse("a=%41+b", null, null, { decodeURIComponent: () => { throw new Error(); } })),
        nullProto: Object.getPrototypeOf(qs.parse("a=1")) === null,
        written: objects.map((o) => qs.stringify(o)),
        separated: qs.stringify({ a: [1, 2], b: 3 }, ";", ":"),
        encoder: qs.stringify({ a: "b c" }, null, null, { encodeURIComponent: (s) => `[${s}]` }),
        escaped: [qs.escape("a b&"), qs.escape({}), qs.escape(5), throws(() => qs.escape("\ud800"))],
        unescaped: [qs.unescape("a%20b"), qs.unescape("%zz%41"), qs.unescapeBuffer("a%20%zz").toString()],
        aliases: [qs.encode === qs.stringify, qs.decode === qs.parse],
      };
    "#,
  )
  .await;
}

#[tokio::test]
async fn util_types_match_node() {
  assert_matches_node(
    r#"
      const types = require("node:util/types");
      const values = {
        date: new Date(0), regexp: /a/, map: new Map(), set: new Set(), u8: new Uint8Array(1), f64: new Float64Array(1),
        view: new DataView(new ArrayBuffer(1)), buffer: new ArrayBuffer(1), promise: Promise.resolve(), error: new Error(),
        boxedNumber: Object(1), boxedString: Object("s"), boxedBool: Object(true), boxedSymbol: Object(Symbol()),
        boxedBigInt: Object(1n), number: 1, string: "s", symbol: Symbol(), nil: null, plain: {}, array: [],
        mapIterator: new Map().keys(), setIterator: new Set().values(), asyncFn: async () => {}, generator: (function* () {})(),
      };
      const names = Object.keys(types).filter((n) => /^is/.test(n) && !/Proxy|External|KeyObject|CryptoKey/.test(n)).sort();
      return Object.fromEntries(names.map((n) => [n, Object.keys(values).filter((v) => types[n](values[v]))]));
    "#,
  )
  .await;
}

#[tokio::test]
async fn stream_consumers_read_node_and_web_streams() {
  let out = assert_matches_node(
    r#"
      const c = require("node:stream/consumers");
      const { Readable } = require("node:stream");
      const encoder = new TextEncoder();
      const web = (...chunks) => new ReadableStream({ start(k) { chunks.forEach((x) => k.enqueue(encoder.encode(x))); k.close(); } });
      const bytes = encoder.encode("né");
      const split = () => Readable.from([bytes.slice(0, 2), bytes.slice(2)]);
      const blob = await c.blob(web("a", "b"));
      return {
        text: await c.text(split()),
        web: await c.text(web("x", "y")),
        strings: await c.text(Readable.from(["a", "b"])),
        json: await c.json(web('{"a":', "1}")),
        buffer: [Buffer.isBuffer(await c.buffer(split())), (await c.buffer(split())).toString("hex")],
        arrayBuffer: (await c.arrayBuffer(web("abc"))).byteLength,
        blob: [blob.size, await blob.text()],
        bad: await c.json(web("{")).catch((e) => e.name),
      };
    "#,
  )
  .await;
  assert_eq!(out["text"], "né");
}

#[tokio::test]
async fn console_and_constants_are_the_realms_own() {
  let out = eval(
    r#"
      const constants = require("constants");
      const os = require("os");
      const { log } = await import("node:console");
      return [require("console") === console, log === console.log, constants.SIGTERM === os.constants.signals.SIGTERM,
        constants.ENOENT === os.constants.errno.ENOENT, constants.R_OK === 4,
        (await import("node:constants")).default.SIGTERM === constants.SIGTERM];
    "#,
    &[],
  )
  .await
  .expect("script");
  assert_eq!(out, json!([true, true, true, true, true, true]));
}

#[tokio::test]
async fn timers_fire_in_order_with_microtasks_between_them() {
  let out = eval(
    r#"
      const log = [];
      for (const n of [1, 2, 3]) setTimeout(() => { log.push(`t${n}`); queueMicrotask(() => log.push(`m${n}`)); }, 0);
      await new Promise((resolve) => setTimeout(resolve, 5));
      for (const n of [4, 5, 6]) setTimeout(() => { log.push(`t${n}`); }, 2);
      await new Promise((resolve) => setTimeout(resolve, 10));

      // Both due before either runs; the first clears the second.
      let second;
      setTimeout(() => { log.push("clears"); clearTimeout(second); }, 1);
      second = setTimeout(() => log.push("cleared"), 1);
      const until = Date.now() + 5;
      while (Date.now() < until);
      // Due at once, but set after two that already are.
      setTimeout(() => log.push("late"), 0);
      await new Promise((resolve) => setTimeout(resolve, 10));

      let ticks = 0;
      await new Promise((resolve) => {
        const interval = setInterval(() => { if (++ticks === 3) { clearInterval(interval); resolve(); } }, 1);
      });
      const many = [];
      await new Promise((resolve) => {
        for (let i = 0; i < 2000; i++) setTimeout(() => many.push(i), 0);
        setTimeout(resolve, 0);
      });
      return { log, ticks, sorted: many.length === 2000 && many.every((n, i) => n === i) };
    "#,
    &[],
  )
  .await
  .expect("script");
  assert_eq!(
    out,
    json!({
      "log": ["t1", "m1", "t2", "m2", "t3", "m3", "t4", "t5", "t6", "clears", "late"],
      "ticks": 3,
      "sorted": true,
    })
  );
}

#[tokio::test]
async fn assertions_and_promisify_match_node() {
  assert_matches_node(
    r#"
      const assert = require("node:assert");
      const { promisify } = require("node:util");
      const passes = (f) => { try { f(); return true; } catch { return false; } };
      const big = () => BigInt("1081160290208438010");
      const settle = (...args) => promisify((callback) => callback(...args))().then((v) => ["ok", v ?? null], (e) => ["error", String(e)]);
      return {
        bigint: passes(() => assert.strictEqual(big(), big())),
        deepBigint: passes(() => assert.deepStrictEqual({ a: [big()] }, { a: [big()] })),
        otherBigint: passes(() => assert.strictEqual(big(), big() + 1n)),
        named: passes(() => assert.throws(() => { throw new RangeError("low"); }, /^RangeError: low$/)),
        message: passes(() => assert.throws(() => { throw new RangeError("low"); }, /^low$/)),
        settled: [await settle(), await settle(null, 1), await settle(new Error("e")), await settle(undefined), await settle(0, 2)],
      };
    "#,
  )
  .await;
}

#[tokio::test]
async fn immediates_yield_to_timers_and_can_be_cleared() {
  let out = eval(
    r#"
      const order = [];
      setImmediate(() => order.push("immediate"));
      queueMicrotask(() => order.push("microtask"));
      const cleared = setImmediate(() => order.push("cleared"));
      clearImmediate(cleared);
      // A loop of immediates must leave room for the timer that ends it.
      let running = true, turns = 0;
      (function spin() { turns += 1; if (running) setImmediate(spin); })();
      await new Promise((resolve) => setTimeout(resolve, 5));
      running = false;
      return [order, turns > 5];
    "#,
    &[],
  )
  .await
  .expect("script");
  assert_eq!(out, json!([["microtask", "immediate"], true]));
}

#[tokio::test]
async fn create_require_takes_a_file_and_nothing_else() {
  let source = "const { createRequire } = require('module'); const said = (from) => { try { createRequire(from); return 'fine' } catch (error) { return error.code } };
    return [said('/a/b.js'), said('file:///a/b.js'), said(new URL('file:///a/')), said('../'), said('https://acme.example/x.js'), said({})];";
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  let wrong = "ERR_INVALID_ARG_VALUE";
  // A file URL names a drive on Windows.
  let url = if cfg!(windows) { wrong } else { "fine" };
  let expected = serde_json::json!(["fine", url, url, wrong, wrong, wrong]);
  assert_eq!(run.result.expect("the script runs"), expected);
}
