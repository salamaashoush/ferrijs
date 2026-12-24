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

/// `STATUS_CODES`.
pub(super) const REASONS: &[(i32, &str)] = &[
  (100, "Continue"),
  (101, "Switching Protocols"),
  (102, "Processing"),
  (103, "Early Hints"),
  (200, "OK"),
  (201, "Created"),
  (202, "Accepted"),
  (203, "Non-Authoritative Information"),
  (204, "No Content"),
  (205, "Reset Content"),
  (206, "Partial Content"),
  (207, "Multi-Status"),
  (208, "Already Reported"),
  (226, "IM Used"),
  (300, "Multiple Choices"),
  (301, "Moved Permanently"),
  (302, "Found"),
  (303, "See Other"),
  (304, "Not Modified"),
  (305, "Use Proxy"),
  (307, "Temporary Redirect"),
  (308, "Permanent Redirect"),
  (400, "Bad Request"),
  (401, "Unauthorized"),
  (402, "Payment Required"),
  (403, "Forbidden"),
  (404, "Not Found"),
  (405, "Method Not Allowed"),
  (406, "Not Acceptable"),
  (407, "Proxy Authentication Required"),
  (408, "Request Timeout"),
  (409, "Conflict"),
  (410, "Gone"),
  (411, "Length Required"),
  (412, "Precondition Failed"),
  (413, "Payload Too Large"),
  (414, "URI Too Long"),
  (415, "Unsupported Media Type"),
  (416, "Range Not Satisfiable"),
  (417, "Expectation Failed"),
  (418, "I'm a Teapot"),
  (421, "Misdirected Request"),
  (422, "Unprocessable Entity"),
  (423, "Locked"),
  (424, "Failed Dependency"),
  (425, "Too Early"),
  (426, "Upgrade Required"),
  (428, "Precondition Required"),
  (429, "Too Many Requests"),
  (431, "Request Header Fields Too Large"),
  (451, "Unavailable For Legal Reasons"),
  (500, "Internal Server Error"),
  (501, "Not Implemented"),
  (502, "Bad Gateway"),
  (503, "Service Unavailable"),
  (504, "Gateway Timeout"),
  (505, "HTTP Version Not Supported"),
  (506, "Variant Also Negotiates"),
  (507, "Insufficient Storage"),
  (508, "Loop Detected"),
  (509, "Bandwidth Limit Exceeded"),
  (510, "Not Extended"),
  (511, "Network Authentication Required"),
];

pub(super) fn reason(status: i32) -> Option<&'static str> {
  REASONS
    .binary_search_by_key(&status, |(known, _)| *known)
    .ok()
    .map(|at| REASONS[at].1)
}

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
pub(super) fn latin1<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Value<'js>> {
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
pub(super) type Fault = (&'static str, &'static str);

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

/// Where in a connection's messages the reading is.
pub(super) struct Reading {
  request: bool,
  /// The most a head may come to.
  most: usize,
  state: State,
  /// Whether the next response has no body whatever its head says.
  bodiless: bool,
}

/// A head taken apart. The fields are places in `text`.
#[allow(clippy::struct_excessive_bools)] // Each something a head may say.
pub(super) struct Head<'a> {
  pub text: &'a [u8],
  pub method: &'static str,
  pub url: &'a [u8],
  pub status: i32,
  pub reason: &'a [u8],
  pub minor: i32,
  pub fields: Vec<Place>,
  pub keep_alive: bool,
  pub upgrade: bool,
  pub host: bool,
  pub expect: Option<&'a [u8]>,
  /// Whether the message ends with the connection and nothing sooner.
  pub closes: bool,
  /// Whether the head is all of the message.
  pub whole: bool,
}

/// Where a field's name and value begin and end.
#[derive(Clone, Copy)]
pub(super) struct Place([u32; 4]);

impl Place {
  fn new(text: &[u8], name: &[u8], value: &[u8]) -> Self {
    let start = |part: &[u8]| part.as_ptr() as usize - text.as_ptr() as usize;
    let place = |at: usize| u32::try_from(at).unwrap_or(u32::MAX);
    let (name_at, value_at) = (start(name), start(value));
    Self([name_at, name_at + name.len(), value_at, value_at + value.len()].map(place))
  }

  fn name(self, text: &[u8]) -> &[u8] {
    &text[self.0[0] as usize..self.0[1] as usize]
  }

  fn value(self, text: &[u8]) -> &[u8] {
    &text[self.0[2] as usize..self.0[3] as usize]
  }
}

/// Whether to read on after a part.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Flow {
  Go,
  Stop,
  /// Leave the head unread, for somebody else.
  Refuse,
}

/// Who hears what a connection's bytes amount to.
pub(super) trait Sink {
  fn head(&mut self, head: Head<'_>) -> Result<Flow>;
  fn body(&mut self, bytes: &[u8]) -> Result<()>;
  /// The message is over; the lines of its trailers, if it had any.
  fn end(&mut self, trailers: &[(&[u8], &[u8])]) -> Result<Flow>;
}

/// One connection's messages, in the direction they arrive.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct HttpReader {
  #[qjs(skip_trace)]
  reading: RefCell<(Reading, Unread)>,
}

/// What came of a line or a head that is not all there.
#[derive(Default)]
struct Unread {
  bytes: Vec<u8>,
  failed: bool,
}

// What `feed` answers with: a list of these, each before what it is about.
const HEAD: i32 = 1;
const BODY: i32 = 2;
const END: i32 = 3;
const TAKEN_OVER: i32 = 4;
const FAULT: i32 = 5;

/// Collects what is heard, for `http.js` to go through.
struct Events<'js> {
  ctx: Ctx<'js>,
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

impl Sink for Events<'_> {
  fn head(&mut self, head: Head<'_>) -> Result<Flow> {
    let ctx = self.ctx.clone();
    let object = Object::new(ctx.clone())?;
    if head.method.is_empty() {
      object.set("status", head.status)?;
      object.set("reason", latin1(&ctx, head.reason)?)?;
    } else {
      object.set("method", head.method)?;
      object.set("url", latin1(&ctx, head.url)?)?;
    }
    object.set("minor", head.minor)?;
    object.set("raw", raw_fields(&ctx, head.text, &head.fields)?)?;
    object.set("keepAlive", head.keep_alive)?;
    object.set("upgrade", head.upgrade)?;
    object.set("closes", head.closes)?;
    object.set("host", head.host)?;
    if let Some(expect) = head.expect {
      object.set("expect", latin1(&ctx, expect)?)?;
    }
    self.push(HEAD, object.into_value())?;
    // If nobody takes it over, it goes on from here as it was.
    Ok(if head.upgrade { Flow::Stop } else { Flow::Go })
  }

  fn body(&mut self, bytes: &[u8]) -> Result<()> {
    let bytes = Buffer(bytes.to_vec()).into_js(&self.ctx)?;
    self.push(BODY, bytes)
  }

  fn end(&mut self, trailers: &[(&[u8], &[u8])]) -> Result<Flow> {
    let about = trailers_of(&self.ctx, trailers)?;
    self.push(END, about)?;
    Ok(Flow::Go)
  }
}

/// `rawTrailers`, or `undefined` for a message that had none.
pub(super) fn trailers_of<'js>(ctx: &Ctx<'js>, trailers: &[(&[u8], &[u8])]) -> Result<Value<'js>> {
  if trailers.is_empty() {
    return Ok(Value::new_undefined(ctx.clone()));
  }
  let list = Array::new(ctx.clone())?;
  for (index, (name, value)) in trailers.iter().enumerate() {
    list.set(index * 2, latin1(ctx, name)?)?;
    list.set(index * 2 + 1, latin1(ctx, value)?)?;
  }
  Ok(list.into_value())
}

/// `rawHeaders`.
pub(super) fn raw_fields<'js>(ctx: &Ctx<'js>, text: &[u8], fields: &[Place]) -> Result<Array<'js>> {
  let raw = Array::new(ctx.clone())?;
  for (index, place) in fields.iter().enumerate() {
    raw.set(index * 2, latin1(ctx, place.name(text))?)?;
    raw.set(index * 2 + 1, latin1(ctx, place.value(text))?)?;
  }
  Ok(raw)
}

#[rquickjs::methods]
impl HttpReader {
  #[qjs(constructor)]
  fn new(request: bool, most: usize) -> Self {
    Self {
      reading: RefCell::new((Reading::new(request, most), Unread::default())),
    }
  }

  /// The response to come answers this method.
  fn expect(&self, method: String) {
    self.reading.borrow_mut().0.bodiless = method == "HEAD";
  }

  /// Take in what arrived, and answer what it amounts to.
  fn feed<'js>(&self, ctx: Ctx<'js>, chunk: Value<'js>) -> Result<Array<'js>> {
    let chunk = ObjectBytes::from(&ctx, &chunk)?;
    let chunk = chunk.as_bytes(&ctx)?;
    let mut events = Events {
      ctx: ctx.clone(),
      list: Array::new(ctx.clone())?,
      count: 0,
    };
    let (reading, unread) = &mut *self.reading.borrow_mut();
    if unread.failed {
      return Ok(events.list);
    }
    let mut joined = std::mem::take(&mut unread.bytes);
    let bytes = if joined.is_empty() {
      chunk
    } else {
      joined.extend_from_slice(chunk);
      &joined
    };
    match reading.read(bytes, &mut events)? {
      Ok((read, Flow::Stop)) => events.push(TAKEN_OVER, Buffer(bytes[read..].to_vec()).into_js(&ctx)?)?,
      Ok((read, _)) => unread.bytes = bytes[read..].to_vec(),
      Err((code, reason)) => {
        unread.failed = true;
        let fault = Array::new(ctx.clone())?;
        fault.set(0, code)?;
        fault.set(1, reason)?;
        events.push(FAULT, fault.into_value())?;
      },
    }
    Ok(events.list)
  }

  /// The other side has finished: `0` between messages, `1` when that is what
  /// ends the one in progress, `2` when it is cut short.
  fn finish(&self) -> i32 {
    let (reading, unread) = &mut *self.reading.borrow_mut();
    match reading.state {
      State::Rest => {
        reading.state = State::Head;
        1
      },
      State::Head if unread.bytes.is_empty() => 0,
      _ => 2,
    }
  }
}

/// How a body is framed.
struct Framing {
  next: State,
  whole: bool,
}

impl Reading {
  pub(super) fn new(request: bool, most: usize) -> Self {
    Self {
      request,
      most,
      state: State::Head,
      bodiless: false,
    }
  }

  /// Whether a message has begun and not ended.
  pub(super) fn is_within(&self) -> bool {
    self.state != State::Head
  }

  /// Read what is there. Answers how much of it was used, which leaves a line
  /// or a head that is not all there for next time, and what it stopped at.
  #[allow(clippy::too_many_lines)] // One arm for each part of a message.
  pub(super) fn read(
    &mut self,
    bytes: &[u8],
    sink: &mut impl Sink,
  ) -> Result<std::result::Result<(usize, Flow), Fault>> {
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
        return Ok(Ok((at, Flow::Go)));
      }};
    }
    macro_rules! end {
      ($trailers:expr) => {{
        self.state = State::Head;
        if sink.end($trailers)? == Flow::Stop {
          return Ok(Ok((at, Flow::Stop)));
        }
      }};
    }
    while at < bytes.len() {
      match self.state {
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
          let (head, next) = match self.head(&rest[..end]) {
            Ok(head) => head,
            Err(fault) => return Ok(Err(fault)),
          };
          let whole = head.whole;
          self.state = next;
          match sink.head(head)? {
            Flow::Refuse => {
              self.state = State::Head;
              return Ok(Ok((at, Flow::Refuse)));
            },
            Flow::Stop => {
              if whole {
                self.state = State::Head;
              }
              return Ok(Ok((at + end + 4, Flow::Stop)));
            },
            Flow::Go => at += end + 4,
          }
          if whole {
            end!(&[]);
          }
        },
        State::Sized(left) => {
          let count = usize::try_from(left).unwrap_or(usize::MAX).min(bytes.len() - at);
          sink.body(&bytes[at..at + count])?;
          at += count;
          self.state = State::Sized(left - count as u64);
          if left == count as u64 {
            end!(&[]);
          }
        },
        State::Rest => {
          sink.body(&bytes[at..])?;
          at = bytes.len();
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
          self.state = if size == 0 {
            State::Trailers
          } else {
            State::ChunkData(size)
          };
        },
        State::ChunkData(left) => {
          let count = usize::try_from(left).unwrap_or(usize::MAX).min(bytes.len() - at);
          sink.body(&bytes[at..at + count])?;
          at += count;
          self.state = if left == count as u64 {
            State::ChunkEnd
          } else {
            State::ChunkData(left - count as u64)
          };
        },
        State::ChunkEnd => match &bytes[at..] {
          [b'\r', b'\n', ..] => {
            at += 2;
            self.state = State::ChunkSize;
          },
          [b'\r'] => hold!(2, "HPE_STRICT", "Expected LF after chunk data"),
          _ => fail!("HPE_STRICT", "Expected LF after chunk data"),
        },
        State::Trailers => {
          let rest = &bytes[at..];
          if rest == b"\r" {
            hold!(2, "HPE_STRICT", "Expected LF after headers");
          }
          let mut trailers = Vec::new();
          if rest.starts_with(b"\r\n") {
            at += 2;
          } else {
            let Some(end) = memchr::memmem::find(rest, b"\r\n\r\n").filter(|end| *end <= self.most) else {
              hold!(self.most, "HPE_HEADER_OVERFLOW", "Header overflow");
            };
            for line in lines(&rest[..end]) {
              let Some(field) = field(line) else {
                fail!("HPE_INVALID_HEADER_TOKEN", "Invalid header token");
              };
              trailers.push(field);
            }
            at += end + 4;
          }
          end!(&trailers);
        },
      }
    }
    Ok(Ok((at, Flow::Go)))
  }

  fn head<'a>(&self, text: &'a [u8]) -> std::result::Result<(Head<'a>, State), Fault> {
    let mut lines = lines(text);
    let first = lines.next().unwrap_or_default();
    let (mut method, mut url, mut status, mut reason) = ("", &text[..0], 0, &text[..0]);
    let minor;
    if self.request {
      let mut parts = first.splitn(3, |byte| *byte == b' ');
      let (verb, target, version) = (parts.next(), parts.next(), parts.next());
      let known = verb.and_then(|verb| METHODS.iter().find(|known| known.as_bytes() == verb));
      method = known.ok_or(("HPE_INVALID_METHOD", "Invalid method encountered"))?;
      let target = target.filter(|url| !url.is_empty() && url.iter().all(|byte| matches!(byte, 0x21..=0x7e | 0x80..)));
      minor = match version {
        Some(b"HTTP/1.1") => 1,
        Some(b"HTTP/1.0") => 0,
        _ => return Err(("HPE_INVALID_CONSTANT", "Expected HTTP/")),
      };
      url = target.ok_or(("HPE_INVALID_URL", "Invalid characters in url"))?;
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
        return Err(("HPE_INVALID_CONSTANT", "Expected HTTP/, RTSP/ or ICE/"));
      }
      minor = i32::from(first[7] - b'0');
      status = first[9..12]
        .iter()
        .fold(0, |status, digit| status * 10 + i32::from(digit - b'0'));
      reason = first.get(13..).unwrap_or_default();
    }

    let mut fields = Vec::with_capacity(12);
    let (mut length, mut coding) = (None, None::<Vec<u8>>);
    let (mut close, mut keep, mut upgrades, mut upgrade) = (false, false, false, false);
    let (mut host, mut expect) = (false, None);
    for line in lines {
      let (name, value) = field(line).ok_or(("HPE_INVALID_HEADER_TOKEN", "Invalid header token"))?;
      fields.push(Place::new(text, name, value));
      // By length first: most are none of these.
      match name.len() {
        4 if name.eq_ignore_ascii_case(b"host") => host = true,
        6 if name.eq_ignore_ascii_case(b"expect") => expect = Some(value),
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
            return Err(("HPE_UNEXPECTED_CONTENT_LENGTH", "Content-Length already present"));
          }
          if value.is_empty() || value.len() > 15 || !value.iter().all(u8::is_ascii_digit) {
            return Err(("HPE_INVALID_CONTENT_LENGTH", "Invalid character in Content-Length"));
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
        return Err((
          "HPE_INVALID_TRANSFER_ENCODING",
          "Transfer-Encoding can't be present with Content-Length",
        ));
      }
      let mut before = false;
      for one in coding.split(|byte| *byte == b',').map(<[u8]>::trim_ascii) {
        before |= chunked;
        chunked = one.eq_ignore_ascii_case(b"chunked");
      }
      if before || (self.request && !chunked) {
        return Err((
          "HPE_INVALID_TRANSFER_ENCODING",
          "Request has invalid `Transfer-Encoding`",
        ));
      }
    }
    // An interim response comes before the one that answers the request.
    let interim = !self.request && status < 200 && status != 101;
    let bodiless = !self.request && (interim || status == 204 || status == 304 || self.bodiless);
    let Framing { next, whole } = match length {
      _ if bodiless => Framing {
        next: State::Head,
        whole: true,
      },
      _ if chunked => Framing {
        next: State::ChunkSize,
        whole: false,
      },
      Some(length) if length > 0 => Framing {
        next: State::Sized(length),
        whole: false,
      },
      None if !self.request => Framing {
        next: State::Rest,
        whole: false,
      },
      _ => Framing {
        next: State::Head,
        whole: true,
      },
    };
    let head = Head {
      text,
      method,
      url,
      status,
      reason,
      minor,
      fields,
      keep_alive: if minor == 1 { !close } else { keep },
      upgrade: method == "CONNECT" || (upgrade && upgrades && (self.request || status == 101)),
      host,
      expect,
      closes: next == State::Rest,
      whole,
    };
    Ok((head, next))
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

/// Headers received, as `message.headers` has them, from `rawHeaders`.
pub(super) fn gather<'js>(ctx: Ctx<'js>, raw: Array<'js>, join: bool) -> Result<Object<'js>> {
  let mut pairs = Vec::with_capacity(raw.len() / 2);
  for index in (0..raw.len()).step_by(2) {
    pairs.push((raw.get::<String>(index)?, raw.get::<Value<'js>>(index + 1)?));
  }
  gathered(&ctx, pairs.into_iter(), join)
}

/// The same from a head nothing has been made of yet.
pub(super) fn gather_fields<'js>(ctx: &Ctx<'js>, text: &[u8], fields: &[Place]) -> Result<Object<'js>> {
  let pairs = fields
    .iter()
    .map(|place| {
      // A name is a token, and so ASCII.
      let name = String::from_utf8_lossy(place.name(text)).into_owned();
      Ok((name, latin1(ctx, place.value(text))?))
    })
    .collect::<Result<Vec<_>>>()?;
  gathered(ctx, pairs.into_iter(), false)
}

fn gathered<'js>(
  ctx: &Ctx<'js>,
  pairs: impl ExactSizeIterator<Item = (String, Value<'js>)>,
  join: bool,
) -> Result<Object<'js>> {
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
  // Few enough to look through in order.
  let mut found: Vec<(String, Value<'js>, Vec<Value<'js>>)> = Vec::with_capacity(pairs.len());
  for (mut name, value) in pairs {
    name.make_ascii_lowercase();
    match found.iter_mut().find(|(known, ..)| *known == name) {
      Some((_, _, more)) => more.push(value),
      None => found.push((name, value, Vec::new())),
    }
  }
  let headers = Object::new(ctx.clone())?;
  for (name, first, more) in found {
    let value = if name == "set-cookie" {
      let list = Array::new(ctx.clone())?;
      for (index, value) in std::iter::once(first).chain(more).enumerate() {
        list.set(index, value)?;
      }
      list.into_value()
    } else if more.is_empty() || (!join && SINGLE.contains(&name.as_str())) {
      first
    } else {
      let texts = std::iter::once(&first)
        .chain(&more)
        .map(Value::get::<String>)
        .collect::<Result<Vec<_>>>()?;
      texts.join(if name == "cookie" { "; " } else { ", " }).into_js(ctx)?
    };
    if name == "__proto__" {
      // A legal name, and a setter if assigned to.
      headers.prop(
        name.as_str(),
        rquickjs::object::Property::from(value)
          .enumerable()
          .configurable()
          .writable(),
      )?;
    } else {
      headers.set(name, value)?;
    }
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

/// What a head is to say beside its fields.
#[allow(clippy::struct_excessive_bools)] // Each a question of its own.
pub(super) struct Wanted {
  pub body: bool,
  /// The body's length, where it is known.
  pub length: Option<u64>,
  /// Whether a body of unknown length may go in chunks.
  pub chunks: bool,
  pub date: bool,
  pub keep_alive: bool,
  /// How long the connection may idle, in milliseconds.
  pub idle: f64,
  /// Whether closing the connection may end the body.
  pub closes: bool,
}

/// How a message is framed, and what its head came to.
#[derive(Default)]
pub(super) struct Rendered {
  chunked: bool,
  pub keep_alive: bool,
  upgrades: bool,
  announced: Option<String>,
}

impl<'js> HttpHeaders<'js> {
  /// Write a head to `bytes`, and all of the content behind it if given.
  pub(super) fn compose(
    &self,
    ctx: &Ctx<'js>,
    first: &str,
    wanted: &Wanted,
    content: Option<&[u8]>,
    bytes: &mut Vec<u8>,
  ) -> Result<Rendered> {
    let mut head = String::with_capacity(256);
    head.push_str(first);
    let (mut date, mut coding, mut connection, mut idle) = (false, None::<String>, None::<String>, false);
    let mut done = Rendered::default();
    for field in self.fields.borrow().iter() {
      let mut whole = String::new();
      let cookies = field.key == "cookie" && field.value.is_array();
      each(&field.value, |value| {
        let text = check_value(ctx, &field.name, value)?;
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
    if !date && wanted.date {
      with_date(|now| {
        let _ = write!(head, "Date: {now}\r\n");
      });
    }

    let last = coding.as_deref().and_then(|coding| coding.rsplit(',').next());
    done.chunked = last.is_some_and(|last| last.trim().eq_ignore_ascii_case("chunked"));
    if done.chunked && done.announced.is_some() {
      return Err(coded(
        ctx,
        "Error",
        "ERR_HTTP_CONTENT_LENGTH_MISMATCH",
        "Content-Length and Transfer-Encoding cannot both be set",
      ));
    }
    done.keep_alive = wanted.keep_alive;
    let mut framing = String::new();
    if !wanted.body {
      done.chunked = false;
    } else if done.announced.is_none() && coding.is_none() {
      if let Some(length) = wanted.length {
        done.announced = Some(length.to_string());
        let _ = write!(framing, "Content-Length: {length}\r\n");
      } else if wanted.chunks {
        done.chunked = true;
        framing.push_str("Transfer-Encoding: chunked\r\n");
      } else if wanted.closes {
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
        let seconds = wanted.idle / 1000.0;
        if seconds >= 1.0 && !idle {
          let _ = write!(head, "Keep-Alive: timeout={}\r\n", seconds.floor());
        }
      },
      None => head.push_str("Connection: close\r\n"),
    }
    head.push_str(&framing);
    head.push_str("\r\n");

    if head.is_ascii() {
      bytes.extend_from_slice(head.as_bytes());
    } else {
      // Every character was checked to be one byte.
      bytes.extend(head.chars().map(|c| u8::try_from(c).unwrap_or(b'?')));
    }
    if let Some(content) = content
      && wanted.body
    {
      append(bytes, content, done.chunked);
      if done.chunked {
        bytes.extend_from_slice(b"0\r\n\r\n");
      }
    }
    Ok(done)
  }

  /// One with nothing in it.
  pub(super) fn empty() -> Self {
    Self {
      fields: RefCell::default(),
    }
  }

  pub(super) fn put(&self, ctx: &Ctx<'js>, name: &Value<'js>, value: Value<'js>) -> Result<()> {
    let name = check_name(ctx, name, "Header name")?;
    each(&value, |value| check_value(ctx, &name, value).map(drop))?;
    let key = name.to_ascii_lowercase();
    let mut fields = self.fields.borrow_mut();
    match fields.iter_mut().find(|field| field.key == key) {
      Some(field) => (field.name, field.value) = (name, value),
      None => fields.push(Field { key, name, value }),
    }
    Ok(())
  }
}

#[rquickjs::methods]
impl<'js> HttpHeaders<'js> {
  #[qjs(constructor)]
  fn new() -> Self {
    Self::empty()
  }

  fn set(&self, ctx: Ctx<'js>, name: Value<'js>, value: Value<'js>) -> Result<()> {
    self.put(&ctx, &name, value)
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
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A length.
    let wanted = Wanted {
      body: options.get("body")?,
      length: options.get::<_, Option<f64>>("length")?.map(|length| length as u64),
      chunks: options.get("chunks")?,
      date: options.get("date")?,
      keep_alive: options.get("keepAlive")?,
      idle: options.get::<_, Option<f64>>("idle")?.unwrap_or(0.0),
      closes: options.get("closes")?,
    };
    let mut bytes = Vec::new();
    let done = match content.0 {
      Some(content) => with_content(&ctx, &content, |content| {
        self.compose(&ctx, &first, &wanted, Some(content), &mut bytes)
      })??,
      None => self.compose(&ctx, &first, &wanted, None, &mut bytes)?,
    };
    let answer = Array::new(ctx.clone())?;
    answer.set(0, Buffer(bytes).into_js(&ctx)?)?;
    answer.set(1, done.chunked)?;
    answer.set(2, done.keep_alive)?;
    answer.set(3, done.upgrades)?;
    answer.set(4, done.announced)?;
    Ok(answer)
  }
}

/// The bytes of a string or a view, for as long as `with` runs.
pub(super) fn with_content<'js, R>(ctx: &Ctx<'js>, content: &Value<'js>, with: impl FnOnce(&[u8]) -> R) -> Result<R> {
  if content.is_string() {
    return super::render::with_text(content, |text| match std::str::from_utf8(text) {
      Ok(_) => with(text),
      // A surrogate with no partner, which UTF-8 has no form for.
      Err(_) => with(String::from_utf8_lossy(text).as_bytes()),
    });
  }
  Ok(with(ObjectBytes::from(ctx, content)?.as_bytes(ctx)?))
}

fn append(bytes: &mut Vec<u8>, content: &[u8], chunked: bool) {
  if content.is_empty() {
    return;
  }
  if chunked {
    bytes.extend_from_slice(format!("{:x}\r\n", content.len()).as_bytes());
  }
  bytes.extend_from_slice(content);
  if chunked {
    bytes.extend_from_slice(b"\r\n");
  }
}

/// One chunk of a body, framed.
pub(super) fn frame<'js>(ctx: Ctx<'js>, content: Value<'js>) -> Result<Value<'js>> {
  let mut bytes = Vec::new();
  with_content(&ctx, &content, |content| append(&mut bytes, content, true))?;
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
