//! `node:dns`. `lookup` is the system's, as `node:net` uses it.
//! The rest asks a name server itself, since the system has no call for the
//! records other than addresses.
//!
//! A name is checked against the `net` grant before it is asked about: the
//! question reaches whoever runs that domain, which is a way out like any
//! other.

use std::cell::Cell;
use std::fmt::Write as _;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use rquickjs::class::Trace;
use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Array, Class, Ctx, Function, IntoJs as _, JsLifetime, Object, Promise, Result, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpSocket, UdpSocket};

use super::bundled::bundled_module;
use super::net::{ADDRCONFIG, ALL, V4MAPPED};
use super::render::text_of;
use super::{check, coded, system_error};
use crate::events::extended::hidden;
use crate::permissions::{check_net, check_sys};
use crate::utils::native::{Call, Native, apply, caught, class, methods, native};

/// The name servers the system is set up with.
fn system_servers() -> Vec<SocketAddr> {
  std::fs::read_to_string("/etc/resolv.conf")
    .unwrap_or_default()
    .lines()
    .filter_map(|line| line.split_whitespace().collect::<Vec<_>>().try_into().ok())
    .filter_map(|[word, address]: [&str; 2]| (word == "nameserver").then(|| address.parse::<IpAddr>().ok())?)
    .map(|address| SocketAddr::new(address, 53))
    .collect()
}

/// Why there is no answer, by the names `node:dns` gives.
type Failure = &'static str;

fn question(id: u16, name: &str, kind: u16) -> std::result::Result<Vec<u8>, Failure> {
  // One question, with recursion asked for.
  let mut message = Vec::with_capacity(name.len() + 18);
  message.extend(id.to_be_bytes());
  message.extend([1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
  for label in name.trim_end_matches('.').split('.') {
    let length = u8::try_from(label.len())
      .ok()
      .filter(|length| (1..=63).contains(length));
    message.push(length.ok_or("EBADNAME")?);
    message.extend(label.as_bytes());
  }
  if message.len() > 12 + 254 {
    return Err("EBADNAME");
  }
  message.push(0);
  message.extend(kind.to_be_bytes());
  message.extend([0, 1]);
  Ok(message)
}

/// The addresses a resolver asks from, for each family it was given one for.
type Local = (Option<Ipv4Addr>, Option<Ipv6Addr>);

async fn exchange(server: SocketAddr, local: Local, sent: &[u8]) -> io::Result<Vec<u8>> {
  let any: IpAddr = if server.is_ipv4() {
    local.0.unwrap_or(Ipv4Addr::UNSPECIFIED).into()
  } else {
    local.1.unwrap_or(Ipv6Addr::UNSPECIFIED).into()
  };
  let socket = UdpSocket::bind((any, 0)).await?;
  // Connected, so only that server's datagrams are let in.
  socket.connect(server).await?;
  socket.send(sent).await?;
  let mut answer = vec![0; 4096];
  loop {
    let count = socket.recv(&mut answer).await?;
    // An answer to another question is somebody guessing, or late.
    if count < sent.len() || answer[..2] != sent[..2] || !answer[12..sent.len()].eq_ignore_ascii_case(&sent[12..]) {
      continue;
    }
    if answer[2] & 2 == 0 {
      answer.truncate(count);
      return Ok(answer);
    }
    break;
  }
  // Too long for a datagram.
  let socket = if server.is_ipv4() {
    TcpSocket::new_v4()
  } else {
    TcpSocket::new_v6()
  }?;
  socket.bind((any, 0).into())?;
  let mut stream = socket.connect(server).await?;
  let length = u16::try_from(sent.len()).unwrap_or(u16::MAX);
  stream.write_all(&length.to_be_bytes()).await?;
  stream.write_all(sent).await?;
  let mut answer = vec![0; usize::from(stream.read_u16().await?)];
  stream.read_exact(&mut answer).await?;
  if answer.len() < sent.len() || answer[..2] != sent[..2] {
    return Err(io::ErrorKind::InvalidData.into());
  }
  Ok(answer)
}

async fn ask(
  servers: Vec<SocketAddr>,
  local: Local,
  name: String,
  kind: u16,
  timeout: Duration,
  tries: u32,
) -> std::result::Result<Vec<u8>, Failure> {
  let sent = question(rand::random(), &name, kind)?;
  let mut failure = "ECONNREFUSED";
  for _ in 0..tries {
    for server in &servers {
      match tokio::time::timeout(timeout, exchange(*server, local, &sent)).await {
        Err(_) => failure = "ETIMEOUT",
        Ok(Err(_)) => failure = "ECONNREFUSED",
        Ok(Ok(answer)) => match answer[3] & 15 {
          0 => return Ok(answer),
          1 => return Err("EFORMERR"),
          3 => return Err("ENOTFOUND"),
          // Another server may do better.
          2 => failure = "ESERVFAIL",
          4 => failure = "ENOTIMP",
          _ => failure = "EREFUSED",
        },
      }
    }
  }
  Err(failure)
}

/// A walk over a message, in which nothing is where it says without a check.
struct Reader<'a> {
  message: &'a [u8],
  at: usize,
}

impl<'a> Reader<'a> {
  fn take(&mut self, count: usize) -> Option<&'a [u8]> {
    let taken = self.message.get(self.at..self.at.checked_add(count)?)?;
    self.at += count;
    Some(taken)
  }

  fn u8(&mut self) -> Option<u8> {
    self.take(1).map(|bytes| bytes[0])
  }

  fn u16(&mut self) -> Option<u16> {
    self.take(2).map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
  }

  fn u32(&mut self) -> Option<u32> {
    self
      .take(4)
      .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
  }

  fn text(&mut self) -> Option<String> {
    let length = self.u8()?;
    self
      .take(length.into())
      .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
  }

  /// A name, which may go on elsewhere in the message, and must not do so in
  /// circles.
  fn name(&mut self) -> Option<String> {
    let mut name = String::new();
    let mut after = None;
    let mut jumps = 0;
    loop {
      let length = self.u8()?;
      if length >= 0xc0 {
        let to = usize::from(length & 0x3f) << 8 | usize::from(self.u8()?);
        after.get_or_insert(self.at);
        jumps += 1;
        if jumps > 64 {
          return None;
        }
        self.at = to;
        continue;
      }
      if length == 0 {
        break;
      }
      if !name.is_empty() {
        name.push('.');
      }
      name.push_str(&String::from_utf8_lossy(self.take(length.into())?));
      if name.len() > 1024 {
        return None;
      }
    }
    if let Some(after) = after {
      self.at = after;
    }
    Some(name)
  }
}

const A: u16 = 1;
const NS: u16 = 2;
const CNAME: u16 = 5;
const SOA: u16 = 6;
const PTR: u16 = 12;
const MX: u16 = 15;
const TXT: u16 = 16;
const AAAA: u16 = 28;
const SRV: u16 = 33;
const NAPTR: u16 = 35;
const TLSA: u16 = 52;
const CAA: u16 = 257;
const ANY: u16 = 255;

/// The answers of `kind`, as `node:dns` gives them.
fn records<'js>(ctx: &Ctx<'js>, message: &[u8], kind: u16) -> Result<Option<Array<'js>>> {
  let found = Array::new(ctx.clone())?;
  let mut reader = Reader { message, at: 4 };
  let read = |reader: &mut Reader<'_>| -> Option<(u16, usize, u32)> {
    reader.name()?;
    let kind = reader.u16()?;
    reader.u16()?;
    let ttl = reader.u32()?;
    let length = reader.u16()?;
    let end = reader.at + usize::from(length);
    (end <= reader.message.len()).then_some((kind, end, ttl))
  };
  let (Some(questions), Some(answers)) = (reader.u16(), reader.u16()) else {
    return Ok(None);
  };
  reader.at = 12;
  for _ in 0..questions {
    if reader.name().is_none() || reader.take(4).is_none() {
      return Ok(None);
    }
  }
  for _ in 0..answers {
    let Some((of, end, ttl)) = read(&mut reader) else {
      return Ok(None);
    };
    if kind == ANY {
      if let Some((_, name)) = KINDS.iter().find(|(known, _)| *known == of) {
        let Some(record) = record(ctx, &mut reader, of, end, ttl)? else {
          return Ok(None);
        };
        found.set(found.len(), labelled(record, name)?)?;
      }
    } else if of == kind {
      let Some(record) = record(ctx, &mut reader, kind, end, ttl)? else {
        return Ok(None);
      };
      found.set(found.len(), record)?;
    }
    reader.at = end;
  }
  Ok(Some(found))
}

const KINDS: &[(u16, &str)] = &[
  (A, "A"),
  (AAAA, "AAAA"),
  (NS, "NS"),
  (CNAME, "CNAME"),
  (PTR, "PTR"),
  (TXT, "TXT"),
  (MX, "MX"),
  (SRV, "SRV"),
  (SOA, "SOA"),
  (NAPTR, "NAPTR"),
  (TLSA, "TLSA"),
  (CAA, "CAA"),
];

/// A record among others of every kind, which says of which it is.
fn labelled<'js>(record: Value<'js>, name: &str) -> Result<Object<'js>> {
  let object = match record.as_object() {
    Some(object) if !record.is_array() => object.clone(),
    _ => {
      let object = Object::new(record.ctx().clone())?;
      object.set(if record.is_array() { "entries" } else { "value" }, record)?;
      object
    },
  };
  object.set("type", name)?;
  Ok(object)
}

fn record<'js>(ctx: &Ctx<'js>, reader: &mut Reader<'_>, kind: u16, end: usize, ttl: u32) -> Result<Option<Value<'js>>> {
  macro_rules! read {
    ($read:expr) => {
      match $read {
        Some(value) => value,
        None => return Ok(None),
      }
    };
  }
  let object = Object::new(ctx.clone())?;
  match kind {
    A => {
      let bytes = read!(reader.take(4));
      object.set(
        "address",
        Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).to_string(),
      )?;
      object.set("ttl", f64::from(ttl))?;
    },
    AAAA => {
      let bytes: [u8; 16] = read!(reader.take(16).and_then(|bytes| bytes.try_into().ok()));
      object.set("address", Ipv6Addr::from(bytes).to_string())?;
      object.set("ttl", f64::from(ttl))?;
    },
    NS | CNAME | PTR => return read!(reader.name()).into_js(ctx).map(Some),
    MX => {
      let priority = read!(reader.u16());
      object.set("exchange", read!(reader.name()))?;
      object.set("priority", priority)?;
    },
    SRV => {
      object.set("priority", read!(reader.u16()))?;
      object.set("weight", read!(reader.u16()))?;
      object.set("port", read!(reader.u16()))?;
      object.set("name", read!(reader.name()))?;
    },
    TXT => {
      let parts = Array::new(ctx.clone())?;
      while reader.at < end {
        parts.set(parts.len(), read!(reader.text()))?;
      }
      return Ok(Some(parts.into_value()));
    },
    SOA => {
      object.set("nsname", read!(reader.name()))?;
      object.set("hostmaster", read!(reader.name()))?;
      for name in ["serial", "refresh", "retry", "expire", "minttl"] {
        object.set(name, f64::from(read!(reader.u32())))?;
      }
    },
    NAPTR => {
      object.set("order", read!(reader.u16()))?;
      object.set("preference", read!(reader.u16()))?;
      for name in ["flags", "service", "regexp"] {
        object.set(name, read!(reader.text()))?;
      }
      object.set("replacement", read!(reader.name()))?;
    },
    TLSA => {
      for name in ["certUsage", "selector", "match"] {
        object.set(name, read!(reader.u8()))?;
      }
      let data = read!(reader.take(end.saturating_sub(reader.at)));
      object.set("data", rquickjs::ArrayBuffer::new_copy(ctx.clone(), data)?)?;
    },
    CAA => {
      object.set("critical", read!(reader.u8()))?;
      let tag = read!(reader.text());
      let value = read!(reader.take(end.saturating_sub(reader.at)));
      object.set(tag, String::from_utf8_lossy(value).into_owned())?;
    },
    _ => return Ok(None),
  }
  if let Some((_, name)) = KINDS.iter().find(|(of, _)| *of == kind && !matches!(kind, A | AAAA)) {
    object.set("type", *name)?;
  }
  Ok(Some(object.into_value()))
}

/// How whoever asked is told: a callback, or a promise.
#[derive(Clone)]
enum Reply<'js> {
  Callback(Function<'js>),
  Promise(Function<'js>, Function<'js>),
}

impl<'js> Reply<'js> {
  fn keep(&self, ctx: &Ctx<'js>, values: Vec<Value<'js>>) -> Result<()> {
    match self {
      Self::Callback(callback) => {
        let mut all = vec![Value::new_null(ctx.clone())];
        all.extend(values);
        apply(callback.as_value(), &Value::new_undefined(ctx.clone()), &all).map(|_| ())
      },
      Self::Promise(resolve, _) => resolve.call((values.into_iter().next(),)),
    }
  }

  fn fail(&self, error: Value<'js>) -> Result<()> {
    match self {
      Self::Callback(callback) => callback.call::<_, Value<'js>>((error,)).map(|_| ()),
      Self::Promise(_, reject) => reject.call((error,)),
    }
  }
}

impl<'js> Reply<'js> {
  /// Throw it to a caller, or reject its promise.
  fn refuse(&self, ctx: &Ctx<'js>, error: rquickjs::Error) -> Result<()> {
    match self {
      Self::Callback(_) => Err(error),
      Self::Promise(..) => self.fail(caught(ctx, error)?),
    }
  }
}

/// A promise that `body` is to settle. What it throws is thrown: wrong arguments
/// are, and only what comes of the question is told through the promise.
fn promised<'js>(ctx: &Ctx<'js>, body: impl FnOnce(Reply<'js>) -> Result<()>) -> Result<Value<'js>> {
  let (promise, resolve, reject) = Promise::new(ctx)?;
  body(Reply::Promise(resolve, reject))?;
  Ok(promise.into_value())
}

fn failure<'js>(ctx: &Ctx<'js>, syscall: &str, code: &str, subject: &str) -> Result<Value<'js>> {
  let class: Constructor<'js> = ctx.globals().get("Error")?;
  let error: Object<'js> = class.construct((format!("{syscall} {code} {subject}"),))?;
  error.set("errno", rquickjs::Undefined)?;
  error.set("code", code)?;
  error.set("syscall", syscall)?;
  error.set("hostname", subject)?;
  Ok(error.into_value())
}

struct Query {
  method: &'static str,
  kind: u16,
  name: &'static str,
  syscall: &'static str,
}

macro_rules! queries {
  ($($method:literal $kind:ident $syscall:literal),+ $(,)?) => {
    &[$(Query { method: $method, kind: $kind, name: stringify!($kind), syscall: $syscall }),+]
  };
}

const QUERIES: &[Query] = queries![
  "resolve4" A "queryA",
  "resolve6" AAAA "queryAaaa",
  "resolveAny" ANY "queryAny",
  "resolveCaa" CAA "queryCaa",
  "resolveCname" CNAME "queryCname",
  "resolveMx" MX "queryMx",
  "resolveNaptr" NAPTR "queryNaptr",
  "resolveNs" NS "queryNs",
  "resolvePtr" PTR "queryPtr",
  "resolveSoa" SOA "querySoa",
  "resolveSrv" SRV "querySrv",
  "resolveTlsa" TLSA "queryTlsa",
  "resolveTxt" TXT "queryTxt",
];

const REVERSE: Query = Query {
  method: "reverse",
  kind: PTR,
  name: "PTR",
  syscall: "getHostByAddr",
};

/// What a `Resolver` keeps.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
struct Asker {
  /// Those the script chose; the system's until then.
  #[qjs(skip_trace)]
  servers: Option<Vec<SocketAddr>>,
  #[qjs(skip_trace)]
  timeout: Duration,
  tries: u32,
  /// How often `cancel` was called: what was asked before it is dropped.
  cancelled: u32,
  pending: u32,
  #[qjs(skip_trace)]
  local: Local,
}

const ASKER: &str = "ferrijs.resolver";

fn asker<'js>(ctx: &Ctx<'js>, resolver: &Value<'js>) -> Result<Class<'js, Asker>> {
  let known = match resolver.as_object() {
    Some(resolver) => resolver.get::<_, Option<Class<'js, Asker>>>(hidden(ctx, ASKER)?)?,
    None => None,
  };
  known.ok_or_else(|| rquickjs::Exception::throw_type(ctx, "Illegal invocation"))
}

/// One question: the name to ask about, and for a reverse one the address that
/// name stands for.
struct Asked {
  name: String,
  about: Option<String>,
  /// Whether addresses come with how long they hold.
  with_ttl: bool,
}

fn ask_for<'js>(
  ctx: &Ctx<'js>,
  asker: Class<'js, Asker>,
  query: &'static Query,
  asked: Asked,
  reply: Reply<'js>,
) -> Result<()> {
  let Asked { name, about, with_ttl } = asked;
  let (servers, local, timeout, tries, before) = {
    let asker = asker.borrow();
    (
      asker.servers.clone(),
      asker.local,
      asker.timeout,
      asker.tries,
      asker.cancelled,
    )
  };
  // The system's are part of what `net` means; one the script chose is a host
  // it talks to.
  let allowed = check_net(ctx, about.as_deref().unwrap_or(&name), None).and_then(|()| {
    let mut chosen = servers.iter().flatten();
    chosen.try_for_each(|server| check_net(ctx, &server.ip().to_string(), Some(server.port())))
  });
  if let Err(error) = allowed {
    return reply.refuse(ctx, error);
  }
  asker.borrow_mut().pending += 1;
  let subject = about.unwrap_or_else(|| name.clone());
  let ctx = ctx.clone();
  crate::background::start(&ctx.clone(), async move {
    let servers = match servers {
      Some(servers) => servers,
      None => tokio::task::spawn_blocking(system_servers).await.unwrap_or_default(),
    };
    let answer = ask(servers, local, name, query.kind, timeout, tries).await;
    let told = (|| {
      asker.borrow_mut().pending -= 1;
      let code = match answer {
        _ if asker.borrow().cancelled != before => "ECANCELLED",
        Ok(message) => match records(&ctx, &message, query.kind)? {
          Some(records) if records.is_empty() => "ENODATA",
          Some(records) => return reply.keep(&ctx, vec![shaped(records, query.kind, with_ttl)?]),
          None => "EBADRESP",
        },
        Err(code) => code,
      };
      reply.fail(failure(&ctx, query.syscall, code, &subject)?)
    })();
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
  Ok(())
}

/// The records as each method gives them.
fn shaped<'js>(records: Array<'js>, kind: u16, with_ttl: bool) -> Result<Value<'js>> {
  if kind == SOA {
    return records.get(0);
  }
  if (kind == A || kind == AAAA) && !with_ttl {
    let addresses = Array::new(records.ctx().clone())?;
    for (at, record) in records.iter::<Object<'js>>().enumerate() {
      addresses.set(at, record?.get::<_, Value<'js>>("address")?)?;
    }
    return Ok(addresses.into_value());
  }
  Ok(records.into_value())
}

/// A method that asks. Held: which it is, the resolver it is bound to if any,
/// and whether it answers with a promise.
fn asking<'js>(ctx: &Ctx<'js>, name: &str, resolver: Option<&Object<'js>>, promise: bool) -> Result<Function<'js>> {
  let which = QUERIES
    .iter()
    .position(|query| query.method == name)
    .map_or(-1, |at| i32::try_from(at).unwrap_or(-1));
  let held = [
    Value::new_int(ctx.clone(), which),
    resolver.map_or_else(|| Value::new_undefined(ctx.clone()), |one| one.clone().into_value()),
    Value::new_bool(ctx.clone(), promise),
  ];
  let body: Native = match name {
    "reverse" => |call| answer(&call, &reverse),
    "resolve" => |call| answer(&call, &resolve),
    _ => |call| {
      let which: usize = call.held_as(0)?;
      answer(&call, &|call, reply| records_of(call, &QUERIES[which], 1, reply))
    },
  };
  native(ctx, name, if promise { 1 } else { 2 }, &held, body)
}

fn answer<'js>(
  call: &Call<'_, 'js>,
  body: &dyn Fn(&Call<'_, 'js>, Option<Reply<'js>>) -> Result<()>,
) -> Result<Value<'js>> {
  if call.held(2).as_bool() == Some(true) {
    return promised(call.ctx(), |reply| body(call, Some(reply)));
  }
  body(call, None)?;
  // Node's `QueryReqWrap`, of which nothing is public.
  call.answer(Object::new(call.ctx().clone())?)
}

fn target<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, Asker>> {
  let bound = call.held(1);
  asker(call.ctx(), &if bound.is_undefined() { call.this() } else { bound })
}

/// The callback: the argument at `from`, or the one after it.
fn callback<'js>(call: &Call<'_, 'js>, from: usize) -> Result<Reply<'js>> {
  let given = if call.arg(from).is_function() {
    call.arg(from)
  } else {
    call.arg(from + 1)
  };
  check::function(call.ctx(), &given, "callback")?;
  Ok(Reply::Callback(given.get()?))
}

/// `resolve4(name[, options][, callback])` and its like; `at` is where the
/// options stand.
fn records_of<'js>(call: &Call<'_, 'js>, query: &'static Query, at: usize, reply: Option<Reply<'js>>) -> Result<()> {
  check::string(call.ctx(), &call.arg(0), "name")?;
  let reply = reply.map_or_else(|| callback(call, at), Ok)?;
  let options = call.arg(at);
  let with_ttl = match options.as_object().filter(|_| !options.is_function()) {
    Some(options) => check::truthy(&options.get("ttl")?)?,
    None => false,
  };
  let name = text_of(&call.arg(0))?;
  whole(call.ctx(), &name, "name")?;
  let asked = Asked {
    name,
    about: None,
    with_ttl,
  };
  ask_for(call.ctx(), target(call)?, query, asked, reply)
}

/// `resolve(name[, rrtype][, callback])`.
fn resolve<'js>(call: &Call<'_, 'js>, reply: Option<Reply<'js>>) -> Result<()> {
  let kind = call.arg(1);
  if kind.is_undefined() || kind.is_function() {
    return records_of(call, &QUERIES[0], 1, reply);
  }
  check::string(call.ctx(), &kind, "rrtype")?;
  let kind = text_of(&kind)?;
  match QUERIES.iter().find(|query| query.name == kind) {
    Some(query) => records_of(call, query, 2, reply),
    None => Err(coded(
      call.ctx(),
      "TypeError",
      "ERR_INVALID_ARG_VALUE",
      &format!("The argument 'rrtype' is invalid. Received '{kind}'"),
    )),
  }
}

/// `reverse(ip[, callback])`.
fn reverse<'js>(call: &Call<'_, 'js>, reply: Option<Reply<'js>>) -> Result<()> {
  let ctx = call.ctx();
  check::string(ctx, &call.arg(0), "name")?;
  let reply = reply.map_or_else(|| callback(call, 1), Ok)?;
  let address = text_of(&call.arg(0))?;
  whole(ctx, &address, "name")?;
  look_back(ctx, target(call)?, &address, reply)
}

fn look_back<'js>(ctx: &Ctx<'js>, asker: Class<'js, Asker>, address: &str, reply: Reply<'js>) -> Result<()> {
  let Some(ip) = address_of(address) else {
    let error = ctx.throw(failure(ctx, REVERSE.syscall, "EINVAL", address)?);
    return reply.refuse(ctx, error);
  };
  let asked = Asked {
    name: reversed(ip),
    about: Some(address.to_owned()),
    with_ttl: false,
  };
  ask_for(ctx, asker, &REVERSE, asked, reply)
}

/// An address, less the zone a link-local one may name.
fn address_of(text: &str) -> Option<IpAddr> {
  let bare = text.split('%').next().unwrap_or_default();
  bare
    .parse()
    .ok()
    .filter(|ip: &IpAddr| ip.is_ipv6() || bare.len() == text.len())
}

/// The name an address is looked up by.
fn reversed(ip: IpAddr) -> String {
  match ip {
    IpAddr::V4(ip) => {
      let [a, b, c, d] = ip.octets();
      format!("{d}.{c}.{b}.{a}.in-addr.arpa")
    },
    IpAddr::V6(ip) => {
      let mut name = String::with_capacity(72);
      for byte in ip.octets().iter().rev() {
        let _ = write!(name, "{:x}.{:x}.", byte & 15, byte >> 4);
      }
      name + "ip6.arpa"
    },
  }
}

/// `address`, `address:port` or `[address]:port`.
fn server(ctx: &Ctx<'_>, given: &Value<'_>, at: usize) -> Result<SocketAddr> {
  check::string(ctx, given, &format!("servers[{at}]"))?;
  let text = text_of(given)?;
  let bracketed = text.strip_prefix('[').and_then(|text| text.strip_suffix(']'));
  if let Some(ip) = address_of(bracketed.unwrap_or(&text)) {
    return Ok(SocketAddr::new(ip, 53));
  }
  let parsed = text.parse::<SocketAddr>().map(|server| {
    // Zero stands for the usual port.
    let port = if server.port() == 0 { 53 } else { server.port() };
    SocketAddr::new(server.ip(), port)
  });
  parsed.map_err(|_| {
    let address = text.split(':').next().unwrap_or_default();
    coded(
      ctx,
      "TypeError",
      "ERR_INVALID_IP_ADDRESS",
      &format!("Invalid IP address: {address}"),
    )
  })
}

fn get_servers<'js>(call: &Call<'_, 'js>, resolver: &Value<'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let chosen = asker(ctx, resolver)?.borrow().servers.clone();
  let servers = if let Some(chosen) = chosen {
    chosen
  } else {
    check_sys(ctx, ferrijs_permissions::SysInfo::NetworkInterfaces)?;
    system_servers()
  };
  let written = |server: &SocketAddr| {
    if server.port() == 53 {
      server.ip().to_string()
    } else {
      server.to_string()
    }
  };
  call.answer(servers.iter().map(written).collect::<Vec<_>>())
}

fn set_servers<'js>(call: &Call<'_, 'js>, resolver: &Value<'js>) -> Result<Value<'js>> {
  let (ctx, given) = (call.ctx(), call.arg(0));
  let Some(list) = given.as_array() else {
    return Err(check::invalid_type(ctx, "servers", "an instance of Array", &given));
  };
  let mut servers = Vec::new();
  for (at, one) in list.iter::<Value<'js>>().enumerate() {
    servers.push(server(ctx, &one?, at)?);
  }
  asker(ctx, resolver)?.borrow_mut().servers = Some(servers);
  call.undefined()
}

/// Refuse a zero byte, at which the system would stop reading.
fn whole(ctx: &Ctx<'_>, text: &str, name: &str) -> Result<()> {
  if !text.contains('\0') {
    return Ok(());
  }
  let shown = super::render::quote(text.as_bytes());
  let message = format!("The argument '{name}' must be a string without null bytes. Received {shown}");
  Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message))
}

/// `setLocalAddress([ipv4][, ipv6])`, where the first may be either.
fn set_local_address<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let mut local: Local = (None, None);
  for (at, name) in ["ipv4", "ipv6"].into_iter().enumerate() {
    let given = call.arg(at);
    if at > 0 && given.is_undefined() {
      continue;
    }
    check::string(ctx, &given, name)?;
    let text = text_of(&given)?;
    whole(ctx, &text, name)?;
    match text.parse() {
      Ok(IpAddr::V4(ip)) if at == 0 => local.0 = Some(ip),
      Ok(IpAddr::V6(ip)) if local.1.is_none() => local.1 = Some(ip),
      Ok(_) => {
        let family = if local.0.is_some() { "IPv4" } else { "IPv6" };
        let message = format!("Cannot specify two {family} addresses.");
        return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message));
      },
      Err(_) => {
        return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", "Invalid IP address."));
      },
    }
  }
  asker(ctx, &call.this())?.borrow_mut().local = local;
  call.undefined()
}

fn make_resolver<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let Some(made) = call.made(&call.held_as(0)?)? else {
    return Err(rquickjs::Exception::throw_type(
      ctx,
      "Class constructor Resolver cannot be invoked without 'new'",
    ));
  };
  let mut asker = Asker {
    servers: None,
    timeout: Duration::from_secs(5),
    tries: 4,
    cancelled: 0,
    pending: 0,
    local: (None, None),
  };
  if let Some(options) = check::options(ctx, &call.arg(0), "options")? {
    let (timeout, tries): (Value<'js>, Value<'js>) = (options.get("timeout")?, options.get("tries")?);
    if !timeout.is_undefined() {
      let timeout = check::between(ctx, &timeout, "options.timeout", -1.0, f64::from(i32::MAX))?;
      if timeout > 0.0 {
        asker.timeout = Duration::from_secs_f64(timeout.min(86_400_000.0) / 1000.0);
      }
    }
    if !tries.is_undefined() {
      let tries = check::between(ctx, &tries, "options.tries", 1.0, f64::from(i32::MAX))?;
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // From one to ten.
      {
        asker.tries = tries.min(10.0) as u32;
      }
    }
  }
  made.prop(
    hidden(ctx, ASKER)?,
    Property::from(Class::instance(ctx.clone(), asker)?),
  )?;
  call.answer(made)
}

fn resolver_class<'js>(ctx: &Ctx<'js>, promise: bool) -> Result<Function<'js>> {
  let prototype = Object::new(ctx.clone())?;
  let made = class(ctx, "Resolver", 0, &prototype, &[], make_resolver)?;
  for name in QUERIES.iter().map(|query| query.method).chain(["resolve", "reverse"]) {
    let method = asking(ctx, name, None, promise)?;
    prototype.prop(name, Property::from(method).configurable().writable())?;
  }
  methods(
    &prototype,
    false,
    &[
      ("getServers", 0, |call| get_servers(&call, &call.this())),
      ("setServers", 1, |call| {
        let ctx = call.ctx();
        if asker(ctx, &call.this())?.borrow().pending > 0 {
          let shown: String = super::util::inspect_function(ctx)?.call((call.arg(0),))?;
          let message = format!("c-ares failed to set servers: \"There are pending queries.\" [{shown}]");
          return Err(coded(ctx, "Error", "ERR_DNS_SET_SERVERS_FAILED", &message));
        }
        set_servers(&call, &call.this())
      }),
      ("setLocalAddress", 2, set_local_address),
      ("cancel", 0, |call| {
        let asker = asker(call.ctx(), &call.this())?;
        let before = asker.borrow().cancelled;
        asker.borrow_mut().cancelled = before.wrapping_add(1);
        call.undefined()
      }),
    ],
  )?;
  Ok(made)
}

/// Which family of addresses comes first when a lookup does not say.
#[derive(Clone, Copy, PartialEq)]
enum Order {
  Verbatim,
  Four,
  Six,
}

struct Default(Cell<Order>);

// SAFETY: holds no value of the engine's.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Default {
  type Changed<'to> = Default;
}

impl Order {
  fn read<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<Self> {
    let text = if value.is_string() {
      text_of(value)?
    } else {
      String::new()
    };
    match text.as_str() {
      "verbatim" => Ok(Self::Verbatim),
      "ipv4first" => Ok(Self::Four),
      "ipv6first" => Ok(Self::Six),
      _ => {
        let kind = if name.contains('.') { "property" } else { "argument" };
        let shown: String = super::util::inspect_function(ctx)?.call((value.clone(),))?;
        let message =
          format!("The {kind} '{name}' must be one of: 'verbatim', 'ipv4first', 'ipv6first'. Received {shown}");
        Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message))
      },
    }
  }

  fn arrange(self, addresses: &mut [IpAddr]) {
    match self {
      Self::Verbatim => {},
      Self::Four => addresses.sort_by_key(IpAddr::is_ipv6),
      Self::Six => addresses.sort_by_key(IpAddr::is_ipv4),
    }
  }
}

/// What a lookup was asked for.
struct Lookup {
  family: u8,
  all: bool,
  order: Order,
}

impl Lookup {
  fn read<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<Self> {
    let order = ctx.userdata::<Default>().map_or(Order::Verbatim, |order| order.0.get());
    let mut lookup = Self {
      family: 0,
      all: false,
      order,
    };
    let mut family = given.clone();
    if let Some(options) = given.as_object() {
      lookup.all = match options.get::<_, Value<'js>>("all")? {
        all if all.is_undefined() || all.is_null() => false,
        all => check::boolean(ctx, &all, "options.all")?,
      };
      let (order, verbatim): (Value<'js>, Value<'js>) = (options.get("order")?, options.get("verbatim")?);
      if !order.is_undefined() && !order.is_null() {
        lookup.order = Order::read(ctx, &order, "options.order")?;
      } else if !verbatim.is_undefined() && !verbatim.is_null() {
        let verbatim = check::boolean(ctx, &verbatim, "options.verbatim")?;
        lookup.order = if verbatim { Order::Verbatim } else { Order::Four };
      }
      family = options.get("family")?;
      let hints: Value<'js> = options.get("hints")?;
      let known = f64::from(ADDRCONFIG | ALL | V4MAPPED);
      if let Some(number) = hints.as_number()
        && (number < 0.0 || number > known || number as i32 & !(ADDRCONFIG | ALL | V4MAPPED) != 0)
      {
        let message = format!("The argument 'hints' is invalid. Received {number}");
        return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message));
      }
    } else if !given.is_undefined() && !given.is_null() && !given.is_number() {
      return Err(check::invalid_type(
        ctx,
        "options",
        "one of type integer or object",
        given,
      ));
    }
    lookup.family = if family.is_undefined() || family.is_null() {
      0
    } else if family.is_string() && text_of(&family)? == "IPv4" {
      4
    } else if family.is_string() && text_of(&family)? == "IPv6" {
      6
    } else {
      match family.as_number() {
        Some(0.0) => 0,
        Some(4.0) => 4,
        Some(6.0) => 6,
        _ => {
          let shown: String = super::util::inspect_function(ctx)?.call((family,))?;
          let name = if given.is_object() {
            "property 'options.family'"
          } else {
            "argument 'family'"
          };
          let message = format!("The {name} must be one of: 0, 4, 6. Received {shown}");
          return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message));
        },
      }
    };
    Ok(lookup)
  }

  fn tell<'js>(&self, ctx: &Ctx<'js>, addresses: &[(String, u8)], reply: &Reply<'js>) -> Result<()> {
    let entry = |(address, family): &(String, u8)| -> Result<Object<'js>> {
      let entry = Object::new(ctx.clone())?;
      entry.set("address", address.as_str())?;
      entry.set("family", *family)?;
      Ok(entry)
    };
    if self.all {
      let all = addresses.iter().map(entry).collect::<Result<Vec<_>>>()?;
      return reply.keep(ctx, vec![all.into_js(ctx)?]);
    }
    let Some(first) = addresses.first() else {
      return Ok(());
    };
    if let Reply::Promise(..) = reply {
      return reply.keep(ctx, vec![entry(first)?.into_value()]);
    }
    let (address, family) = first;
    reply.keep(ctx, vec![address.as_str().into_js(ctx)?, family.into_js(ctx)?])
  }
}

fn look_up<'js>(ctx: &Ctx<'js>, host: &Value<'js>, options: &Value<'js>, reply: Reply<'js>) -> Result<()> {
  if host.is_undefined() || host.is_null() || (host.is_string() && text_of(host)?.is_empty()) {
    let shown: String = super::util::inspect_function(ctx)?.call((host.clone(),))?;
    let message = format!("The argument 'hostname' must be a non-empty string. Received {shown}");
    return reply.refuse(ctx, coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message));
  }
  check::string(ctx, host, "hostname")?;
  let host = text_of(host)?;
  whole(ctx, &host, "hostname")?;
  let lookup = Lookup::read(ctx, options)?;
  let known = address_of(&host);
  if known.is_none()
    && let Err(error) = check_net(ctx, &host, None)
  {
    return reply.refuse(ctx, error);
  }
  let ctx = ctx.clone();
  crate::background::start(&ctx.clone(), async move {
    let mut addresses = match known {
      Some(_) => Vec::new(),
      None => super::net::resolve(host.clone()).await.unwrap_or_default(),
    };
    // The system lists an address once for each kind of socket.
    let mut seen = std::collections::HashSet::new();
    addresses.retain(|ip| seen.insert(*ip) && (lookup.family == 0 || (lookup.family == 4) == ip.is_ipv4()));
    lookup.order.arrange(&mut addresses);
    let family = |ip: &IpAddr| if ip.is_ipv4() { 4 } else { 6 };
    let mut found: Vec<_> = addresses.iter().map(|ip| (ip.to_string(), family(ip))).collect();
    if let Some(ip) = known {
      // As it was written.
      found.push((host.clone(), family(&ip)));
    }
    let told = if found.is_empty() {
      system_error::not_found(&ctx, &host).and_then(|error| reply.fail(error.into_js(&ctx)?))
    } else {
      lookup.tell(&ctx, &found, &reply)
    };
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
  Ok(())
}

const SERVICES: &[(u16, &str)] = &[
  (21, "ftp"),
  (22, "ssh"),
  (25, "smtp"),
  (53, "domain"),
  (80, "http"),
  (110, "pop3"),
  (143, "imap"),
  (443, "https"),
];

/// Held: the resolver that is asked.
fn look_up_service<'js>(call: &Call<'_, 'js>, reply: Reply<'js>) -> Result<()> {
  let (ctx, address, port) = (call.ctx(), call.arg(0), call.arg(1));
  let text = if address.is_string() {
    text_of(&address)?
  } else {
    String::new()
  };
  if address_of(&text).is_none() {
    let shown: String = super::util::inspect_function(ctx)?.call((address,))?;
    let message = format!("The argument 'address' is invalid. Received {shown}");
    return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message));
  }
  let number = port.get::<rquickjs::Coerced<f64>>().map_or(f64::NAN, |port| port.0);
  if !(0.0..=65535.0).contains(&number) || number.fract() != 0.0 || !(port.is_number() || port.is_string()) {
    let message = format!(
      "Port should be >= 0 and < 65536. Received {}.",
      super::path::received(ctx, &port)
    );
    return Err(coded(ctx, "RangeError", "ERR_SOCKET_BAD_PORT", &message));
  }
  let known = SERVICES.iter().find(|(port, _)| number.to_string() == port.to_string());
  let service = known.map_or_else(|| number.to_string(), |(_, name)| (*name).to_owned());
  let (keep, fail) = match &reply {
    Reply::Callback(callback) => (callback.clone().into_value(), callback.clone().into_value()),
    Reply::Promise(resolve, reject) => (resolve.clone().into_value(), reject.clone().into_value()),
  };
  let held = [
    keep,
    fail,
    service.into_js(ctx)?,
    Value::new_bool(ctx.clone(), matches!(reply, Reply::Promise(..))),
  ];
  let named = native(ctx, "", 2, &held, |call| {
    let (ctx, error, nothing) = (call.ctx(), call.arg(0), call.undefined()?);
    if !error.is_null() {
      return apply(&call.held(1), &nothing, &[error]);
    }
    let host: Value<'_> = call.arg(1).get::<Array<'_>>()?.get(0)?;
    if call.held(3).as_bool() == Some(true) {
      let answer = Object::new(ctx.clone())?;
      answer.set("hostname", host)?;
      answer.set("service", call.held(2))?;
      return apply(&call.held(0), &nothing, &[answer.into_value()]);
    }
    apply(&call.held(0), &nothing, &[error, host, call.held(2)])
  })?;
  look_back(ctx, asker(ctx, &call.held(0))?, &text, Reply::Callback(named))
}

fn set_order<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let order = Order::read(call.ctx(), &call.arg(0), "dnsOrder")?;
  if let Some(default) = call.ctx().userdata::<Default>() {
    default.0.set(order);
  }
  call.undefined()
}

fn get_order<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let order = call.ctx().userdata::<Default>().map(|order| order.0.get());
  call.answer(match order {
    Some(Order::Four) => "ipv4first",
    Some(Order::Six) => "ipv6first",
    _ => "verbatim",
  })
}

const CODES: &[&str] = &[
  "NODATA",
  "FORMERR",
  "SERVFAIL",
  "NOTFOUND",
  "NOTIMP",
  "REFUSED",
  "BADQUERY",
  "BADNAME",
  "BADFAMILY",
  "BADRESP",
  "CONNREFUSED",
  "TIMEOUT",
  "EOF",
  "FILE",
  "NOMEM",
  "DESTRUCTION",
  "BADSTR",
  "BADFLAGS",
  "NONAME",
  "BADHINTS",
  "NOTINITIALIZED",
  "LOADIPHLPAPI",
  "ADDRGETNETWORKPARAMS",
  "CANCELLED",
];

/// What the module and its `promises` have in common.
fn common<'js>(ctx: &Ctx<'js>, usual: &Object<'js>, promise: bool) -> Result<Object<'js>> {
  let exports = Object::new(ctx.clone())?;
  for code in CODES {
    exports.set(*code, format!("E{code}"))?;
  }
  exports.set("Resolver", resolver_class(ctx, promise)?)?;
  for name in QUERIES.iter().map(|query| query.method).chain(["resolve", "reverse"]) {
    exports.set(name, asking(ctx, name, Some(usual), promise)?)?;
  }
  let held = [usual.clone().into_value()];
  let servers = native(ctx, "getServers", 0, &held, |call| get_servers(&call, &call.held(0)))?;
  exports.set("getServers", servers)?;
  let servers = native(ctx, "setServers", 1, &held, |call| set_servers(&call, &call.held(0)))?;
  exports.set("setServers", servers)?;
  let service: Native = if promise {
    |call| promised(call.ctx(), |reply| look_up_service(&call, reply))
  } else {
    |call| {
      if call.count() < 3 {
        return Err(check::missing(call.ctx(), &["address", "port", "callback"]));
      }
      check::function(call.ctx(), &call.arg(2), "callback")?;
      look_up_service(&call, Reply::Callback(call.arg(2).get()?))?;
      call.answer(Object::new(call.ctx().clone())?)
    }
  };
  exports.set("lookupService", native(ctx, "lookupService", 3, &held, service)?)?;
  methods(
    &exports,
    true,
    &[
      ("setDefaultResultOrder", 1, set_order),
      ("getDefaultResultOrder", 0, get_order),
    ],
  )?;
  Ok(exports)
}

const LOOK_UP_LATER: Native = |call| {
  promised(call.ctx(), |reply| {
    look_up(call.ctx(), &call.arg(0), &call.arg(1), reply)
  })
};

#[derive(JsLifetime)]
struct Exported<'js> {
  module: Object<'js>,
  ours: Value<'js>,
}

/// `dns.lookup`, where a script has put another in the place of ours: whoever
/// needs an address asks that one. `undefined` otherwise.
pub(super) fn other_lookup<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  if let Some(lookup) = ctx.userdata::<Exported<'js>>() {
    let now: Value<'js> = lookup.module.get("lookup")?;
    if now.is_function() && !crate::utils::raw::Ref::of(&now).is(crate::utils::raw::Ref::of(&lookup.ours)) {
      return Ok(now);
    }
  }
  Ok(Value::new_undefined(ctx.clone()))
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  crate::utils::userdata::keep(ctx, Default(Cell::new(Order::Verbatim)));
  let class: Constructor<'js> = resolver_class(ctx, false)?.into_value().get()?;
  let usual: Object<'js> = class.construct(())?;
  let exports = common(ctx, &usual, false)?;
  exports.set("ADDRCONFIG", ADDRCONFIG)?;
  exports.set("ALL", ALL)?;
  exports.set("V4MAPPED", V4MAPPED)?;
  let lookup = native(ctx, "lookup", 3, &[], |call| {
    let reply = callback(&call, 1)?;
    let options = if call.arg(1).is_function() {
      call.undefined()?
    } else {
      call.arg(1)
    };
    look_up(call.ctx(), &call.arg(0), &options, reply)?;
    call.answer(Object::new(call.ctx().clone())?)
  })?;
  // `util.promisify(dns.lookup)` answers with both the address and its family.
  let symbol: Function<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get("for")?;
  lookup.prop(
    symbol.call::<_, Value<'js>>(("nodejs.util.promisify.custom",))?,
    Property::from(native(ctx, "lookup", 2, &[], LOOK_UP_LATER)?),
  )?;
  exports.set("lookup", lookup.clone())?;
  crate::utils::userdata::keep(
    ctx,
    Exported {
      module: exports.clone(),
      ours: lookup.into_value(),
    },
  );
  let promises = common(ctx, &usual, true)?;
  promises.set("lookup", native(ctx, "lookup", 2, &[], LOOK_UP_LATER)?)?;
  exports.set("promises", promises)?;
  Ok(exports)
}

bundled_module!(
  /// `import dns from 'node:dns'`.
  DnsModule,
  build,
  [
    "ADDRCONFIG",
    "ALL",
    "ADDRGETNETWORKPARAMS",
    "BADFAMILY",
    "BADFLAGS",
    "BADHINTS",
    "BADNAME",
    "BADQUERY",
    "BADRESP",
    "BADSTR",
    "CANCELLED",
    "CONNREFUSED",
    "DESTRUCTION",
    "EOF",
    "FILE",
    "FORMERR",
    "LOADIPHLPAPI",
    "NODATA",
    "NOMEM",
    "NONAME",
    "NOTFOUND",
    "NOTIMP",
    "NOTINITIALIZED",
    "REFUSED",
    "Resolver",
    "SERVFAIL",
    "TIMEOUT",
    "V4MAPPED",
    "getDefaultResultOrder",
    "getServers",
    "lookup",
    "lookupService",
    "promises",
    "resolve",
    "resolve4",
    "resolve6",
    "resolveAny",
    "resolveCaa",
    "resolveCname",
    "resolveMx",
    "resolveNaptr",
    "resolveNs",
    "resolvePtr",
    "resolveSoa",
    "resolveSrv",
    "resolveTlsa",
    "resolveTxt",
    "reverse",
    "setDefaultResultOrder",
    "setServers"
  ]
);

pub(crate) mod promises {
  use rquickjs::{Ctx, Object, Result};

  use super::super::bundled::bundled_module;

  fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    super::namespace(ctx)?.get("promises")
  }

  bundled_module!(
    /// `import dns from 'node:dns/promises'`.
    DnsPromisesModule,
    build,
    [
      "Resolver",
      "getDefaultResultOrder",
      "getServers",
      "lookup",
      "lookupService",
      "resolve",
      "resolve4",
      "resolve6",
      "resolveAny",
      "resolveCaa",
      "resolveCname",
      "resolveMx",
      "resolveNaptr",
      "resolveNs",
      "resolvePtr",
      "resolveSoa",
      "resolveSrv",
      "resolveTlsa",
      "resolveTxt",
      "reverse",
      "setDefaultResultOrder",
      "setServers"
    ]
  );
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_question_is_laid_out_as_the_protocol_has_it() {
    let sent = question(0x1234, "a.example.", MX).expect("question");
    assert_eq!(sent, b"\x12\x34\x01\0\0\x01\0\0\0\0\0\0\x01a\x07example\0\0\x0f\0\x01");
    assert!(question(0, "", A).is_err());
    assert!(question(0, "a..b", A).is_err());
    assert!(question(0, &"x".repeat(64), A).is_err());
    assert!(question(0, &["abcdefgh"; 40].join("."), A).is_err());
  }

  #[test]
  fn a_name_that_points_at_itself_ends() {
    let mut reader = Reader {
      message: &[0xc0, 0x00],
      at: 0,
    };
    assert_eq!(reader.name(), None);
    let mut reader = Reader {
      message: b"\x01a\0\x01b\xc0\0!",
      at: 3,
    };
    assert_eq!(reader.name().as_deref(), Some("b.a"));
    assert_eq!(reader.u8(), Some(b'!'));
  }
}
