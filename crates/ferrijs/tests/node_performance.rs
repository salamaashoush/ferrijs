#![allow(clippy::expect_used)]
//! `performance`, its observer, and what `node:buffer` does with encodings, held to the
//! answers of Node 27.

use ferrijs::{RunOptions, Runtime};
use serde_json::{Value, json};

async fn eval(source: &str) -> Value {
  let realm = Runtime::builder().build().await.expect("a realm");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test]
async fn user_timing_answers_as_node() {
  let source = r"
    const said = (body) => { try { return body() } catch (error) { return [error.name, error.code ?? null, error.message] } };
    const shape = (entry) => [entry.name, entry.entryType, entry.startTime, Math.sign(entry.duration), entry.detail];
    performance.mark('a', { startTime: 3 });
    const detail = { n: 1 }, kept = performance.mark('kept', { startTime: 4, detail }).detail; detail.n = 2;
    return [kept, said(() => performance.mark()), performance.mark(1).name, said(() => performance.mark('x', 1)),
      said(() => performance.mark('x', { startTime: -1 })), said(() => performance.mark('x', { startTime: '1' })),
      shape(performance.measure('m', { detail: { a: 1 } })), shape(performance.measure('m', 'a', 'kept')), said(() => performance.measure(1)),
      said(() => performance.measure('m', 'no')), said(() => performance.measure('m', { start: 1 }, 'a')),
      said(() => performance.measure('m', { start: 1, end: 2, duration: 3 })), said(() => new PerformanceMeasure()),
      performance.getEntriesByName('m').length, Object.prototype.toString.call(performance),
      require('util').inspect(performance.measure('m', { start: 1, end: 2 }))]";
  assert_eq!(
    eval(source).await,
    json!([{"n": 1}, ["TypeError", "ERR_MISSING_ARGS", "The \"name\" argument must be specified"], "1", ["TypeError", "ERR_INVALID_ARG_TYPE", "The \"options\" argument must be of type object. Received type number (1)"], ["TypeError", "ERR_PERFORMANCE_INVALID_TIMESTAMP", "-1 is not a valid timestamp"], ["TypeError", "ERR_INVALID_ARG_TYPE", "The \"startTime\" argument must be of type number. Received type string ('1')"], ["m", "measure", 0, 1, {"a": 1}], ["m", "measure", 3, 1, null], ["TypeError", "ERR_INVALID_ARG_TYPE", "The \"name\" argument must be of type string. Received type number (1)"], ["SyntaxError", 12, "The \"no\" performance mark has not been set"], ["TypeError", "ERR_PERFORMANCE_MEASURE_INVALID_OPTIONS", "endMark must not be specified"], ["TypeError", "ERR_PERFORMANCE_MEASURE_INVALID_OPTIONS", "Must not have options.start, options.end, and options.duration specified"], ["TypeError", "ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor"], 2, "[object Performance]", "PerformanceMeasure {\n  name: 'm',\n  entryType: 'measure',\n  startTime: 1,\n  duration: 1,\n  detail: null\n}"])
  );
}

#[tokio::test]
async fn an_observer_hears_of_entries() {
  let source = r"
    const { performance, PerformanceObserver, PerformanceObserverEntryList } = require('perf_hooks');
    const seen = [], said = (body) => { try { return body() } catch (error) { return [error.name, error.code] } };
    const wait = () => new Promise((go) => setTimeout(go, 20));
    performance.mark('early', { startTime: 5 });
    const many = new PerformanceObserver((list, self) =>
      seen.push([list.getEntries().map((entry) => entry.name), self === many, list instanceof PerformanceObserverEntryList]));
    many.observe({ entryTypes: ['mark', 'measure', 'nope'] });
    const one = new PerformanceObserver((list) => seen.push(list.getEntriesByType('mark').map((entry) => entry.name)));
    one.observe({ type: 'mark', buffered: true });
    performance.mark('b', { startTime: 9 }); performance.mark('a', { startTime: 7 }); performance.measure('m', 'a', 'b'); seen.push('sync');
    await wait(); performance.mark('c'); seen.push(many.takeRecords().map((entry) => entry.name)); one.disconnect(); await wait();
    many.disconnect(); performance.mark('d'); await wait();
    return [seen, said(() => new PerformanceObserver()), said(() => many.observe({})), said(() => many.observe({ entryTypes: 'mark' })),
      said(() => new PerformanceObserverEntryList()), Object.isFrozen(PerformanceObserver.supportedEntryTypes)]";
  assert_eq!(
    eval(source).await,
    json!([
      [
        "sync",
        ["early", "a", "b"],
        [["a", "m", "b"], true, true],
        ["c"],
        [[], true, true]
      ],
      ["TypeError", "ERR_INVALID_ARG_TYPE"],
      ["TypeError", "ERR_MISSING_ARGS"],
      ["TypeError", "ERR_INVALID_ARG_TYPE"],
      ["TypeError", "ERR_ILLEGAL_CONSTRUCTOR"],
      true
    ])
  );
}

#[tokio::test]
async fn a_buffer_is_transcoded() {
  let source = r"
    const { transcode, isLatin1, isAscii } = require('buffer');
    const said = (body) => { try { return body().toString('hex') } catch (error) { return error.code } };
    const from = (text, encoding) => Buffer.from(text, encoding), gone = new ArrayBuffer(1); new Uint8Array(gone)[0] = 255;
    structuredClone(gone, { transfer: [gone] });
    return [said(() => transcode(from('\u20ac\u00e9'), 'utf8', 'latin1')), said(() => transcode(from('\u20ac'), 'utf8', 'ucs2')),
      said(() => transcode(from('\u20ac\u00e9', 'ucs2'), 'utf16le', 'utf8')), said(() => transcode(from([233, 65]), 'ascii', 'utf8')),
      said(() => transcode(from([255]), 'utf8', 'ucs2')), said(() => transcode(from('a'), 'utf8', 'hex')), said(() => transcode('a')),
      isLatin1('\u00ff'), isLatin1('\u0100'), isLatin1('\ud800'), isAscii(gone)]";
  assert_eq!(
    eval(source).await,
    json!([
      "3fe9",
      "ac20",
      "e282acc3a9",
      "efbfbd41",
      "U_INVALID_CHAR_FOUND",
      "U_ILLEGAL_ARGUMENT_ERROR",
      "ERR_INVALID_ARG_TYPE",
      true,
      false,
      false,
      true
    ])
  );
}
