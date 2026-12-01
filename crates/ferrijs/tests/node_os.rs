#![allow(clippy::expect_used, clippy::unwrap_used)]
//! The native `os` / `node:os` module, over both the ESM import and the
//! `CommonJS` `require` path, checked against what the host actually
//! reports.

use ferrijs::{Permissions, RunOptions, Runtime};

async fn runtime() -> Runtime {
  Runtime::builder()
    .permissions(Permissions::none().allow_all_sys())
    .build()
    .await
    .expect("runtime")
}

async fn run(source: &str, rt: &Runtime) -> serde_json::Value {
  let out = rt
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  match out.result {
    Ok(value) => value,
    Err(error) => panic!("expected ok, got error: {error:?}"),
  }
}

#[tokio::test]
async fn os_reports_the_host_it_runs_on() {
  let rt = runtime().await;

  let value = run(
    r"
      import os from 'node:os';
      export default {
        platform: os.platform(),
        arch: os.arch(),
        type: os.type(),
        release: os.release(),
        version: os.version(),
        machine: os.machine(),
        endianness: os.endianness(),
        eol: os.EOL,
        devNull: os.devNull,
        homedir: os.homedir(),
        tmpdir: os.tmpdir(),
        hostname: os.hostname(),
        parallelism: os.availableParallelism(),
        cpuCount: os.cpus().length,
        firstCpu: os.cpus()[0],
        totalmem: os.totalmem(),
        freemem: os.freemem(),
        uptime: os.uptime(),
        loadavg: os.loadavg(),
        user: os.userInfo(),
        priority: os.getPriority(),
        interfaces: os.networkInterfaces(),
      };
    ",
    &rt,
  )
  .await;

  assert_identity(&value);
  assert_resources(&value);
  assert_user_and_network(&value);
}

/// Who and where the host is: the uname triple, the paths, the constants.
fn assert_identity(value: &serde_json::Value) {
  let expected_platform = if cfg!(target_os = "macos") {
    "darwin"
  } else if cfg!(target_os = "windows") {
    "win32"
  } else {
    "linux"
  };
  let expected_type = if cfg!(target_os = "macos") {
    "Darwin"
  } else if cfg!(target_os = "windows") {
    "Windows_NT"
  } else {
    "Linux"
  };
  assert_eq!(value["platform"], expected_platform);
  assert_eq!(value["type"], expected_type);
  assert_eq!(
    value["endianness"],
    if cfg!(target_endian = "little") { "LE" } else { "BE" }
  );
  assert_eq!(value["eol"], if cfg!(target_os = "windows") { "\r\n" } else { "\n" });
  assert_eq!(
    value["devNull"],
    if cfg!(target_os = "windows") {
      r"\\.\nul"
    } else {
      "/dev/null"
    }
  );
  assert_eq!(
    value["arch"],
    match std::env::consts::ARCH {
      "aarch64" => "arm64",
      "x86_64" => "x64",
      other => other,
    }
  );

  assert!(
    value["release"].as_str().is_some_and(|r| !r.is_empty()),
    "release comes from uname: {value:?}"
  );
  assert!(
    value["version"].as_str().is_some_and(|v| !v.is_empty()),
    "version: {value:?}"
  );
  assert!(
    value["machine"].as_str().is_some_and(|m| !m.is_empty()),
    "machine: {value:?}"
  );
  assert!(
    value["hostname"].as_str().is_some_and(|h| !h.is_empty()),
    "hostname: {value:?}"
  );

  // Windows has no HOME; Node reads USERPROFILE there, and so does the `home`
  // crate this runtime uses.
  let home_var = if cfg!(target_os = "windows") {
    "USERPROFILE"
  } else {
    "HOME"
  };
  assert_eq!(
    value["homedir"].as_str(),
    std::env::var(home_var).ok().as_deref(),
    "homedir matches the environment"
  );
  assert_eq!(
    value["tmpdir"].as_str(),
    std::env::temp_dir().to_str(),
    "tmpdir matches the environment"
  );
}

/// What the host has: CPUs, memory, uptime, load.
fn assert_resources(value: &serde_json::Value) {
  assert!(value["parallelism"].as_u64().is_some_and(|n| n > 0));
  assert!(value["cpuCount"].as_u64().is_some_and(|n| n > 0));
  assert!(value["totalmem"].as_u64().is_some_and(|n| n > 0), "totalmem: {value:?}");
  let total = value["totalmem"].as_u64().unwrap_or(0);
  assert!(
    value["freemem"].as_u64().is_some_and(|n| n > 0 && n <= total),
    "freemem is within totalmem: {value:?}"
  );
  assert!(value["uptime"].as_u64().is_some_and(|n| n > 0), "uptime: {value:?}");
  assert_eq!(value["loadavg"].as_array().map(Vec::len), Some(3));

  // The vendored upstream reports every CPU time as a hardcoded 0. These come
  // from /proc/stat, host_processor_info or NtQuerySystemInformation, so a
  // machine that has run long enough to reach this assertion has spent time
  // somewhere.
  let times = &value["firstCpu"]["times"];
  let busy: u64 = ["user", "nice", "sys", "idle", "irq"]
    .iter()
    .filter_map(|k| times[*k].as_u64())
    .sum();
  assert!(busy > 0, "cpu times are read from the kernel, not zeroed: {times:?}");
  assert!(
    value["firstCpu"]["model"].as_str().is_some_and(|m| !m.is_empty()),
    "cpu model: {value:?}"
  );
}

/// Who is running it, and what it is attached to.
fn assert_user_and_network(value: &serde_json::Value) {
  let user = &value["user"];
  // Node reports uid and gid as -1 on Windows, which has no such ids, and
  // leaves shell null there.
  if cfg!(target_os = "windows") {
    assert_eq!(user["uid"].as_i64(), Some(-1), "userInfo uid: {user:?}");
    assert_eq!(user["gid"].as_i64(), Some(-1), "userInfo gid: {user:?}");
    assert!(user["shell"].is_null(), "userInfo shell: {user:?}");
  } else {
    assert!(user["uid"].as_u64().is_some(), "userInfo uid: {user:?}");
    assert!(user["gid"].as_u64().is_some(), "userInfo gid: {user:?}");
    assert!(
      user["shell"].as_str().is_some_and(|s| s.starts_with('/')),
      "userInfo shell: {user:?}"
    );
  }
  assert!(
    user["username"].as_str().is_some_and(|u| !u.is_empty()),
    "userInfo username comes from the password database: {user:?}"
  );
  assert!(value["priority"].as_i64().is_some(), "getPriority: {value:?}");

  let interfaces = value["interfaces"].as_object().expect("networkInterfaces object");
  let entries: Vec<serde_json::Value> = interfaces
    .values()
    .flat_map(|entries| entries.as_array().cloned().unwrap_or_default())
    .collect();
  assert!(!entries.is_empty(), "no interfaces in {interfaces:?}");

  // Every host has a loopback, and Node marks it internal. `sysinfo` does not
  // enumerate Windows' loopback pseudo-interface, so it is absent there and
  // this runtime differs from Node on that one entry; the shape of whatever
  // interfaces it does report is still checked.
  let loopback = entries.iter().find(|entry| entry["address"] == "127.0.0.1");
  if cfg!(target_os = "windows") && loopback.is_none() {
    for entry in &entries {
      assert!(
        entry["cidr"].as_str().is_some_and(|c| c.contains('/')),
        "interface cidr: {entry:?}"
      );
      assert!(
        matches!(entry["family"].as_str(), Some("IPv4" | "IPv6")),
        "family: {entry:?}"
      );
    }
    return;
  }
  let loopback = loopback.unwrap_or_else(|| panic!("no loopback interface in {interfaces:?}"));
  assert_eq!(loopback["family"], "IPv4");
  assert_eq!(loopback["internal"], serde_json::Value::Bool(true));
  assert_eq!(loopback["netmask"], "255.0.0.0");
  assert!(
    loopback["cidr"].as_str().is_some_and(|c| c.starts_with("127.0.0.1/")),
    "loopback cidr: {loopback:?}"
  );
}

#[tokio::test]
async fn os_serves_the_same_surface_through_require() {
  let rt = runtime().await;

  let value = run(
    r"
      const os = require('os');
      const named = require('node:os');
      export default {
        platform: os.platform(),
        sameThroughPrefixedSpecifier: named.platform() === os.platform(),
        keys: Object.keys(os).sort(),
      };
    ",
    &rt,
  )
  .await;

  assert_eq!(
    value["platform"],
    if cfg!(target_os = "macos") {
      "darwin"
    } else if cfg!(target_os = "windows") {
      "win32"
    } else {
      "linux"
    }
  );
  assert_eq!(value["sameThroughPrefixedSpecifier"], serde_json::Value::Bool(true));

  // The require namespace must carry the whole documented surface, not a
  // subset of what the ESM path exports.
  let keys: Vec<&str> = value["keys"]
    .as_array()
    .expect("keys")
    .iter()
    .filter_map(serde_json::Value::as_str)
    .collect();
  for expected in [
    "EOL",
    "arch",
    "availableParallelism",
    "constants",
    "cpus",
    "devNull",
    "endianness",
    "freemem",
    "getPriority",
    "homedir",
    "hostname",
    "loadavg",
    "machine",
    "networkInterfaces",
    "platform",
    "release",
    "setPriority",
    "tmpdir",
    "totalmem",
    "type",
    "uptime",
    "userInfo",
    "version",
  ] {
    assert!(
      keys.contains(&expected),
      "require('os') is missing {expected}: {keys:?}"
    );
  }
}

#[tokio::test]
async fn os_constants_carry_the_platform_numbers() {
  let rt = runtime().await;
  let value = run(
    r"
      import os from 'node:os';
      import { constants } from 'node:os';
      export default {
        same: os.constants === constants,
        enoent: os.constants.errno.ENOENT,
        ebadf: os.constants.errno.EBADF,
        sigterm: os.constants.signals.SIGTERM,
        normal: os.constants.priority.PRIORITY_NORMAL,
      };
    ",
    &rt,
  )
  .await;
  assert_eq!(value["same"], serde_json::json!(true));
  // The three numbers every POSIX platform and the Windows CRT share.
  assert_eq!(value["enoent"], serde_json::json!(2));
  assert_eq!(value["ebadf"], serde_json::json!(9));
  assert_eq!(value["sigterm"], serde_json::json!(15));
  assert_eq!(value["normal"], serde_json::json!(0));
}
