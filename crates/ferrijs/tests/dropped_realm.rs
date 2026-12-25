#![allow(clippy::expect_used)]
//! A host that drops a realm is rid of all that its script began: nothing fires,
//! nothing is on the wire, no port is taken and no child runs.

use std::io::Read as _;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use ferrijs::js::{Ctx, Function};
use ferrijs::{FnExtension, Permissions, RunOptions, Runtime};

async fn realm(count: &Arc<AtomicU32>) -> Runtime {
  let count = Arc::clone(count);
  let tick = FnExtension::new("tick", move |ctx: &Ctx<'_>| {
    let count = Arc::clone(&count);
    let tick = Function::new(ctx.clone(), move || count.fetch_add(1, Ordering::Relaxed))?;
    ctx.globals().set("tick", tick)
  });
  Runtime::builder()
    .permissions(Permissions::all())
    .extension(tick)
    .build()
    .await
    .expect("a realm")
}

async fn eval(realm: &Runtime, source: &str) -> serde_json::Value {
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{source}\n{error}"))
}

async fn until(what: &str, mut is_so: impl FnMut() -> bool) {
  let started = Instant::now();
  while !is_so() {
    assert!(started.elapsed() < Duration::from_secs(10), "{what}");
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn timers_and_loops_stop() {
  let count = Arc::new(AtomicU32::new(0));
  let realm = realm(&count).await;
  let source = "
    setInterval(tick, 1); setImmediate(function again() { tick(); setImmediate(again) });
    (async () => { while (true) { await new Promise((go) => setTimeout(go, 1)); tick() } })()";
  eval(&realm, source).await;
  until("they run", || count.load(Ordering::Relaxed) > 20).await;
  drop(realm);
  tokio::time::sleep(Duration::from_millis(200)).await;
  let then = count.load(Ordering::Relaxed);
  tokio::time::sleep(Duration::from_millis(300)).await;
  assert_eq!(count.load(Ordering::Relaxed), then);
}

/// Whether the other end of a connection went away.
fn is_closed(peer: &mut TcpStream) -> bool {
  peer.set_nonblocking(true).expect("a socket");
  let mut room = [0; 1024];
  loop {
    match peer.read(&mut room) {
      Ok(0) => return true,
      Ok(_) => {},
      Err(error) => return error.kind() != std::io::ErrorKind::WouldBlock,
    }
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_and_sockets_are_closed() {
  let count = Arc::new(AtomicU32::new(0));
  for begin in [
    "fetch(`http://127.0.0.1:${port}/`).catch(() => {})",
    "require('http').get({ port, host: '127.0.0.1' }).on('error', () => {})",
    "require('net').connect(port, '127.0.0.1').on('error', () => {})",
  ] {
    let server = TcpListener::bind("127.0.0.1:0").expect("a port");
    let port = server.local_addr().expect("an address").port();
    let realm = realm(&count).await;
    eval(&realm, &format!("const port = {port}; {begin}; return 1")).await;
    let accepted = tokio::task::spawn_blocking(move || server.accept().expect("a client").0);
    let mut peer = accepted.await.expect("accepts");
    assert!(!is_closed(&mut peer), "{begin}");
    drop(realm);
    until(begin, || is_closed(&mut peer)).await;
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn servers_give_up_their_port() {
  let count = Arc::new(AtomicU32::new(0));
  for listen in [
    "require('http').createServer(() => {})",
    "require('net').createServer(() => {})",
  ] {
    let realm = realm(&count).await;
    let source = format!(
      "const server = {listen}; await new Promise((go) => server.listen(0, '127.0.0.1', go)); return server.address().port"
    );
    let port = u16::try_from(eval(&realm, &source).await.as_u64().expect("a number")).expect("a port");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());
    drop(realm);
    until(listen, || TcpListener::bind(("127.0.0.1", port)).is_ok()).await;
  }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn children_are_ended() {
  let count = Arc::new(AtomicU32::new(0));
  for start in [
    "spawn('sleep', ['60'])",
    "exec('exec sleep 60')",
    "execFile('sleep', ['60'])",
  ] {
    let realm = realm(&count).await;
    let source =
      format!("const child = require('child_process').{start}; child.on('error', () => {{}}); return child.pid");
    let pid = eval(&realm, &source).await.as_u64().expect("a pid").to_string();
    let is_there = || {
      let mut kill = std::process::Command::new("kill");
      let asked = kill.args(["-0", &pid]).stderr(std::process::Stdio::null()).status();
      asked.expect("kill runs").success()
    };
    assert!(is_there(), "{start}");
    drop(realm);
    until(start, || !is_there()).await;
  }

  // What the script let go of goes on, as in Node.
  for start in [
    "spawn('sleep', ['3'], { detached: true, stdio: 'ignore' })",
    "spawn('sleep', ['3'], { stdio: 'ignore' }).unref() ?? child",
  ] {
    let realm = realm(&count).await;
    let begin = start.replace(".unref() ?? child", "");
    let unref = if begin == start { "" } else { "child.unref();" };
    let source = format!("const child = require('child_process').{begin}; {unref} return child.pid");
    let pid = eval(&realm, &source).await.as_u64().expect("a pid").to_string();
    drop(realm);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut kill = std::process::Command::new("kill");
    assert!(
      kill.args(["-0", &pid]).status().expect("kill runs").success(),
      "{start}"
    );
  }
}
