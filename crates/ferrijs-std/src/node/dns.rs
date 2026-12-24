//! `node:dns` (`dns.js`). `lookup` is the system's, as `node:net` uses it.
//! The rest asks a name server itself, since the system has no call for the
//! records other than addresses.
//!
//! A name is checked against the `net` grant before it is asked about: the
//! question reaches whoever runs that domain, which is a way out like any
//! other.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use rquickjs::function::Func;
use rquickjs::{Array, Ctx, Function, IntoJs as _, Object, Result, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpStream, UdpSocket};

use super::bundled::{Bundled, bundled_module};
use crate::permissions::{check_net, check_sys};

static DNS: Bundled = Bundled::new("ferrijs:dns", include_str!("dns.js"));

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

async fn exchange(server: SocketAddr, sent: &[u8]) -> io::Result<Vec<u8>> {
  let any: IpAddr = if server.is_ipv4() {
    Ipv4Addr::UNSPECIFIED.into()
  } else {
    Ipv6Addr::UNSPECIFIED.into()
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
  let mut stream = TcpStream::connect(server).await?;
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
  name: String,
  kind: u16,
  timeout: Duration,
  tries: u32,
) -> std::result::Result<Vec<u8>, Failure> {
  let sent = question(rand::random(), &name, kind)?;
  let mut failure = "ECONNREFUSED";
  for _ in 0..tries {
    for server in &servers {
      match tokio::time::timeout(timeout, exchange(*server, &sent)).await {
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
    if of == kind {
      let Some(record) = record(ctx, &mut reader, kind, end, ttl)? else {
        return Ok(None);
      };
      found.set(found.len(), record)?;
    }
    reader.at = end;
  }
  Ok(Some(found))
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
      object.set("ttl", ttl)?;
    },
    AAAA => {
      let bytes: [u8; 16] = read!(reader.take(16).and_then(|bytes| bytes.try_into().ok()));
      object.set("address", Ipv6Addr::from(bytes).to_string())?;
      object.set("ttl", ttl)?;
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
        object.set(name, read!(reader.u32()))?;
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
  let named = [
    (MX, "MX"),
    (SRV, "SRV"),
    (SOA, "SOA"),
    (NAPTR, "NAPTR"),
    (TLSA, "TLSA"),
    (CAA, "CAA"),
  ];
  if let Some((_, name)) = named.iter().find(|(of, _)| *of == kind) {
    object.set("type", *name)?;
  }
  Ok(Some(object.into_value()))
}

/// `resolve(name, type, { servers, timeout, tries }, callback)`.
fn resolve<'js>(
  ctx: Ctx<'js>,
  name: String,
  kind: String,
  options: Object<'js>,
  callback: Function<'js>,
) -> Result<()> {
  let kind = match kind.as_str() {
    "A" => A,
    "AAAA" => AAAA,
    "CAA" => CAA,
    "CNAME" => CNAME,
    "MX" => MX,
    "NAPTR" => NAPTR,
    "NS" => NS,
    "PTR" => PTR,
    "SOA" => SOA,
    "SRV" => SRV,
    "TLSA" => TLSA,
    "TXT" => TXT,
    _ => {
      return Err(crate::node::coded(
        &ctx,
        "TypeError",
        "ERR_INVALID_ARG_VALUE",
        &format!("The argument 'rrtype' is invalid. Received '{kind}'"),
      ));
    },
  };
  // One that names an address is about that address.
  let about: Option<String> = options.get("address")?;
  check_net(&ctx, about.as_deref().unwrap_or(&name), None)?;
  let mut servers = Vec::new();
  for server in options.get::<_, Option<Vec<String>>>("servers")?.unwrap_or_default() {
    if let Ok(server) = server.parse::<SocketAddr>() {
      // The system's are part of what `net` means; one the script chose is a
      // host it talks to.
      check_net(&ctx, &server.ip().to_string(), Some(server.port()))?;
      servers.push(server);
    }
  }
  let timeout = Duration::from_millis(options.get::<_, Option<u32>>("timeout")?.unwrap_or(5000).into());
  let tries = options.get::<_, Option<u32>>("tries")?.unwrap_or(2).clamp(1, 10);
  ctx.clone().spawn(async move {
    if servers.is_empty() {
      servers = tokio::task::spawn_blocking(system_servers).await.unwrap_or_default();
    }
    let answer = ask(servers, name, kind, timeout, tries).await;
    let told = (|| {
      let code = match answer {
        Ok(message) => match records(&ctx, &message, kind)? {
          Some(records) if records.is_empty() => "ENODATA",
          Some(records) => return callback.call::<_, ()>((Value::new_null(ctx.clone()), records)),
          None => "EBADRESP",
        },
        Err(code) => code,
      };
      callback.call((code,))
    })();
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
  Ok(())
}

fn servers(ctx: Ctx<'_>) -> Result<Vec<String>> {
  check_sys(&ctx, ferrijs_permissions::SysInfo::NetworkInterfaces)?;
  Ok(system_servers().iter().map(|server| server.ip().to_string()).collect())
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let native = Object::new(ctx.clone())?;
  native.set("lookup", Func::from(super::net::lookup))?;
  native.set("resolve", Func::from(resolve))?;
  native.set("servers", Func::from(servers))?;
  let load: Function<'js> = DNS.evaluate(ctx)?.get()?;
  load.call((native, super::net::namespace(ctx)?))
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
