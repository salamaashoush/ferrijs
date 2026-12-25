//! HTTP/1.1 as bytes, for `node:http`: messages taken apart and heads put
//! together.
//!
//! Where two programs could disagree on where a message stops, it is refused
//! rather than guessed at. That disagreement is what request smuggling is.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rquickjs::class::Trace;
use rquickjs::{Array, Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use crate::node::coded;
use crate::utils::bytes::ObjectBytes;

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
const CHUNK_LINE: usize = 16 * 1024;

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

pub(super) fn is_token(name: &[u8]) -> bool {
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

/// How many fields a head may have where nobody says, as in Node.
const MOST_FIELDS: usize = 1000;

/// Where in a connection's messages the reading is.
#[allow(clippy::struct_excessive_bools)] // Each something a message or its reader said.
pub(super) struct Reading {
  request: bool,
  /// The most a head may come to.
  most: usize,
  state: State,
  /// Whether the next response has no body whatever its head says.
  bodiless: bool,
  /// The most fields a head may have.
  most_fields: usize,
  /// Whether the last message said that it is the last.
  last: bool,
  /// Whether a value may have control characters in it.
  lenient: bool,
  /// How much of what came was well-formed, once something was not.
  parsed: usize,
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
      most_fields: MOST_FIELDS,
      last: false,
      lenient: false,
      parsed: 0,
    }
  }

  /// The answer to come has no body, whatever its head says.
  pub(super) fn expect(&mut self, bodiless: bool) {
    self.bodiless = bodiless;
  }

  /// The other side has finished. Answers whether that is what ends the message
  /// in progress.
  pub(super) fn ends(&mut self) -> bool {
    let ends = self.state == State::Rest;
    if ends {
      self.state = State::Head;
    }
    ends
  }

  /// Take values as they come, but for what would end their line.
  pub(super) fn is_lenient(&mut self) {
    self.lenient = true;
  }

  /// Allow a head this many fields.
  pub(super) fn allow(&mut self, fields: usize) {
    self.most_fields = fields;
  }

  pub(super) fn parsed(&self) -> usize {
    self.parsed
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
      ($code:literal, $reason:literal) => {{
        self.parsed = if $code == "HPE_HEADER_OVERFLOW" {
          bytes.len()
        } else {
          at
        };
        return Ok(Err(($code, $reason)));
      }};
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
          if self.last {
            fail!("HPE_CLOSED_CONNECTION", "Data after `Connection: close`");
          }
          let rest = &bytes[at..];
          let Some(end) = memchr::memmem::find(rest, b"\r\n\r\n").filter(|end| *end <= self.most) else {
            if !self.request && !rest.starts_with(b"HTTP/") && !b"HTTP/".starts_with(rest) {
              fail!("HPE_INVALID_CONSTANT", "Expected HTTP/, RTSP/ or ICE/");
            }
            if self.request && !may_be_method(rest) {
              self.parsed = at + method_part(rest);
              return Ok(Err(("HPE_INVALID_METHOD", "Invalid method encountered")));
            }
            // A line without its carriage return would be waited on for good,
            // and read otherwise by whatever passed it on.
            if memchr::memchr_iter(b'\n', rest).any(|feed| feed == 0 || rest[feed - 1] != b'\r') {
              fail!("HPE_CR_EXPECTED", "Missing expected CR after header value");
            }
            hold!(self.most, "HPE_HEADER_OVERFLOW", "Header overflow");
          };
          let (head, next) = match self.head(&rest[..end]) {
            Ok(head) => head,
            Err(fault) => {
              self.parsed = at
                + if fault.0 == "HPE_INVALID_METHOD" {
                  method_part(rest)
                } else {
                  0
                };
              return Ok(Err(fault));
            },
          };
          let whole = head.whole;
          self.last = self.request && !head.keep_alive && !head.upgrade;
          self.state = next;
          match sink.head(head)? {
            Flow::Refuse => {
              self.state = State::Head;
              self.last = false;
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
            if memchr::memchr(b'\n', rest).is_some_and(|feed| feed <= CHUNK_LINE) {
              fail!("HPE_CR_EXPECTED", "Missing expected CR after chunk size");
            }
            hold!(CHUNK_LINE, "HPE_CHUNK_EXTENSIONS_OVERFLOW", "Chunk extensions overflow");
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
              match field(line, self.lenient) {
                Ok(field) => trailers.push(field),
                Err(fault) => {
                  self.parsed = at;
                  return Ok(Err(fault));
                },
              }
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
      let (name, value) = field(line, self.lenient)?;
      if fields.len() == self.most_fields {
        return Err(("HPE_HEADER_OVERFLOW", "Header overflow"));
      }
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

/// Whether what there is of a request may yet turn out to have a method.
fn may_be_method(text: &[u8]) -> bool {
  let end = memchr::memchr(b' ', text);
  let verb = &text[..end.unwrap_or(text.len())];
  METHODS.iter().any(|known| {
    let known = known.as_bytes();
    if end.is_some() {
      known == verb
    } else {
      known.starts_with(verb)
    }
  })
}

/// How much of `text` is the beginning of a method, of HTTP's or of those of RTSP
/// that Node's parser knows.
fn method_part(text: &[u8]) -> usize {
  const RTSP: &[&str] = &[
    "ANNOUNCE",
    "DESCRIBE",
    "FLUSH",
    "GET_PARAMETER",
    "PAUSE",
    "PLAY",
    "PRI",
    "RECORD",
    "REDIRECT",
    "SETUP",
    "SET_PARAMETER",
    "TEARDOWN",
  ];
  let same = |known: &&str| {
    text
      .iter()
      .zip(known.as_bytes())
      .take_while(|(byte, known)| byte == known)
      .count()
  };
  METHODS.iter().chain(RTSP).map(same).max().unwrap_or(0)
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
fn field(line: &[u8], lenient: bool) -> std::result::Result<(&[u8], &[u8]), Fault> {
  const TOKEN: Fault = ("HPE_INVALID_HEADER_TOKEN", "Invalid header token");
  let colon = memchr::memchr(b':', line).ok_or(TOKEN)?;
  let (name, value) = (&line[..colon], &line[colon + 1..]);
  if !is_token(name) {
    return Err(TOKEN);
  }
  let value = trimmed(value);
  if is_value(value) || (lenient && !value.iter().any(|byte| matches!(byte, b'\0' | b'\r' | b'\n'))) {
    return Ok((name, value));
  }
  // Half of a line's end, which somebody on the way may have taken for all of it.
  Err(match value.iter().find(|byte| matches!(byte, b'\r' | b'\n')) {
    Some(b'\r') => ("HPE_LF_EXPECTED", "Missing expected LF after header value"),
    Some(_) => ("HPE_CR_EXPECTED", "Missing expected CR after header value"),
    None => TOKEN,
  })
}

/// Without the spaces and tabs around it, and with anything else: a carriage
/// return on its own is no space.
fn trimmed(mut value: &[u8]) -> &[u8] {
  while let [b' ' | b'\t', rest @ ..] | [rest @ .., b' ' | b'\t'] = value {
    value = rest;
  }
  value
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

/// Headers received, as `message.headers` has them, from the first `most` of
/// `rawHeaders`.
pub(super) fn gather<'js>(ctx: &Ctx<'js>, raw: &Array<'js>, most: usize, join: bool) -> Result<Object<'js>> {
  let mut pairs = Vec::with_capacity(most / 2);
  for index in (0..most).step_by(2) {
    pairs.push((raw.get::<String>(index)?, raw.get::<Value<'js>>(index + 1)?));
  }
  gathered(ctx, pairs.into_iter(), join)
}

/// The same from a head nothing has been made of yet.
pub(super) fn gather_fields<'js>(ctx: &Ctx<'js>, text: &[u8], fields: &[Place], join: bool) -> Result<Object<'js>> {
  let pairs = fields
    .iter()
    .map(|place| {
      // A name is a token, and so ASCII.
      let name = String::from_utf8_lossy(place.name(text)).into_owned();
      Ok((name, latin1(ctx, place.value(text))?))
    })
    .collect::<Result<Vec<_>>>()?;
  gathered(ctx, pairs.into_iter(), join)
}

/// Whether only the first of several counts.
pub(super) fn is_single(name: &str) -> bool {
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
  SINGLE.contains(&name)
}

fn gathered<'js>(
  ctx: &Ctx<'js>,
  pairs: impl ExactSizeIterator<Item = (String, Value<'js>)>,
  join: bool,
) -> Result<Object<'js>> {
  // Few enough to look through in order.
  let mut found: Vec<(String, Value<'js>, Vec<Value<'js>>)> = Vec::with_capacity(pairs.len());
  for (mut name, value) in pairs {
    name.make_ascii_lowercase();
    match found.iter_mut().find(|(known, ..)| *known == name) {
      Some((_, _, more)) => more.push(value),
      None => found.push((name, value, Vec::new())),
    }
  }
  let headers = Object::new_proto(ctx.clone(), None)?;
  for (name, first, more) in found {
    let value = if name == "set-cookie" {
      let list = Array::new(ctx.clone())?;
      for (index, value) in std::iter::once(first).chain(more).enumerate() {
        list.set(index, value)?;
      }
      list.into_value()
    } else if more.is_empty() || (!join && is_single(&name)) {
      first
    } else {
      let texts = std::iter::once(&first)
        .chain(&more)
        .map(Value::get::<String>)
        .collect::<Result<Vec<_>>>()?;
      texts.join(if name == "cookie" { "; " } else { ", " }).into_js(ctx)?
    };
    headers.set(name, value)?;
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

/// `ERR_HTTP_INVALID_HEADER_VALUE`, for a field that was given nothing.
pub(super) fn no_value(ctx: &Ctx<'_>, name: &str) -> rquickjs::Error {
  let message = format!("Invalid value \"undefined\" for header \"{name}\"");
  coded(ctx, "TypeError", "ERR_HTTP_INVALID_HEADER_VALUE", &message)
}

/// Whether a value can be sent. A head is Latin-1, so nothing past it can. What
/// is `lenient` lets every control character by but those that end a line.
pub(super) fn legal(text: &str, lenient: bool) -> bool {
  text.chars().all(|c| {
    if lenient {
      !matches!(c, '\0' | '\n' | '\r' | '\u{100}'..)
    } else {
      matches!(c, '\t' | '\u{20}'..='\u{7e}' | '\u{80}'..='\u{ff}')
    }
  })
}

/// What the fields of an ordinary answer say of it.
#[derive(Default)]
pub(super) struct Plain {
  pub date: bool,
  pub length: bool,
}

impl<'js> HttpHeaders<'js> {
  /// One with nothing in it.
  pub(super) fn empty() -> Self {
    Self {
      fields: RefCell::default(),
    }
  }

  /// Write the fields to `head`, of an answer with `length` bytes of body.
  /// `None` where one of them changes how the message goes, and it takes more
  /// than this to send it.
  pub(super) fn plain(&self, head: &mut String, length: usize) -> Result<Option<Plain>> {
    let mut plain = Plain::default();
    for field in self.fields.borrow().iter() {
      let key = field.key.as_str();
      if matches!(
        key,
        "connection" | "transfer-encoding" | "trailer" | "expect" | "keep-alive" | "cookie"
      ) || index_of(key).is_some()
        || !field.value.is_string() && !field.value.is_number()
      {
        return Ok(None);
      }
      let text = crate::node::render::text_of(&field.value)?;
      if !legal(&text, false) {
        return Ok(None);
      }
      match key {
        "date" => plain.date = true,
        "content-length" if text.parse() == Ok(length) => plain.length = true,
        "content-length" => return Ok(None),
        _ => {},
      }
      let _ = write!(head, "{}: {text}\r\n", field.name);
    }
    Ok(Some(plain))
  }

  /// Set a field, where it stood if there is one of that name.
  pub(super) fn put(&self, name: String, value: Value<'js>) {
    let key = name.to_ascii_lowercase();
    let mut fields = self.fields.borrow_mut();
    match fields.iter_mut().find(|field| field.key == key) {
      Some(field) => (field.name, field.value) = (name, value),
      None => fields.push(Field { key, name, value }),
    }
  }

  pub(super) fn find(&self, name: &str) -> Option<Value<'js>> {
    let fields = self.fields.borrow();
    let found = fields.iter().find(|field| field.key.eq_ignore_ascii_case(name));
    found.map(|field| field.value.clone())
  }

  /// Change the value of a field that there is.
  pub(super) fn replace(&self, name: &str, value: Value<'js>) {
    let mut fields = self.fields.borrow_mut();
    if let Some(field) = fields.iter_mut().find(|field| field.key.eq_ignore_ascii_case(name)) {
      field.value = value;
    }
  }

  pub(super) fn remove(&self, name: &str) {
    let mut fields = self.fields.borrow_mut();
    fields.retain(|field| !field.key.eq_ignore_ascii_case(name));
  }

  /// Every field, by its name as it was given or in lower case.
  pub(super) fn list(&self, raw: bool) -> Vec<(String, Value<'js>)> {
    let fields = self.fields.borrow();
    let name = |field: &Field<'js>| if raw { field.name.clone() } else { field.key.clone() };
    let mut list: Vec<_> = fields.iter().map(|field| (name(field), field.value.clone())).collect();
    if fields.iter().any(|field| index_of(&field.key).is_some()) {
      // Node keeps them in an object, whose integer names come first and in order.
      list.sort_by_key(|(name, _)| index_of(name).unwrap_or(u32::MAX));
    }
    list
  }
}

/// The number that a name spells, where an object would keep it as one.
fn index_of(name: &str) -> Option<u32> {
  let index = name.parse::<u32>().ok()?;
  (index != u32::MAX && index.to_string() == name).then_some(index)
}

/// The bytes of a string or a view, for as long as `with` runs.
pub(super) fn with_content<'js, R>(ctx: &Ctx<'js>, content: &Value<'js>, with: impl FnOnce(&[u8]) -> R) -> Result<R> {
  if content.is_string() {
    return crate::node::render::with_text(content, |text| match std::str::from_utf8(text) {
      Ok(_) => with(text),
      // A surrogate with no partner, which UTF-8 has no form for.
      Err(_) => with(String::from_utf8_lossy(text).as_bytes()),
    });
  }
  Ok(with(ObjectBytes::from(ctx, content)?.as_bytes(ctx)?))
}

/// Put some of a body behind `bytes`, as a chunk where it goes in chunks.
pub(super) fn append(bytes: &mut Vec<u8>, content: &[u8], chunked: bool) {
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

thread_local! {
  static DATE: RefCell<(u64, String)> = const { RefCell::new((0, String::new())) };
}

/// The time as a `Date` header gives it, made once a second.
pub(super) fn with_date(with: impl FnOnce(&str)) {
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
