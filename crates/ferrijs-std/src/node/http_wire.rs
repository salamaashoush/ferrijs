//! HTTP/1.1 as bytes, for `node:http`: messages taken apart and heads put
//! together.
//!
//! Where two programs could disagree on where a message stops, it is refused
//! rather than guessed at. That disagreement is what request smuggling is.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rquickjs::class::Trace;
use rquickjs::{Array, Class, Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use crate::buffer::Buffer;
use crate::node::coded;
use crate::utils::bytes::ObjectBytes;
use crate::utils::given::Given;

pub(super) const METHODS: &[&str] = &[
  "ACL",
  "BIND",
  "CHECKOUT",
  "CONNECT",
  "COPY",
  "DELETE",
  "GET",
  "HEAD",
  "LINK",
  "LOCK",
  "M-SEARCH",
  "MERGE",
  "MKACTIVITY",
  "MKCALENDAR",
  "MKCOL",
  "MOVE",
  "NOTIFY",
  "OPTIONS",
  "PATCH",
  "POST",
  "PROPFIND",
  "PROPPATCH",
  "PURGE",
  "PUT",
  "QUERY",
  "REBIND",
  "REPORT",
  "SEARCH",
  "SOURCE",
  "SUBSCRIBE",
  "TRACE",
  "UNBIND",
  "UNLINK",
  "UNLOCK",
  "UNSUBSCRIBE",
];

/// The longest line that gives a chunk's size, extensions and all.
const CHUNK_LINE: usize = 1024;

const fn token_table() -> [bool; 256] {
  let mut table = [false; 256];
  let mut byte = 0;
  while byte < 128 {
    let c = byte as u8;
    table[byte] = c.is_ascii_alphanumeric()
      || matches!(
        c,
        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
      );
    byte += 1;
  }
  table
}
static TOKEN: [bool; 256] = token_table();

fn is_token(name: &[u8]) -> bool {
  !name.is_empty() && name.iter().all(|byte| TOKEN[usize::from(*byte)])
}

fn is_value(value: &[u8]) -> bool {
  value.iter().all(|byte| matches!(byte, b'\t' | 0x20..=0x7e | 0x80..))
}

/// Bytes as the characters of the same numbers, which is how HTTP heads are
/// read.
fn latin1<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Value<'js>> {
  match std::str::from_utf8(bytes) {
    Ok(text) if text.is_ascii() => text.into_js(ctx),
    _ => bytes
      .iter()
      .map(|byte| char::from(*byte))
      .collect::<String>()
      .into_js(ctx),
  }
}

/// llhttp's name for what is wrong, and what it says of it.
type Fault = (&'static str, &'static str);

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
  Head,
  /// This many bytes to go.
  Sized(u64),
  /// Until the connection closes.
  Rest,
  ChunkSize,
  ChunkData(u64),
  ChunkEnd,
  Trailers,
}

struct Reading {
  state: State,
  /// What came of a line or a head that is not all there.
  held: Vec<u8>,
  /// Whether the next response has no body whatever its head says.
  bodiless: bool,
  failed: bool,
}

/// One connection's messages, in the direction they arrive.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct HttpReader {
  #[qjs(skip_trace)]
  request: bool,
  #[qjs(skip_trace)]
  most: usize,
  #[qjs(skip_trace)]
  reading: RefCell<Reading>,
}

// What `feed` answers with: a list of these, each before what it is about.
const HEAD: i32 = 1;
const BODY: i32 = 2;
const END: i32 = 3;
const TAKEN_OVER: i32 = 4;
const FAULT: i32 = 5;

struct Events<'js> {
  list: Array<'js>,
  count: usize,
}

impl<'js> Events<'js> {
  fn push(&mut self, kind: i32, about: Value<'js>) -> Result<()> {
    self.list.set(self.count, kind)?;
    self.list.set(self.count + 1, about)?;
    self.count += 2;
    Ok(())
  }
}

struct Framing {
  next: State,
  upgrade: bool,
}

#[rquickjs::methods]
impl HttpReader {
  #[qjs(constructor)]
  fn new(request: bool, most: usize) -> Self {
    Self {
      request,
      most,
      reading: RefCell::new(Reading {
        state: State::Head,
        held: Vec::new(),
        bodiless: false,
        failed: false,
      }),
    }
  }

  /// The response to come answers this method.
  fn expect(&self, method: String) {
    self.reading.borrow_mut().bodiless = method == "HEAD";
  }

  /// Take in what arrived, and answer what it amounts to.
  fn feed<'js>(&self, ctx: Ctx<'js>, chunk: Value<'js>) -> Result<Array<'js>> {
    let chunk = ObjectBytes::from(&ctx, &chunk)?;
    let chunk = chunk.as_bytes(&ctx)?;
    let mut events = Events {
      list: Array::new(ctx.clone())?,
      count: 0,
    };
    let mut reading = self.reading.borrow_mut();
    if reading.failed {
      return Ok(events.list);
    }
    let joined;
    let bytes = if reading.held.is_empty() {
      chunk
    } else {
      let mut held = std::mem::take(&mut reading.held);
      held.extend_from_slice(chunk);
      joined = held;
      &joined
    };
    if let Err((code, reason)) = self.read(&ctx, &mut reading, bytes, &mut events)? {
      reading.failed = true;
      let fault = Array::new(ctx.clone())?;
      fault.set(0, code)?;
      fault.set(1, reason)?;
      events.push(FAULT, fault.into_value())?;
    }
    Ok(events.list)
  }

  /// The other side has finished: `0` between messages, `1` when that is what
  /// ends the one in progress, `2` when it is cut short.
  fn finish(&self) -> i32 {
    let mut reading = self.reading.borrow_mut();
    match reading.state {
      State::Rest => {
        reading.state = State::Head;
        1
      },
      State::Head if reading.held.is_empty() => 0,
      _ => 2,
    }
  }
}

impl HttpReader {
  #[allow(clippy::too_many_lines)] // One arm for each part of a message.
  fn read<'js>(
    &self,
    ctx: &Ctx<'js>,
    reading: &mut Reading,
    bytes: &[u8],
    events: &mut Events<'js>,
  ) -> Result<std::result::Result<(), Fault>> {
    let mut at = 0;
    macro_rules! fail {
      ($code:literal, $reason:literal) => {
        return Ok(Err(($code, $reason)))
      };
    }
    macro_rules! hold {
      ($most:expr, $code:literal, $reason:literal) => {{
        if bytes.len() - at > $most {
          fail!($code, $reason);
        }
        reading.held = bytes[at..].to_vec();
        return Ok(Ok(()));
      }};
    }
    while at < bytes.len() {
      match reading.state {
        State::Head => {
          // A client may send empty lines between requests.
          while self.request && bytes[at..].starts_with(b"\r\n") {
            at += 2;
          }
          if at == bytes.len() {
            break;
          }
          let rest = &bytes[at..];
          let Some(end) = memchr::memmem::find(rest, b"\r\n\r\n").filter(|end| *end <= self.most) else {
            // A line without its carriage return would be waited on for good,
            // and read otherwise by whatever passed it on.
            if memchr::memchr_iter(b'\n', rest).any(|feed| feed == 0 || rest[feed - 1] != b'\r') {
              fail!("HPE_CR_EXPECTED", "Missing expected CR after header value");
            }
            hold!(self.most, "HPE_HEADER_OVERFLOW", "Header overflow");
          };
          at += end + 4;
          let framing = match self.head(ctx, reading, &rest[..end], events)? {
            Ok(framing) => framing,
            Err(fault) => return Ok(Err(fault)),
          };
          reading.state = framing.next;
          if framing.upgrade {
            // If nobody takes it over, it goes on from here as it was.
            events.push(TAKEN_OVER, Buffer(bytes[at..].to_vec()).into_js(ctx)?)?;
            return Ok(Ok(()));
          }
          if reading.state == State::Sized(0) {
            reading.state = State::Head;
            events.push(END, Value::new_undefined(ctx.clone()))?;
          }
        },
        State::Sized(left) => {
          let count = usize::try_from(left).unwrap_or(usize::MAX).min(bytes.len() - at);
          events.push(BODY, Buffer(bytes[at..at + count].to_vec()).into_js(ctx)?)?;
          at += count;
          reading.state = State::Sized(left - count as u64);
          if left == count as u64 {
            reading.state = State::Head;
            events.push(END, Value::new_undefined(ctx.clone()))?;
          }
        },
        State::Rest => {
          events.push(BODY, Buffer(bytes[at..].to_vec()).into_js(ctx)?)?;
          break;
        },
        State::ChunkSize => {
          let rest = &bytes[at..];
          let Some(end) = memchr::memmem::find(rest, b"\r\n").filter(|end| *end <= CHUNK_LINE) else {
            hold!(CHUNK_LINE, "HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size");
          };
          let Some(size) = chunk_size(&rest[..end]) else {
            fail!("HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size");
          };
          at += end + 2;
          reading.state = if size == 0 {
            State::Trailers
          } else {
            State::ChunkData(size)
          };
        },
        State::ChunkData(left) => {
          let count = usize::try_from(left).unwrap_or(usize::MAX).min(bytes.len() - at);
          events.push(BODY, Buffer(bytes[at..at + count].to_vec()).into_js(ctx)?)?;
          at += count;
          reading.state = if left == count as u64 {
            State::ChunkEnd
          } else {
            State::ChunkData(left - count as u64)
          };
        },
        State::ChunkEnd => match &bytes[at..] {
          [b'\r', b'\n', ..] => {
            at += 2;
            reading.state = State::ChunkSize;
          },
          [b'\r'] => hold!(2, "HPE_STRICT", "Expected LF after chunk data"),
          _ => fail!("HPE_STRICT", "Expected LF after chunk data"),
        },
        State::Trailers => {
          let rest = &bytes[at..];
          if rest == b"\r" {
            hold!(2, "HPE_STRICT", "Expected LF after headers");
          }
          let trailers = Array::new(ctx.clone())?;
          if rest.starts_with(b"\r\n") {
            at += 2;
          } else {
            let Some(end) = memchr::memmem::find(rest, b"\r\n\r\n").filter(|end| *end <= self.most) else {
              hold!(self.most, "HPE_HEADER_OVERFLOW", "Header overflow");
            };
            for line in lines(&rest[..end]) {
              let Some((name, value)) = field(line) else {
                fail!("HPE_INVALID_HEADER_TOKEN", "Invalid header token");
              };
              trailers.set(trailers.len(), latin1(ctx, name)?)?;
              trailers.set(trailers.len(), latin1(ctx, value)?)?;
            }
            at += end + 4;
          }
          reading.state = State::Head;
          events.push(END, trailers.into_value())?;
        },
      }
    }
    // A head with nothing after it may still be a whole message.
    Ok(Ok(()))
  }

  fn head<'js>(
    &self,
    ctx: &Ctx<'js>,
    reading: &mut Reading,
    text: &[u8],
    events: &mut Events<'js>,
  ) -> Result<std::result::Result<Framing, Fault>> {
    let mut lines = lines(text);
    let first = lines.next().unwrap_or_default();
    let head = Object::new(ctx.clone())?;
    let mut status = 0;
    let mut connect = false;
    let minor;
    if self.request {
      let mut parts = first.splitn(3, |byte| *byte == b' ');
      let (method, url, version) = (parts.next(), parts.next(), parts.next());
      let known = method.and_then(|method| METHODS.iter().find(|known| known.as_bytes() == method));
      let Some(method) = known else {
        return Ok(Err(("HPE_INVALID_METHOD", "Invalid method encountered")));
      };
      let url = url.filter(|url| !url.is_empty() && url.iter().all(|byte| matches!(byte, 0x21..=0x7e | 0x80..)));
      minor = match version {
        Some(b"HTTP/1.1") => 1,
        Some(b"HTTP/1.0") => 0,
        _ => return Ok(Err(("HPE_INVALID_CONSTANT", "Expected HTTP/"))),
      };
      let Some(url) = url else {
        return Ok(Err(("HPE_INVALID_URL", "Invalid characters in url")));
      };
      connect = *method == "CONNECT";
      head.set("method", *method)?;
      head.set("url", latin1(ctx, url)?)?;
    } else {
      let well_formed = first.len() >= 12
        && first.starts_with(b"HTTP/1.")
        && first[8] == b' '
        && matches!(first[9], b'1'..=b'9')
        && first[10].is_ascii_digit()
        && first[11].is_ascii_digit()
        && matches!(first.get(12), None | Some(b' '))
        && is_value(first);
      if !well_formed || !matches!(first[7], b'0' | b'1') {
        return Ok(Err(("HPE_INVALID_CONSTANT", "Expected HTTP/, RTSP/ or ICE/")));
      }
      minor = i32::from(first[7] - b'0');
      status = first[9..12]
        .iter()
        .fold(0, |status, digit| status * 10 + i32::from(digit - b'0'));
      head.set("status", status)?;
      head.set("reason", latin1(ctx, first.get(13..).unwrap_or_default())?)?;
    }

    let raw = Array::new(ctx.clone())?;
    let mut count = 0;
    let (mut length, mut coding) = (None, None::<Vec<u8>>);
    let (mut close, mut keep, mut upgrades, mut upgrade) = (false, false, false, false);
    for line in lines {
      let Some((name, value)) = field(line) else {
        return Ok(Err(("HPE_INVALID_HEADER_TOKEN", "Invalid header token")));
      };
      raw.set(count, latin1(ctx, name)?)?;
      raw.set(count + 1, latin1(ctx, value)?)?;
      count += 2;
      // By length first: most are none of these.
      match name.len() {
        4 if name.eq_ignore_ascii_case(b"host") => head.set("host", true)?,
        6 if name.eq_ignore_ascii_case(b"expect") => head.set("expect", latin1(ctx, value)?)?,
        7 if name.eq_ignore_ascii_case(b"upgrade") => upgrade = true,
        10 if name.eq_ignore_ascii_case(b"connection") => {
          for option in value.split(|byte| *byte == b',').map(<[u8]>::trim_ascii) {
            close |= option.eq_ignore_ascii_case(b"close");
            keep |= option.eq_ignore_ascii_case(b"keep-alive");
            upgrades |= option.eq_ignore_ascii_case(b"upgrade");
          }
        },
        14 if name.eq_ignore_ascii_case(b"content-length") => {
          if length.is_some() {
            return Ok(Err(("HPE_UNEXPECTED_CONTENT_LENGTH", "Content-Length already present")));
          }
          let digits = !value.is_empty() && value.len() <= 15 && value.iter().all(u8::is_ascii_digit);
          if !digits {
            return Ok(Err((
              "HPE_INVALID_CONTENT_LENGTH",
              "Invalid character in Content-Length",
            )));
          }
          length = Some(
            value
              .iter()
              .fold(0, |length, digit| length * 10 + u64::from(digit - b'0')),
          );
        },
        17 if name.eq_ignore_ascii_case(b"transfer-encoding") => {
          let known = coding.get_or_insert_with(Vec::new);
          known.push(b',');
          known.extend_from_slice(value);
        },
        _ => {},
      }
    }

    let mut chunked = false;
    if let Some(coding) = &coding {
      if length.is_some() {
        return Ok(Err((
          "HPE_INVALID_TRANSFER_ENCODING",
          "Transfer-Encoding can't be present with Content-Length",
        )));
      }
      let mut before = false;
      for one in coding.split(|byte| *byte == b',').map(<[u8]>::trim_ascii) {
        before |= chunked;
        chunked = one.eq_ignore_ascii_case(b"chunked");
      }
      if before || (self.request && !chunked) {
        return Ok(Err((
          "HPE_INVALID_TRANSFER_ENCODING",
          "Request has invalid `Transfer-Encoding`",
        )));
      }
    }

    let keep_alive = if minor == 1 { !close } else { keep };
    let upgrade = connect || (upgrade && upgrades && (self.request || status == 101));
    // An interim response comes before the one that answers the request.
    let interim = !self.request && status < 200 && status != 101;
    let no_body = !self.request && (interim || status == 204 || status == 304 || reading.bodiless);
    let next = if no_body {
      State::Sized(0)
    } else if chunked {
      State::ChunkSize
    } else if let Some(length) = length {
      State::Sized(length)
    } else if self.request {
      State::Sized(0)
    } else {
      State::Rest
    };
    head.set("minor", minor)?;
    head.set("raw", raw)?;
    head.set("keepAlive", keep_alive)?;
    head.set("upgrade", upgrade)?;
    head.set("closes", next == State::Rest)?;
    events.push(HEAD, head.into_value())?;
    Ok(Ok(Framing { next, upgrade }))
  }
}

fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
  let mut rest = Some(text);
  std::iter::from_fn(move || {
    let text = rest?;
    let Some(end) = memchr::memmem::find(text, b"\r\n") else {
      rest = None;
      return Some(text);
    };
    rest = Some(&text[end + 2..]);
    Some(&text[..end])
  })
}

/// A header line. Folded ones and those with a space before the colon have no
/// name that is a token, and so are none.
fn field(line: &[u8]) -> Option<(&[u8], &[u8])> {
  let colon = memchr::memchr(b':', line)?;
  let (name, value) = (&line[..colon], &line[colon + 1..]);
  let value = value.trim_ascii();
  (is_token(name) && is_value(value)).then_some((name, value))
}

fn chunk_size(line: &[u8]) -> Option<u64> {
  let digits = line.iter().take_while(|byte| byte.is_ascii_hexdigit()).count();
  let (digits, rest) = line.split_at(digits);
  let extension = rest.trim_ascii_start();
  if digits.is_empty() || digits.len() > 13 || !(extension.is_empty() && rest.is_empty() || extension.starts_with(b";"))
  {
    return None;
  }
  if !is_value(rest) {
    return None;
  }
  u64::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

/// Headers received, as `message.headers` has them.
pub(super) fn gather<'js>(ctx: Ctx<'js>, raw: Array<'js>, join: bool) -> Result<Object<'js>> {
  const SINGLE: &[&str] = &[
    "age",
    "authorization",
    "content-length",
    "content-type",
    "etag",
    "expires",
    "from",
    "host",
    "if-modified-since",
    "if-unmodified-since",
    "last-modified",
    "location",
    "max-forwards",
    "proxy-authorization",
    "referer",
    "retry-after",
    "server",
    "user-agent",
  ];
  // Joined before any is made a string of the engine's. Few enough to look
  // through in order.
  let mut found: Vec<(String, Vec<Value<'js>>)> = Vec::with_capacity(raw.len() / 2);
  for index in (0..raw.len()).step_by(2) {
    let mut name: String = raw.get(index)?;
    name.make_ascii_lowercase();
    let value: Value<'js> = raw.get(index + 1)?;
    match found.iter_mut().find(|(known, _)| *known == name) {
      Some((_, values)) => values.push(value),
      None => found.push((name, vec![value])),
    }
  }
  let headers = Object::new(ctx.clone())?;
  for (name, mut values) in found {
    let value = if name == "set-cookie" {
      let list = Array::new(ctx.clone())?;
      for (index, value) in values.into_iter().enumerate() {
        list.set(index, value)?;
      }
      list.into_value()
    } else if values.len() == 1 || (!join && SINGLE.contains(&name.as_str())) {
      values.swap_remove(0)
    } else {
      let texts = values.iter().map(Value::get::<String>).collect::<Result<Vec<_>>>()?;
      texts.join(if name == "cookie" { "; " } else { ", " }).into_js(&ctx)?
    };
    // Defined, not assigned: `__proto__` is a legal header name.
    headers.prop(
      name.as_str(),
      rquickjs::object::Property::from(value)
        .enumerable()
        .configurable()
        .writable(),
    )?;
  }
  Ok(headers)
}

struct Field<'js> {
  /// Lower case, for looking up.
  key: String,
  name: String,
  value: Value<'js>,
}

/// The headers of a message to be sent.
#[derive(JsLifetime)]
#[rquickjs::class]
pub struct HttpHeaders<'js> {
  fields: RefCell<Vec<Field<'js>>>,
}

// SAFETY: the values are of the context the class instance belongs to.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Field<'js> {
  type Changed<'to> = Field<'to>;
}

impl<'js> Trace<'js> for HttpHeaders<'js> {
  fn trace<'a>(&self, tracer: rquickjs::class::Tracer<'a, 'js>) {
    for field in self.fields.borrow().iter() {
      field.value.trace(tracer);
    }
  }
}

pub(super) fn bad_name(ctx: &Ctx<'_>, name: &str, label: &str) -> rquickjs::Error {
  coded(
    ctx,
    "TypeError",
    "ERR_INVALID_HTTP_TOKEN",
    &format!("{label} must be a valid HTTP token [\"{name}\"]"),
  )
}

pub(super) fn check_name(ctx: &Ctx<'_>, name: &Value<'_>, label: &str) -> Result<String> {
  let text: String = name.get::<rquickjs::Coerced<String>>()?.0;
  if name.is_string() && is_token(text.as_bytes()) {
    return Ok(text);
  }
  Err(bad_name(ctx, &text, label))
}

/// The text of one value, checked. A head is read as Latin-1, so nothing past
/// it can be said.
pub(super) fn check_value(ctx: &Ctx<'_>, name: &str, value: &Value<'_>) -> Result<String> {
  if value.is_undefined() {
    return Err(coded(
      ctx,
      "TypeError",
      "ERR_HTTP_INVALID_HEADER_VALUE",
      &format!("Invalid value \"undefined\" for header \"{name}\""),
    ));
  }
  let text = value.get::<rquickjs::Coerced<String>>()?.0;
  let legal = text
    .chars()
    .all(|c| matches!(c, '\t' | '\u{20}'..='\u{7e}' | '\u{80}'..='\u{ff}'));
  if legal {
    return Ok(text);
  }
  Err(coded(
    ctx,
    "TypeError",
    "ERR_INVALID_CHAR",
    &format!("Invalid character in header content [\"{name}\"]"),
  ))
}

/// Each of a value that is a list, or the one it is.
fn each<'js>(value: &Value<'js>, mut with: impl FnMut(&Value<'js>) -> Result<()>) -> Result<()> {
  match value.as_array() {
    Some(list) => list.iter::<Value<'js>>().try_for_each(|value| with(&value?)),
    None => with(value),
  }
}

/// How a message is framed, and what its head came to.
#[derive(Default)]
struct Rendered {
  chunked: bool,
  keep_alive: bool,
  upgrades: bool,
  announced: Option<String>,
}

#[rquickjs::methods]
impl<'js> HttpHeaders<'js> {
  #[qjs(constructor)]
  fn new() -> Self {
    Self {
      fields: RefCell::default(),
    }
  }

  fn set(&self, ctx: Ctx<'js>, name: Value<'js>, value: Value<'js>) -> Result<()> {
    let name = check_name(&ctx, &name, "Header name")?;
    each(&value, |value| check_value(&ctx, &name, value).map(drop))?;
    let key = name.to_ascii_lowercase();
    let mut fields = self.fields.borrow_mut();
    match fields.iter_mut().find(|field| field.key == key) {
      Some(field) => (field.name, field.value) = (name, value),
      None => fields.push(Field { key, name, value }),
    }
    Ok(())
  }

  fn get(&self, ctx: Ctx<'js>, name: String) -> Value<'js> {
    let fields = self.fields.borrow();
    let found = fields.iter().find(|field| field.key.eq_ignore_ascii_case(&name));
    found.map_or_else(|| Value::new_undefined(ctx), |field| field.value.clone())
  }

  fn has(&self, name: String) -> bool {
    self
      .fields
      .borrow()
      .iter()
      .any(|field| field.key.eq_ignore_ascii_case(&name))
  }

  fn remove(&self, name: String) {
    self
      .fields
      .borrow_mut()
      .retain(|field| !field.key.eq_ignore_ascii_case(&name));
  }

  fn names(&self, raw: bool) -> Vec<String> {
    let fields = self.fields.borrow();
    fields
      .iter()
      .map(|field| if raw { field.name.clone() } else { field.key.clone() })
      .collect()
  }

  /// `render(firstLine, { body, length, chunks, date, keepAlive, idle, closes },
  /// content)`: the head, settling how the message is framed, with the whole
  /// content behind it when there is one. Answers `[bytes, chunked, keepAlive,
  /// upgrades, announcedLength]`.
  fn render(
    &self,
    ctx: Ctx<'js>,
    first: String,
    options: Object<'js>,
    content: Given<Value<'js>>,
  ) -> Result<Array<'js>> {
    let has_body: bool = options.get("body")?;
    let length: Option<u64> = options.get::<_, Option<f64>>("length")?.map(|length| length as u64);
    let mut head = String::with_capacity(256);
    head.push_str(&first);
    let (mut date, mut coding, mut connection, mut idle) = (false, None::<String>, None::<String>, false);
    let mut done = Rendered::default();
    for field in self.fields.borrow().iter() {
      let mut whole = String::new();
      let cookies = field.key == "cookie" && field.value.is_array();
      each(&field.value, |value| {
        let text = check_value(&ctx, &field.name, value)?;
        if cookies {
          let _ = write!(whole, "{}{text}", if whole.is_empty() { "" } else { "; " });
          return Ok(());
        }
        let _ = write!(head, "{}: {text}\r\n", field.name);
        if matches!(
          field.key.as_str(),
          "connection" | "transfer-encoding" | "content-length"
        ) {
          let _ = write!(whole, "{}{text}", if whole.is_empty() { "" } else { "," });
        }
        Ok(())
      })?;
      if cookies {
        let _ = write!(head, "{}: {whole}\r\n", field.name);
      }
      match field.key.as_str() {
        "date" => date = true,
        "keep-alive" => idle = true,
        "connection" => connection = Some(whole),
        "transfer-encoding" => coding = Some(whole),
        "content-length" => done.announced = Some(whole),
        _ => {},
      }
    }
    if !date && options.get::<_, bool>("date")? {
      with_date(|now| {
        let _ = write!(head, "Date: {now}\r\n");
      });
    }

    let last = coding.as_deref().and_then(|coding| coding.rsplit(',').next());
    done.chunked = last.is_some_and(|last| last.trim().eq_ignore_ascii_case("chunked"));
    if done.chunked && done.announced.is_some() {
      return Err(coded(
        &ctx,
        "Error",
        "ERR_HTTP_CONTENT_LENGTH_MISMATCH",
        "Content-Length and Transfer-Encoding cannot both be set",
      ));
    }
    done.keep_alive = options.get("keepAlive")?;
    let mut framing = None;
    if !has_body {
      done.chunked = false;
    } else if done.announced.is_none() && coding.is_none() {
      if let Some(length) = length {
        done.announced = Some(length.to_string());
        framing = Some(format!("Content-Length: {length}\r\n"));
      } else if options.get("chunks")? {
        done.chunked = true;
        framing = Some("Transfer-Encoding: chunked\r\n".to_owned());
      } else if options.get("closes")? {
        done.keep_alive = false;
      }
    }
    match connection {
      Some(connection) => {
        for option in connection.split(',').map(str::trim) {
          if option.eq_ignore_ascii_case("close") {
            done.keep_alive = false;
          }
          done.upgrades |= option.eq_ignore_ascii_case("upgrade");
        }
      },
      None if done.keep_alive => {
        head.push_str("Connection: keep-alive\r\n");
        let seconds = options.get::<_, Option<f64>>("idle")?.unwrap_or(0.0) / 1000.0;
        if seconds >= 1.0 && !idle {
          let _ = write!(head, "Keep-Alive: timeout={}\r\n", seconds.floor());
        }
      },
      None => head.push_str("Connection: close\r\n"),
    }
    if let Some(framing) = framing {
      head.push_str(&framing);
    }
    head.push_str("\r\n");

    let mut bytes = if head.is_ascii() {
      head.into_bytes()
    } else {
      // Every character was checked to be one byte.
      head.chars().map(|c| u8::try_from(c).unwrap_or(b'?')).collect()
    };
    if let Some(content) = content.0
      && has_body
    {
      append(&ctx, &mut bytes, &content, done.chunked)?;
      if done.chunked {
        bytes.extend_from_slice(b"0\r\n\r\n");
      }
    }
    let answer = Array::new(ctx.clone())?;
    answer.set(0, Buffer(bytes).into_js(&ctx)?)?;
    answer.set(1, done.chunked)?;
    answer.set(2, done.keep_alive)?;
    answer.set(3, done.upgrades)?;
    answer.set(4, done.announced)?;
    Ok(answer)
  }
}

fn append<'js>(ctx: &Ctx<'js>, bytes: &mut Vec<u8>, content: &Value<'js>, chunked: bool) -> Result<()> {
  let mut add = |content: &[u8]| {
    if content.is_empty() {
      return;
    }
    if chunked {
      bytes.extend_from_slice(format!("{:x}\r\n", content.len()).as_bytes());
      bytes.extend_from_slice(content);
      bytes.extend_from_slice(b"\r\n");
    } else {
      bytes.extend_from_slice(content);
    }
  };
  if content.is_string() {
    return super::render::with_text(content, |text| match std::str::from_utf8(text) {
      Ok(_) => add(text),
      // A surrogate with no partner, which UTF-8 has no form for.
      Err(_) => add(String::from_utf8_lossy(text).as_bytes()),
    });
  }
  add(ObjectBytes::from(ctx, content)?.as_bytes(ctx)?);
  Ok(())
}

/// One chunk of a body, framed.
pub(super) fn frame<'js>(ctx: Ctx<'js>, content: Value<'js>) -> Result<Value<'js>> {
  let mut bytes = Vec::new();
  append(&ctx, &mut bytes, &content, true)?;
  Buffer(bytes).into_js(&ctx)
}

thread_local! {
  static DATE: RefCell<(u64, String)> = const { RefCell::new((0, String::new())) };

}

/// The time as a `Date` header gives it, made once a second.
fn with_date(with: impl FnOnce(&str)) {
  let now = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or(Duration::ZERO)
    .as_secs();
  DATE.with_borrow_mut(|(made, text)| {
    if *made != now || text.is_empty() {
      *made = now;
      *text = date(now);
    }
    with(text);
  });
}

fn date(seconds: u64) -> String {
  const WEEK: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
  const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
  ];
  let days = seconds / 86_400;
  let clock = seconds % 86_400;
  // Days since 0000-03-01, in eras of 400 years, so that leap days come last.
  let shifted = days + 719_468;
  let of_era = shifted % 146_097;
  let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
  let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
  let from_march = (5 * of_year + 2) / 153;
  let day = of_year - (153 * from_march + 2) / 5 + 1;
  let month = if from_march < 10 {
    from_march + 2
  } else {
    from_march - 10
  };
  let year = year_of_era + shifted / 146_097 * 400 + u64::from(month < 2);
  let weekday = WEEK[(days % 7) as usize];
  format!(
    "{weekday}, {day:02} {} {year} {:02}:{:02}:{:02} GMT",
    MONTHS[month as usize],
    clock / 3600,
    clock / 60 % 60,
    clock % 60
  )
}

/// The constructors `http.js` makes readers and headers with.
pub(super) fn natives<'js>(native: &Object<'js>) -> Result<()> {
  Class::<HttpReader>::define(native)?;
  Class::<HttpHeaders<'js>>::define(native)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_date_is_written_as_http_has_it() {
    assert_eq!(date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
    assert_eq!(date(784_111_777), "Sun, 06 Nov 1994 08:49:37 GMT");
    assert_eq!(date(951_827_696), "Tue, 29 Feb 2000 12:34:56 GMT");
    assert_eq!(date(4_102_444_799), "Thu, 31 Dec 2099 23:59:59 GMT");
  }

  #[test]
  fn a_chunk_size_is_hexadecimal_and_nothing_else() {
    assert_eq!(chunk_size(b"1aF"), Some(0x1af));
    assert_eq!(chunk_size(b"3;name=value"), Some(3));
    assert_eq!(chunk_size(b"3 ;name"), Some(3));
    for line in [&b""[..], b"0x3", b"+3", b"3 ", b" 3", b"3\n", b"xz", b"12345678901234"] {
      assert_eq!(chunk_size(line), None, "{line:?}");
    }
  }
}
