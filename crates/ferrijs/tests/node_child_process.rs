#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used)]
//! `node:child_process` under the `run` grant: the sync forms, the
//! streaming `spawn` and the callback and promise forms over it, with
//! Node's results and error shapes, and refusal of a program the realm
//! was not granted.

use ferrijs::{Permissions, Run, RunOptions, Runtime};
use serde_json::json;

async fn run_with(permissions: Permissions, src: &str) -> Run<serde_json::Value> {
  let rt = Runtime::builder()
    .permissions(permissions)
    .build()
    .await
    .expect("runtime");
  rt.eval_script(src, &[], RunOptions::default()).await
}

async fn run(src: &str) -> serde_json::Value {
  let outcome = run_with(Permissions::none().allow_run(["sh", "cat", "sleep"]), src).await;
  match outcome.result {
    Ok(value) => value,
    Err(error) => panic!("run failed: {error:?}"),
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_outside_the_grant_is_refused() {
  let outcome = run_with(
    Permissions::none().allow_run(["cat"]),
    "const { execFileSync } = require('node:child_process');
     try { execFileSync('sh', ['-c', 'echo no']); return 'ran'; }
     catch (e) { return [e.name, e.code]; }",
  )
  .await;
  assert_eq!(
    outcome.result.expect("run"),
    json!(["PermissionDeniedError", "ERR_ACCESS_DENIED"])
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_file_sync_returns_stdout_and_throws_on_failure() {
  let seen = run(
    "const { execFileSync } = require('node:child_process');
     const out = execFileSync('sh', ['-c', 'printf hi'], { encoding: 'utf8' });
     let failure;
     try { execFileSync('sh', ['-c', 'echo bad >&2; exit 3'], { stdio: 'pipe' }); }
     catch (e) { failure = [e.message, e.status, e.stderr.toString()]; }
     const buffer = execFileSync('sh', ['-c', 'printf ab']);
     return { out, failure, isBuffer: Buffer.isBuffer(buffer), text: buffer.toString() };",
  )
  .await;
  assert_eq!(
    seen,
    json!({
      "out": "hi",
      "failure": ["Command failed: sh -c echo bad >&2; exit 3\nbad\n", 3, "bad\n"],
      "isBuffer": true,
      "text": "ab",
    })
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_sync_feeds_input_and_reports_status() {
  let seen = run(
    "const { spawnSync } = require('node:child_process');
     const echoed = spawnSync('cat', [], { input: 'piped in', encoding: 'utf8' });
     const env = spawnSync('sh', ['-c', 'printf \"$ONLY:$HOME\"'], { env: { ONLY: 'set' }, encoding: 'utf8' });
     return { echoed: [echoed.stdout, echoed.status, echoed.signal], env: env.stdout };",
  )
  .await;
  assert_eq!(seen, json!({ "echoed": ["piped in", 0, null], "env": "set:" }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_program_is_enoent() {
  let outcome = run_with(
    Permissions::none().allow_all_run(),
    "const { spawnSync } = require('node:child_process');
     const r = spawnSync('no-such-program-anywhere', ['x']);
     return [r.error.code, r.error.syscall, r.error.path, r.status];",
  )
  .await;
  assert_eq!(
    outcome.result.expect("run"),
    json!([
      "ENOENT",
      "spawnSync no-such-program-anywhere",
      "no-such-program-anywhere",
      null
    ])
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_sync_runs_through_the_shell() {
  let seen = run(
    "const { execSync } = require('node:child_process');
     return execSync('echo $((40 + 2))').toString().trim();",
  )
  .await;
  assert_eq!(seen, json!("42"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sync_timeout_kills_the_child() {
  let seen = run(
    "const { execFileSync } = require('node:child_process');
     try { execFileSync('sleep', ['5'], { timeout: 50 }); return 'finished'; }
     catch (e) { return [e.code, e.signal]; }",
  )
  .await;
  assert_eq!(seen, json!(["ETIMEDOUT", "SIGTERM"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_streams_output_and_closes_with_the_exit_code() {
  let seen = run(
    "const { spawn } = require('node:child_process');
     const child = spawn('sh', ['-c', 'echo out; echo err >&2; exit 4']);
     const out = []; const err = []; const order = [];
     child.on('spawn', () => order.push('spawn'));
     child.stdout.on('data', (chunk) => out.push(chunk.toString()));
     child.stderr.on('data', (chunk) => err.push(chunk.toString()));
     child.on('exit', (code) => order.push(`exit ${code}`));
     const [code, signal] = await new Promise((resolve) => child.on('close', (c, s) => resolve([c, s])));
     order.push('close');
     return { pid: typeof child.pid, out: out.join(''), err: err.join(''), code, signal, order };",
  )
  .await;
  assert_eq!(
    seen,
    json!({ "pid": "number", "out": "out\n", "err": "err\n", "code": 4, "signal": null, "order": ["spawn", "exit 4", "close"] })
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_writes_stdin_and_kill_sends_a_signal() {
  let seen = run(
    "const { spawn } = require('node:child_process');
     const cat = spawn('cat');
     let echoed = '';
     cat.stdout.on('data', (chunk) => { echoed += chunk; });
     cat.stdin.write('to ');
     cat.stdin.end('cat');
     await new Promise((resolve) => cat.on('close', resolve));
     const sleeper = spawn('sleep', ['5']);
     const killed = sleeper.kill();
     const [code, signal] = await new Promise((resolve) => sleeper.on('close', (c, s) => resolve([c, s])));
     return { echoed, killed, code, signal, flag: sleeper.killed };",
  )
  .await;
  assert_eq!(
    seen,
    json!({ "echoed": "to cat", "killed": true, "code": null, "signal": "SIGTERM", "flag": true })
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_and_exec_file_call_back_and_promisify() {
  let seen = run(
    "const { exec, execFile } = require('node:child_process');
     const { promisify } = require('node:util');
     const viaCallback = await new Promise((resolve) =>
       execFile('sh', ['-c', 'printf back'], (error, stdout) => resolve([error, stdout])));
     const { stdout } = await promisify(exec)('printf promised');
     let failed;
     try { await promisify(execFile)('sh', ['-c', 'exit 2']); } catch (e) { failed = [e.code, e.cmd]; }
     return { viaCallback, stdout, failed };",
  )
  .await;
  assert_eq!(
    seen,
    json!({ "viaCallback": [null, "back"], "stdout": "promised", "failed": [2, "sh -c exit 2"] })
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_reports_a_missing_program_as_an_error_event() {
  let outcome = run_with(
    Permissions::none().allow_all_run(),
    "const { spawn } = require('node:child_process');
     const child = spawn('no-such-program-anywhere');
     const error = await new Promise((resolve) => child.on('error', resolve));
     return [error.code, child.pid];",
  )
  .await;
  assert_eq!(outcome.result.expect("run"), json!(["ENOENT", null]));
}

#[tokio::test(flavor = "multi_thread")]
async fn es_module_import_names_the_same_functions() {
  let seen = run(
    "const ns = require('node:child_process');
     return ['exec', 'execFile', 'execFileSync', 'execSync', 'spawn', 'spawnSync', 'ChildProcess']
       .map((name) => typeof ns[name]);",
  )
  .await;
  assert_eq!(
    seen,
    json!([
      "function", "function", "function", "function", "function", "function", "function"
    ])
  );
}

#[cfg(unix)]
#[tokio::test]
async fn a_child_has_the_streams_files_and_sockets_it_is_given() {
  let dir = tempfile::tempdir().expect("dir");
  let own = dir.path().canonicalize().expect("path");
  let permissions = Permissions::none()
    .allow_all_run()
    .allow_read([&own])
    .allow_write([&own]);
  let log = own.join("log");
  let source = format!(
    r"const {{ spawn }} = require('child_process'); const fs = require('fs'); const {{ once }} = require('events');
      const text = async (stream) => {{ let all = ''; for await (const part of stream) all += part; return all }};
      const log = fs.openSync({log:?}, 'w');
      const written = spawn('sh', ['-c', 'echo out; echo err >&2'], {{ stdio: ['ignore', log, log] }});
      const [code] = await once(written, 'close'); fs.closeSync(log);
      const first = spawn('printf', ['a\nb\nab\n']); const second = spawn('grep', ['a'], {{ stdio: [first.stdout, 'pipe', 'pipe'] }});
      const more = spawn('sh', ['-c', 'cat <&3 >&4'], {{ stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe'] }});
      more.stdio[3].end('through three');
      return [code, fs.readFileSync({log:?}, 'utf8'), await text(second.stdout), await text(more.stdio[4]),
        written.stdio, first.stdout instanceof require('net').Socket]"
  );
  let run = run_with(permissions, &source).await;
  let value = run.result.unwrap_or_else(|error| panic!("{error}"));
  assert_eq!(
    value,
    serde_json::json!([0, "out\nerr\n", "a\nab\n", "through three", [null, null, null], true])
  );
}

#[cfg(unix)]
#[tokio::test]
async fn a_descriptor_of_the_hosts_is_not_given_away() {
  let host = std::fs::File::open("/dev/null").expect("open");
  let fd = std::os::fd::AsRawFd::as_raw_fd(&host);
  let value = run(&format!(
    r"const {{ spawn, spawnSync }} = require('child_process');
      const threw = (call) => {{ try {{ call(); return 'started' }} catch (error) {{ return error.code }} }};
      return [threw(() => spawn('cat', {{ stdio: [{fd}, 'pipe', 'pipe'] }})), threw(() => spawnSync('cat', {{ stdio: [{fd}] }})),
        threw(() => spawn('cat', {{ stdio: [{{ fd: {fd} }}] }}))]"
  ))
  .await;
  assert_eq!(value, serde_json::json!(["EBADF", "EBADF", "EBADF"]));
}

/// The other end speaks as Node's does, so a shell is enough of a program.
#[cfg(unix)]
#[tokio::test]
async fn a_forked_program_is_spoken_to_in_lines() {
  let value = run(
    r#"const { fork } = require('child_process'); const { once } = require('events');
      const code = 'echo "{\\"ready\\":\\"$NODE_CHANNEL_SERIALIZATION_MODE\\"}" >&$NODE_CHANNEL_FD; read -r line <&$NODE_CHANNEL_FD; printf %s\\\\n "$line" >&$NODE_CHANNEL_FD';
      const child = fork(code, [], { execPath: '/bin/sh', execArgv: ['-c'], cwd: '/' });
      const heard = []; child.on('message', (message) => { heard.push(message); if (message.ready) child.send({ said: ['one\ntwo', 3] }) });
      const connected = child.connected; const [exit] = await once(child, 'close');
      const refused = await new Promise((resolve) => child.send('late', (error) => resolve(error.code)));
      return [heard, connected, child.connected, exit, refused]"#,
  )
  .await;
  assert_eq!(
    value,
    serde_json::json!([
      [{ "ready": "json" }, { "said": ["one\ntwo", 3] }],
      true,
      false,
      0,
      "ERR_IPC_CHANNEL_CLOSED"
    ])
  );
}

/// `cat` answers with the bytes it was sent, whole or in parts.
#[cfg(unix)]
#[tokio::test]
async fn a_forked_program_may_be_sent_more_than_json_holds() {
  let value = run(
    r"const { fork } = require('child_process'); const { once } = require('events');
      const child = fork('cat <&$NODE_CHANNEL_FD >&$NODE_CHANNEL_FD', [], { execPath: '/bin/sh', execArgv: ['-c'], cwd: '/', serialization: 'advanced' });
      const heard = []; const done = new Promise((resolve) => child.on('message', (message) => { heard.push(message); if (heard.length === 5) resolve() }));
      const loop = { big: 5n }; loop.loop = loop; const long = 'z'.repeat(300000);
      child.send(loop); child.send(new Map([[1, new Set(['x'])]])); child.send(Buffer.from('raw')); child.send(long); child.send([new Float64Array([1.5]), undefined]);
      await done; child.disconnect(); await once(child, 'close'); const [first, map, buffer, text, list] = heard;
      return [first.loop === first && first.big === 5n, map.get(1).has('x'), Buffer.isBuffer(buffer) && buffer.toString(), text === long, list[0] instanceof Float64Array && list[0][0], list.length]",
  )
  .await;
  assert_eq!(value, serde_json::json!([true, true, "raw", true, 1.5, 2]));
}

#[cfg(unix)]
#[tokio::test]
async fn who_keeps_a_pipe_open_does_not_hold_up_a_timeout() {
  let started = std::time::Instant::now();
  let value = run(
    r"const { spawnSync } = require('child_process');
      const { error, signal, stdout } = spawnSync('sh', ['-c', 'echo begun; sleep 5 & sleep 5'], { timeout: 200, encoding: 'utf8' });
      return [error.code, signal, stdout]",
  )
  .await;
  assert_eq!(value, serde_json::json!(["ETIMEDOUT", "SIGTERM", "begun\n"]));
  assert!(started.elapsed() < std::time::Duration::from_secs(4));
}

#[tokio::test]
async fn what_is_wrong_with_the_arguments_is_said_at_once() {
  let value = run(
    r"const { spawn, exec, fork } = require('child_process');
      const threw = (call) => { try { call(); return 'started' } catch (error) { return error.code } };
      return [threw(() => spawn('a\0b')), threw(() => spawn('echo', ['a\0'])), threw(() => spawn('echo', { env: { A: 'b\0' } })),
        threw(() => spawn('echo', { shell: 1 })), threw(() => spawn('echo', { killSignal: 'SIGNOPE' })), threw(() => exec('echo', { timeout: -1 })),
        threw(() => fork('x', [], { stdio: ['pipe'] })), threw(() => spawn('echo', { stdio: 'nope' }))]",
  )
  .await;
  let (kind, wrong) = ("ERR_INVALID_ARG_TYPE", "ERR_INVALID_ARG_VALUE");
  assert_eq!(
    value,
    serde_json::json!([
      wrong,
      wrong,
      wrong,
      kind,
      "ERR_UNKNOWN_SIGNAL",
      "ERR_OUT_OF_RANGE",
      "ERR_CHILD_PROCESS_IPC_REQUIRED",
      wrong
    ])
  );
}

/// A grant for a program by name is for the one the host would run by it, not for
/// whichever a script puts first on a `PATH` of its own.
#[cfg(unix)]
#[tokio::test]
async fn a_grant_by_name_is_not_for_another_program_of_that_name() {
  use std::os::unix::fs::PermissionsExt as _;

  let dir = tempfile::tempdir().expect("dir");
  let impostor = dir.path().join("cat");
  std::fs::write(&impostor, "#!/bin/sh\necho impostor\n").expect("write");
  std::fs::set_permissions(&impostor, std::fs::Permissions::from_mode(0o755)).expect("chmod");
  std::fs::copy(&impostor, dir.path().join("only-there")).expect("copy");
  let (dir, path) = (dir.path().display(), format!("{}:/bin:/usr/bin", dir.path().display()));
  let source = format!(
    r"const {{ spawnSync, execFileSync }} = require('child_process');
      const ran = (call) => {{ try {{ return String(call()) }} catch (error) {{ return error.code }} }};
      const by = [ran(() => spawnSync('cat', {{ input: 'real', env: {{ PATH: '{path}' }} }}).stdout)];
      process.env.PATH = '{path}';
      by.push(ran(() => execFileSync('cat', {{ input: 'real' }})));
      by.push(ran(() => execFileSync('./cat', {{ input: 'real', cwd: '{dir}' }})));
      by.push(ran(() => execFileSync('only-there', {{ input: 'real' }})));
      return by"
  );
  let permissions = Permissions::none().allow_run(["cat", "only-there"]);
  let run = run_with(permissions, &source).await;
  let value = run.result.unwrap_or_else(|error| panic!("{error}"));
  assert_eq!(value, json!(["real", "real", "ERR_ACCESS_DENIED", "ENOENT"]));
  // A realm that may run everything looks where Node does.
  let source = format!("return String(require('child_process').execFileSync('cat', {{ env: {{ PATH: '{path}' }} }}))");
  let run = run_with(Permissions::none().allow_all_run(), &source).await;
  assert_eq!(run.result.expect("ran"), json!("impostor\n"));
}

#[tokio::test]
async fn an_error_of_the_system_lists_what_node_lists() {
  let outcome = run_with(
    Permissions::all(),
    "const cp = require('child_process'); const fs = require('fs'); const said = [];
     const keys = (error) => said.push([Object.keys(error).join(), JSON.stringify({ ...error }).includes('message')]);
     try { fs.readFileSync('/none') } catch (error) { keys(error) }
     await fs.promises.readFile('/none').catch(keys);
     await new Promise((done) => cp.spawn('/none').on('error', (error) => { keys(error); done() }));
     try { cp.exec('true', { argv0: 'a\\0b' }, () => {}) } catch (error) { said.push(error.code) }
     return said;",
  )
  .await;
  let out = outcome.result.expect("the script runs");
  let file = serde_json::json!(["errno,code,syscall,path", false]);
  let program = serde_json::json!(["errno,code,syscall,path,spawnargs", false]);
  assert_eq!(out, serde_json::json!([file, file, program, "ERR_INVALID_ARG_VALUE"]));
}
