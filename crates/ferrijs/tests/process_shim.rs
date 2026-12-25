#![allow(clippy::expect_used, clippy::unwrap_used)]
//! The sandbox-safe `process` global: default-deny `env`, inert
//! identity, neutered `exit`. No browser.

use ferrijs::{ConsoleLevel, Permissions, Run, RunOptions, Runtime};

async fn run(src: &str, permissions: Permissions) -> Run<serde_json::Value> {
  Runtime::builder()
    .permissions(permissions)
    .build()
    .await
    .expect("runtime")
    .eval_script(src, &[], RunOptions::default())
    .await
}

fn val(o: &Run<serde_json::Value>) -> &serde_json::Value {
  match &o.result {
    Ok(value) => value,
    Err(error) => panic!("expected ok, got error: {error:?}"),
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn env_is_empty_by_default_and_inert_identity_is_present() {
  let o = run(
    "return { keys: Object.keys(process.env), os: typeof process.platform, \
       arch: typeof process.arch, ver: process.version, node: process.versions.node };",
    Permissions::none(),
  )
  .await;
  let v = val(&o);
  assert_eq!(v["keys"], serde_json::json!([]), "env default-deny");
  assert_eq!(v["os"], serde_json::json!("string"));
  assert_eq!(v["arch"], serde_json::json!("string"));
  assert_eq!(
    v["ver"],
    serde_json::json!("v27.0.0"),
    "the Node release followed, for version gates"
  );
  assert_eq!(
    v["node"],
    serde_json::json!("27.0.0"),
    "the same release, where libraries split it"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn env_exposes_only_the_allow_list_intersected_with_real_env() {
  // Use the ambient PATH (always present) rather than mutating the
  // environment (set_var is `unsafe` in edition 2024 and racy).
  let caps = Permissions::none().allow_env(["PATH", "FERRI_DEFINITELY_ABSENT_VAR_xyz"]);
  let o = run(
    "return { allowed: typeof process.env.PATH, \
       allowedLen: (process.env.PATH ?? '').length > 0, \
       undeclared: process.env.HOME ?? null, \
       missing: process.env.FERRI_DEFINITELY_ABSENT_VAR_xyz ?? null };",
    caps,
  )
  .await;
  let v = val(&o);
  assert_eq!(v["allowed"], serde_json::json!("string"), "declared+present exposed");
  assert_eq!(v["allowedLen"], serde_json::json!(true));
  assert_eq!(v["undeclared"], serde_json::json!(null), "undeclared env not exposed");
  assert_eq!(
    v["missing"],
    serde_json::json!(null),
    "declared-but-absent not invented"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn exit_is_neutered() {
  let o = run(
    "try { process.exit(2); return 'no throw'; } catch (e) { return String(e); }",
    Permissions::none(),
  )
  .await;
  assert!(
    val(&o)
      .as_str()
      .unwrap_or("")
      .contains("process.exit(2) is not available"),
    "{:?}",
    val(&o)
  );
}

/// As Node's: what is set is text, and is seen by whatever reads it next.
#[tokio::test(flavor = "multi_thread")]
async fn env_is_the_scripts_own_to_change() {
  let o = run(
    "const env = process.env; const threw = (call) => { try { return call() } catch (error) { return error.name } };
     env.A = 1; env.B = undefined; env.C = 'c'; Object.assign(env, { D: true });
     return [env.A, 'B' in env, env.B, delete env.A, env.A ?? null, 'A' in env, Object.entries(env), { ...env },
       threw(() => { env.S = Symbol('s') }), typeof env.hasOwnProperty, env.hasOwnProperty('C'), env instanceof Object, JSON.stringify(env)]",
    Permissions::none(),
  )
  .await;
  assert_eq!(
    val(&o),
    &serde_json::json!([
      "1", true, "undefined", true, null, false,
      [["B", "undefined"], ["C", "c"], ["D", "true"]], { "B": "undefined", "C": "c", "D": "true" },
      "TypeError", "function", true, true, "{\"B\":\"undefined\",\"C\":\"c\",\"D\":\"true\"}"
    ])
  );
}

/// What a script sets goes no further than its realm, and lets it see no more.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_script_sets_is_not_the_hosts() {
  let granted = Permissions::none().allow_env(["PATH"]);
  let o = run(
    "const had = process.env.PATH.length > 0; process.env.PATH = '/nowhere'; process.env.FERRI_SET_BY_A_SCRIPT = 'x';
     delete process.env.HOME; return [had, process.env.PATH, process.env.HOME ?? null]",
    granted,
  )
  .await;
  assert_eq!(val(&o), &serde_json::json!([true, "/nowhere", null]));
  assert!(std::env::var("FERRI_SET_BY_A_SCRIPT").is_err());
  assert_ne!(std::env::var("PATH").expect("PATH"), "/nowhere");
}

#[tokio::test(flavor = "multi_thread")]
async fn stdout_stderr_write_route_into_console_capture() {
  let r = run(
    "const a = process.stdout.write('hello\\n'); \
     const b = process.stderr.write('boom'); \
     return { a, b, tty: process.stdout.isTTY };",
    Permissions::none(),
  )
  .await;
  let v = val(&r);
  assert_eq!(v["a"], serde_json::json!(true), "write returns true");
  assert_eq!(v["b"], serde_json::json!(true));
  assert_eq!(v["tty"], serde_json::json!(false), "not a TTY");
  let logged: Vec<_> = r.console.iter().map(|e| (&e.level, e.message.as_str())).collect();
  assert!(
    logged
      .iter()
      .any(|(l, m)| matches!(l, ConsoleLevel::Log) && *m == "hello"),
    "stdout.write -> console Log, trailing newline trimmed: {logged:?}"
  );
  assert!(
    logged
      .iter()
      .any(|(l, m)| matches!(l, ConsoleLevel::Error) && *m == "boom"),
    "stderr.write -> console Error: {logged:?}"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn hrtime_bigint_and_diff() {
  let o = run(
    "const t0 = process.hrtime(); \
     for (let i = 0; i < 50000; i++) {} \
     const d = process.hrtime(t0); \
     const b0 = process.hrtime.bigint(); const b1 = process.hrtime.bigint(); \
     return { tuple: Array.isArray(t0) && t0.length === 2, \
       diffOk: d[0] >= 0 && d[1] >= 0, \
       bigintType: typeof process.hrtime.bigint(), \
       monotonic: b1 >= b0 };",
    Permissions::none(),
  )
  .await;
  let v = val(&o);
  assert_eq!(v["tuple"], serde_json::json!(true), "hrtime() -> [s, ns]");
  assert_eq!(v["diffOk"], serde_json::json!(true), "hrtime(prev) non-negative diff");
  assert_eq!(
    v["bigintType"],
    serde_json::json!("bigint"),
    "hrtime.bigint() -> BigInt"
  );
  assert_eq!(v["monotonic"], serde_json::json!(true), "bigint clock monotonic");
}

#[tokio::test(flavor = "multi_thread")]
async fn next_tick_runs_as_a_fifo_microtask() {
  // Documented behaviour: process.nextTick is a microtask (FIFO via
  // queueMicrotask), NOT Node's separate higher-priority queue. Order
  // therefore follows scheduling order.
  let o = run(
    "const order = []; \
     process.nextTick(() => order.push('nexttick')); \
     Promise.resolve().then(() => order.push('promise')); \
     await Promise.resolve(); await Promise.resolve(); \
     return order;",
    Permissions::none(),
  )
  .await;
  assert_eq!(
    val(&o),
    &serde_json::json!(["nexttick", "promise"]),
    "nextTick scheduled first runs first (FIFO microtask)"
  );
}

async fn realm_with_exit() -> (Runtime, std::sync::Arc<std::sync::Mutex<Vec<i32>>>) {
  let codes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
  let heard = std::sync::Arc::clone(&codes);
  let realm = Runtime::builder()
    .on_exit(move |code| heard.lock().unwrap().push(code))
    .build()
    .await
    .expect("runtime");
  (realm, codes)
}

#[tokio::test(flavor = "multi_thread")]
async fn exit_reaches_the_hook_and_stops_the_script() {
  let (realm, codes) = realm_with_exit().await;
  let run = realm
    .eval_script(
      "globalThis.reached = false; process.exit(3); globalThis.reached = true; return 'after'",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.err().expect("the exit fails the run").message, "process.exit(3)");
  assert!(!run.poisoned, "an exit is not a force-halt");
  assert_eq!(*codes.lock().unwrap(), vec![3]);
  let after = realm
    .eval_script("return globalThis.reached", &[], RunOptions::default())
    .await;
  assert_eq!(val(&after), &serde_json::json!(false));
}

#[tokio::test(flavor = "multi_thread")]
async fn no_try_catches_the_exit_on_either_side_of_an_await() {
  let (realm, codes) = realm_with_exit().await;
  let sync = realm
    .eval_script(
      "try { process.exit(4); } catch { return 'caught'; } return 'fell through'",
      &[],
      RunOptions::default(),
    )
    .await;
  assert!(sync.err().is_some());
  let awaited = realm
    .eval_script(
      "const leave = async () => { await null; process.exit(5); }; \
       try { await leave(); } catch { return 'caught'; } return 'fell through'",
      &[],
      RunOptions::default(),
    )
    .await;
  assert!(awaited.err().is_some());
  assert_eq!(*codes.lock().unwrap(), vec![4, 5]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_exit_code_is_nodes() {
  let (realm, codes) = realm_with_exit().await;
  for source in [
    "process.exit()",
    "process.exitCode = 7; process.exit()",
    "process.exitCode = undefined; process.exit('9')",
    "process.exit(-1)",
    "process.exit(2 ** 32 + 6)",
  ] {
    let run = realm.eval_script(source, &[], RunOptions::default()).await;
    assert!(run.err().is_some(), "{source}");
  }
  assert_eq!(*codes.lock().unwrap(), vec![0, 7, 9, -1, 6]);

  let refused = realm
    .eval_script(
      "return [true, 1.5, 'x'].map((code) => { \
         try { process.exit(code); return 'exited'; } catch (e) { return [e.name, e.code]; } })",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    val(&refused),
    &serde_json::json!([
      ["TypeError", "ERR_INVALID_ARG_TYPE"],
      ["RangeError", "ERR_OUT_OF_RANGE"],
      ["TypeError", "ERR_INVALID_ARG_TYPE"]
    ])
  );
  assert_eq!(codes.lock().unwrap().len(), 5, "a refused code never reaches the hook");
}

#[tokio::test(flavor = "multi_thread")]
async fn argv_follows_nodes_layout_and_argv0_can_be_set() {
  let script = "return { argv: process.argv, argv0: process.argv0 }";
  let default = Runtime::builder()
    .identity(ferrijs::Identity::new("acme", "1.0.0"))
    .process(ferrijs::ProcessOptions {
      argv: vec!["main.js".into(), "--flag".into()],
      ..ferrijs::ProcessOptions::default()
    })
    .build()
    .await
    .expect("runtime")
    .eval_script(script, &[], RunOptions::default())
    .await;
  assert_eq!(
    val(&default),
    &serde_json::json!({ "argv": ["acme", "main.js", "--flag"], "argv0": "acme" })
  );

  let set = Runtime::builder()
    .identity(ferrijs::Identity::new("acme", "1.0.0"))
    .process(ferrijs::ProcessOptions {
      argv: vec!["main.js".into()],
      argv0: Some("/usr/local/bin/acme".into()),
      ..ferrijs::ProcessOptions::default()
    })
    .build()
    .await
    .expect("runtime")
    .eval_script(script, &[], RunOptions::default())
    .await;
  assert_eq!(
    val(&set),
    &serde_json::json!({ "argv": ["/usr/local/bin/acme", "main.js"], "argv0": "/usr/local/bin/acme" })
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn process_is_an_event_emitter() {
  let o = run(
    "let seen = []; const on = (v) => seen.push(v); \
     process.addListener('acme', on); process.once('acme', (v) => seen.push('once:' + v)); \
     process.emit('acme', 1); process.emit('acme', 2); process.removeListener('acme', on); process.emit('acme', 3); \
     return { seen, count: process.listenerCount('acme'), exitListeners: (process.on('exit', () => {}), process.listenerCount('exit')) };",
    Permissions::none(),
  )
  .await;
  let v = val(&o);
  assert_eq!(v["seen"], serde_json::json!([1, "once:1", 2]));
  assert_eq!(v["count"], serde_json::json!(0));
  assert_eq!(v["exitListeners"], serde_json::json!(1));
}
