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
use std::future::poll_fn;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;

use rquickjs::function::{Func, Opt};
use rquickjs::{Array, Ctx, Function, IntoJs, Object, Result, Value};
use tokio::io::{AsyncRead as _, AsyncWrite as _, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Notify, mpsc};

use super::bundled::{Bundled, bundled_module};
use super::system_error;
use crate::buffer::Buffer;
use crate::permissions::check_net;
use crate::utils::bytes::ObjectBytes;

static NET: Bundled = Bundled::new("ferrijs:net", include_str!("net.js"));

const CHUNK: usize = 64 * 1024;

/// What the handle a script holds and the futures behind it share.
#[derive(Default)]
pub(super) struct Shared {
  /// Whether the realm waits for it.
  referenced: Cell<bool>,
  pub closed: Cell<bool>,
  /// Whether the script wants what arrives. Nothing is read otherwise, so a
  /// slow reader holds the sender back.
  pub reading: Cell<bool>,
  /// Whether it waits for a first byte before it keeps the realm busy, as a
  /// connection to an `unref`'d server does.
  untried: Cell<bool>,
  /// Whether the other side has finished sending.
  ended: Cell<bool>,
  /// Whether a handshake has the stream to itself.
  securing: Cell<bool>,
  /// The connection, once there is one.
  pub stream: RefCell<Option<Stream>>,
  /// Orders given and not yet carried out.
  pub queued: Cell<usize>,
  pub changed: Notify,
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

  /// One order fewer to carry out.
  pub(super) fn carried_out(&self) {
    self.queued.set(self.queued.get() - 1);
    if self.ended.get() {
      self.changed.notify_waiters();
    }
  }

  pub(super) fn close(&self) {
    self.set(&self.closed, true);
  }

  /// Something came: the connection is in use.
  pub(super) fn tried(self: &Rc<Self>, ctx: &Ctx<'_>) {
    if self.untried.replace(false) {
      self.referenced.set(true);
      keep_busy(ctx, self);
    }
  }

  pub(super) async fn until(&self, done: impl Fn(&Self) -> bool) {
    loop {
      let changed = self.changed.notified();
      if done(self) {
        return;
      }
      changed.await;
    }
  }
}

/// Keep the realm busy until the handle is closed or `unref`'d, or has nothing
/// more to hear and nothing to send: Node does not wait for such a socket.
fn keep_busy(ctx: &Ctx<'_>, shared: &Rc<Shared>) {
  let shared = Rc::clone(shared);
  ctx.spawn(async move {
    shared
      .until(|s| s.closed.get() || !s.referenced.get() || (s.ended.get() && s.queued.get() == 0))
      .await;
  });
}

fn lifetime_methods<'js>(ctx: &Ctx<'js>, handle: &Object<'js>, shared: &Rc<Shared>) -> Result<()> {
  let of = Rc::clone(shared);
  handle.set(
    "ref",
    Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      of.untried.set(false);
      if !of.closed.get() && !of.referenced.get() {
        of.set(&of.referenced, true);
        keep_busy(&ctx, &of);
      }
    })?,
  )?;
  let of = Rc::clone(shared);
  handle.set(
    "unref",
    Function::new(ctx.clone(), move || {
      of.untried.set(false);
      of.set(&of.referenced, false);
    })?,
  )?;
  let of = Rc::clone(shared);
  handle.set("hasRef", Function::new(ctx.clone(), move || of.referenced.get())?)?;
  let of = Rc::clone(shared);
  handle.set("close", Function::new(ctx.clone(), move || of.close())?)
}

/// Tell the script, and report what its listener throws.
pub(super) fn tell<'js>(on_event: &Function<'js>, name: &str, detail: impl IntoJs<'js>) {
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
pub(super) async fn resolve(host: String) -> io::Result<Vec<IpAddr>> {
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
pub(super) fn lookup<'js>(ctx: Ctx<'js>, host: String, callback: Function<'js>) -> Result<()> {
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
        tell(&on_event, "connect", ());
        run(stream, shared, writes, on_event, Vec::new()).await;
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

pub(super) enum Order<'js> {
  /// Go on in TLS.
  #[cfg(feature = "tls")]
  Secure(super::tls::Setup),
  Write(Vec<u8>, Function<'js>),
  /// Send what is queued, then say there is no more.
  Finish(Function<'js>),
  /// Send on what TLS still holds.
  Flush,
  NoDelay(bool),
  KeepAlive(bool, Duration),
}

type Ends = Rc<RefCell<Option<(SocketAddr, SocketAddr)>>>;

pub(super) struct Orders<'js> {
  pub queue: mpsc::UnboundedReceiver<Order<'js>>,
  stream: Ends,
}

fn socket_handle<'js>(ctx: &Ctx<'js>, shared: &Rc<Shared>) -> Result<(Object<'js>, Orders<'js>)> {
  let (sender, queue) = mpsc::unbounded_channel::<Order<'js>>();
  let ends: Ends = Rc::default();
  let handle = Object::new(ctx.clone())?;
  lifetime_methods(ctx, &handle, shared)?;
  let of = Rc::clone(shared);
  let order = move |order: Order<'js>| {
    of.queued.set(of.queued.get() + 1);
    let _ = sender.send(order);
  };

  // Straight to the system when nothing is ahead of it, which is nearly
  // always. Answers how much it took: the caller queues the rest.
  let of = Rc::clone(shared);
  let flush = order.clone();
  handle.set(
    "tryWrite",
    Function::new(ctx.clone(), move |ctx: Ctx<'js>, chunk: Value<'js>| -> Result<usize> {
      let bytes = ObjectBytes::from(&ctx, &chunk)?;
      let bytes = bytes.as_bytes(&ctx)?;
      let (sent, flushed) = of.try_write(bytes);
      if !flushed {
        flush(Order::Flush);
      }
      Ok(sent)
    })?,
  )?;
  let of = Rc::clone(shared);
  handle.set("tryFinish", Function::new(ctx.clone(), move || of.try_finish())?)?;
  let send = order.clone();
  handle.set(
    "write",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, chunk: Value<'js>, done: Function<'js>| -> Result<()> {
        send(Order::Write(super::bytes::buffer_source_bytes(&ctx, &chunk)?, done));
        Ok(())
      },
    )?,
  )?;
  let send = order.clone();
  handle.set(
    "finish",
    Function::new(ctx.clone(), move |done: Function<'js>| send(Order::Finish(done)))?,
  )?;
  let send = order.clone();
  handle.set(
    "setNoDelay",
    Function::new(ctx.clone(), move |on: bool| send(Order::NoDelay(on)))?,
  )?;
  #[cfg(feature = "tls")]
  {
    let send = order.clone();
    let of = Rc::clone(shared);
    handle.set(
      "secure",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| -> Result<()> {
        let setup = super::tls::Setup::read(&ctx, &options)?;
        // From here on, not when its turn comes: what arrives before the
        // handshake is over is part of it, and never the script's to read.
        of.set(&of.securing, true);
        send(Order::Secure(setup));
        Ok(())
      })?,
    )?;
  }
  handle.set(
    "setKeepAlive",
    Function::new(ctx.clone(), move |on: bool, delay: f64| {
      let delay = Duration::try_from_secs_f64(delay.max(0.0) / 1000.0).unwrap_or_default();
      order(Order::KeepAlive(on, delay));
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

/// A connection, plain or in TLS.
pub(super) enum Stream {
  Plain(TcpStream),
  #[cfg(feature = "tls")]
  Tls(Box<tokio_rustls::TlsStream<TcpStream>>),
}

impl Stream {
  pub(super) fn tcp(&self) -> &TcpStream {
    match self {
      Self::Plain(stream) => stream,
      #[cfg(feature = "tls")]
      Self::Tls(stream) => stream.get_ref().0,
    }
  }

  pub(super) fn poll_read(&mut self, cx: &mut Context<'_>, into: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
    match self {
      Self::Plain(stream) => Pin::new(stream).poll_read(cx, into),
      #[cfg(feature = "tls")]
      Self::Tls(stream) => Pin::new(stream).poll_read(cx, into).map(|read| match read {
        // Closed without TLS's own goodbye, as many servers do.
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        read => read,
      }),
    }
  }

  fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
    match self {
      Self::Plain(stream) => Pin::new(stream).poll_write(cx, bytes),
      #[cfg(feature = "tls")]
      Self::Tls(stream) => Pin::new(stream).poll_write(cx, bytes),
    }
  }

  fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    match self {
      Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
      #[cfg(feature = "tls")]
      Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
    }
  }

  pub(super) fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    match self {
      Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
      #[cfg(feature = "tls")]
      Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
    }
  }
}

impl Shared {
  /// Whether a call may go to the stream now, ahead of every order.
  fn is_clear(&self) -> bool {
    self.queued.get() == 0 && !self.closed.get()
  }

  /// Write without waiting: how much went, and whether all of that is out of
  /// this program's hands. A failure is for the queued write to meet.
  pub(super) fn try_write(&self, bytes: &[u8]) -> (usize, bool) {
    if !self.is_clear() {
      return (0, true);
    }
    match &mut *self.stream.borrow_mut() {
      Some(Stream::Plain(tcp)) => (tcp.try_write(bytes).unwrap_or(0), true),
      #[cfg(feature = "tls")]
      Some(stream) => {
        // Nobody waits to write, so there is no waker for this to displace.
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut sent = 0;
        while sent < bytes.len() {
          match stream.poll_write(&mut cx, &bytes[sent..]) {
            Poll::Ready(Ok(count)) if count > 0 => sent += count,
            _ => break,
          }
        }
        (sent, sent == 0 || stream.poll_flush(&mut cx).is_ready())
      },
      None => (0, true),
    }
  }

  fn try_finish(&self) -> bool {
    self.is_clear()
      && self.stream.borrow_mut().as_mut().is_some_and(|stream| {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        matches!(stream.poll_shutdown(&mut cx), Poll::Ready(Ok(())))
      })
  }

  /// Poll the stream. It is borrowed for the poll alone, so that reading,
  /// writing and the script's own writes take turns at it.
  pub(super) async fn stream<R>(
    &self,
    mut poll: impl FnMut(&mut Stream, &mut Context<'_>) -> Poll<io::Result<R>>,
  ) -> io::Result<R> {
    poll_fn(|cx| match &mut *self.stream.borrow_mut() {
      Some(stream) => poll(stream, cx),
      None => Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
    })
    .await
  }

  pub(super) async fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
    let mut sent = 0;
    while sent < bytes.len() {
      sent += match self.stream(|stream, cx| stream.poll_write(cx, &bytes[sent..])).await? {
        0 => return Err(io::ErrorKind::WriteZero.into()),
        count => count,
      };
    }
    self.stream(Stream::poll_flush).await
  }
}

/// Move bytes both ways until the script closes the socket.
async fn run<'js>(
  stream: TcpStream,
  shared: Rc<Shared>,
  orders: Orders<'js>,
  on_event: Function<'js>,
  arrived: Vec<u8>,
) {
  shared.stream.replace(Some(Stream::Plain(stream)));
  relay(shared, orders, on_event, arrived).await;
}

/// The same for a stream already in its place, of which `arrived` has been
/// read.
pub(super) async fn relay<'js>(shared: Rc<Shared>, mut orders: Orders<'js>, on_event: Function<'js>, arrived: Vec<u8>) {
  let ctx = on_event.ctx().clone();
  if !arrived.is_empty() {
    tell(&on_event, "data", Buffer(arrived));
  }
  let reads = async {
    let mut chunk = vec![0; CHUNK];
    loop {
      shared.until(|s| s.reading.get() && !s.securing.get()).await;
      let read = poll_fn(|cx| {
        // The handshake started while this was waiting.
        if shared.securing.get() {
          return Poll::Ready(None);
        }
        let mut into = ReadBuf::new(&mut chunk);
        let mut stream = shared.stream.borrow_mut();
        let Some(stream) = &mut *stream else {
          return Poll::Pending;
        };
        stream
          .poll_read(cx, &mut into)
          .map(|read| Some(read.map(|()| into.filled().len())))
      });
      match read.await {
        None => {},
        Some(Ok(0)) => {
          shared.set(&shared.ended, true);
          tell(&on_event, "end", ());
          return;
        },
        Some(Ok(count)) => {
          shared.tried(&ctx);
          tell(&on_event, "data", Buffer(chunk[..count].to_vec()));
        },
        Some(Err(error)) => {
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
        Order::Write(bytes, done) => (shared.write_all(&bytes).await, done, "write"),
        Order::Finish(done) => (shared.stream(Stream::poll_shutdown).await, done, "shutdown"),
        Order::Flush => {
          // The next write meets what is wrong, if anything is.
          let _ = shared.stream(Stream::poll_flush).await;
          shared.carried_out();
          continue;
        },
        Order::NoDelay(on) => {
          if let Some(stream) = &*shared.stream.borrow() {
            let _ = stream.tcp().set_nodelay(on);
          }
          shared.carried_out();
          continue;
        },
        Order::KeepAlive(on, delay) => {
          if let Some(stream) = &*shared.stream.borrow() {
            keep_alive(stream.tcp(), on, delay);
          }
          shared.carried_out();
          continue;
        },
        #[cfg(feature = "tls")]
        Order::Secure(setup) => {
          let Some(Stream::Plain(tcp)) = shared.stream.take() else {
            return;
          };
          match setup.shake(tcp).await {
            Ok((secured, how)) => {
              shared.stream.replace(Some(Stream::Tls(Box::new(secured))));
              shared.set(&shared.securing, false);
              shared.carried_out();
              match how.into_js(&ctx) {
                Ok(how) => tell(&on_event, "secure", how),
                Err(error) => crate::uncaught::report_error(&ctx, &error),
              }
              continue;
            },
            Err(failure) => {
              if let Ok(error) = failure.into_js(&ctx) {
                tell(&on_event, "error", error);
              }
              return;
            },
          }
        },
      };
      shared.carried_out();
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
  let Some(mut stream) = shared.stream.take() else {
    return;
  };
  // What was written just before the socket was destroyed still goes, as far
  // as the system takes it at once: Node would have passed it on already.
  let mut cx = Context::from_waker(std::task::Waker::noop());
  while let Ok(order) = orders.queue.try_recv() {
    let Order::Write(bytes, _) = order else { continue };
    match stream.poll_write(&mut cx, &bytes) {
      Poll::Ready(Ok(count)) if count == bytes.len() => {},
      _ => break,
    }
  }
  let _ = stream.poll_flush(&mut cx);
}

#[cfg(unix)]
pub(super) fn keep_alive(stream: &TcpStream, on: bool, delay: Duration) {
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
pub(super) fn keep_alive(_stream: &TcpStream, _on: bool, _delay: Duration) {}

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
          if let Err(error) = accept(&ctx, stream, &on_event, shared.referenced.get()) {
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
fn accept<'js>(ctx: &Ctx<'js>, stream: TcpStream, on_event: &Function<'js>, awaited: bool) -> Result<()> {
  let shared = Shared::open();
  shared.referenced.set(awaited);
  shared.untried.set(!awaited);
  let (handle, orders) = socket_handle(ctx, &shared)?;
  orders
    .stream
    .replace(stream.local_addr().ok().zip(stream.peer_addr().ok()));
  let heard: Value<'js> = on_event.call(("connection", handle.clone()))?;
  if let Some(listener) = heard.as_function() {
    keep_busy(ctx, &shared);
    crate::background::spawn(ctx, run(stream, shared, orders, listener.clone(), Vec::new()));
  } else if let Some(plan) = heard.as_object() {
    // `node:http` has the connection to itself.
    keep_busy(ctx, &shared);
    shared.stream.replace(Some(Stream::Plain(stream)));
    let talk = super::http_server::Talk::open(ctx, plan, handle, &shared)?;
    crate::background::spawn(ctx, talk.go_on(shared, orders));
  }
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
  let made: Array<'js> = load.call((native, deps))?;
  let _ = ctx.store_userdata(Inner(made.get(1)?));
  made.get(0)
}

/// The parts of `net.js` that `tls.js` and `http.js` build on and no script sees.
#[derive(rquickjs::JsLifetime)]
struct Inner<'js>(Object<'js>);

pub(super) fn inner<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  namespace(ctx)?;
  ctx
    .userdata::<Inner<'js>>()
    .map(|inner| inner.0.clone())
    .ok_or(rquickjs::Error::Unknown)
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
