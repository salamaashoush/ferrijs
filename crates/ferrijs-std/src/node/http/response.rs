//! `http.ServerResponse`, after Node 27's `lib/internal/http/server.js`.

use std::fmt::Write as _;

use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Coerced, Ctx, Function, IntoJs as _, Object, Result, Value};

use super::outgoing::{self, Message, has_word, message};
use super::wire::{self, check_name, legal};
use super::{Http, http, incoming, instance_warning};
use crate::node::net::args::{emit, invoke, made, this};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::literal::Literal as _;
use crate::utils::native::{Native, class, methods};

const RESPONSE: Native = |call| {
  let ctx = call.ctx();
  let http = http(ctx)?;
  let Some(object) = made(&call, &http.response)? else {
    instance_warning(ctx, "ServerResponse")?;
    let class: Constructor<'_> = http.response.read("constructor")?;
    return class.construct((call.arg(0), call.arg(1)));
  };
  let n = &http.n;
  outgoing::start(ctx, &http, &object, &call.arg(1))?;
  let request: Object<'_> = call.arg(0).get()?;
  object.set(n.req.atom(), request.clone())?;
  let method: Value<'_> = request.get(n.method.atom())?;
  if method.is_string() && text_of(&method)? == "HEAD" {
    object.set(n.has_body.atom(), false)?;
  }
  let version = |name: &str| -> Result<f64> { Ok(request.get::<_, Value<'_>>(name)?.as_number().unwrap_or(0.0)) };
  if version("httpVersionMajor")? < 1.0 || version("httpVersionMinor")? < 1.0 {
    let chunks = incoming::raw_header(&request, "te")?.is_some_and(|te| has_word(&te, "chunked"));
    object.set(n.by_default.atom(), chunks)?;
    object.set(n.keep_alive.atom(), false)?;
  }
  Ok(object.into_value())
};

fn invalid_status<'js>(ctx: &Ctx<'js>, status: &Value<'js>) -> rquickjs::Error {
  // As `%s` shows it.
  let shown = if status.is_object() {
    crate::node::util::inspect_function(ctx).and_then(|inspect| inspect.call::<_, String>((status.clone(),)))
  } else {
    text_of(status)
  };
  let shown = shown.unwrap_or_default();
  let message = format!("Invalid status code: {shown}");
  coded(ctx, "RangeError", "ERR_HTTP_INVALID_STATUS_CODE", &message)
}

fn sent(ctx: &Ctx<'_>) -> rquickjs::Error {
  let message = "Cannot write headers after they are sent to the client";
  coded(ctx, "Error", "ERR_HTTP_HEADERS_SENT", message)
}

/// The pairs that `writeHead` was given.
fn pairs<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<Vec<(Value<'js>, Value<'js>)>> {
  match (given.as_array(), given.as_object()) {
    (Some(list), _) => outgoing::pairs_of(ctx, list),
    (None, Some(object)) => object.props().collect(),
    _ => Ok(Vec::new()),
  }
}

fn write_head<'js>(m: &Message<'_, 'js>, status: &Value<'js>, reason: Value<'js>, given: Value<'js>) -> Result<()> {
  let (ctx, n) = (m.ctx, &m.http.n);
  if m.is(&n.header)? {
    return Err(sent(ctx));
  }
  let mut code = status.get::<Coerced<i32>>()?.0;
  if !(100..=999).contains(&code) {
    return Err(invalid_status(ctx, status));
  }
  let explicit = reason.is_string();
  let mut given = given;
  if explicit {
    m.set(&n.reason, reason)?;
  } else if given.is_undefined() || given.is_null() {
    given = reason;
  }
  m.set(&n.status, code)?;

  let hears = m.is_heard()? && {
    let count = invoke(m.object, "listenerCount", &["sendingHeaders".into_js(ctx)?])?;
    check::truthy(&count)?
  };
  let has_own = outgoing::fields_of(m)?.is_some();
  let mut given = Some(given).filter(Value::is_object);
  if (has_own || hears)
    && let Some(given) = given.take()
  {
    let is_list = given.is_array();
    let pairs = pairs(ctx, &given)?;
    // A list takes the place of what was set, and may name a field twice.
    if is_list {
      for (name, _) in &pairs {
        outgoing::remove_header(m, &text_of(name)?)?;
      }
    }
    for (name, value) in &pairs {
      if !check::truthy(name)? {
        continue;
      }
      if is_list || !has_own {
        outgoing::append_header(m, name, value)?;
      } else {
        invoke(m.object, "setHeader", &[name.clone(), value.clone()])?;
      }
    }
  }
  let told = hears && !check::truthy(&m.object.read("_sendingHeaders")?)?;
  if told {
    if !explicit && text_is_empty(&m.get(&n.reason)?) {
      m.set(&n.reason, m.undefined())?;
    }
    m.object
      .prop("_sendingHeaders", Property::from(true).writable().configurable())?;
    emit(m.object, ("sendingHeaders",))?;
    // The listener may have sent them itself.
    if m.is(&n.header)? {
      return Err(sent(ctx));
    }
    let status = m.get(&n.status)?;
    code = status.get::<Coerced<i32>>()?.0;
    if !(100..=999).contains(&code) {
      return Err(invalid_status(ctx, &status));
    }
  }
  let usual = wire::reason(code);
  let said = m.get(&n.reason)?;
  let keeps_empty = text_is_empty(&said) && check::truthy(&m.object.read("_sendingHeaders")?)?;
  if !explicit && !check::truthy(&said)? && !keeps_empty {
    m.set(&n.reason, usual.unwrap_or("unknown"))?;
  }
  let reason = text_of(&m.get(&n.reason)?)?;
  if !legal(&reason, false) {
    let message = "Invalid character in statusMessage";
    return Err(coded(ctx, "TypeError", "ERR_INVALID_CHAR", message));
  }
  if matches!(code, 100..=199 | 204 | 304) {
    m.set(&n.has_body, false)?;
  }
  // The client may have sent the body it was waiting to be asked for.
  if check::truthy(&m.object.read("_expect_continue")?)? && !check::truthy(&m.object.read("_sent100")?)? {
    m.set(&n.keep_alive, false)?;
  }
  let first = format!("HTTP/1.1 {code} {reason}\r\n");
  outgoing::store_head(m, &first, given.as_ref())
}

fn text_is_empty(value: &Value<'_>) -> bool {
  crate::utils::raw::Ref::of(value).is_empty_text()
}

fn information<'js>(m: &Message<'_, 'js>, status: &Value<'js>, headers: &Value<'js>, done: Value<'js>) -> Result<bool> {
  let ctx = m.ctx;
  if m.is(&m.http.n.header)? {
    return Err(sent(ctx));
  }
  #[allow(clippy::cast_possible_truncation)] // Between the two it was checked against.
  let code = check::between(ctx, status, "statusCode", 100.0, 199.0)? as i32;
  if code == 101 {
    return Err(invalid_status(ctx, status));
  }
  let mut head = format!("HTTP/1.1 {code} {}\r\n", wire::reason(code).unwrap_or("unknown"));
  if !headers.is_undefined() && !headers.is_null() {
    if !headers.is_array() {
      check::object(ctx, headers, "headers")?;
    }
    for (name, value) in pairs(ctx, headers)? {
      let name = check_name(ctx, &name, "Header name")?;
      if value.is_undefined() {
        return Err(wire::no_value(ctx, &name));
      }
      let value = text_of(&value)?;
      let fine = legal(&value, false) || (outgoing::is_lenient(m)? && legal(&value, true));
      if !fine {
        let message = format!("Invalid character in header content [\"{name}\"]");
        return Err(coded(ctx, "TypeError", "ERR_INVALID_CHAR", &message));
      }
      let _ = write!(head, "{name}: {value}\r\n");
    }
  }
  head.push_str("\r\n");
  outgoing::write_raw(m, head.into_js(ctx)?, "latin1".into_js(ctx)?, done)
}

/// Whether a text is a link as a `Link` header has them:
/// `</styles.css>; rel=preload; as=style`.
fn is_link(text: &str) -> bool {
  let Some((target, mut rest)) = text.strip_prefix('<').and_then(|text| text.split_once('>')) else {
    return false;
  };
  if target.contains(['\r', '\n']) {
    return false;
  }
  loop {
    rest = rest.trim_start();
    if rest.is_empty() {
      return true;
    }
    let Some(after) = rest.strip_prefix(';') else {
      return false;
    };
    let after = after.trim_start();
    let end = after.find([';', ' ', '\t', '\n', '\r']).unwrap_or(after.len());
    let (part, next) = after.split_at(end);
    let (name, value) = part.split_once('=').unwrap_or((part, ""));
    let bare = value
      .strip_prefix('"')
      .map_or(Some(value), |value| value.strip_suffix('"'));
    if name.is_empty() || name.contains('"') || bare.is_none_or(|value| value.contains('"')) {
      return false;
    }
    rest = next;
  }
}

fn links_of(ctx: &Ctx<'_>, given: &Value<'_>) -> Result<String> {
  let mut links = Vec::new();
  let mut fine = true;
  match given.as_array() {
    Some(list) => {
      for link in list.iter::<Value<'_>>() {
        links.push(text_of(&link?)?);
      }
    },
    None if given.is_string() => links.push(text_of(given)?),
    None => fine = false,
  }
  if fine && links.iter().all(|link| is_link(link)) {
    return Ok(links.join(", "));
  }
  let reason = "must be an array or string of format \"</styles.css>; rel=preload; as=style\"";
  Err(check::invalid_value(ctx, "TypeError", "hints", given, reason))
}

const METHODS: &[(&str, i32, Native)] = &[
  ("writeHead", 3, |call| {
    message!(call, m, write_head(&m, &call.arg(0), call.arg(1), call.arg(2)))?;
    Ok(call.this())
  }),
  ("_implicitHeader", 0, |call| {
    message!(call, m, {
      let status = m.get(&m.http.n.status)?;
      invoke(m.object, "writeHead", &[status])?;
      call.undefined()
    })
  }),
  ("writeInformation", 3, |call| {
    message!(call, m, {
      let room = information(&m, &call.arg(0), &call.arg(1), call.arg(2))?;
      call.answer(room)
    })
  }),
  ("writeContinue", 1, |call| {
    message!(call, m, {
      information(&m, &100.into_js(m.ctx)?, &m.undefined(), call.arg(0))?;
      m.object.write("_sent100", true)?;
      call.undefined()
    })
  }),
  ("writeProcessing", 1, |call| {
    message!(call, m, {
      information(&m, &102.into_js(m.ctx)?, &m.undefined(), call.arg(0))?;
      call.undefined()
    })
  }),
  ("writeEarlyHints", 2, |call| {
    message!(call, m, {
      let hints = check::object(m.ctx, &call.arg(0), "hints")?;
      let link: Value<'_> = hints.read("link")?;
      if link.is_undefined() || link.is_null() {
        return call.undefined();
      }
      let link = links_of(m.ctx, &link)?;
      if link.is_empty() {
        return call.undefined();
      }
      let headers = Object::new_proto(m.ctx.clone(), None)?;
      headers.write("Link", link)?;
      for pair in hints.props::<String, Value<'_>>() {
        let (name, value) = pair?;
        if name != "link" {
          headers.set(name, value)?;
        }
      }
      information(&m, &103.into_js(m.ctx)?, headers.as_value(), call.arg(1))?;
      call.undefined()
    })
  }),
  ("assignSocket", 1, |call| {
    message!(call, m, {
      let n = &m.http.n;
      let socket: Object<'_> = call.arg(0).get()?;
      if check::truthy(&socket.get(n.message.atom())?)? {
        let message = "ServerResponse has an already assigned socket";
        return Err(coded(m.ctx, "Error", "ERR_HTTP_SOCKET_ASSIGNED", message));
      }
      socket.set(n.message.atom(), m.object.clone())?;
      invoke(&socket, "on", &["close".into_js(m.ctx)?, m.http.lost.clone()])?;
      m.object.write("socket", socket.clone())?;
      if m.is_heard()? {
        emit(m.object, ("socket", socket))?;
      }
      outgoing::flush(&m)?;
      call.undefined()
    })
  }),
  ("detachSocket", 1, |call| {
    message!(call, m, {
      let socket: Object<'_> = call.arg(0).get()?;
      invoke(
        &socket,
        "removeListener",
        &["close".into_js(m.ctx)?, m.http.lost.clone()],
      )?;
      let null = Value::new_null(m.ctx.clone());
      socket.set(m.http.n.message.atom(), null.clone())?;
      m.object.write("socket", null)?;
      call.undefined()
    })
  }),
];

/// `socket.on("close")`: whoever was answering on it is told.
pub(super) const LOST: Native = |call| {
  let answer: Value<'_> = this(&call)?.read("_httpMessage")?;
  if let Some(answer) = answer.as_object() {
    outgoing::close(call.ctx(), answer)?;
  }
  call.undefined()
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, http: &Http<'js>) -> Result<Function<'js>> {
  let prototype = &http.response;
  let n = &http.n;
  for (name, value) in [
    (&n.status, 200.into_js(ctx)?),
    (&n.reason, Value::new_undefined(ctx.clone())),
    (&n.send_date, Value::new_bool(ctx.clone(), true)),
  ] {
    let own = Property::from(value).writable().configurable().enumerable();
    prototype.prop(name.atom(), own)?;
  }
  methods(prototype, true, METHODS)?;
  prototype.write("writeHeader", prototype.read::<Value<'js>>("writeHead")?)?;
  let response = class(ctx, "ServerResponse", 2, prototype, &[], RESPONSE)?;
  response.set_prototype(Some(&http.outgoing.read::<Object<'js>>("constructor")?))?;
  Ok(response)
}

#[cfg(test)]
mod tests {
  use super::is_link;

  #[test]
  fn a_link_has_a_target_and_well_formed_parameters() {
    assert!(is_link("</styles.css>; rel=preload; as=style"));
    assert!(is_link("</a>; rel=\"preload\""));
    assert!(is_link("</a>"));
    assert!(!is_link("bad argument object"));
    assert!(!is_link("</a> rel=preload"));
    assert!(!is_link("</a>; rel=\"preload"));
  }
}
