#![allow(clippy::expect_used, clippy::panic)]
//! `Worker` of `node:worker_threads`: what it tells of itself, as Node 27 has it, and what
//! a host is promised of it.

use std::time::{Duration, Instant};

use ferrijs::{Limits, ModulePolicy, Permissions, RunOptions, Runtime, Workers};
use serde_json::{Value, json};

const HEAD: &str = "const { Worker, MessageChannel, SHARE_ENV } = require('worker_threads'); const { once } = require('events');
  const code = (call) => { try { return call() } catch (e) { return `${e.name} ${e.code}` } };
  const all = async (source, options = {}, act = () => {}) => { const worker = new Worker(source, { eval: true, ...options }); const told = [];
    for (const name of ['online', 'message', 'error']) worker.on(name, (value) => told.push([name, value instanceof Error ? `${value.name}: ${value.message}` : value]));
    act(worker); await new Promise((done) => worker.on('exit', (code) => { told.push(['exit', code]); done() })); return told };";

async fn realm(permissions: Permissions, workers: &Workers) -> Runtime {
  Runtime::builder()
    .permissions(permissions)
    .workers(workers.clone())
    .build()
    .await
    .expect("realm")
}

async fn eval_in(rt: &Runtime, source: &str) -> Value {
  let run = rt
    .eval_script(&format!("{HEAD} {source}"), &[], RunOptions::default())
    .await;
  run.result.unwrap_or_else(|error| panic!("{source}\n{error}"))
}

async fn eval(source: &str) -> Value {
  eval_in(&realm(Permissions::none(), &Workers::up_to(8)).await, source).await
}

/// A path as a script can have it in a string, on Windows too.
fn in_script(path: &std::path::Path) -> String {
  path.display().to_string().replace('\\', "/")
}

#[tokio::test]
async fn it_runs_tells_and_ends() {
  let source = "return [
     await all(`const { parentPort, workerData, isMainThread, threadId } = require('worker_threads'); parentPort.postMessage([workerData, isMainThread, threadId > 0])`, { workerData: { a: [1] } }),
     await all(`require('worker_threads').parentPort.once('message', (m) => { require('worker_threads').parentPort.postMessage(m + 1) })`, {}, (w) => w.postMessage(1)),
     await all(`throw new TypeError('no')`), await all(`Promise.reject(new RangeError('late'))`), await all(`process.exit(3)`), await all(`process.exitCode = 4`)]";
  assert_eq!(
    eval(source).await,
    json!([
      [["online", null], ["message", [{ "a": [1] }, false, true]], ["exit", 0]],
      [["online", null], ["message", 2], ["exit", 0]],
      [["online", null], ["error", "TypeError: no"], ["exit", 1]],
      [["online", null], ["error", "RangeError: late"], ["exit", 1]],
      [["online", null], ["exit", 3]],
      [["online", null], ["exit", 4]]
    ])
  );
}

/// Whether it is busy, waits, or has nothing to do.
#[tokio::test]
async fn it_can_be_ended_whatever_it_does() {
  let source = "const ended = []; for (const source of ['while (true);', 'setInterval(() => {}, 1000)',
       'Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0)', 'await_ = new Promise(() => {}); setInterval(() => {}, 9)']) {
       const worker = new Worker(source, { eval: true }); await once(worker, 'online'); ended.push(await worker.terminate()) }
     return ended";
  let began = Instant::now();
  assert_eq!(eval(source).await, json!([1, 1, 1, 1]));
  assert!(began.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn memory_can_be_shared_and_waited_on() {
  let source = "const shared = new SharedArrayBuffer(8); const view = new Int32Array(shared);
     const worker = new Worker(`const view = new Int32Array(require('worker_threads').workerData); view[1] = 42; Atomics.store(view, 0, 1); Atomics.notify(view, 0)`,
       { eval: true, workerData: shared }); const how = Atomics.wait(view, 0, 0, 5000); await once(worker, 'exit');
     return [how === 'ok' || how === 'not-equal', view[1]]";
  assert_eq!(eval(source).await, json!([true, 42]));
}

#[tokio::test]
async fn a_realm_has_none_unless_the_host_says_so() {
  let rt = Runtime::builder()
    .permissions(Permissions::all())
    .build()
    .await
    .expect("realm");
  assert_eq!(
    eval_in(&rt, "return code(() => new Worker('1', { eval: true }))").await,
    json!("Error ERR_FEATURE_UNAVAILABLE_ON_PLATFORM")
  );
}

/// Those that workers start count as well, and one that has ended does not.
#[tokio::test]
async fn there_are_no_more_than_the_host_allows() {
  let workers = Workers::up_to(2);
  let rt = realm(Permissions::none(), &workers).await;
  let source = "const idle = 'setInterval(() => {}, 1000)'; const one = new Worker(idle, { eval: true });
     const nested = await all(`const { Worker, parentPort } = require('worker_threads'); try { new Worker('1', { eval: true }); parentPort.postMessage('made') } catch (e) { parentPort.postMessage('refused') }`);
     const other = new Worker(idle, { eval: true }); const refused = code(() => new Worker(idle, { eval: true })).startsWith('Error');
     await one.terminate(); const again = new Worker('1', { eval: true }); await once(again, 'exit'); await other.terminate();
     return [nested[1], refused]";
  assert_eq!(eval_in(&rt, source).await, json!([["message", "refused"], true]));
  assert_eq!(workers.live(), 0);
}

/// Not what the realm could once do, nor what a worker asks for.
#[tokio::test]
async fn it_may_do_what_the_realm_may_and_no_more() {
  let file = std::env::temp_dir().join(format!("ferrijs-workers-{}.txt", std::process::id()));
  std::fs::write(&file, "text").expect("file");
  let source = format!(
    "return (await all(`const {{ parentPort }} = require('worker_threads'); try {{ parentPort.postMessage(require('fs').readFileSync('{}', 'utf8')) }} catch (e) {{ parentPort.postMessage('refused') }}`))[1][1]",
    in_script(&file)
  );
  let workers = Workers::up_to(4);
  assert_eq!(
    eval_in(&realm(Permissions::all(), &workers).await, &source).await,
    json!("text")
  );
  assert_eq!(eval(&source).await, json!("refused"));
  let narrowed = realm(Permissions::all(), &workers).await;
  narrowed.permissions().revoke(&Permissions::none());
  assert_eq!(eval_in(&narrowed, &source).await, json!("refused"));
  std::fs::remove_file(&file).expect("removed");
}

/// The file of one is code as any that `require` loads, and held to the same policy.
#[tokio::test]
async fn its_file_is_one_that_the_realm_could_load() {
  let dir = std::env::temp_dir().join(format!("ferrijs-workers-{}", std::process::id()));
  std::fs::create_dir_all(dir.join("in")).expect("folder");
  let text = "require('worker_threads').parentPort.postMessage('ran')";
  std::fs::write(dir.join("out.js"), text).expect("file");
  std::fs::write(dir.join("in/own.js"), text).expect("file");
  let source = format!(
    "const run = async (name) => {{ const worker = new Worker(`{}/${{name}}`); const told = []; worker.on('message', (m) => told.push(m)); worker.on('error', () => told.push('refused'));
       await new Promise((done) => worker.on('exit', done)); return told }}; return [await run('in/own.js'), await run('out.js')]",
    in_script(&dir)
  );
  let anywhere = ModulePolicy::new(dir.join("in"));
  let mut jailed = anywhere.clone();
  jailed.jail = true;
  let mut without = anywhere.clone();
  without.files = false;
  for (policy, expected) in [
    (anywhere, json!([["ran"], ["ran"]])),
    (jailed, json!([["ran"], ["refused"]])),
    (without, json!([["refused"], ["refused"]])),
  ] {
    let rt = Runtime::builder()
      .modules(policy)
      .workers(Workers::up_to(4))
      .build()
      .await
      .expect("realm");
    assert_eq!(eval_in(&rt, &source).await, expected);
  }
  std::fs::remove_dir_all(&dir).expect("removed");
}

#[tokio::test]
async fn one_that_uses_up_its_memory_ends_alone() {
  let source = "const told = await all(`const kept = []; while (true) kept.push(new Array(1000).fill({}))`, { resourceLimits: { maxOldGenerationSizeMb: 16 } });
     return [told.at(-1), told.at(-2)[0]]";
  assert_eq!(eval(source).await, json!([["exit", 1], "error"]));
}

/// A realm that is dropped ends the workers that it started.
#[tokio::test]
async fn they_end_with_the_realm() {
  let workers = Workers::up_to(8);
  let rt = Runtime::builder()
    .permissions(Permissions::none())
    .limits(Limits::default())
    .workers(workers.clone())
    .build()
    .await
    .expect("realm");
  let source = "for (const source of ['while (true);', 'setInterval(() => {}, 1000)', `const { Worker } = require('worker_threads'); new Worker('while (true);', { eval: true })`]) {
       const worker = new Worker(source, { eval: true }); worker.unref(); await once(worker, 'online') } return 1";
  assert_eq!(eval_in(&rt, source).await, json!(1));
  assert!(workers.live() >= 3);
  drop(rt);
  let dropped = Instant::now();
  while workers.live() > 0 && dropped.elapsed() < Duration::from_secs(10) {
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  assert_eq!(workers.live(), 0);
}
