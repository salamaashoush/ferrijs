//! Connections and listeners: what [`node:net`](super) is a face of, and what
//! `node:http` is built on.
//!
//! The `net` grant is asked about the name a script gave before that name is
//! looked up, and about the address as well where the script did the looking
//! up. The cloud metadata address is refused whatever the grant, wherever it
//! came from, as it is for `fetch`: a socket must not be the way round that. A
//! socket that is a file is read from and written to, so it takes both of those
//! grants.
//!
//! A socket's own futures run in the background set, and a separate one keeps
//! the realm busy for as long as the socket is open and not `unref`'d.

use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;

use rquickjs::class::Trace;
use rquickjs::{Array, Class, Ctx, Function, IntoJs, JsLifetime, Object, Result, Value};
use tokio::io::{AsyncRead as _, AsyncWrite as _, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc};

use super::address::Rules;
use crate::background::turn;
use crate::buffer::Buffer;
use crate::node::system_error;
use crate::permissions::{check_net, check_read, check_write};
use crate::utils::bytes::ObjectBytes;
use crate::utils::literal::Literal as _;

const CHUNK: usize = 64 * 1024;

/// What the handle a script holds and the futures behind it share.
#[derive(Default)]
pub(in crate::node) struct Shared {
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
  /// Whether something waits for it on the realm's behalf.
  kept: Cell<bool>,
  /// Whether whoever has it always waits: a listener, and `node:http`.
  pub exclusive: Cell<bool>,
  /// Whether it is to end with a reset rather than a goodbye.
  resets: Cell<bool>,
  /// Whether something was read that the script has yet to hear of.
  arriving: Cell<bool>,
  /// How much is read at once, where that is less than usual.
  most: Cell<Option<usize>>,
  /// How many bytes came, and how many were given to be sent.
  pub came: Cell<u64>,
  pub sent: Cell<u64>,
}

impl Shared {
  fn open() -> Rc<Self> {
    let shared = Self::default();
    shared.referenced.set(true);
    Rc::new(shared)
  }

  /// Whether the realm has something to wait for here: not where nobody reads
  /// and nothing is being sent, which is as idle as Node has it.
  fn is_busy(&self) -> bool {
    let at_work = self.exclusive.get()
      || self.queued.get() > 0
      || self.securing.get()
      || (self.reading.get() && !self.ended.get())
      || self.stream.borrow().is_none();
    self.referenced.get() && !self.closed.get() && at_work
  }

  fn set(&self, cell: &Cell<bool>, to: bool) {
    if cell.replace(to) != to {
      self.changed.notify_waiters();
    }
  }

  /// One order fewer to carry out.
  pub(in crate::node) fn carried_out(&self) {
    self.queued.set(self.queued.get() - 1);
    if self.ended.get() || !self.reading.get() {
      self.changed.notify_waiters();
    }
  }

  pub(in crate::node) fn close(&self) {
    self.set(&self.closed, true);
  }

  /// Something came: the connection is in use.
  pub(in crate::node) fn tried(self: &Rc<Self>, ctx: &Ctx<'_>) {
    if self.untried.replace(false) {
      self.referenced.set(true);
      keep_busy(ctx, self);
    }
  }

  pub(in crate::node) async fn until(&self, done: impl Fn(&Self) -> bool) {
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
  if !shared.is_busy() || shared.kept.replace(true) {
    return;
  }
  let shared = Rc::clone(shared);
  ctx.spawn(async move {
    shared.until(|s| !s.is_busy()).await;
    shared.kept.set(false);
  });
}

/// What a handle of something else than a connection does with one: it is waited
/// for until it is closed, unless a script says otherwise.
impl Shared {
  pub(in crate::node) fn held(ctx: &Ctx<'_>) -> Rc<Self> {
    let shared = Self::open();
    shared.exclusive.set(true);
    keep_busy(ctx, &shared);
    shared
  }

  pub(in crate::node) fn refer(self: &Rc<Self>, ctx: &Ctx<'_>) {
    self.set(&self.referenced, true);
    keep_busy(ctx, self);
  }

  pub(in crate::node) fn unrefer(&self) {
    self.set(&self.referenced, false);
  }

  pub(in crate::node) fn is_referenced(&self) -> bool {
    self.referenced.get()
  }
}

/// Tell the script, and report what its listener throws.
pub(in crate::node) fn tell<'js>(on_event: &Function<'js>, name: &str, detail: impl IntoJs<'js>) {
  let ctx = on_event.ctx();
  let told = detail
    .into_js(ctx)
    .and_then(|detail| on_event.call::<_, ()>((name, detail)));
  if let Err(error) = told {
    crate::uncaught::report_error(ctx, &error);
  }
  // Each is a turn of the event loop, and its microtasks end with it.
  crate::uncaught::drain(ctx);
}

fn address<'js>(ctx: &Ctx<'js>, address: SocketAddr) -> Result<Object<'js>> {
  let object = Object::new(ctx.clone())?;
  object.write("address", address.ip().to_string())?;
  object.write("family", if address.is_ipv4() { "IPv4" } else { "IPv6" })?;
  object.write("port", address.port())?;
  Ok(object)
}

fn blocked(ip: IpAddr) -> io::Result<()> {
  if ferrijs_permissions::is_metadata_ip(ip) {
    return Err(crate::node::system_error::of(libc::EACCES));
  }
  Ok(())
}

/// Look a name up away from the event loop.
pub(in crate::node) async fn resolve(host: String) -> io::Result<Vec<IpAddr>> {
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

/// Why a connection was not made.
pub(super) enum Failure {
  Lookup,
  Blocked(IpAddr),
  Connect(io::Error, SocketAddr),
}

/// What is to be connected to.
pub(super) enum Target {
  /// A name, and the addresses a script's own lookup found for it.
  Host {
    host: String,
    port: u16,
    found: Option<Vec<IpAddr>>,
  },
  File(PathBuf),
}

/// How a connection is to be made.
pub(super) struct Dial {
  pub target: Target,
  /// 4 or 6, or 0 for either.
  pub family: u8,
  pub local: Option<SocketAddr>,
  /// How long one address has before the next is tried beside it; `None` to try
  /// the first alone.
  pub patience: Option<Duration>,
  pub blocked: Option<Rules>,
}

fn attempted<'js>(ctx: &Ctx<'js>, address: SocketAddr) -> Result<Array<'js>> {
  let told = Array::new(ctx.clone())?;
  told.set(0, address.ip().to_string())?;
  told.set(1, address.port())?;
  told.set(2, if address.is_ipv4() { 4 } else { 6 })?;
  Ok(told)
}

async fn attempt(address: SocketAddr, local: Option<SocketAddr>) -> io::Result<TcpStream> {
  blocked(address.ip())?;
  let socket = if address.is_ipv4() {
    TcpSocket::new_v4()
  } else {
    TcpSocket::new_v6()
  }?;
  if let Some(local) = local {
    socket.bind(local)?;
  }
  socket.connect(address).await
}

/// Each family in its turn, beginning with that of the first.
fn in_turns(addresses: Vec<IpAddr>) -> Vec<IpAddr> {
  let first = addresses.first().is_none_or(IpAddr::is_ipv4);
  let (mut one, mut other): (Vec<_>, Vec<_>) = addresses.into_iter().partition(|ip| ip.is_ipv4() == first);
  let mut all = Vec::with_capacity(one.len() + other.len());
  let (mut one, mut other) = (one.drain(..), other.drain(..));
  loop {
    match (one.next(), other.next()) {
      (None, None) => return all,
      (next, after) => all.extend(next.into_iter().chain(after)),
    }
  }
}

impl Dial {
  async fn addresses(&self, on_event: &Function<'_>) -> std::result::Result<Vec<SocketAddr>, Vec<Failure>> {
    let Target::Host { host, port, found } = &self.target else {
      return Ok(Vec::new());
    };
    let ctx = on_event.ctx();
    let named = host.parse::<IpAddr>().is_err();
    let found = if let Some(found) = found {
      found.clone()
    } else {
      let found = resolve(host.clone()).await.unwrap_or_default();
      if found.is_empty() {
        turn(ctx).await;
        let told = system_error::not_found(ctx, host).and_then(|error| {
          let told = Array::new(ctx.clone())?;
          told.set(0, error)?;
          told.set(1, Value::new_undefined(ctx.clone()))?;
          told.set(2, Value::new_undefined(ctx.clone()))?;
          told.set(3, host.as_str())?;
          Ok(told)
        });
        tell_all(on_event, "lookup", told);
      }
      found
    };
    let mut addresses: Vec<IpAddr> = Vec::new();
    for ip in found {
      let wanted = (self.family != 4 || ip.is_ipv4()) && (self.family != 6 || ip.is_ipv6());
      if wanted && !addresses.contains(&ip) {
        addresses.push(ip);
      }
    }
    if addresses.is_empty() {
      return Err(vec![Failure::Lookup]);
    }
    let mut addresses = in_turns(addresses);
    if self.patience.is_none() {
      addresses.truncate(1);
    }
    if named && matches!(&self.target, Target::Host { found: None, .. }) {
      turn(ctx).await;
      for ip in &addresses {
        let told = (|| {
          let told = Array::new(ctx.clone())?;
          told.set(0, Value::new_null(ctx.clone()))?;
          told.set(1, ip.to_string())?;
          told.set(2, if ip.is_ipv4() { 4 } else { 6 })?;
          told.set(3, host.as_str())?;
          Ok(told)
        })();
        tell_all(on_event, "lookup", told);
      }
    }
    Ok(addresses.into_iter().map(|ip| SocketAddr::new(ip, *port)).collect())
  }

  /// Try the addresses in order, each beside those before it once they have had
  /// their time, until one answers.
  async fn connect(&self, on_event: &Function<'_>) -> std::result::Result<Stream, Vec<Failure>> {
    use futures_util::stream::{FuturesUnordered, StreamExt as _};

    let ctx = on_event.ctx();
    #[cfg(unix)]
    if let Target::File(path) = &self.target {
      // Its error has no address; the path is known to who asked.
      return UnixStream::connect(path).await.map(Stream::Unix).map_err(|error| {
        let nowhere = SocketAddr::from(([0, 0, 0, 0], 0));
        vec![Failure::Connect(error, nowhere)]
      });
    }
    let addresses = self.addresses(on_event).await?;
    let mut left = addresses.into_iter().peekable();
    let mut trying = FuturesUnordered::new();
    let mut failures = Vec::new();
    let mut latest = None;
    loop {
      if let Some(address) = left.next() {
        latest = Some(address);
        turn(ctx).await;
        tell_all(on_event, "attempt", attempted(ctx, address));
        let ip = address.ip();
        if self.blocked.as_ref().is_some_and(|rules| rules.has(ip)) {
          failures.push(Failure::Blocked(ip));
        } else {
          let local = self.local;
          trying.push(async move { (address, attempt(address, local).await) });
        }
      }
      let more = left.peek().is_some();
      let outcome = if trying.is_empty() {
        if more {
          continue;
        }
        return Err(failures);
      } else if let Some(patience) = self.patience.filter(|_| more) {
        tokio::time::timeout(patience, trying.next()).await.unwrap_or_default()
      } else {
        trying.next().await
      };
      match outcome {
        Some((_, Ok(stream))) => return Ok(Stream::Plain(stream)),
        Some((address, Err(error))) => {
          if let Ok(told) = attempted(ctx, address)
            && let Ok(shown) = system_error::connection(ctx, &error, "connect", address)
          {
            turn(ctx).await;
            tell_all(on_event, "attemptFailed", told.set(3, shown).map(|()| told));
          }
          failures.push(Failure::Connect(error, address));
        },
        // This one has had its time.
        None => {
          if let Some(address) = latest {
            turn(ctx).await;
            tell_all(on_event, "attemptTimeout", attempted(ctx, address));
          }
        },
      }
    }
  }
}

/// [`tell`], where making what is to be told may have failed.
fn tell_all<'js>(on_event: &Function<'js>, name: &str, detail: Result<Array<'js>>) {
  match detail {
    Ok(detail) => tell(on_event, name, detail),
    Err(error) => crate::uncaught::report_error(on_event.ctx(), &error),
  }
}

/// Ask for the grants a connection takes.
pub(super) fn may_dial(ctx: &Ctx<'_>, dial: &Dial) -> Result<()> {
  match &dial.target {
    Target::Host { host, port, found } => {
      check_net(ctx, host, Some(*port))?;
      // The script did its own lookup: each address answers for itself as well.
      for ip in found.iter().flatten() {
        check_net(ctx, &ip.to_string(), Some(*port))?;
      }
      Ok(())
    },
    Target::File(path) => {
      check_read(ctx, path)?;
      check_write(ctx, path)
    },
  }
}

/// A handle at once, and `connect`, `data`, `end` and `error` as they come.
/// [`may_dial`] has been asked.
pub(super) fn connect<'js>(ctx: &Ctx<'js>, dial: Dial, on_event: Function<'js>) -> Result<Class<'js, Handle<'js>>> {
  let shared = Shared::open();
  let (handle, writes) = handle(ctx, &shared, matches!(dial.target, Target::Host { .. }))?;
  keep_busy(ctx, &shared);
  let ends = Rc::clone(&writes.stream);
  let ctx = ctx.clone();
  crate::background::spawn(&ctx.clone(), async move {
    let dialled = tokio::select! {
      () = shared.until(|s| s.closed.get()) => return,
      dialled = dial.connect(&on_event) => dialled,
    };
    turn(&ctx).await;
    match dialled {
      Ok(stream) => {
        ends.replace(stream.ends());
        // In its place first, so that what a listener writes at once goes at
        // once.
        shared.stream.replace(Some(stream));
        tell(&on_event, "connect", ());
        // Nobody may want to read it.
        shared.changed.notify_waiters();
        relay(shared, writes, on_event, Vec::new()).await;
      },
      Err(failures) => {
        shared.close();
        match failed(&ctx, &dial, failures) {
          Ok(error) => tell(&on_event, "error", error),
          Err(error) => crate::uncaught::report_error(&ctx, &error),
        }
      },
    }
  });
  Ok(handle)
}

fn failed<'js>(ctx: &Ctx<'js>, dial: &Dial, failures: Vec<Failure>) -> Result<Value<'js>> {
  let mut errors = Vec::with_capacity(failures.len());
  for failure in failures {
    errors.push(match (failure, &dial.target) {
      (Failure::Lookup, Target::Host { host, .. }) => system_error::not_found(ctx, host)?,
      (Failure::Connect(error, _), Target::File(path)) => {
        system_error::on_file(ctx, &error, "connect", &path.to_string_lossy())?
      },
      (Failure::Connect(error, address), _) => system_error::connection(ctx, &error, "connect", address)?,
      (Failure::Blocked(ip), _) => {
        let message = format!("IP({ip}) is blocked by net.BlockList");
        let thrown = crate::node::coded(ctx, "Error", "ERR_IP_BLOCKED", &message);
        crate::utils::native::caught(ctx, thrown)?
      },
      (Failure::Lookup, Target::File(_)) => Value::new_undefined(ctx.clone()),
    });
  }
  if errors.len() == 1 {
    return Ok(errors.remove(0));
  }
  let first = errors.first().and_then(Value::as_object).cloned();
  let class: rquickjs::function::Constructor<'js> = ctx.globals().read("AggregateError")?;
  let error: Object<'js> = class.construct((errors,))?;
  if let Some(first) = first {
    error.write("code", first.read::<Value<'js>>("code")?)?;
  }
  Ok(error.into_value())
}

pub(in crate::node) enum Order<'js> {
  #[cfg(feature = "tls")]
  /// Go on in TLS, with what the script had read already before the rest.
  Secure(crate::node::tls::Setup<'js>, Vec<u8>),
  Write(Vec<u8>, Function<'js>),
  /// Send what is queued, then say there is no more.
  Finish(Function<'js>),
  /// Send on what TLS still holds.
  Flush,
  NoDelay(bool),
  KeepAlive(KeepAlive),
  TypeOfService(i32),
}

/// When to ask whether the other side is still there. What is not given is the
/// system's to choose.
#[derive(Clone, Copy, Default)]
pub(in crate::node) struct KeepAlive {
  pub on: bool,
  /// In whole seconds, as the system takes them.
  pub delay: u32,
  pub interval: u32,
  pub count: u32,
}

type Ends = Rc<RefCell<Option<(SocketAddr, SocketAddr)>>>;

pub(in crate::node) struct Orders<'js> {
  pub queue: mpsc::UnboundedReceiver<Order<'js>>,
  stream: Ends,
}

/// What a socket of a script holds of its connection.
#[rquickjs::class]
#[derive(Trace)]
pub struct Handle<'js> {
  #[qjs(skip_trace)]
  shared: Rc<Shared>,
  #[qjs(skip_trace)]
  orders: mpsc::UnboundedSender<Order<'js>>,
  #[qjs(skip_trace)]
  ends: Ends,
  is_tcp: bool,
}

// SAFETY: the values among the orders are of the context the handle is in;
// `Changed` only renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Handle<'js> {
  type Changed<'to> = Handle<'to>;
}

fn handle<'js>(ctx: &Ctx<'js>, shared: &Rc<Shared>, is_tcp: bool) -> Result<(Class<'js, Handle<'js>>, Orders<'js>)> {
  let (orders, queue) = mpsc::unbounded_channel::<Order<'js>>();
  let ends: Ends = Rc::default();
  let handle = Handle {
    shared: Rc::clone(shared),
    orders,
    ends: Rc::clone(&ends),
    is_tcp,
  };
  Ok((Class::instance(ctx.clone(), handle)?, Orders { queue, stream: ends }))
}

impl<'js> Handle<'js> {
  /// Set an option of the system's: at once, where nothing is ahead of it.
  fn option(&self, option: Order<'js>) {
    if self.shared.stream.borrow().is_some() && self.shared.is_clear() {
      self.shared.set_option(&option);
    } else {
      self.order(option);
    }
  }

  fn order(&self, order: Order<'js>) {
    self.shared.queued.set(self.shared.queued.get() + 1);
    let _ = self.orders.send(order);
  }

  pub fn is_tcp(&self) -> bool {
    self.is_tcp
  }

  pub fn came(&self) -> u64 {
    self.shared.came.get()
  }

  pub fn sent(&self) -> u64 {
    self.shared.sent.get()
  }

  /// Send what the system takes at once, which is nearly always all of it, and
  /// answer how much that was.
  pub fn send_now(&self, bytes: &[u8]) -> usize {
    let (sent, flushed) = self.shared.try_write(bytes);
    if !flushed {
      self.order(Order::Flush);
    }
    self.count(sent);
    sent
  }

  /// The same for several pieces that follow each other.
  pub fn send_all_now(&self, pieces: &[io::IoSlice<'_>]) -> usize {
    if let Some(Stream::Plain(tcp)) = &*self.shared.stream.borrow()
      && self.shared.is_clear()
    {
      let sent = tcp.try_write_vectored(pieces).unwrap_or(0);
      self.count(sent);
      return sent;
    }
    let mut sent = 0;
    for piece in pieces {
      let took = self.send_now(piece);
      sent += took;
      if took < piece.len() {
        break;
      }
    }
    sent
  }

  fn count(&self, more: usize) {
    self.shared.sent.set(self.shared.sent.get() + more as u64);
  }

  /// Send it once all before it has gone, and call back then.
  pub fn send(&self, bytes: Vec<u8>, done: Function<'js>) {
    self.count(bytes.len());
    let ctx = done.ctx().clone();
    self.order(Order::Write(bytes, done));
    keep_busy(&ctx, &self.shared);
  }

  pub(super) fn keep_alive(&self, how: KeepAlive) {
    self.option(Order::KeepAlive(how));
  }

  /// Go on in TLS. What arrives before the handshake is over is part of it, and
  /// never the script's to read: from here on, not when its turn comes.
  #[cfg(feature = "tls")]
  pub(in crate::node) fn secure(&self, setup: crate::node::tls::Setup<'js>, ahead: Vec<u8>) {
    self.shared.set(&self.shared.securing, true);
    self.order(Order::Secure(setup, ahead));
  }

  pub fn set_type_of_service(&self, to: i32) {
    self.option(Order::TypeOfService(to));
  }

  pub fn type_of_service(&self) -> io::Result<i32> {
    match &*self.shared.stream.borrow() {
      Some(stream) => stream.tcp().map_or(Ok(0), service::get),
      None => Ok(0),
    }
  }

  /// Have the realm wait for it, or not.
  pub fn hold(&self, ctx: &Ctx<'_>) {
    self.shared.refer(ctx);
  }

  pub fn let_go(&self) {
    self.shared.unrefer();
  }

  /// A descriptor of its own for the same connection, to give to a program.
  #[cfg(unix)]
  pub(in crate::node) fn share(&self) -> io::Result<crate::node::child_process::Descriptor> {
    use std::os::fd::AsFd as _;

    match &*self.shared.stream.borrow() {
      Some(Stream::Unix(stream)) => stream.as_fd().try_clone_to_owned(),
      Some(Stream::Plain(stream)) => stream.as_fd().try_clone_to_owned(),
      _ => Err(crate::node::system_error::of(libc::EBADF)),
    }
  }

  #[cfg(not(unix))]
  pub(in crate::node) fn share(&self) -> io::Result<crate::node::child_process::Descriptor> {
    Err(crate::node::system_error::of(libc::EBADF))
  }

  /// Whether anything came that nobody has read, by what the system knows now.
  #[cfg(all(unix, feature = "net"))]
  #[allow(unsafe_code)]
  pub(in crate::node) fn has_pending_read(&self) -> bool {
    use std::os::fd::AsRawFd as _;

    let descriptor = match &*self.shared.stream.borrow() {
      Some(Stream::Unix(stream)) => stream.as_raw_fd(),
      Some(stream) => match stream.tcp() {
        Some(stream) => stream.as_raw_fd(),
        None => return self.shared.arriving.get(),
      },
      None => return false,
    };
    let mut byte = 0u8;
    let flags = libc::MSG_PEEK | libc::MSG_DONTWAIT;
    // SAFETY: the descriptor of a live stream, and room for the one byte.
    let count = unsafe { libc::recv(descriptor, (&raw mut byte).cast(), 1, flags) };
    self.shared.arriving.get() || count > 0
  }

  #[cfg(all(not(unix), feature = "net"))]
  pub(in crate::node) fn has_pending_read(&self) -> bool {
    self.shared.arriving.get()
  }

  /// Read no more than that at once.
  pub fn read_at_most(&self, count: usize) {
    self.shared.most.set(Some(count));
  }

  /// End the connection with a reset, dropping what has not been sent.
  pub fn reset(&self) {
    self.shared.resets.set(true);
    self.shared.close();
  }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> Handle<'js> {
  #[qjs(rename = "ref")]
  pub fn refer(&self, ctx: Ctx<'js>) {
    let shared = &self.shared;
    shared.untried.set(false);
    if !shared.closed.get() && !shared.referenced.get() {
      shared.set(&shared.referenced, true);
      keep_busy(&ctx, shared);
    }
  }

  pub fn unref(&self) {
    self.shared.untried.set(false);
    self.shared.set(&self.shared.referenced, false);
  }

  pub fn has_ref(&self) -> bool {
    self.shared.referenced.get()
  }

  pub fn close(&self) {
    self.shared.close();
  }

  #[qjs(rename = "tryWrite")]
  pub fn write_now(&self, ctx: Ctx<'js>, chunk: Value<'js>) -> Result<usize> {
    let bytes = ObjectBytes::from(&ctx, &chunk)?;
    Ok(self.send_now(bytes.as_bytes(&ctx)?))
  }

  pub fn write(&self, ctx: Ctx<'js>, chunk: Value<'js>, done: Function<'js>) -> Result<()> {
    self.send(crate::node::bytes::buffer_source_bytes(&ctx, &chunk)?, done);
    Ok(())
  }

  #[qjs(rename = "tryFinish")]
  pub fn finish_now(&self) -> bool {
    self.shared.try_finish()
  }

  pub fn finish(&self, done: Function<'js>) {
    let ctx = done.ctx().clone();
    self.order(Order::Finish(done));
    keep_busy(&ctx, &self.shared);
  }

  pub fn set_no_delay(&self, on: bool) {
    self.option(Order::NoDelay(on));
  }

  /// The delay and the interval are in whole seconds.
  pub fn set_keep_alive(
    &self,
    on: bool,
    delay: rquickjs::function::Opt<Option<f64>>,
    interval: rquickjs::function::Opt<Option<f64>>,
    count: rquickjs::function::Opt<Option<f64>>,
  ) {
    let how = super::socket::keep_alive_of(on, delay.0.flatten(), interval.0.flatten(), count.0.flatten());
    self.keep_alive(how);
  }

  #[qjs(rename = "setTypeOfService")]
  pub fn serve_as(&self, to: i32) {
    self.set_type_of_service(to);
  }

  pub fn read(&self, ctx: Ctx<'js>, on: bool) {
    self.shared.set(&self.shared.reading, on);
    keep_busy(&ctx, &self.shared);
  }

  #[qjs(get)]
  pub fn reading(&self) -> bool {
    self.shared.reading.get()
  }

  /// This end's address and the other's, once there is a connection between
  /// two that have one.
  pub fn names(&self, ctx: Ctx<'js>) -> Result<Option<Array<'js>>> {
    let Some((local, remote)) = *self.ends.borrow() else {
      return Ok(None);
    };
    let names = Array::new(ctx.clone())?;
    names.set(0, address(&ctx, local)?)?;
    names.set(1, address(&ctx, remote)?)?;
    Ok(Some(names))
  }
}

/// A connection, plain or in TLS.
pub(in crate::node) enum Stream {
  Plain(TcpStream),
  #[cfg(unix)]
  Unix(UnixStream),
  #[cfg(feature = "tls")]
  Tls(Box<tokio_rustls::TlsStream<Under>>),
  /// What only reads: this process's input, and a child's output where that is
  /// no socket.
  Reads(Box<dyn tokio::io::AsyncRead + Unpin>),
  /// What only writes, likewise.
  #[cfg(not(unix))]
  Writes(Box<dyn tokio::io::AsyncWrite + Unpin>),
  /// One end of a pair within the process, for TLS over what is no socket.
  #[cfg(feature = "tls")]
  Within(tokio::io::DuplexStream),
}

impl Stream {
  /// The connection beneath, where it is one of the network.
  pub(in crate::node) fn tcp(&self) -> Option<&TcpStream> {
    match self {
      Self::Plain(stream) => Some(stream),
      #[cfg(unix)]
      Self::Unix(_) => None,
      Self::Reads(_) => None,
      #[cfg(not(unix))]
      Self::Writes(_) => None,
      #[cfg(feature = "tls")]
      Self::Tls(stream) => stream.get_ref().0.stream.tcp(),
      #[cfg(feature = "tls")]
      Self::Within(_) => None,
    }
  }

  fn ends(&self) -> Option<(SocketAddr, SocketAddr)> {
    let tcp = self.tcp()?;
    tcp.local_addr().ok().zip(tcp.peer_addr().ok())
  }

  pub(in crate::node) fn poll_read(&mut self, cx: &mut Context<'_>, into: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
    match self {
      Self::Plain(stream) => Pin::new(stream).poll_read(cx, into),
      #[cfg(unix)]
      Self::Unix(stream) => Pin::new(stream).poll_read(cx, into),
      Self::Reads(stream) => Pin::new(stream).poll_read(cx, into),
      #[cfg(not(unix))]
      Self::Writes(_) => Poll::Ready(Ok(())),
      #[cfg(feature = "tls")]
      Self::Within(stream) => Pin::new(stream).poll_read(cx, into),
      #[cfg(feature = "tls")]
      Self::Tls(stream) => Pin::new(stream).poll_read(cx, into).map(|read| match read {
        // Closed without TLS's own goodbye, as many servers do.
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        read => read,
      }),
    }
  }

  pub(in crate::node) fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
    match self {
      Self::Plain(stream) => Pin::new(stream).poll_write(cx, bytes),
      #[cfg(unix)]
      Self::Unix(stream) => Pin::new(stream).poll_write(cx, bytes),
      #[cfg(not(unix))]
      Self::Writes(stream) => Pin::new(stream).poll_write(cx, bytes),
      Self::Reads(_) => Poll::Ready(Err(io::ErrorKind::Unsupported.into())),
      #[cfg(feature = "tls")]
      Self::Within(stream) => Pin::new(stream).poll_write(cx, bytes),
      #[cfg(feature = "tls")]
      Self::Tls(stream) => Pin::new(stream).poll_write(cx, bytes),
    }
  }

  pub(in crate::node) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    match self {
      Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
      #[cfg(unix)]
      Self::Unix(stream) => Pin::new(stream).poll_flush(cx),
      #[cfg(not(unix))]
      Self::Writes(stream) => Pin::new(stream).poll_flush(cx),
      Self::Reads(_) => Poll::Ready(Ok(())),
      #[cfg(feature = "tls")]
      Self::Within(stream) => Pin::new(stream).poll_flush(cx),
      #[cfg(feature = "tls")]
      Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
    }
  }

  pub(in crate::node) fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    match self {
      Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
      #[cfg(unix)]
      Self::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
      #[cfg(not(unix))]
      Self::Writes(stream) => Pin::new(stream).poll_shutdown(cx),
      Self::Reads(_) => Poll::Ready(Ok(())),
      #[cfg(feature = "tls")]
      Self::Within(stream) => Pin::new(stream).poll_shutdown(cx),
      #[cfg(feature = "tls")]
      Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
    }
  }
}

/// What TLS runs over: a stream, and what a script had read of it already.
#[cfg(feature = "tls")]
pub(in crate::node) struct Under {
  ahead: Vec<u8>,
  stream: Stream,
}

#[cfg(feature = "tls")]
impl tokio::io::AsyncRead for Under {
  fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, into: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
    if self.ahead.is_empty() {
      return self.stream.poll_read(cx, into);
    }
    let count = self.ahead.len().min(into.remaining());
    into.put_slice(&self.ahead[..count]);
    self.ahead.drain(..count);
    Poll::Ready(Ok(()))
  }
}

#[cfg(feature = "tls")]
impl tokio::io::AsyncWrite for Under {
  fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
    self.stream.poll_write(cx, bytes)
  }

  fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.stream.poll_flush(cx)
  }

  fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.stream.poll_shutdown(cx)
  }
}

/// A handle for a stream that is connected already.
pub(in crate::node) fn over<'js>(
  ctx: &Ctx<'js>,
  stream: Stream,
  on_event: Function<'js>,
) -> Result<Class<'js, Handle<'js>>> {
  let shared = Shared::open();
  let (handle, orders) = handle(ctx, &shared, false)?;
  shared.stream.replace(Some(stream));
  crate::background::spawn(ctx, relay(shared, orders, on_event, Vec::new()));
  Ok(handle)
}

/// Two handles whose sockets, that `hear` them, are connected to each other.
#[cfg(feature = "tls")]
pub(in crate::node) fn pair<'js>(ctx: &Ctx<'js>, hear: [Function<'js>; 2]) -> Result<[Class<'js, Handle<'js>>; 2]> {
  let (one, other) = tokio::io::duplex(CHUNK);
  let [first, second] = hear;
  Ok([
    over(ctx, Stream::Within(one), first)?,
    over(ctx, Stream::Within(other), second)?,
  ])
}

impl Shared {
  /// Whether a call may go to the stream now, ahead of every order.
  fn is_clear(&self) -> bool {
    self.queued.get() == 0 && !self.closed.get()
  }

  /// Write without waiting: how much went, and whether all of that is out of
  /// this program's hands. A failure is for the queued write to meet.
  pub(in crate::node) fn try_write(&self, bytes: &[u8]) -> (usize, bool) {
    if !self.is_clear() {
      return (0, true);
    }
    match &mut *self.stream.borrow_mut() {
      Some(Stream::Plain(tcp)) => (tcp.try_write(bytes).unwrap_or(0), true),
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

  /// Carry out an order that is one of the system's options.
  pub(in crate::node) fn set_option(&self, order: &Order<'_>) {
    let stream = self.stream.borrow();
    let Some(tcp) = stream.as_ref().and_then(Stream::tcp) else {
      return;
    };
    match order {
      Order::NoDelay(on) => drop(tcp.set_nodelay(*on)),
      Order::KeepAlive(how) => keep_alive(tcp, *how),
      Order::TypeOfService(to) => service::set(tcp, *to),
      _ => {},
    }
  }

  /// Poll the stream. It is borrowed for the poll alone, so that reading,
  /// writing and the script's own writes take turns at it.
  pub(in crate::node) async fn stream<R>(
    &self,
    mut poll: impl FnMut(&mut Stream, &mut Context<'_>) -> Poll<io::Result<R>>,
  ) -> io::Result<R> {
    poll_fn(|cx| match &mut *self.stream.borrow_mut() {
      Some(stream) => poll(stream, cx),
      None => Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
    })
    .await
  }

  pub(in crate::node) async fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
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

/// Move the bytes of a stream that is in its place both ways, until the script
/// closes the socket. `arrived` has been read of it.
pub(in crate::node) async fn relay<'js>(
  shared: Rc<Shared>,
  mut orders: Orders<'js>,
  on_event: Function<'js>,
  arrived: Vec<u8>,
) {
  let ctx = on_event.ctx().clone();
  if !arrived.is_empty() {
    shared.came.set(shared.came.get() + arrived.len() as u64);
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
        let most = shared.most.get().unwrap_or(CHUNK).clamp(1, CHUNK);
        let mut into = ReadBuf::new(&mut chunk[..most]);
        let mut stream = shared.stream.borrow_mut();
        let Some(stream) = &mut *stream else {
          return Poll::Pending;
        };
        stream
          .poll_read(cx, &mut into)
          .map(|read| Some(read.map(|()| into.filled().len())))
      });
      let read = read.await;
      shared.arriving.set(matches!(read, Some(Ok(1..))));
      turn(&ctx).await;
      shared.arriving.set(false);
      match read {
        // Closed by what had its turn first.
        _ if shared.closed.get() => return,
        None => {},
        Some(Ok(0)) => {
          shared.set(&shared.ended, true);
          tell(&on_event, "end", ());
          return;
        },
        Some(Ok(count)) => {
          shared.tried(&ctx);
          shared.came.set(shared.came.get() + count as u64);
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
        order @ (Order::NoDelay(_) | Order::KeepAlive(_) | Order::TypeOfService(_)) => {
          shared.set_option(&order);
          shared.carried_out();
          continue;
        },
        #[cfg(feature = "tls")]
        Order::Secure(setup, ahead) => {
          let Some(stream) = shared.stream.take() else {
            return;
          };
          match Box::pin(setup.shake(&ctx, Under { ahead, stream })).await {
            Ok((secured, how)) => {
              shared.stream.replace(Some(Stream::Tls(Box::new(secured))));
              shared.set(&shared.securing, false);
              shared.carried_out();
              turn(&ctx).await;
              match how.into_js(&ctx) {
                Ok(how) => tell(&on_event, "secure", how),
                Err(error) => crate::uncaught::report_error(&ctx, &error),
              }
              continue;
            },
            Err(failure) => {
              turn(&ctx).await;
              if let Ok(error) = failure.into_js(&ctx) {
                tell(&on_event, "error", error);
              }
              return;
            },
          }
        },
      };
      shared.carried_out();
      turn(&ctx).await;
      let error = match outcome {
        Ok(()) => Value::new_null(ctx.clone()),
        Err(error) => system_error::call(&ctx, &error, syscall).unwrap_or_else(|_| Value::new_undefined(ctx.clone())),
      };
      if let Err(error) = done.call::<_, ()>((error,)) {
        crate::uncaught::report_error(&ctx, &error);
      }
      crate::uncaught::drain(&ctx);
    }
  };
  tokio::select! {
    biased;
    () = shared.until(|s| s.closed.get()) => {},
    _ = async { tokio::join!(reads, writes) } => {},
  }
  let_go(&shared, &mut orders);
}

/// Close a connection, or reset it where that was asked for.
pub(in crate::node) fn let_go(shared: &Shared, orders: &mut Orders<'_>) {
  shared.close();
  let Some(mut stream) = shared.stream.take() else {
    return;
  };
  if shared.resets.get() {
    if let Some(tcp) = stream.tcp() {
      let _ = tcp.set_zero_linger();
    }
    return;
  }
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

/// Set an option that is an int.
#[cfg(unix)]
fn set_option(stream: &TcpStream, level: libc::c_int, name: libc::c_int, value: libc::c_int) {
  use std::os::fd::AsRawFd as _;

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
}

#[cfg(unix)]
fn keep_alive(stream: &TcpStream, how: KeepAlive) {
  #[cfg(target_vendor = "apple")]
  const IDLE: libc::c_int = libc::TCP_KEEPALIVE;
  #[cfg(not(target_vendor = "apple"))]
  const IDLE: libc::c_int = libc::TCP_KEEPIDLE;
  set_option(stream, libc::SOL_SOCKET, libc::SO_KEEPALIVE, libc::c_int::from(how.on));
  if !how.on {
    return;
  }
  for (name, value) in [
    (IDLE, how.delay),
    (libc::TCP_KEEPINTVL, how.interval),
    (libc::TCP_KEEPCNT, how.count),
  ] {
    if value > 0 {
      set_option(
        stream,
        libc::IPPROTO_TCP,
        name,
        libc::c_int::try_from(value).unwrap_or(libc::c_int::MAX),
      );
    }
  }
}
#[cfg(not(unix))]
fn keep_alive(_stream: &TcpStream, how: KeepAlive) {
  let KeepAlive {
    on,
    delay,
    interval,
    count,
  } = how;
  tracing::debug!(
    on,
    delay,
    interval,
    count,
    "whether a connection is kept alive is left to the system"
  );
}

/// `IP_TOS`, or what IPv6 has for it.
#[cfg(unix)]
mod service {
  use super::{TcpStream, io, set_option};

  fn option(stream: &TcpStream) -> (libc::c_int, libc::c_int) {
    if stream.local_addr().is_ok_and(|address| address.is_ipv6()) {
      (libc::IPPROTO_IPV6, libc::IPV6_TCLASS)
    } else {
      (libc::IPPROTO_IP, libc::IP_TOS)
    }
  }

  pub fn set(stream: &TcpStream, to: i32) {
    let (level, name) = option(stream);
    set_option(stream, level, name, to);
  }

  pub fn get(stream: &TcpStream) -> io::Result<i32> {
    use std::os::fd::AsRawFd as _;

    let (level, name) = option(stream);
    let mut value: libc::c_int = 0;
    let mut length = libc::socklen_t::try_from(size_of::<libc::c_int>()).unwrap_or(4);
    // SAFETY: the descriptor is the live stream's, and the answer an int with
    // room for one.
    #[allow(unsafe_code)]
    let done = unsafe {
      libc::getsockopt(
        stream.as_raw_fd(),
        level,
        name,
        (&raw mut value).cast(),
        &raw mut length,
      )
    };
    if done == 0 {
      Ok(value)
    } else {
      Err(io::Error::last_os_error())
    }
  }
}
#[cfg(not(unix))]
mod service {
  use super::{TcpStream, io};

  pub fn set(_stream: &TcpStream, _to: i32) {}

  pub fn get(_stream: &TcpStream) -> io::Result<i32> {
    Ok(0)
  }
}

// ---- listening

/// Where to listen.
pub(super) enum Place {
  Address {
    ip: IpAddr,
    port: u16,
    only_v6: bool,
    share: bool,
  },
  /// `everybody` is the mode added for who is neither its owner nor in its
  /// group.
  File { path: PathBuf, everybody: u32 },
}

enum Listener {
  Tcp(TcpListener),
  #[cfg(unix)]
  Unix(UnixListener, PathBuf),
}

impl Listener {
  async fn accept(&self) -> io::Result<Stream> {
    match self {
      Self::Tcp(listener) => listener.accept().await.map(|(stream, _)| Stream::Plain(stream)),
      #[cfg(unix)]
      Self::Unix(listener, _) => listener.accept().await.map(|(stream, _)| Stream::Unix(stream)),
    }
  }
}

#[cfg(unix)]
impl Drop for Listener {
  fn drop(&mut self) {
    if let Self::Unix(_, path) = self {
      // The file is of use to nobody without who listens on it.
      let _ = std::fs::remove_file(path);
    }
  }
}

/// What a server of a script holds of its listener.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
pub struct Listening<'js> {
  #[qjs(skip_trace)]
  shared: Rc<Shared>,
  /// Its address, or its path.
  name: Value<'js>,
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> Listening<'js> {
  #[qjs(rename = "ref")]
  pub fn refer(&self, ctx: Ctx<'js>) {
    let shared = &self.shared;
    if !shared.closed.get() && !shared.referenced.get() {
      shared.set(&shared.referenced, true);
      keep_busy(&ctx, shared);
    }
  }

  pub fn unref(&self) {
    self.shared.set(&self.shared.referenced, false);
  }

  pub fn has_ref(&self) -> bool {
    self.shared.referenced.get()
  }

  pub fn close(&self) {
    self.shared.close();
  }

  #[qjs(get)]
  pub fn name(&self) -> Value<'js> {
    self.name.clone()
  }
}

pub(super) fn may_listen(ctx: &Ctx<'_>, place: &Place) -> Result<()> {
  match place {
    Place::Address { ip, port, .. } => check_net(ctx, &ip.to_string(), (*port != 0).then_some(*port)),
    Place::File { path, .. } => {
      check_read(ctx, path)?;
      check_write(ctx, path)
    },
  }
}

fn bind(place: &Place, backlog: u32) -> io::Result<Listener> {
  match place {
    Place::Address {
      ip,
      port,
      only_v6,
      share,
    } => {
      let socket = if ip.is_ipv4() {
        TcpSocket::new_v4()
      } else {
        TcpSocket::new_v6()
      }?;
      #[cfg(unix)]
      {
        use std::os::fd::AsRawFd as _;

        socket.set_reuseaddr(true)?;
        if *share {
          socket.set_reuseport(true)?;
        }
        if *only_v6 && ip.is_ipv6() {
          let on: libc::c_int = 1;
          // SAFETY: the descriptor is the live socket's, and the option an int
          // that outlives the call.
          #[allow(unsafe_code)]
          unsafe {
            libc::setsockopt(
              socket.as_raw_fd(),
              libc::IPPROTO_IPV6,
              libc::IPV6_V6ONLY,
              (&raw const on).cast(),
              libc::socklen_t::try_from(size_of::<libc::c_int>()).unwrap_or(4),
            )
          };
        }
      }
      #[cfg(not(unix))]
      let _ = (only_v6, share);
      socket.bind(SocketAddr::new(*ip, *port))?;
      socket.listen(backlog).map(Listener::Tcp)
    },
    #[cfg(unix)]
    Place::File { path, everybody } => {
      use std::os::unix::fs::PermissionsExt as _;

      let listener = UnixListener::bind(path).map(|listener| Listener::Unix(listener, path.clone()))?;
      if *everybody != 0 {
        let mode = std::fs::metadata(path)?.permissions().mode();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | everybody))?;
      }
      Ok(listener)
    },
    #[cfg(not(unix))]
    Place::File { path, everybody } => {
      tracing::debug!(?path, everybody, "a socket cannot be a file here");
      Err(io::ErrorKind::Unsupported.into())
    },
  }
}

/// Bound at once, or the error; then `connection` with a socket's handle for
/// each. [`may_listen`] has been asked.
pub(super) fn listen<'js>(
  ctx: &Ctx<'js>,
  place: &Place,
  backlog: u32,
  on_event: Function<'js>,
) -> Result<std::result::Result<Class<'js, Listening<'js>>, Value<'js>>> {
  let listener = match bind(place, backlog) {
    Ok(listener) => listener,
    Err(error) => {
      return match place {
        Place::Address { ip, port, .. } => {
          system_error::connection(ctx, &error, "listen", SocketAddr::new(*ip, *port)).map(Err)
        },
        Place::File { path, .. } => system_error::on_file(ctx, &error, "listen", &path.to_string_lossy()).map(Err),
      };
    },
  };
  let shared = Shared::open();
  shared.exclusive.set(true);
  let name = match &listener {
    Listener::Tcp(listener) => match listener.local_addr() {
      Ok(local) => address(ctx, local)?.into_value(),
      Err(_) => Value::new_null(ctx.clone()),
    },
    #[cfg(unix)]
    Listener::Unix(_, path) => path.to_string_lossy().into_owned().into_js(ctx)?,
  };
  let listening = Listening {
    shared: Rc::clone(&shared),
    name,
  };
  keep_busy(ctx, &shared);
  let ctx = ctx.clone();
  crate::background::spawn(&ctx.clone(), async move {
    loop {
      let accepted = tokio::select! {
        biased;
        () = shared.until(|s| s.closed.get()) => return,
        accepted = listener.accept() => accepted,
      };
      match accepted {
        Ok(stream) => {
          turn(&ctx).await;
          if shared.closed.get() {
            return;
          }
          if let Err(error) = accept(&ctx, stream, &on_event, shared.referenced.get()) {
            crate::uncaught::report_error(&ctx, &error);
          }
          crate::uncaught::drain(&ctx);
        },
        // Out of descriptors, most likely: trying again at once would spin.
        Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
      }
    }
  });
  Class::instance(listening.name.ctx().clone(), listening).map(Ok)
}

/// Hand a connection to the script, which answers with what hears its events.
fn accept<'js>(ctx: &Ctx<'js>, stream: Stream, on_event: &Function<'js>, awaited: bool) -> Result<()> {
  let shared = Shared::open();
  shared.referenced.set(awaited);
  shared.untried.set(!awaited);
  let (handle, orders) = handle(ctx, &shared, stream.tcp().is_some())?;
  orders.stream.replace(stream.ends());
  shared.stream.replace(Some(stream));
  let heard: Value<'js> = on_event.call(("connection", handle.clone()))?;
  if let Some(listener) = heard.as_function() {
    keep_busy(ctx, &shared);
    crate::background::spawn(ctx, relay(shared, orders, listener.clone(), Vec::new()));
  } else if let Some(plan) = heard.as_object() {
    // `node:http` has the connection to itself.
    shared.exclusive.set(true);
    keep_busy(ctx, &shared);
    #[cfg(feature = "net")]
    {
      let talk = crate::node::http::Talk::open(ctx, plan, handle, &shared)?;
      crate::background::spawn(ctx, talk.go_on(shared, orders));
    }
    #[cfg(not(feature = "net"))]
    let _ = (plan, handle, orders);
  }
  Ok(())
}
