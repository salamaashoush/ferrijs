//! TCP for `node:net` (`net.js`), and what `node:http` is built on.
//!
//! The `net` grant is asked about the name a script gave before that name is
//! looked up, and about the address as well where the script did the looking
//! up. The cloud metadata address is refused whatever the grant, wherever it
//! came from, as it is for `fetch`: a socket must not be the way round that.
//!
//! A socket's own futures run in the background set, and a separate one keeps
//! the realm busy for as long as the socket is open and not `unref`'d.

use std::cell::{Cell, RefCell};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;
use std::time::Duration;

use rquickjs::function::{Func, Opt};
use rquickjs::{Array, Ctx, Function, IntoJs, Object, Result, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Notify, mpsc};

use super::bundled::{Bundled, bundled_module};
use super::system_error;
use crate::buffer::Buffer;
use crate::permissions::check_net;

static NET: Bundled = Bundled::new("ferrijs:net", include_str!("net.js"));

const CHUNK: usize = 64 * 1024;

/// What the handle a script holds and the futures behind it share.
#[derive(Default)]
struct Shared {
  /// Whether the realm waits for it.
  referenced: Cell<bool>,
  closed: Cell<bool>,
  /// Whether the script wants what arrives. Nothing is read otherwise, so a
  /// slow reader holds the sender back.
  reading: Cell<bool>,
  changed: Notify,
}

impl Shared {
  fn open() -> Rc<Self> {
    let shared = Self::default();
    shared.referenced.set(true);
    Rc::new(shared)
  }

  fn set(&self, cell: &Cell<bool>, to: bool) {
    if cell.replace(to) != to {
      self.changed.notify_waiters();
    }
  }

  fn close(&self) {
    self.set(&self.closed, true);
  }

  async fn until(&self, done: impl Fn(&Self) -> bool) {
    loop {
      let changed = self.changed.notified();
      if done(self) {
        return;
      }
      changed.await;
    }
  }
}

/// Keep the realm busy until the handle is closed or `unref`'d.
fn keep_busy(ctx: &Ctx<'_>, shared: &Rc<Shared>) {
  let shared = Rc::clone(shared);
  ctx.spawn(async move { shared.until(|s| s.closed.get() || !s.referenced.get()).await });
}

fn lifetime_methods<'js>(ctx: &Ctx<'js>, handle: &Object<'js>, shared: &Rc<Shared>) -> Result<()> {
  let of = Rc::clone(shared);
  handle.set(
    "ref",
    Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if !of.closed.get() && !of.referenced.get() {
        of.set(&of.referenced, true);
        keep_busy(&ctx, &of);
      }
    })?,
  )?;
  let of = Rc::clone(shared);
  handle.set(
    "unref",
    Function::new(ctx.clone(), move || of.set(&of.referenced, false))?,
  )?;
  let of = Rc::clone(shared);
  handle.set("hasRef", Function::new(ctx.clone(), move || of.referenced.get())?)?;
  let of = Rc::clone(shared);
  handle.set("close", Function::new(ctx.clone(), move || of.close())?)
}

/// Tell the script, and report what its listener throws.
fn tell<'js>(on_event: &Function<'js>, name: &str, detail: impl IntoJs<'js>) {
  let ctx = on_event.ctx();
  let told = detail
    .into_js(ctx)
    .and_then(|detail| on_event.call::<_, ()>((name, detail)));
  if let Err(error) = told {
    crate::uncaught::report_error(ctx, &error);
  }
  // Each is a turn of the event loop, and its microtasks end with it.
  let _ = ctx.drain_jobs();
}

fn address<'js>(ctx: &Ctx<'js>, address: SocketAddr) -> Result<Object<'js>> {
  let object = Object::new(ctx.clone())?;
  object.set("address", address.ip().to_string())?;
  object.set("family", if address.is_ipv4() { "IPv4" } else { "IPv6" })?;
  object.set("port", address.port())?;
  Ok(object)
}

fn blocked(ip: IpAddr) -> io::Result<()> {
  if ferrijs_permissions::is_metadata_ip(ip) {
    return Err(io::Error::from_raw_os_error(libc::EACCES));
  }
  Ok(())
}

/// Look a name up away from the event loop.
async fn resolve(host: String) -> io::Result<Vec<IpAddr>> {
  if let Ok(ip) = host.parse() {
    return Ok(vec![ip]);
  }
  Ok(
    tokio::net::lookup_host((host, 0))
      .await?
      .map(|address| address.ip())
      .collect(),
  )
}

/// `lookup(host, callback)`: every address of a name.
fn lookup<'js>(ctx: Ctx<'js>, host: String, callback: Function<'js>) -> Result<()> {
  check_net(&ctx, &host, None)?;
  ctx.clone().spawn(async move {
    let outcome = resolve(host.clone()).await;
    let told = (|| {
      let found = Array::new(ctx.clone())?;
      let addresses = match outcome {
        Ok(addresses) if !addresses.is_empty() => addresses,
        _ => return callback.call::<_, ()>((system_error::not_found(&ctx, &host)?,)),
      };
      for (index, ip) in addresses.into_iter().enumerate() {
        let entry = Object::new(ctx.clone())?;
        entry.set("address", ip.to_string())?;
        entry.set("family", if ip.is_ipv4() { 4 } else { 6 })?;
        found.set(index, entry)?;
      }
      callback.call::<_, ()>((Value::new_null(ctx.clone()), found))
    })();
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
  Ok(())
}

/// Why a connection was not made.
enum Failure {
  Lookup,
  Connect(io::Error, SocketAddr),
}

async fn dial(
  host: String,
  port: u16,
  family: u8,
  local: Option<SocketAddr>,
) -> std::result::Result<TcpStream, Failure> {
  let addresses = resolve(host).await.map_err(|_| Failure::Lookup)?;
  let mut failure = Failure::Lookup;
  for ip in addresses {
    if (family == 4 && !ip.is_ipv4()) || (family == 6 && !ip.is_ipv6()) {
      continue;
    }
    let address = SocketAddr::new(ip, port);
    let attempt = async {
      blocked(ip)?;
      let socket = if ip.is_ipv4() {
        TcpSocket::new_v4()
      } else {
        TcpSocket::new_v6()
      }?;
      if let Some(local) = local {
        socket.bind(local)?;
      }
      socket.connect(address).await
    };
    match attempt.await {
      Ok(stream) => return Ok(stream),
      Err(error) => failure = Failure::Connect(error, address),
    }
  }
  Err(failure)
}

/// `connect(options, onEvent)`: a handle at once, and `connect`, `data`, `end`
/// and `error` as they come.
fn connect<'js>(ctx: Ctx<'js>, options: Object<'js>, on_event: Function<'js>) -> Result<Object<'js>> {
  let host: String = options.get("host")?;
  let port: u16 = options.get("port")?;
  let family: Option<u8> = options.get("family")?;
  check_net(&ctx, &host, Some(port))?;
  // The script did its own lookup: the address answers for itself as well.
  let resolved: Option<String> = options.get("address")?;
  if let Some(resolved) = &resolved {
    check_net(&ctx, resolved, Some(port))?;
  }
  let local_address: Option<String> = options.get("localAddress")?;
  let local_port: Option<u16> = options.get("localPort")?;
  let local = (local_address.is_some() || local_port.is_some()).then(|| {
    let ip = local_address.and_then(|text| text.parse().ok());
    SocketAddr::new(ip.unwrap_or(IpAddr::from([0, 0, 0, 0])), local_port.unwrap_or(0))
  });

  let shared = Shared::open();
  let (handle, writes) = socket_handle(&ctx, &shared)?;
  keep_busy(&ctx, &shared);
  let stream_slot = Rc::clone(&writes.stream);
  crate::background::spawn(&ctx.clone(), async move {
    let target = resolved.unwrap_or_else(|| host.clone());
    let dialled = tokio::select! {
      () = shared.until(|s| s.closed.get()) => return,
      dialled = dial(target, port, family.unwrap_or(0), local) => dialled,
    };
    match dialled {
      Ok(stream) => {
        stream_slot.replace(stream.local_addr().ok().zip(stream.peer_addr().ok()));
        run(stream, shared, writes, on_event, true).await;
      },
      Err(failure) => {
        let error = match failure {
          Failure::Lookup => system_error::not_found(&ctx, &host),
          Failure::Connect(error, address) => system_error::connection(&ctx, &error, "connect", address),
        };
        shared.close();
        if let Ok(error) = error {
          tell(&on_event, "error", error);
        }
      },
    }
  });
  Ok(handle)
}

enum Order<'js> {
  Write(Vec<u8>, Function<'js>),
  /// Send what is queued, then say there is no more.
  Finish(Function<'js>),
  NoDelay(bool),
  KeepAlive(bool, Duration),
}

type Ends = Rc<RefCell<Option<(SocketAddr, SocketAddr)>>>;

struct Orders<'js> {
  queue: mpsc::UnboundedReceiver<Order<'js>>,
  stream: Ends,
}

fn socket_handle<'js>(ctx: &Ctx<'js>, shared: &Rc<Shared>) -> Result<(Object<'js>, Orders<'js>)> {
  let (sender, queue) = mpsc::unbounded_channel::<Order<'js>>();
  let ends: Ends = Rc::default();
  let handle = Object::new(ctx.clone())?;
  lifetime_methods(ctx, &handle, shared)?;

  let send = sender.clone();
  handle.set(
    "write",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, chunk: Value<'js>, done: Function<'js>| -> Result<()> {
        let bytes = super::bytes::buffer_source_bytes(&ctx, &chunk)?;
        let _ = send.send(Order::Write(bytes, done));
        Ok(())
      },
    )?,
  )?;
  let send = sender.clone();
  handle.set(
    "finish",
    Function::new(ctx.clone(), move |done: Function<'js>| {
      let _ = send.send(Order::Finish(done));
    })?,
  )?;
  let send = sender.clone();
  handle.set(
    "setNoDelay",
    Function::new(ctx.clone(), move |on: bool| {
      let _ = send.send(Order::NoDelay(on));
    })?,
  )?;
  handle.set(
    "setKeepAlive",
    Function::new(ctx.clone(), move |on: bool, delay: f64| {
      let delay = Duration::try_from_secs_f64(delay.max(0.0) / 1000.0).unwrap_or_default();
      let _ = sender.send(Order::KeepAlive(on, delay));
    })?,
  )?;
  let of = Rc::clone(shared);
  handle.set(
    "read",
    Function::new(ctx.clone(), move |on: bool| of.set(&of.reading, on))?,
  )?;
  let known = Rc::clone(&ends);
  handle.set(
    "names",
    Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Option<Array<'js>>> {
      let Some((local, remote)) = *known.borrow() else {
        return Ok(None);
      };
      let names = Array::new(ctx.clone())?;
      names.set(0, address(&ctx, local)?)?;
      names.set(1, address(&ctx, remote)?)?;
      Ok(Some(names))
    })?,
  )?;
  Ok((handle, Orders { queue, stream: ends }))
}

/// Move bytes both ways until the script closes the socket.
async fn run<'js>(
  stream: TcpStream,
  shared: Rc<Shared>,
  mut orders: Orders<'js>,
  on_event: Function<'js>,
  announce: bool,
) {
  let ctx = on_event.ctx().clone();
  if announce {
    tell(&on_event, "connect", ());
  }
  let (mut reader, mut writer) = stream.into_split();
  let reads = async {
    let mut chunk = vec![0; CHUNK];
    loop {
      shared.until(|s| s.reading.get()).await;
      match reader.read(&mut chunk).await {
        Ok(0) => {
          tell(&on_event, "end", ());
          return;
        },
        Ok(count) => tell(&on_event, "data", Buffer(chunk[..count].to_vec())),
        Err(error) => {
          if let Ok(error) = system_error::call(&ctx, &error, "read") {
            tell(&on_event, "error", error);
          }
          return;
        },
      }
    }
  };
  let writes = async {
    while let Some(order) = orders.queue.recv().await {
      let (outcome, done, syscall) = match order {
        Order::Write(bytes, done) => (writer.write_all(&bytes).await, done, "write"),
        Order::Finish(done) => (writer.shutdown().await, done, "shutdown"),
        Order::NoDelay(on) => {
          let _ = writer.as_ref().set_nodelay(on);
          continue;
        },
        Order::KeepAlive(on, delay) => {
          keep_alive(writer.as_ref(), on, delay);
          continue;
        },
      };
      let error = match outcome {
        Ok(()) => Value::new_null(ctx.clone()),
        Err(error) => system_error::call(&ctx, &error, syscall).unwrap_or_else(|_| Value::new_undefined(ctx.clone())),
      };
      if let Err(error) = done.call::<_, ()>((error,)) {
        crate::uncaught::report_error(&ctx, &error);
      }
      let _ = ctx.drain_jobs();
    }
  };
  tokio::select! {
    biased;
    () = shared.until(|s| s.closed.get()) => {},
    _ = async { tokio::join!(reads, writes) } => {},
  }
  shared.close();
  // What was written just before the socket was destroyed still goes, as far
  // as the system takes it at once: Node would have passed it on already.
  while let Ok(order) = orders.queue.try_recv() {
    let Order::Write(bytes, _) = order else { continue };
    if writer.try_write(&bytes).ok() != Some(bytes.len()) {
      break;
    }
  }
}

#[cfg(unix)]
fn keep_alive(stream: &TcpStream, on: bool, delay: Duration) {
  use std::os::fd::AsRawFd as _;

  #[cfg(target_vendor = "apple")]
  const IDLE: libc::c_int = libc::TCP_KEEPALIVE;
  #[cfg(not(target_vendor = "apple"))]
  const IDLE: libc::c_int = libc::TCP_KEEPIDLE;
  let set = |level, name, value: libc::c_int| {
    // SAFETY: the descriptor is the live stream's, and the option an int that
    // outlives the call.
    #[allow(unsafe_code)]
    unsafe {
      libc::setsockopt(
        stream.as_raw_fd(),
        level,
        name,
        (&raw const value).cast(),
        libc::socklen_t::try_from(size_of::<libc::c_int>()).unwrap_or(4),
      )
    };
  };
  set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, libc::c_int::from(on));
  if on && delay >= Duration::from_secs(1) {
    set(
      libc::IPPROTO_TCP,
      IDLE,
      libc::c_int::try_from(delay.as_secs()).unwrap_or(libc::c_int::MAX),
    );
  }
}
#[cfg(not(unix))]
fn keep_alive(_stream: &TcpStream, _on: bool, _delay: Duration) {}

/// `listen(host, port, backlog, onEvent)`: bound at once, or a throw; then a
/// `connection` with a socket's handle for each.
fn listen<'js>(ctx: Ctx<'js>, host: String, port: u16, backlog: u32, on_event: Function<'js>) -> Result<Object<'js>> {
  check_net(&ctx, &host, (port != 0).then_some(port))?;
  let ip: IpAddr = host
    .parse()
    .map_err(|_| crate::node::coded(&ctx, "TypeError", "ERR_INVALID_ADDRESS", "Invalid address"))?;
  let wanted = SocketAddr::new(ip, port);
  let bound = (|| -> io::Result<TcpListener> {
    let socket = if ip.is_ipv4() {
      TcpSocket::new_v4()
    } else {
      TcpSocket::new_v6()
    }?;
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.bind(wanted)?;
    socket.listen(backlog)
  })();
  let listener = match bound {
    Ok(listener) => listener,
    Err(error) => return Err(ctx.throw(system_error::connection(&ctx, &error, "listen", wanted)?)),
  };

  let shared = Shared::open();
  let handle = Object::new(ctx.clone())?;
  lifetime_methods(&ctx, &handle, &shared)?;
  if let Ok(local) = listener.local_addr() {
    handle.set("name", address(&ctx, local)?)?;
  }
  keep_busy(&ctx, &shared);
  crate::background::spawn(&ctx.clone(), async move {
    loop {
      let accepted = tokio::select! {
        biased;
        () = shared.until(|s| s.closed.get()) => return,
        accepted = listener.accept() => accepted,
      };
      match accepted {
        Ok((stream, _)) => {
          if let Err(error) = accept(&ctx, stream, &on_event) {
            crate::uncaught::report_error(&ctx, &error);
          }
          let _ = ctx.drain_jobs();
        },
        // Out of descriptors, most likely: trying again at once would spin.
        Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
      }
    }
  });
  Ok(handle)
}

/// Hand a connection to the script, which answers with what hears its events.
fn accept<'js>(ctx: &Ctx<'js>, stream: TcpStream, on_event: &Function<'js>) -> Result<()> {
  let shared = Shared::open();
  let (handle, orders) = socket_handle(ctx, &shared)?;
  orders
    .stream
    .replace(stream.local_addr().ok().zip(stream.peer_addr().ok()));
  let Some(listener) = on_event.call::<_, Option<Function<'js>>>(("connection", handle))? else {
    return Ok(());
  };
  keep_busy(ctx, &shared);
  crate::background::spawn(ctx, run(stream, shared, orders, listener, false));
  Ok(())
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let native = Object::new(ctx.clone())?;
  native.set("connect", Func::from(connect))?;
  native.set("listen", Func::from(listen))?;
  native.set("lookup", Func::from(lookup))?;
  native.set(
    "isIP",
    Func::from(|text: Opt<Value<'_>>| {
      let text = text.0.and_then(|text| text.get::<rquickjs::Coerced<String>>().ok());
      // A zone names an interface, which `IpAddr` has no place for.
      let ip = text.as_ref().map(|text| match text.split_once('%') {
        Some((address, zone)) if address.contains(':') && !zone.is_empty() => address,
        _ => text.as_str(),
      });
      match ip.and_then(|ip| ip.parse::<IpAddr>().ok()) {
        Some(IpAddr::V4(_)) => 4,
        Some(IpAddr::V6(_)) => 6,
        None => 0,
      }
    }),
  )?;
  let deps = Object::new(ctx.clone())?;
  deps.set("stream", super::stream::stream_namespace(ctx)?)?;
  deps.set("events", crate::modules::events_namespace(ctx)?)?;
  deps.set("Buffer", ctx.globals().get::<_, Value<'js>>("Buffer")?)?;
  let load: Function<'js> = NET.evaluate(ctx)?.get()?;
  load.call((native, deps))
}

bundled_module!(
  /// `import net from 'node:net'`.
  NetModule,
  build,
  [
    "BlockList",
    "Server",
    "Socket",
    "SocketAddress",
    "Stream",
    "connect",
    "createConnection",
    "createServer",
    "getDefaultAutoSelectFamily",
    "getDefaultAutoSelectFamilyAttemptTimeout",
    "isIP",
    "isIPv4",
    "isIPv6",
    "setDefaultAutoSelectFamily",
    "setDefaultAutoSelectFamilyAttemptTimeout"
  ]
);
