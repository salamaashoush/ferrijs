#![allow(clippy::expect_used)]
//! What `process` tells and does, and the grants it takes for that.

use ferrijs::{Permissions, RunOptions, Runtime};
use serde_json::{Value, json};

async fn run(permissions: Permissions, source: &str) -> Value {
  let realm = Runtime::builder()
    .permissions(permissions)
    .build()
    .await
    .expect("runtime");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  run.result.unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack))
}

#[tokio::test]
#[cfg(unix)]
async fn what_takes_a_grant_is_refused_without_it() {
  let source = "const code = (body) => { try { body(); return 'did' } catch (error) { return error.code } };
     export default [() => process.kill(process.pid, 0), () => process.getuid(), () => process.geteuid(),
       () => process.getgid(), () => process.getegid(), () => process.getgroups(),
       () => process.loadEnvFile('/etc/hosts')].map(code);";
  assert_eq!(
    run(Permissions::none(), source).await,
    json!(vec!["ERR_ACCESS_DENIED"; 7])
  );
  assert_eq!(run(Permissions::all(), source).await, json!(vec!["did"; 7]));
}

#[tokio::test]
#[cfg(unix)]
async fn a_grant_to_run_other_programs_is_none_to_signal() {
  let source = "let code = 'did'; try { process.kill(process.pid, 0) } catch (error) { code = error.code }
     export default code;";
  let only = |program: &str| Permissions::none().allow_run([program]);
  assert_eq!(run(only("ls"), source).await, json!("ERR_ACCESS_DENIED"));
  assert_eq!(run(only("kill"), source).await, json!("did"));
}

#[tokio::test]
#[cfg(unix)]
async fn a_signal_is_sent_only_where_it_is_meant() {
  let lines = run(
    Permissions::all(),
    "const said = (...args) => { try { return process.kill(...args) }
       catch (error) { return [error.name, error.code, error.message] } };
     export default [said('x'), said(null), said(1.5), said(2 ** 40), said(process.pid, 'sigterm'),
       said(process.pid, 987), said(99999999, 0), said(String(process.pid), 0)];",
  )
  .await;
  let wrong = |shown: &str| {
    let message = format!("The \"pid\" argument must be of type number. Received {shown}");
    json!(["TypeError", "ERR_INVALID_ARG_TYPE", message])
  };
  assert_eq!(
    lines,
    json!([
      wrong("type string ('x')"),
      wrong("null"),
      wrong("type number (1.5)"),
      wrong("type number (1099511627776)"),
      ["TypeError", "ERR_UNKNOWN_SIGNAL", "Unknown signal: sigterm"],
      ["Error", "EINVAL", "kill EINVAL"],
      ["Error", "ESRCH", "kill ESRCH"],
      true
    ])
  );
}

#[tokio::test]
async fn an_embedded_script_cannot_end_its_host() {
  let kinds = run(
    Permissions::all(),
    "let code; try { process.chdir('/') } catch (error) { code = error.code }
     export default [typeof process.abort, code];",
  )
  .await;
  assert_eq!(kinds, json!(["undefined", "ERR_WORKER_UNSUPPORTED_OPERATION"]));
}

#[tokio::test]
async fn memory_is_the_realms_own() {
  let limits = ferrijs::Limits {
    memory: 64 << 20,
    ..ferrijs::Limits::default()
  };
  let realm = Runtime::builder().limits(limits).build().await.expect("runtime");
  let source = "export default [process.constrainedMemory(), process.availableMemory()];";
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  let answer = run.result.expect("runs");
  assert_eq!(answer[0], json!(64 << 20));
  assert!(
    answer[1].as_i64().is_some_and(|left| left > 0 && left < 64 << 20),
    "{answer}"
  );
}

#[tokio::test]
async fn an_exit_code_is_one_that_a_process_can_end_with() {
  let lines = run(
    Permissions::none(),
    "const set = (code) => { try { process.exitCode = code; return process.exitCode ?? 'none' }
       catch (error) { return error.code } };
     export default ['', '1 one', {}, true, 2.1, NaN, 1, '2', null, undefined].map(set);",
  )
  .await;
  let (kind, range) = ("ERR_INVALID_ARG_TYPE", "ERR_OUT_OF_RANGE");
  assert_eq!(
    lines,
    json!([kind, kind, kind, kind, range, range, 1, 2, "none", "none"])
  );
}

#[tokio::test]
async fn a_capture_callback_comes_before_the_listeners() {
  let heard = run(
    Permissions::none(),
    "const heard = []; const later = (ms) => new Promise((done) => setTimeout(done, ms));
     process.on('uncaughtException', (error) => heard.push('event ' + error.message));
     process.setUncaughtExceptionCaptureCallback((error) => heard.push('only ' + error.message));
     try { process.setUncaughtExceptionCaptureCallback(() => {}) } catch (error) { heard.push(error.code) }
     setTimeout(() => { throw new Error('a') }); await later(5);
     process.setUncaughtExceptionCaptureCallback(null);
     process.addUncaughtExceptionCaptureCallback((error) => error.message === 'b');
     setTimeout(() => { throw new Error('b') }); setTimeout(() => { throw new Error('c') }); await later(5);
     export default heard;",
  )
  .await;
  let taken = "ERR_UNCAUGHT_EXCEPTION_CAPTURE_ALREADY_SET";
  assert_eq!(heard, json!([taken, "only a", "event c"]));
}

#[tokio::test]
async fn the_environment_is_filled_in_and_copied() {
  let dir = tempfile::tempdir().expect("dir");
  let file = dir.path().join("some.env");
  std::fs::write(&file, "ONE=1\nTWO='2'\n").expect("write");
  let source = format!(
    "process.env.TWO = 'own'; process.loadEnvFile({:?});
     export default [process.env.ONE, process.env.TWO, structuredClone(process.env)];",
    file.to_string_lossy()
  );
  let copy = json!({ "ONE": "1", "TWO": "own" });
  let permissions = Permissions::none().allow_read([dir.path()]);
  assert_eq!(run(permissions, &source).await, json!(["1", "own", copy]));
}
