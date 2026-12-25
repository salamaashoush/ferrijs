//! `http.OutgoingMessage`, after Node 27's `lib/internal/http/outgoing.js`.
//!
//! Not a `Writable`: a message is mostly one `end(body)`, which goes out with its
//! head in a single write. What a message starts with is on the prototype, so
//! that one costs as few properties as it can.

use std::fmt::Write as _;

use rquickjs::function::Constructor;
use rquickjs::{Array, Class, Ctx, Function, IntoJs, Object, Result, Value};

use super::link::HttpLink;
use super::wire::{self, HttpHeaders, check_name, legal, with_content};
use super::{Http, http, instance_warning};
use crate::buffer::Buffer;
use crate::node::net::args::{emit, flag, invoke, made, number, this};
use crate::node::net::send_past_stream;
use crate::node::render::text_of;
use crate::node::streams::{K, streams};
use crate::node::{check, coded, make_error};
use crate::uncaught::tick;
use crate::utils::instance::instance;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, accessor, apply, class, getter, methods, native};
use crate::utils::raw::{Name, Ref};

/// A message, with the names of its properties at hand.
#[derive(Clone, Copy)]
pub(super) struct Message<'a, 'js> {
  pub ctx: &'a Ctx<'js>,
  pub http: &'a Http<'js>,
  pub object: &'a Object<'js>,
}

/// Run the body of a method with its message at hand.
macro_rules! message {
  ($call:ident, $m:ident, $body:expr) => {{
    let http = $crate::node::http::http($call.ctx())?;
    let object = $crate::node::net::args::this(&$call)?;
    let $m = $crate::node::http::outgoing::Message {
      ctx: $call.ctx(),
      http: &http,
      object: &object,
    };
    // Named, so that what it borrows is let go of before the message is.
    let answer = $body;
    answer
  }};
}
pub(super) use message;

impl<'js> Message<'_, 'js> {
  pub fn get(&self, name: &Name<'js>) -> Result<Value<'js>> {
    let object = Ref::of(self.object.as_value());
    Ok(object.get(name.id())?.into_value(self.ctx))
  }

  pub fn set(&self, name: &Name<'js>, value: impl IntoJs<'js>) -> Result<()> {
    self.object.set(name.atom(), value)
  }

  pub fn is(&self, name: &Name<'js>) -> Result<bool> {
    check::truthy(&self.get(name)?)
  }

  pub fn number(&self, name: &Name<'js>) -> Result<f64> {
    Ok(self.get(name)?.as_number().unwrap_or(0.0))
  }

  /// The connection it goes out on, as much of one as there is.
  pub fn socket(&self) -> Result<Option<Object<'js>>> {
    Ok(self.get(&self.http.n.socket)?.into_object())
  }

  fn has_head(&self) -> Result<bool> {
    self.is(&self.http.n.header)
  }

  pub fn undefined(&self) -> Value<'js> {
    Value::new_undefined(self.ctx.clone())
  }

  /// Whether anybody listens to it.
  pub fn is_heard(&self) -> Result<bool> {
    Ok(!self.get(&self.http.n.events)?.is_undefined())
  }

  pub fn emit(&self, event: &Name<'js>) -> Result<()> {
    if self.is_heard()? {
      self.http.say(self.object, event, &[])?;
    }
    Ok(())
  }

  fn error(&self, code: &str, message: &str) -> Result<Value<'js>> {
    make_error(self.ctx, "Error", Some(code), message)
  }
}

fn headers_sent(ctx: &Ctx<'_>, action: &str) -> rquickjs::Error {
  let message = format!("Cannot {action} headers after they are sent to the client");
  coded(ctx, "Error", "ERR_HTTP_HEADERS_SENT", &message)
}

const DESTROYED: &str = "ERR_STREAM_DESTROYED";

fn after_destroy(what: &str) -> String {
  format!("Cannot call {what} after a stream was destroyed")
}

// ---- fields

/// The fields set one at a time, if any were.
pub(super) fn fields_of<'js>(m: &Message<'_, 'js>) -> Result<Option<Class<'js, HttpHeaders<'js>>>> {
  let own = m.get(&m.http.n.own)?;
  Ok(instance(&own))
}

fn some_fields<'js>(m: &Message<'_, 'js>) -> Result<Class<'js, HttpHeaders<'js>>> {
  if let Some(fields) = fields_of(m)? {
    return Ok(fields);
  }
  let fields = Class::instance(m.ctx.clone(), HttpHeaders::empty())?;
  m.set(&m.http.n.own, fields.clone())?;
  Ok(fields)
}

/// Whether values may have in them what RFC 9110 lets a recipient put up with.
pub(super) fn is_lenient(m: &Message<'_, '_>) -> Result<bool> {
  let known = m.get(&m.http.n.lenient)?;
  if let Some(known) = known.as_bool() {
    return Ok(known);
  }
  let request: Value<'_> = m.object.read("req")?;
  let mut server = m.undefined();
  if let Some(socket) = request
    .as_object()
    .map(|request| request.get::<_, Value<'_>>(m.http.n.socket.atom()))
    .transpose()?
    && let Some(socket) = socket.as_object()
  {
    server = socket.read("_server")?;
  }
  let mut lenient = false;
  for of in [Some(m.object), server.as_object()].into_iter().flatten() {
    let how: Value<'_> = of.read("httpValidation")?;
    if !how.is_undefined() {
      lenient = text_of(&how)? != "strict";
      break;
    }
    let insecure: Value<'_> = of.read("insecureHTTPParser")?;
    if let Some(insecure) = insecure.as_bool() {
      lenient = insecure;
      break;
    }
  }
  m.set(&m.http.n.lenient, lenient)?;
  Ok(lenient)
}

/// The text of a value, or what is wrong with it.
fn value_text<'js>(m: &Message<'_, 'js>, name: &str, value: &Value<'js>, what: &str) -> Result<String> {
  let text = text_of(value)?;
  if legal(&text, false) || (is_lenient(m)? && legal(&text, true)) {
    return Ok(text);
  }
  let message = format!("Invalid character in {what} [\"{name}\"]");
  Err(coded(m.ctx, "TypeError", "ERR_INVALID_CHAR", &message))
}

fn header_text<'js>(m: &Message<'_, 'js>, name: &str, value: &Value<'js>) -> Result<String> {
  if value.is_undefined() {
    return Err(wire::no_value(m.ctx, name));
  }
  value_text(m, name, value, "header content")
}

/// Each of a value that is a list, or the one it is.
fn each<'js>(value: &Value<'js>, mut with: impl FnMut(&Value<'js>) -> Result<()>) -> Result<()> {
  match value.as_array() {
    Some(list) => list.iter::<Value<'js>>().try_for_each(|value| with(&value?)),
    None => with(value),
  }
}

fn copy_of<'js>(value: &Value<'js>) -> Result<Value<'js>> {
  match value.as_array() {
    Some(list) => invoke(list.as_object(), "slice", &[]),
    None => Ok(value.clone()),
  }
}

pub(super) fn set_header<'js>(m: &Message<'_, 'js>, name: &Value<'js>, value: &Value<'js>) -> Result<()> {
  if m.has_head()? {
    return Err(headers_sent(m.ctx, "set"));
  }
  let name = check_name(m.ctx, name, "Header name")?;
  if value.is_undefined() {
    return Err(wire::no_value(m.ctx, &name));
  }
  each(value, |one| value_text(m, &name, one, "header content").map(drop))?;
  // A list is added to later, which the caller's own must not be.
  let value = copy_of(value)?;
  some_fields(m)?.borrow().put(name, value);
  Ok(())
}

pub(super) fn append_header<'js>(m: &Message<'_, 'js>, name: &Value<'js>, value: &Value<'js>) -> Result<()> {
  if m.has_head()? {
    return Err(headers_sent(m.ctx, "append"));
  }
  let text = check_name(m.ctx, name, "Header name")?;
  let known = fields_of(m)?.and_then(|fields| fields.borrow().find(&text));
  let Some(known) = known else {
    return set_header(m, name, value);
  };
  if value.is_undefined() {
    return Err(wire::no_value(m.ctx, &text));
  }
  each(value, |one| value_text(m, &text, one, "header content").map(drop))?;
  let list = if let Some(list) = known.as_array() {
    list.clone()
  } else {
    let list = Array::new(m.ctx.clone())?;
    list.set(0, known)?;
    if let Some(fields) = fields_of(m)? {
      fields.borrow().replace(&text, list.clone().into_value());
    }
    list
  };
  each(value, |one| list.set(list.len(), one.clone()))
}

pub(super) fn get_header<'js>(m: &Message<'_, 'js>, name: &str) -> Result<Value<'js>> {
  let found = fields_of(m)?.and_then(|fields| fields.borrow().find(name));
  Ok(found.unwrap_or_else(|| m.undefined()))
}

pub(super) fn remove_header(m: &Message<'_, '_>, name: &str) -> Result<()> {
  if m.has_head()? {
    return Err(headers_sent(m.ctx, "remove"));
  }
  let n = &m.http.n;
  match name.to_ascii_lowercase().as_str() {
    "connection" => m.set(&n.no_connection, true)?,
    "content-length" => m.set(&n.no_length, true)?,
    "transfer-encoding" => m.set(&n.no_coding, true)?,
    "date" => m.set(&n.send_date, false)?,
    _ => {},
  }
  if let Some(fields) = fields_of(m)? {
    fields.borrow().remove(name);
  }
  Ok(())
}

const SET_HEADERS: Native = |call| {
  message!(call, m, {
    if m.has_head()? {
      return Err(headers_sent(m.ctx, "set"));
    }
    let given = call.arg(0);
    let has = |name: &str| match given.as_object() {
      Some(given) => given.get::<_, Value<'_>>(name).map(|method| method.is_function()),
      None => Ok(false),
    };
    if given.is_array() || !has("keys")? || !has("get")? {
      return Err(check::invalid_type(
        m.ctx,
        "headers",
        "an instance of Headers or Map",
        &given,
      ));
    }
    // `Headers` gives each cookie on its own, and to set one would drop the last.
    let cookies = Array::new(m.ctx.clone())?;
    let from: Function<'_> = m.ctx.globals().read::<Object<'_>>("Array")?.read("from")?;
    for pair in from.call::<_, Array<'_>>((given,))?.iter::<Array<'_>>() {
      let pair = pair?;
      let (name, value): (Value<'_>, Value<'_>) = (pair.get(0)?, pair.get(1)?);
      if name.is_string() && text_of(&name)? == "set-cookie" {
        each(&value, |one| cookies.set(cookies.len(), one.clone()))?;
      } else {
        invoke(m.object, "setHeader", &[name, value])?;
      }
    }
    if !cookies.is_empty() {
      invoke(
        m.object,
        "setHeader",
        &["set-cookie".into_js(m.ctx)?, cookies.into_value()],
      )?;
    }
    Ok(call.this())
  })
};

/// `getHeaders()`, by the names in lower case or as they were given.
fn all_headers<'js>(m: &Message<'_, 'js>, raw: bool) -> Result<Object<'js>> {
  let all = if raw {
    Object::new(m.ctx.clone())?
  } else {
    Object::new_proto(m.ctx.clone(), None)?
  };
  if let Some(fields) = fields_of(m)? {
    for (name, value) in fields.borrow().list(raw) {
      all.set(name, value)?;
    }
  }
  Ok(all)
}

fn names<'js>(call: &Call<'_, 'js>, raw: bool) -> Result<Value<'js>> {
  message!(call, m, {
    let names: Vec<String> = match fields_of(&m)? {
      Some(fields) => fields.borrow().list(raw).into_iter().map(|(name, _)| name).collect(),
      None => Vec::new(),
    };
    call.answer(names)
  })
}

// ---- the head

/// What the fields of a head say of how the message goes.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)] // Each a field that is there or not.
struct Said {
  head: String,
  connection: bool,
  length: bool,
  coding: bool,
  date: bool,
  expect: bool,
  trailer: bool,
}

/// Whether `word` stands on its own in a list of options.
pub(super) fn has_word(text: &str, word: &str) -> bool {
  let is_part = |byte: Option<&u8>| byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
  let bytes = text.as_bytes();
  bytes.windows(word.len()).enumerate().any(|(at, part)| {
    part.eq_ignore_ascii_case(word.as_bytes())
      && !is_part(at.checked_sub(1).and_then(|at| bytes.get(at)))
      && !is_part(bytes.get(at + word.len()))
  })
}

impl Said {
  fn line(&mut self, m: &Message<'_, '_>, name: &str, text: &str) -> Result<()> {
    let n = &m.http.n;
    let _ = write!(self.head, "{name}: {text}\r\n");
    // By length first: most are none of these.
    match name.len() {
      4 if name.eq_ignore_ascii_case("date") => self.date = true,
      6 if name.eq_ignore_ascii_case("expect") => self.expect = true,
      7 if name.eq_ignore_ascii_case("trailer") => self.trailer = true,
      10 if name.eq_ignore_ascii_case("connection") => {
        self.connection = true;
        m.set(&n.no_connection, false)?;
        if has_word(text, "close") {
          m.set(&n.last, true)?;
        } else {
          m.set(&n.keep_alive, true)?;
        }
      },
      10 if name.eq_ignore_ascii_case("keep-alive") => m.set(&n.own_keep_alive, true)?,
      14 if name.eq_ignore_ascii_case("content-length") => {
        self.length = true;
        m.set(&n.content_length, text.trim().parse::<f64>().unwrap_or(f64::NAN))?;
        m.set(&n.no_length, false)?;
      },
      17 if name.eq_ignore_ascii_case("transfer-encoding") => {
        self.coding = true;
        m.set(&n.no_coding, false)?;
        if has_word(text, "chunked") {
          m.set(&n.chunked, true)?;
        }
      },
      _ => {},
    }
    Ok(())
  }

  fn field<'js>(&mut self, m: &Message<'_, 'js>, name: &str, value: &Value<'js>, checked: bool) -> Result<()> {
    let text = |value: &Value<'js>| {
      if checked {
        // Looked at again: the script may have got at the list since.
        value_text(m, name, value, "header content")
      } else {
        header_text(m, name, value)
      }
    };
    let Some(list) = value.as_array() else {
      let text = text(value)?;
      return self.line(m, name, &text);
    };
    let one_line = (list.len() > 1 && name.eq_ignore_ascii_case("cookie")) || is_unique(m, name)?;
    if !one_line {
      return list
        .iter::<Value<'js>>()
        .try_for_each(|value| self.line(m, name, &text(&value?)?));
    }
    let all: Vec<String> = list
      .iter::<Value<'js>>()
      .map(|value| text(&value?))
      .collect::<Result<_>>()?;
    self.line(m, name, &all.join("; "))
  }
}

/// Whether a field is to be sent once, whatever its values: `uniqueHeaders`.
fn is_unique(m: &Message<'_, '_>, name: &str) -> Result<bool> {
  let unique = m.get(&m.http.n.unique)?;
  let Some(unique) = unique.as_array() else {
    return Ok(false);
  };
  for one in unique.iter::<Value<'_>>() {
    if text_of(&one?)?.eq_ignore_ascii_case(name) {
      return Ok(true);
    }
  }
  Ok(false)
}

/// `uniqueHeaders`, where it is a list.
pub(super) fn unique_of<'js>(options: &Object<'js>) -> Result<Value<'js>> {
  let given: Value<'js> = options.read("uniqueHeaders")?;
  if given.is_array() {
    return Ok(given);
  }
  Ok(Value::new_null(options.ctx().clone()))
}

/// The pairs of a list of headers, flat or in pairs.
pub(super) fn pairs_of<'js>(ctx: &Ctx<'js>, list: &Array<'js>) -> Result<Vec<(Value<'js>, Value<'js>)>> {
  let first: Value<'js> = list.get(0)?;
  if first.is_array() {
    return list
      .iter::<Array<'js>>()
      .map(|pair| {
        let pair = pair?;
        Ok((pair.get(0)?, pair.get(1)?))
      })
      .collect();
  }
  if !list.len().is_multiple_of(2) {
    return Err(check::invalid_value(
      ctx,
      "TypeError",
      "headers",
      list.as_value(),
      "is invalid",
    ));
  }
  (0..list.len())
    .step_by(2)
    .map(|at| Ok((list.get(at)?, list.get(at + 1)?)))
    .collect()
}

/// `_storeHeader(firstLine, headers)`: settle the head, and by it how the message
/// is framed and whether the connection outlives it. Without `given` it is made
/// of the fields that were set.
pub(super) fn store_head<'js>(m: &Message<'_, 'js>, first: &str, given: Option<&Value<'js>>) -> Result<()> {
  let n = &m.http.n;
  let mut said = Said {
    head: String::with_capacity(256),
    ..Said::default()
  };
  said.head.push_str(first);
  match given {
    None => {
      let fields = fields_of(m)?.map(|fields| fields.borrow().list(true));
      for (name, value) in fields.unwrap_or_default() {
        said.field(m, &name, &value, true)?;
      }
    },
    Some(given) => {
      let pairs = match (given.as_array(), given.as_object()) {
        (Some(list), _) => pairs_of(m.ctx, list)?,
        (None, Some(object)) => object.props::<Value<'js>, Value<'js>>().collect::<Result<Vec<_>>>()?,
        _ => Vec::new(),
      };
      for (name, value) in pairs {
        let name = check_name(m.ctx, &name, "Header name")?;
        said.field(m, &name, &value, false)?;
      }
    },
  }
  finish_head(m, &mut said)?;
  let head = said.head + "\r\n";
  m.set(&n.header, head)?;
  m.set(&n.header_sent, false)?;
  // It goes with the first of the body, unless somebody is to answer it first.
  if said.expect {
    invoke(m.object, "_send", &["".into_js(m.ctx)?])?;
  }
  Ok(())
}

/// The lines that the fields leave to be said.
fn finish_head(m: &Message<'_, '_>, said: &mut Said) -> Result<()> {
  let n = &m.http.n;
  if !said.date && m.is(&n.send_date)? {
    wire::with_date(|now| {
      let _ = write!(said.head, "Date: {now}\r\n");
    });
  }
  // Such an answer has no body, not even an empty chunk, which a proxy could take
  // for the start of the next.
  if m.is(&n.chunked)? && matches!(m.get(&n.status)?.as_number(), Some(204.0 | 304.0)) {
    m.set(&n.chunked, false)?;
    m.set(&n.keep_alive, false)?;
  }
  let by_default = m.is(&n.by_default)?;
  if m.is(&n.no_connection)? {
    let keep = m.is(&n.keep_alive)?;
    m.set(&n.last, !keep)?;
  } else if !said.connection {
    let lasts = m.is(&n.keep_alive)? && (said.length || by_default || m.is(&n.agent)?);
    if lasts && m.is(&n.is_last_allowed)? {
      said.head.push_str("Connection: close\r\n");
    } else if lasts {
      said.head.push_str("Connection: keep-alive\r\n");
      let mut idle = m.number(&n.keep_alive_timeout)?;
      if let Some(link) = m
        .socket()?
        .as_ref()
        .and_then(|socket| instance::<HttpLink<'_>>(socket.as_value()))
      {
        idle = link.borrow().idles();
      }
      if idle != 0.0 && !m.is(&n.own_keep_alive)? {
        let _ = write!(said.head, "Keep-Alive: timeout={}", (idle / 1000.0).floor());
        let most = m.number(&n.most_requests)?.trunc();
        if most > 0.0 {
          let _ = write!(said.head, ", max={most}");
        }
        said.head.push_str("\r\n");
      }
    } else {
      m.set(&n.last, true)?;
      said.head.push_str("Connection: close\r\n");
    }
  }
  if !said.length && !said.coding {
    if !m.is(&n.has_body)? {
      m.set(&n.chunked, false)?;
    } else if !by_default {
      m.set(&n.last, true)?;
    } else if let Some(length) = m
      .get(&n.content_length)?
      .as_number()
      .filter(|_| !said.trailer)
      .filter(|_| m.is(&n.no_length).is_ok_and(|not| !not))
    {
      let _ = write!(said.head, "Content-Length: {length}\r\n");
    } else if m.is(&n.no_coding)? {
      // With neither, the body is whatever comes until the connection closes.
      m.set(&n.last, true)?;
    } else {
      said.head.push_str("Transfer-Encoding: chunked\r\n");
      m.set(&n.chunked, true)?;
    }
  }
  if said.trailer && !m.is(&n.chunked)? {
    let message = "Trailers are invalid with this transfer encoding";
    return Err(coded(m.ctx, "Error", "ERR_HTTP_TRAILER_INVALID", message));
  }
  Ok(())
}

// ---- sending

/// The bytes of what is to be sent; those of a head are Latin-1.
fn bytes_of<'js>(m: &Message<'_, 'js>, data: &Value<'js>, encoding: &Value<'js>) -> Result<Vec<u8>> {
  if !data.is_string() {
    return with_content(m.ctx, data, <[u8]>::to_vec);
  }
  if is_utf8(encoding)? {
    return with_content(m.ctx, data, <[u8]>::to_vec);
  }
  let encoded = encode(m, data, encoding)?;
  with_content(m.ctx, &encoded, <[u8]>::to_vec)
}

fn encode<'js>(m: &Message<'_, 'js>, data: &Value<'js>, encoding: &Value<'js>) -> Result<Value<'js>> {
  let streams = streams(m.ctx)?;
  let k = K {
    ctx: m.ctx,
    s: &streams,
  };
  let encoded = k.buffer_from(Ref::of(data), Ref::of(encoding))?;
  Ok(encoded.into_value(m.ctx))
}

fn is_utf8(encoding: &Value<'_>) -> Result<bool> {
  if !encoding.is_string() {
    return Ok(true);
  }
  let name = text_of(encoding)?;
  Ok(name.is_empty() || name.eq_ignore_ascii_case("utf8") || name.eq_ignore_ascii_case("utf-8"))
}

fn is_encoding(m: &Message<'_, '_>, encoding: &Value<'_>) -> Result<bool> {
  let streams = streams(m.ctx)?;
  let k = K {
    ctx: m.ctx,
    s: &streams,
  };
  k.is_encoding(Ref::of(encoding))
}

fn latin1(text: &str) -> Vec<u8> {
  if text.is_ascii() {
    return text.as_bytes().to_vec();
  }
  text.chars().map(|c| u8::try_from(c).unwrap_or(b'?')).collect()
}

fn told_of(m: &Message<'_, '_>, more: f64) -> Result<()> {
  let heard = m.get(&m.http.n.on_pending)?;
  if heard.is_function() {
    apply(&heard, &m.undefined(), &[number(m.ctx, more)])?;
  }
  Ok(())
}

/// `_send(data, encoding, callback)`: the same as [`write_raw`], behind the head
/// where that has not gone yet.
fn send<'js>(m: &Message<'_, 'js>, data: Value<'js>, encoding: Value<'js>, callback: Value<'js>) -> Result<bool> {
  let n = &m.http.n;
  if m.is(&n.header_sent)? {
    return write_raw(m, data, encoding, callback);
  }
  let head = m.get(&n.header)?;
  if !head.is_string() {
    return write_raw(m, data, encoding, callback);
  }
  let mut bytes = latin1(&text_of(&head)?);
  bytes.extend(bytes_of(m, &data, &encoding)?);
  m.set(&n.header_sent, true)?;
  let null = Value::new_null(m.ctx.clone());
  write_raw(m, Buffer(bytes).into_js(m.ctx)?, null, callback)
}

/// `_writeRaw(data, encoding, callback)`: to the socket, or kept until there is
/// one that is this message's. Answers whether there is room for more.
pub(super) fn write_raw<'js>(
  m: &Message<'_, 'js>,
  data: Value<'js>,
  mut encoding: Value<'js>,
  mut callback: Value<'js>,
) -> Result<bool> {
  let n = &m.http.n;
  if encoding.is_function() {
    callback = std::mem::replace(&mut encoding, Value::new_null(m.ctx.clone()));
  }
  if let Some(socket) = m.socket()? {
    if let Some(link) = instance::<HttpLink<'js>>(socket.as_value()) {
      if link.borrow().is_closed() {
        return Ok(false);
      }
      let bytes = bytes_of(m, &data, &encoding)?;
      return super::link::write(m, &link, bytes, callback);
    }
    if check::truthy(&socket.get(n.destroyed.atom())?)? {
      return Ok(false);
    }
    let whose: Value<'js> = socket.get(n.message.atom())?;
    if whose == *m.object.as_value() && check::truthy(&socket.get(n.writable.atom())?)? {
      flush_output(m, &socket)?;
      let sent = invoke(&socket, "write", &[data, encoding, callback])?;
      return check::truthy(&sent);
    }
  }
  let length: f64 = if data.is_string() {
    data.get::<Object<'js>>().map_or_else(
      |_| with_content(m.ctx, &data, <[u8]>::len).map(size),
      |text| text.read("length"),
    )?
  } else {
    data.get::<Object<'js>>()?.read("length")?
  };
  let entry = Object::new(m.ctx.clone())?;
  entry.write("data", data)?;
  entry.write("encoding", encoding)?;
  entry.write("callback", callback)?;
  let output = output_of(m)?;
  output.set(output.len(), entry)?;
  let all = m.number(&n.output_size)? + length;
  m.set(&n.output_size, all)?;
  told_of(m, length)?;
  Ok(all < high_water_mark(m)?)
}

#[allow(clippy::cast_precision_loss)] // The length of something in memory.
fn size(count: usize) -> f64 {
  count as f64
}

fn high_water_mark(m: &Message<'_, '_>) -> Result<f64> {
  if let Some(mark) = m.get(&m.http.n.mark)?.as_number() {
    return Ok(mark);
  }
  Ok(crate::node::streams::user_high_water_mark(m.ctx)?.unwrap_or(65536.0))
}

fn output_of<'js>(m: &Message<'_, 'js>) -> Result<Array<'js>> {
  if let Some(output) = m.get(&m.http.n.output)?.into_array() {
    return Ok(output);
  }
  let output = Array::new(m.ctx.clone())?;
  m.set(&m.http.n.output, output.clone())?;
  Ok(output)
}

/// Send what was kept. `None` where nothing was.
fn flush_output<'js>(m: &Message<'_, 'js>, socket: &Object<'js>) -> Result<Option<bool>> {
  let n = &m.http.n;
  let Some(output) = m.get(&n.output)?.into_array().filter(|output| !output.is_empty()) else {
    return Ok(None);
  };
  let link = instance::<HttpLink<'js>>(socket.as_value());
  if link.is_none() && output.len() == 1 {
    // Most requests: all of one is here, and its connection does nothing else.
    let entry: Object<'js> = output.get(0)?;
    let bytes = bytes_of(m, &entry.read("data")?, &entry.read("encoding")?)?;
    let sent = send_past_stream(socket, &bytes)?;
    if sent == bytes.len() {
      later(m.ctx, &entry.read("callback")?, &Value::new_null(m.ctx.clone()))?;
      forget_output(m)?;
      return Ok(Some(true));
    }
    if sent > 0 {
      entry.write("data", Buffer(bytes[sent..].to_vec()))?;
    }
  }
  if link.is_none() {
    invoke(socket, "cork", &[])?;
  }
  let mut room = true;
  for entry in output.iter::<Object<'js>>() {
    let entry = entry?;
    let (data, encoding, callback): (Value<'js>, Value<'js>, Value<'js>) =
      (entry.read("data")?, entry.read("encoding")?, entry.read("callback")?);
    room = if let Some(link) = &link {
      super::link::write(m, link, bytes_of(m, &data, &encoding)?, callback)?
    } else {
      check::truthy(&invoke(socket, "write", &[data, encoding, callback])?)?
    };
  }
  if link.is_none() {
    invoke(socket, "uncork", &[])?;
  }
  forget_output(m)?;
  Ok(Some(room))
}

fn forget_output(m: &Message<'_, '_>) -> Result<()> {
  let n = &m.http.n;
  m.set(&n.output, m.undefined())?;
  let kept = m.number(&n.output_size)?;
  m.set(&n.output_size, 0)?;
  told_of(m, -kept)
}

/// `_flush()`: the socket is this message's now.
pub(super) fn flush(m: &Message<'_, '_>) -> Result<()> {
  let n = &m.http.n;
  let Some(socket) = m.socket()? else {
    return Ok(());
  };
  if !check::truthy(&socket.get(n.writable.atom())?)? {
    return Ok(());
  }
  let room = flush_output(m, &socket)?;
  if m.is(&n.finished)? {
    invoke(m.object, "_finish", &[])?;
  } else if m.is(&n.need_drain)? && room != Some(false) {
    m.set(&n.need_drain, false)?;
    emit(m.object, ("drain",))?;
  }
  Ok(())
}

/// The connection took what it had been given.
pub(super) fn drained(m: &Message<'_, '_>) -> Result<()> {
  let n = &m.http.n;
  if !m.is(&n.finished)? && m.is(&n.need_drain)? && pending(m)? == 0.0 {
    m.set(&n.need_drain, false)?;
    emit(m.object, ("drain",))?;
  }
  Ok(())
}

/// `writableLength`
fn pending(m: &Message<'_, '_>) -> Result<f64> {
  let n = &m.http.n;
  let mut parts = m.number(&n.parts_size)?;
  if parts != 0.0 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A length.
    let digits = format!("{:x}", parts as u64).len();
    parts += size(digits) + 4.0;
    let head = m.get(&n.header)?;
    if !m.is(&n.header_sent)? && head.is_string() {
      parts += with_content(m.ctx, &head, <[u8]>::len).map(size)?;
    }
  }
  let socket = match m.socket()? {
    Some(socket) => socket.read::<Value<'_>>("writableLength")?.as_number().unwrap_or(0.0),
    None => 0.0,
  };
  Ok(m.number(&n.output_size)? + parts + socket)
}

fn water_mark(m: &Message<'_, '_>) -> Result<f64> {
  match m.socket()? {
    Some(socket) => Ok(
      socket
        .read::<Value<'_>>("writableHighWaterMark")?
        .as_number()
        .unwrap_or(65536.0),
    ),
    None => high_water_mark(m),
  }
}

// ---- writing a body

/// The chunks that wait for the end of the turn, which go as one: each entry a
/// chunk and its callback.
fn parts_of<'js>(m: &Message<'_, 'js>) -> Result<Option<Array<'js>>> {
  let parts = m.get(&m.http.n.parts)?.into_array();
  Ok(parts.filter(|parts| !parts.is_empty()))
}

fn keep_part<'js>(m: &Message<'_, 'js>, chunk: Value<'js>, callback: Value<'js>) -> Result<()> {
  let parts = if let Some(parts) = m.get(&m.http.n.parts)?.into_array() {
    parts
  } else {
    let parts = Array::new(m.ctx.clone())?;
    m.set(&m.http.n.parts, parts.clone())?;
    parts
  };
  let at = parts.len();
  parts.set(at, chunk)?;
  parts.set(at + 1, callback)
}

fn cork(m: &Message<'_, '_>) -> Result<()> {
  let n = &m.http.n;
  let corked = m.number(&n.corked)?;
  m.set(&n.corked, corked + 1.0)?;
  if let Some(socket) = m.socket()? {
    invoke(&socket, "cork", &[])?;
  }
  Ok(())
}

fn uncork(m: &Message<'_, '_>) -> Result<()> {
  let n = &m.http.n;
  let corked = m.number(&n.corked)? - 1.0;
  m.set(&n.corked, corked)?;
  let socket = m.socket()?;
  let sent = if corked == 0.0 {
    send_parts(m, socket.as_ref())
  } else {
    Ok(false)
  };
  if let Some(socket) = &socket {
    invoke(socket, "uncork", &[])?;
  }
  if sent? && m.is(&n.need_drain)? && pending(m)? == 0.0 {
    m.set(&n.need_drain, false)?;
    emit(m.object, ("drain",))?;
  }
  Ok(())
}

/// Send the chunks that waited, as one. Answers whether there were any.
fn send_parts<'js>(m: &Message<'_, 'js>, socket: Option<&Object<'js>>) -> Result<bool> {
  let n = &m.http.n;
  let Some(parts) = parts_of(m)? else {
    return Ok(false);
  };
  m.set(&n.parts, m.undefined())?;
  let length = m.number(&n.parts_size)?;
  m.set(&n.parts_size, 0)?;
  let socket_destroyed = match socket {
    Some(socket) => check::truthy(&socket.get(n.destroyed.atom())?)?,
    None => false,
  };
  let mut callbacks = vec![m.object.clone().into_value()];
  let mut chunks = Vec::with_capacity(parts.len() / 2);
  for at in (0..parts.len()).step_by(2) {
    chunks.push(parts.get::<Value<'js>>(at)?);
    let callback: Value<'js> = parts.get(at + 1)?;
    if callback.is_function() {
      callbacks.push(callback);
    }
  }
  if m.is(&n.destroyed)? || socket_destroyed {
    let mut error = m.get(&n.errored)?;
    if !check::truthy(&error)?
      && let Some(socket) = socket
    {
      error = socket.read("errored")?;
    }
    if !check::truthy(&error)? {
      error = m.error(DESTROYED, &after_destroy("write"))?;
    }
    for callback in &callbacks[1..] {
      later(m.ctx, callback, &error)?;
    }
    return Ok(false);
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A length.
  let length = length as usize;
  let mut bytes = format!("{length:x}\r\n").into_bytes();
  for chunk in &chunks {
    with_content(m.ctx, chunk, |chunk| bytes.extend_from_slice(chunk))?;
  }
  bytes.extend_from_slice(b"\r\n");
  let list = callbacks.into_js(m.ctx)?;
  let done = native(m.ctx, "", 1, &[list], |call| {
    let all: Vec<Value<'_>> = call.held_as(0)?;
    let error = call.arg(0);
    for callback in &all[1..] {
      apply(callback, &call.undefined()?, std::slice::from_ref(&error))?;
    }
    if !check::truthy(&error)?
      && let Some(object) = all[0].as_object()
    {
      let http = http(call.ctx())?;
      let m = Message {
        ctx: call.ctx(),
        http: &http,
        object,
      };
      if !m.is(&m.http.n.destroyed)? {
        drained(&m)?;
      }
    }
    call.undefined()
  })?;
  let null = Value::new_null(m.ctx.clone());
  send(m, Buffer(bytes).into_js(m.ctx)?, null, done.into_value())?;
  Ok(true)
}

/// `callback(value)`, on the next tick.
pub(super) fn later<'js>(ctx: &Ctx<'js>, callback: &Value<'js>, value: &Value<'js>) -> Result<()> {
  if !callback.is_function() {
    return Ok(());
  }
  tick(
    ctx,
    |ctx, args| {
      let undefined = Value::new_undefined(ctx.clone());
      apply(&args[0].to_value(ctx), &undefined, &[args[1].to_value(ctx)]).map(drop)
    },
    &[Ref::of(callback), Ref::of(value)],
  )
}

/// Refuse a write: to its callback, and to whoever listens for errors.
fn refuse<'js>(m: &Message<'_, 'js>, error: &Value<'js>, callback: &Value<'js>) -> Result<()> {
  tick(
    m.ctx,
    |ctx, args| {
      let (message, error, callback) = (args[0].to_value(ctx), args[1].to_value(ctx), args[2].to_value(ctx));
      if callback.is_function() {
        apply(
          &callback,
          &Value::new_undefined(ctx.clone()),
          std::slice::from_ref(&error),
        )?;
      }
      let message: Object<'_> = message.get()?;
      if !check::truthy(&message.read("destroyed")?)? {
        emit(&message, ("error", error))?;
      }
      Ok(())
    },
    &[Ref::of(m.object.as_value()), Ref::of(error), Ref::of(callback)],
  )
}

fn is_content(chunk: &Value<'_>) -> bool {
  chunk.is_string() || Ref::of(chunk).bytes().is_some()
}

/// Whether the length that was announced is to be kept to.
fn is_strict(m: &Message<'_, '_>) -> Result<bool> {
  let n = &m.http.n;
  Ok(
    m.is(&n.strict)?
      && m.get(&n.content_length)?.is_number()
      && m.is(&n.has_body)?
      && !m.is(&n.no_length)?
      && !m.is(&n.chunked)?
      && get_header(m, "transfer-encoding")?.is_undefined(),
  )
}

fn mismatch(m: &Message<'_, '_>, sent: f64) -> Result<rquickjs::Error> {
  let said = m.number(&m.http.n.content_length)?;
  let message = format!(
    "Response body's content-length of {sent} byte(s) does not match the content-length of {said} byte(s) set in header"
  );
  Ok(coded(m.ctx, "Error", "ERR_HTTP_CONTENT_LENGTH_MISMATCH", &message))
}

fn write<'js>(
  m: &Message<'_, 'js>,
  mut chunk: Value<'js>,
  mut encoding: Value<'js>,
  callback: Value<'js>,
  is_end: bool,
) -> Result<bool> {
  let n = &m.http.n;
  if chunk.is_null() {
    let message = "May not write null values to stream";
    return Err(coded(m.ctx, "TypeError", "ERR_STREAM_NULL_VALUES", message));
  }
  if !is_content(&chunk) {
    let expected = "of type string or an instance of Buffer or Uint8Array";
    return Err(check::invalid_type(m.ctx, "chunk", expected, &chunk));
  }
  let refused = if m.is(&n.finished)? {
    Some(m.error("ERR_STREAM_WRITE_AFTER_END", "write after end")?)
  } else if m.is(&n.destroyed)? {
    Some(m.error(DESTROYED, &after_destroy("write"))?)
  } else {
    None
  };
  if let Some(error) = refused {
    if m.is(&n.destroyed)? {
      later(m.ctx, &callback, &error)?;
    } else {
      refuse(m, &error, &callback)?;
    }
    return Ok(false);
  }
  // From here on it is text in UTF-8 or bytes, whose length is what is sent.
  let mut unknown = None;
  if chunk.is_string() && !is_utf8(&encoding)? {
    if is_encoding(m, &encoding)? {
      chunk = encode(m, &chunk, &encoding)?;
      encoding = Value::new_null(m.ctx.clone());
    } else {
      unknown = Some(text_of(&encoding)?);
    }
  }
  let length = size(with_content(m.ctx, &chunk, <[u8]>::len)?);
  if m.is(&n.strict)? {
    let sent = m.number(&n.written)? + length;
    if is_strict(m)? {
      let said = m.number(&n.content_length)?;
      #[allow(clippy::float_cmp)] // Both are whole.
      if if is_end { sent != said } else { sent > said } {
        return Err(mismatch(m, sent)?);
      }
    }
    m.set(&n.written, sent)?;
  }
  if !m.has_head()? {
    if is_end {
      m.set(&n.content_length, length)?;
    }
    invoke(m.object, "_implicitHeader", &[])?;
  }
  if !m.is(&n.has_body)? {
    if m.is(&n.rejects)? {
      let message = "Adding content for this request method or response status is not allowed.";
      return Err(coded(m.ctx, "Error", "ERR_HTTP_BODY_NOT_ALLOWED", message));
    }
    later(m.ctx, &callback, &m.undefined())?;
    return Ok(true);
  }
  let chunked = m.is(&n.chunked)?;
  if chunked && let Some(name) = unknown {
    let message = format!("Unknown encoding: {name}");
    return Err(coded(m.ctx, "TypeError", "ERR_UNKNOWN_ENCODING", &message));
  }
  if !is_end
    && !m.is(&n.corked)?
    && let Some(socket) = m.socket()?
    && !check::truthy(&socket.read("writableCorked")?)?
  {
    cork(m)?;
    tick(
      m.ctx,
      |ctx, args| {
        let http = http(ctx)?;
        let object: Object<'_> = args[0].to_value(ctx).get()?;
        let m = Message {
          ctx,
          http: &http,
          object: &object,
        };
        if m.is(&m.http.n.corked)? {
          uncork(&m)?;
        }
        Ok(())
      },
      &[Ref::of(m.object.as_value())],
    )?;
  }
  if length != 0.0 {
    let told = m.get(&n.on_body_chunk)?;
    if told.is_function() {
      apply(&told, m.object.as_value(), &[chunk.clone(), encoding.clone()])?;
    }
  }
  if !chunked {
    return send(m, chunk, encoding, callback);
  }
  if m.is(&n.corked)? && (length != 0.0 || parts_of(m)?.is_some()) {
    // The caller may use its memory again before the turn is over.
    if !chunk.is_string() {
      chunk = Buffer(with_content(m.ctx, &chunk, <[u8]>::to_vec)?).into_js(m.ctx)?;
    }
    keep_part(m, chunk, callback)?;
    let all = m.number(&n.parts_size)? + length;
    m.set(&n.parts_size, all)?;
    return Ok(pending(m)? < water_mark(m)?);
  }
  if length == 0.0 {
    return send(m, chunk, encoding, callback);
  }
  let mut bytes = Vec::new();
  with_content(m.ctx, &chunk, |chunk| wire::append(&mut bytes, chunk, true))?;
  let null = Value::new_null(m.ctx.clone());
  send(m, Buffer(bytes).into_js(m.ctx)?, null, callback)
}

// ---- the end of one

fn queue_end<'js>(m: &Message<'_, 'js>, callback: &Value<'js>) -> Result<()> {
  let n = &m.http.n;
  if m.is(&n.done)? {
    let error = m.error(
      "ERR_STREAM_ALREADY_FINISHED",
      "Cannot call end after a stream was finished",
    )?;
    return apply(callback, &m.undefined(), &[error]).map(drop);
  }
  let failed = m.get(&n.flush_error)?;
  if !failed.is_null() && !failed.is_undefined() {
    return later(m.ctx, callback, &failed);
  }
  let waiting = if let Some(waiting) = m.get(&n.end_callbacks)?.into_array() {
    waiting
  } else {
    let waiting = Array::new(m.ctx.clone())?;
    m.set(&n.end_callbacks, waiting.clone())?;
    waiting
  };
  waiting.set(waiting.len(), callback.clone())
}

fn call_ends<'js>(m: &Message<'_, 'js>, error: &Value<'js>) -> Result<()> {
  let Some(waiting) = m.get(&m.http.n.end_callbacks)?.into_array() else {
    return Ok(());
  };
  m.set(&m.http.n.end_callbacks, m.undefined())?;
  for callback in waiting.iter::<Value<'js>>() {
    apply(&callback?, &m.undefined(), std::slice::from_ref(error))?;
  }
  Ok(())
}

/// The last of it was written, or could not be.
pub(super) fn finished<'js>(m: &Message<'_, 'js>, error: &Value<'js>) -> Result<()> {
  let n = &m.http.n;
  let mut failed = error.clone();
  if !check::truthy(&failed)? {
    failed = m.get(&n.errored)?;
  }
  if !check::truthy(&failed)?
    && let Some(socket) = m.socket()?
    && instance::<HttpLink<'js>>(socket.as_value()).is_none()
  {
    failed = socket.read("errored")?;
    if !check::truthy(&failed)? && check::truthy(&socket.read("_hadError")?)? {
      failed = m.error(DESTROYED, &after_destroy("end"))?;
    }
  }
  if check::truthy(&failed)? {
    m.set(&n.flush_error, failed.clone())?;
    return call_ends(m, &failed);
  }
  m.set(&n.done, true)?;
  super::link::end_socket(m)?;
  call_ends(m, &Value::new_null(m.ctx.clone()))?;
  m.emit(&n.on_finish)?;
  super::link::settle(m)
}

/// A callback that says it was.
pub(super) fn finisher<'js>(m: &Message<'_, 'js>) -> Result<Value<'js>> {
  let done = native(m.ctx, "", 1, &[m.object.clone().into_value()], |call| {
    let http = http(call.ctx())?;
    let object: Object<'_> = call.held_as(0)?;
    let m = Message {
      ctx: call.ctx(),
      http: &http,
      object: &object,
    };
    finished(&m, &call.arg(0))?;
    call.undefined()
  })?;
  Ok(done.into_value())
}

/// Hold the socket back until all of the end is written to it.
fn cork_socket(m: &Message<'_, '_>) -> Result<()> {
  if let Some(socket) = m.socket()? {
    invoke(&socket, "cork", &[])?;
  }
  Ok(())
}

pub(super) fn end<'js>(
  m: &Message<'_, 'js>,
  mut chunk: Value<'js>,
  mut encoding: Value<'js>,
  mut callback: Value<'js>,
) -> Result<()> {
  let n = &m.http.n;
  let null = Value::new_null(m.ctx.clone());
  if chunk.is_function() {
    callback = std::mem::replace(&mut chunk, null.clone());
    encoding = null.clone();
  } else if encoding.is_function() {
    callback = std::mem::replace(&mut encoding, null.clone());
  }
  let has_callback = callback.is_function();
  let mut last = None;
  let mut wrote = false;
  if check::truthy(&chunk)? {
    if m.is(&n.finished)? {
      let error = m.error("ERR_STREAM_WRITE_AFTER_END", "write after end")?;
      if !m.is(&n.destroyed)? {
        refuse(m, &error, &callback)?;
      }
      return Ok(());
    }
    cork_socket(m)?;
    // Without chunks, a body that is all here ends the message with itself.
    if is_content(&chunk) && !m.is(&n.destroyed)? && !m.is(&n.strict)? {
      if chunk.is_string() && !is_utf8(&encoding)? && is_encoding(m, &encoding)? {
        chunk = encode(m, &chunk, &encoding)?;
        encoding = null.clone();
      }
      if !m.has_head()? {
        let length = size(with_content(m.ctx, &chunk, <[u8]>::len)?);
        m.set(&n.content_length, length)?;
        invoke(m.object, "_implicitHeader", &[])?;
      }
      if m.has_head()? && m.is(&n.has_body)? && !m.is(&n.chunked)? {
        if has_callback {
          queue_end(m, &callback)?;
        }
        last = Some(finisher(m)?);
      }
    }
    let done = last.clone().unwrap_or_else(|| null.clone());
    write(m, chunk, encoding, done, true)?;
    wrote = true;
  } else if m.is(&n.finished)? {
    if has_callback {
      queue_end(m, &callback)?;
    }
    return Ok(());
  } else if !m.has_head()? {
    cork_socket(m)?;
    m.set(&n.content_length, 0)?;
    invoke(m.object, "_implicitHeader", &[])?;
  }
  if has_callback && last.is_none() {
    queue_end(m, &callback)?;
  }
  #[allow(clippy::float_cmp)] // Both are whole.
  if is_strict(m)? && m.number(&n.written)? != m.number(&n.content_length)? {
    return Err(mismatch(m, m.number(&n.written)?)?);
  }
  if parts_of(m)?.is_some() {
    cork_socket(m)?;
    m.set(&n.corked, 1)?;
    uncork(m)?;
  }
  if last.is_none() {
    let done = finisher(m)?;
    if m.is(&n.has_body)? && m.is(&n.chunked)? {
      let trailer = text_of(&m.get(&n.trailer)?)?;
      let bytes = latin1(&format!("0\r\n{trailer}\r\n"));
      send(m, Buffer(bytes).into_js(m.ctx)?, null, done)?;
    } else if !m.is(&n.header_sent)? || pending(m)? != 0.0 || wrote {
      send(m, "".into_js(m.ctx)?, null, done)?;
    } else {
      later(m.ctx, &done, &m.undefined())?;
    }
  }
  if let Some(socket) = m.socket()?
    && let Some(state) = socket.read::<Value<'js>>("_writableState")?.as_object()
  {
    // Whoever corked it, it all goes now.
    state.write("corked", 1)?;
    invoke(&socket, "uncork", &[])?;
  }
  m.set(&n.corked, 1)?;
  uncork(m)?;
  m.set(&n.finished, true)?;
  let told = m.get(&n.on_body_sent)?;
  if told.is_function() {
    apply(&told, m.object.as_value(), &[])?;
  }
  let is_out = m.get(&n.output)?.as_array().is_none_or(rquickjs::Array::is_empty);
  if is_out && let Some(socket) = m.socket()? {
    let whose: Value<'js> = socket.get(n.message.atom())?;
    if whose == *m.object.as_value() || instance::<HttpLink<'js>>(socket.as_value()).is_some() {
      invoke(m.object, "_finish", &[])?;
    }
  }
  Ok(())
}

const ADD_TRAILERS: Native = |call| {
  message!(call, m, {
    let n = &m.http.n;
    if m.is(&n.finished)? {
      return Err(headers_sent(m.ctx, "set trailing"));
    }
    let given = call.arg(0);
    let pairs = match (given.as_array(), given.as_object()) {
      (Some(list), _) => list
        .iter::<Array<'_>>()
        .map(|pair| {
          let pair = pair?;
          Ok((pair.get(0)?, pair.get(1)?))
        })
        .collect::<Result<Vec<(Value<'_>, Value<'_>)>>>()?,
      (None, Some(object)) => object.props().collect::<Result<_>>()?,
      _ => {
        return Err(rquickjs::Exception::throw_type(
          m.ctx,
          "Cannot convert undefined or null to object",
        ));
      },
    };
    let mut all = String::new();
    for (name, value) in pairs {
      let name = check_name(m.ctx, &name, "Trailer name")?;
      let mut texts = Vec::new();
      each(&value, |one| {
        texts.push(value_text(&m, &name, one, "trailer content")?);
        Ok(())
      })?;
      if is_unique(&m, &name)? {
        texts = vec![texts.join("; ")];
      }
      for text in texts {
        let _ = write!(all, "{name}: {text}\r\n");
      }
    }
    m.set(&n.trailer, all)?;
    call.undefined()
  })
};

// ---- the class

const OUTGOING: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let Some(object) = made(&call, &http.outgoing)? else {
    instance_warning(ctx, "OutgoingMessage")?;
    let class: Constructor<'_> = http.outgoing.read("constructor")?;
    return class.construct((call.arg(0),));
  };
  start(ctx, &http, &object, &call.arg(0))?;
  Ok(object.into_value())
};

/// `OutgoingMessage.call(object, options)`
pub(super) fn start<'js>(ctx: &Ctx<'js>, http: &Http<'js>, object: &Object<'js>, options: &Value<'js>) -> Result<()> {
  let m = Message { ctx, http, object };
  m.set(&http.n.socket, Value::new_null(ctx.clone()))?;
  if let Some(options) = options.as_object() {
    let mark: Value<'js> = options.read("highWaterMark")?;
    if mark.is_number() {
      m.set(&http.n.mark, mark)?;
    }
    if check::truthy(&options.read("rejectNonStandardBodyWrites")?)? {
      m.set(&http.n.rejects, true)?;
    }
  }
  Ok(())
}

fn destroy<'js>(m: &Message<'_, 'js>, error: Value<'js>) -> Result<()> {
  let n = &m.http.n;
  if m.is(&n.destroyed)? {
    return Ok(());
  }
  m.set(&n.destroyed, true)?;
  m.set(&n.errored, error.clone())?;
  if parts_of(m)?.is_some() {
    // Their callbacks are still to be told.
    m.set(&n.corked, 1)?;
    uncork(m)?;
  }
  if let Some(socket) = m.socket()? {
    return invoke(&socket, "destroy", &[error]).map(drop);
  }
  tick(
    m.ctx,
    |ctx, args| close(ctx, &args[0].to_value(ctx).get()?),
    &[Ref::of(m.object.as_value())],
  )
}

/// Say, once, that a message is over with.
pub(super) fn close<'js>(ctx: &Ctx<'js>, object: &Object<'js>) -> Result<()> {
  let http = http(ctx)?;
  let m = Message {
    ctx,
    http: &http,
    object,
  };
  if m.is(&http.n.closed)? {
    return Ok(());
  }
  m.set(&http.n.destroyed, true)?;
  m.set(&http.n.closed, true)?;
  m.emit(&http.n.on_close)
}

const METHODS: &[(&str, i32, Native)] = &[
  ("setHeader", 2, |call| {
    message!(call, m, set_header(&m, &call.arg(0), &call.arg(1)))?;
    Ok(call.this())
  }),
  ("setHeaders", 1, SET_HEADERS),
  ("appendHeader", 2, |call| {
    message!(call, m, append_header(&m, &call.arg(0), &call.arg(1)))?;
    Ok(call.this())
  }),
  ("getHeader", 1, |call| {
    check::string(call.ctx(), &call.arg(0), "name")?;
    message!(call, m, get_header(&m, &text_of(&call.arg(0))?))
  }),
  ("getHeaderNames", 0, |call| names(&call, false)),
  ("getRawHeaderNames", 0, |call| names(&call, true)),
  ("getHeaders", 0, |call| {
    message!(call, m, call.answer(all_headers(&m, false)?))
  }),
  ("hasHeader", 1, |call| {
    check::string(call.ctx(), &call.arg(0), "name")?;
    let name = text_of(&call.arg(0))?;
    message!(call, m, {
      let found = fields_of(&m)?.is_some_and(|fields| fields.borrow().find(&name).is_some());
      call.answer(found)
    })
  }),
  ("removeHeader", 1, |call| {
    check::string(call.ctx(), &call.arg(0), "name")?;
    message!(call, m, remove_header(&m, &text_of(&call.arg(0))?))?;
    call.undefined()
  }),
  ("_renderHeaders", 0, |call| {
    message!(call, m, {
      if m.has_head()? {
        return Err(headers_sent(m.ctx, "render"));
      }
      call.answer(all_headers(&m, true)?)
    })
  }),
  ("_implicitHeader", 0, |call| {
    let message = "The _implicitHeader() method is not implemented";
    Err(coded(call.ctx(), "Error", "ERR_METHOD_NOT_IMPLEMENTED", message))
  }),
  ("_storeHeader", 2, |call| {
    let given = call.arg(1);
    message!(call, m, {
      let first = text_of(&call.arg(0))?;
      let given = Some(&given).filter(|given| given.is_object());
      store_head(&m, &first, given)?;
      call.undefined()
    })
  }),
  ("_send", 4, |call| {
    message!(call, m, {
      let room = send(&m, call.arg(0), call.arg(1), call.arg(2))?;
      Ok(flag(m.ctx, room))
    })
  }),
  ("_writeRaw", 4, |call| {
    message!(call, m, {
      let room = write_raw(&m, call.arg(0), call.arg(1), call.arg(2))?;
      Ok(flag(m.ctx, room))
    })
  }),
  ("addTrailers", 1, ADD_TRAILERS),
  ("write", 3, |call| {
    let (mut encoding, mut callback) = (call.arg(1), call.arg(2));
    if encoding.is_function() {
      callback = std::mem::replace(&mut encoding, Value::new_null(call.ctx().clone()));
    }
    message!(call, m, {
      let room = write(&m, call.arg(0), encoding, callback, false)?;
      if !room {
        m.set(&m.http.n.need_drain, true)?;
      }
      Ok(flag(m.ctx, room))
    })
  }),
  ("end", 3, |call| {
    message!(call, m, {
      if !(call.count() <= 1 && super::link::answer(&m, &call.arg(0))?) {
        end(&m, call.arg(0), call.arg(1), call.arg(2))?;
      }
      Ok(call.this())
    })
  }),
  ("_finish", 0, |call| {
    message!(call, m, m.emit(&m.http.n.on_prefinish))?;
    call.undefined()
  }),
  ("_flush", 0, |call| {
    message!(call, m, flush(&m))?;
    call.undefined()
  }),
  ("_flushOutput", 1, |call| {
    let socket: Object<'_> = call.arg(0).get()?;
    message!(call, m, call.answer(flush_output(&m, &socket)?))
  }),
  ("flushHeaders", 0, |call| {
    message!(call, m, {
      if !m.has_head()? {
        invoke(m.object, "_implicitHeader", &[])?;
      }
      invoke(m.object, "_send", &["".into_js(m.ctx)?])?;
      call.undefined()
    })
  }),
  ("cork", 0, |call| {
    message!(call, m, cork(&m))?;
    call.undefined()
  }),
  ("uncork", 0, |call| {
    message!(call, m, uncork(&m))?;
    call.undefined()
  }),
  ("setTimeout", 2, |call| {
    let object = this(&call)?;
    if check::truthy(&call.arg(1))? {
      invoke(&object, "on", &["timeout".into_js(call.ctx())?, call.arg(1)])?;
    }
    message!(call, m, {
      if let Some(socket) = m.socket()? {
        invoke(&socket, "setTimeout", &[call.arg(0)])?;
      } else {
        let set = native(m.ctx, "", 1, &[call.arg(0)], |call| {
          invoke(&call.arg(0).get()?, "setTimeout", &[call.held(0)])
        })?;
        crate::node::net::args::once(m.object, "socket", set)?;
      }
      Ok(call.this())
    })
  }),
  ("destroy", 1, |call| {
    message!(call, m, destroy(&m, call.arg(0)))?;
    Ok(call.this())
  }),
  ("pipe", 0, |call| {
    let error = make_error(
      call.ctx(),
      "Error",
      Some("ERR_STREAM_CANNOT_PIPE"),
      "Cannot pipe, not readable",
    )?;
    emit(&this(&call)?, ("error", error))?;
    call.undefined()
  }),
];

/// Put another socket under a message, which is corked as often as it was.
fn put_socket<'js>(m: &Message<'_, 'js>, socket: Value<'js>) -> Result<()> {
  let corked = m.number(&m.http.n.corked)?;
  let mut done = 0.0;
  while done < corked {
    if let Some(next) = socket.as_object() {
      invoke(next, "cork", &[])?;
    }
    if let Some(last) = m.socket()? {
      invoke(&last, "uncork", &[])?;
    }
    done += 1.0;
  }
  m.set(&m.http.n.socket, socket)
}

const SOCKET: Native = |call| message!(call, m, super::link::real_socket(m.ctx, m.get(&m.http.n.socket)?));
const PUT_SOCKET: Native = |call| {
  message!(call, m, put_socket(&m, call.arg(0)))?;
  call.undefined()
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, http: &Http<'js>, base: &Object<'js>) -> Result<Function<'js>> {
  let prototype = &http.outgoing;
  let n = &http.n;
  let null = || Value::new_null(ctx.clone());
  let undefined = || Value::new_undefined(ctx.clone());
  let start: [(&Name<'js>, Value<'js>); 28] = [
    (&n.own, undefined()),
    (&n.output, undefined()),
    (&n.output_size, number(ctx, 0.0)),
    (&n.writable, flag(ctx, true)),
    (&n.destroyed, flag(ctx, false)),
    (&n.last, flag(ctx, false)),
    (&n.chunked, flag(ctx, false)),
    (&n.keep_alive, flag(ctx, true)),
    (&n.is_last_allowed, flag(ctx, false)),
    (&n.by_default, flag(ctx, true)),
    (&n.send_date, flag(ctx, false)),
    (&n.no_connection, flag(ctx, false)),
    (&n.no_length, flag(ctx, false)),
    (&n.no_coding, flag(ctx, false)),
    (&n.strict, flag(ctx, false)),
    (&n.content_length, null()),
    (&n.has_body, flag(ctx, true)),
    (&n.trailer, "".into_js(ctx)?),
    (&n.finished, flag(ctx, false)),
    (&n.header_sent, flag(ctx, false)),
    (&n.closed, flag(ctx, false)),
    (&n.header, null()),
    (&n.keep_alive_timeout, number(ctx, 0.0)),
    (&n.errored, null()),
    (&n.corked, number(ctx, 0.0)),
    (&n.done, flag(ctx, false)),
    (&n.socket, null()),
    (&n.lenient, undefined()),
  ];
  for (name, value) in start {
    prototype.prop(
      name.atom(),
      rquickjs::object::Property::from(value).writable().configurable(),
    )?;
  }
  methods(prototype, true, METHODS)?;
  accessor(
    prototype,
    true,
    "outputData",
    &[],
    |call| message!(call, m, call.answer(output_of(&m)?)),
    Some(|call| {
      message!(call, m, m.set(&m.http.n.output, call.arg(0)))?;
      call.undefined()
    }),
  )?;
  for name in ["socket", "connection"] {
    accessor(prototype, true, name, &[], SOCKET, Some(PUT_SOCKET))?;
  }
  const READ: &[(&str, Native)] = &[
    ("headersSent", |call| message!(call, m, Ok(flag(m.ctx, m.has_head()?)))),
    ("writableEnded", |call| message!(call, m, m.get(&m.http.n.finished))),
    ("writableFinished", |call| message!(call, m, m.get(&m.http.n.done))),
    ("writableNeedDrain", |call| {
      message!(call, m, {
        let n = &m.http.n;
        let needs = !m.is(&n.destroyed)? && !m.is(&n.finished)? && m.is(&n.need_drain)?;
        Ok(flag(m.ctx, needs))
      })
    }),
    ("writableLength", |call| {
      message!(call, m, Ok(number(m.ctx, pending(&m)?)))
    }),
    ("writableHighWaterMark", |call| {
      message!(call, m, Ok(number(m.ctx, water_mark(&m)?)))
    }),
    ("writableCorked", |call| message!(call, m, m.get(&m.http.n.corked))),
    ("writableObjectMode", |call| call.answer(false)),
    ("errored", |call| message!(call, m, m.get(&m.http.n.errored))),
    ("closed", |call| message!(call, m, m.get(&m.http.n.closed))),
    ("_headers", |call| {
      message!(call, m, call.answer(all_headers(&m, false)?))
    }),
  ];
  for (name, read) in READ {
    getter(prototype, *name == "headersSent", name, *read)?;
  }
  let rejection = rquickjs::Symbol::new_global(ctx.clone(), "nodejs.rejection")?;
  let rejected = native(ctx, "", 2, &[], |call| invoke(&this(&call)?, "destroy", &[call.arg(0)]))?;
  prototype.prop(
    rejection,
    rquickjs::object::Property::from(rejected).writable().configurable(),
  )?;
  let outgoing = class(ctx, "OutgoingMessage", 1, prototype, &[], OUTGOING)?;
  outgoing.set_prototype(Some(base))?;
  Ok(outgoing)
}

#[cfg(test)]
mod tests {
  use super::has_word;

  #[test]
  fn a_word_stands_on_its_own() {
    assert!(has_word("close", "close"));
    assert!(has_word("keep-alive, Close", "close"));
    assert!(!has_word("closed", "close"));
    assert!(!has_word("un_close", "close"));
    assert!(!has_word("", "close"));
  }
}
