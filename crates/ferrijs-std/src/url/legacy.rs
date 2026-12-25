//! The `Url` of `node:url` from before the URL standard, after Node 27's
//! `lib/url.js`: `url.parse`, `url.resolve` and what formats one.
//!
//! It guesses where the standard does not, and programs depend on what it
//! guesses, so the order things are looked at in is Node's.

use std::fmt::Write as _;

use rquickjs::function::Constructor;
use rquickjs::{Ctx, Function, IntoJs as _, Object, Result, Value};

use crate::node::net::args::{invoke, made, this};
use crate::node::render::text_of;
use crate::node::{check, make_error};
use crate::utils::native::{Native, class, methods};

/// The longest a host name may be.
const LONGEST_HOST: usize = 255;

fn bare(protocol: &str) -> &str {
  protocol.strip_suffix(':').unwrap_or(protocol)
}

/// Whether a protocol has no host, and what follows it is left alone.
fn is_hostless(protocol: &str) -> bool {
  bare(protocol) == "javascript"
}

/// Whether what follows a protocol always begins with slashes.
fn is_slashed(protocol: &str) -> bool {
  matches!(
    bare(protocol),
    "http" | "https" | "ftp" | "gopher" | "file" | "ws" | "wss"
  )
}

fn is_v6(host: &str) -> bool {
  host.starts_with('[') && host.ends_with(']')
}

struct Url<'js> {
  protocol: Option<String>,
  slashes: Option<bool>,
  auth: Option<String>,
  host: Option<String>,
  port: Option<String>,
  hostname: Option<String>,
  hash: Option<String>,
  search: Option<String>,
  /// A text, or what `querystring.parse` made of it.
  query: Value<'js>,
  pathname: Option<String>,
  path: Option<String>,
  href: Option<String>,
}

fn filled(text: Option<&String>) -> Option<&str> {
  text.map(String::as_str).filter(|text| !text.is_empty())
}

fn query_string<'js>(ctx: &Ctx<'js>, method: &'static str, about: Value<'js>) -> Result<Value<'js>> {
  let module = crate::node::querystring::namespace(ctx)?;
  invoke(&module, method, &[about])
}

/// Escape what no part of a URL may have in it.
fn escape(rest: &str) -> String {
  let mut escaped = String::with_capacity(rest.len());
  for c in rest.chars() {
    match c {
      '\t' | '\n' | '\r' | ' ' | '"' | '\'' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}' => {
        let _ = write!(escaped, "%{:02X}", c as u32);
      },
      c => escaped.push(c),
    }
  }
  escaped
}

fn escape_auth(auth: &str) -> String {
  let mut escaped = String::with_capacity(auth.len());
  for byte in auth.bytes() {
    match byte {
      b'!' | b'\'' | b'(' | b')' | b'*' | b'-' | b'.' | b':' | b'_' | b'~' => escaped.push(char::from(byte)),
      byte if byte.is_ascii_alphanumeric() => escaped.push(char::from(byte)),
      byte => {
        let _ = write!(escaped, "%{byte:02X}");
      },
    }
  }
  escaped
}

/// Without the space around it, and with its slashes the right way round up to
/// where the query begins. Answers whether it has a hash and an `@` as well.
fn tidy(url: &str) -> (String, bool, bool) {
  let is_space = |c: char| c < '!' || c == '\u{a0}' || c == '\u{feff}';
  let (mut rest, mut split, mut hash, mut at) = (String::new(), false, false, false);
  for c in url.trim_matches(is_space).chars() {
    match c {
      '#' => (split, hash) = (true, true),
      '?' if !split => split = true,
      '@' if !split => at = true,
      '\\' if !split => {
        rest.push('/');
        continue;
      },
      _ => {},
    }
    rest.push(c);
  }
  (rest, hash, at)
}

/// The path and the query of what is no more than those.
fn simple_path(rest: &str) -> Option<(&str, Option<&str>)> {
  let after = rest.strip_prefix('/')?;
  let after = after.strip_prefix('/').unwrap_or(after);
  if after.starts_with('/') || rest.contains(char::is_whitespace) {
    return None;
  }
  Some(match rest.find('?') {
    Some(at) => (&rest[..at], Some(&rest[at..])),
    None => (rest, None),
  })
}

fn protocol_of(rest: &str) -> Option<&str> {
  let end = rest.find(':')?;
  let legal = rest[..end]
    .bytes()
    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'));
  (end > 0 && legal).then(|| &rest[..=end])
}

/// `//user@host`
fn has_auth(rest: &str) -> bool {
  let Some(after) = rest.strip_prefix("//") else {
    return false;
  };
  let part = |text: &str| text.find(['@', '/']).unwrap_or(text.len());
  let user = part(after);
  user > 0 && after[user..].starts_with('@') && part(&after[user + 1..]) > 0
}

impl<'js> Url<'js> {
  fn empty(ctx: &Ctx<'js>) -> Self {
    Self {
      protocol: None,
      slashes: None,
      auth: None,
      host: None,
      port: None,
      hostname: None,
      hash: None,
      search: None,
      query: Value::new_null(ctx.clone()),
      pathname: None,
      path: None,
      href: None,
    }
  }

  /// Out of the properties of an object, which need not be one of ours.
  fn of(object: &Object<'js>) -> Result<Self> {
    let text = |name: &str| -> Result<Option<String>> {
      let value: Value<'js> = object.get(name)?;
      if value.is_undefined() || value.is_null() || value.as_bool() == Some(false) {
        return Ok(None);
      }
      text_of(&value).map(Some)
    };
    let slashes: Value<'js> = object.get("slashes")?;
    Ok(Self {
      protocol: text("protocol")?,
      slashes: if slashes.is_null() || slashes.is_undefined() {
        None
      } else {
        Some(check::truthy(&slashes)?)
      },
      auth: text("auth")?,
      host: text("host")?,
      port: text("port")?,
      hostname: text("hostname")?,
      hash: text("hash")?,
      search: text("search")?,
      query: object.get("query")?,
      pathname: text("pathname")?,
      path: text("path")?,
      href: text("href")?,
    })
  }

  fn put(self, object: &Object<'js>) -> Result<()> {
    let ctx = object.ctx();
    let null = || Value::new_null(ctx.clone());
    let text = |text: Option<String>| text.map_or_else(|| Ok(null()), |text| text.into_js(ctx));
    object.set("protocol", text(self.protocol)?)?;
    object.set(
      "slashes",
      self.slashes.map_or_else(null, |on| Value::new_bool(ctx.clone(), on)),
    )?;
    object.set("auth", text(self.auth)?)?;
    object.set("host", text(self.host)?)?;
    object.set("port", text(self.port)?)?;
    object.set("hostname", text(self.hostname)?)?;
    object.set("hash", text(self.hash)?)?;
    object.set("search", text(self.search)?)?;
    object.set("query", self.query)?;
    object.set("pathname", text(self.pathname)?)?;
    object.set("path", text(self.path)?)?;
    object.set("href", text(self.href)?)
  }

  fn set_search(&mut self, ctx: &Ctx<'js>, search: Option<&str>, parse: bool) -> Result<()> {
    self.search = search.map(str::to_owned);
    let Some(search) = search else {
      if parse {
        self.query = Object::new_proto(ctx.clone(), None)?.into_value();
      }
      return Ok(());
    };
    self.query = search[1..].into_js(ctx)?;
    if parse {
      self.query = query_string(ctx, "parse", self.query.clone())?;
    }
    Ok(())
  }

  fn set_path(&mut self) {
    if self.pathname.is_some() || self.search.is_some() {
      let part = |part: &Option<String>| part.clone().unwrap_or_default();
      self.path = Some(part(&self.pathname) + &part(&self.search));
    }
  }

  fn parse(ctx: &Ctx<'js>, url: &str, parse_query: bool, slashes_denote_host: bool) -> Result<Self> {
    let mut made = Self::empty(ctx);
    let (mut rest, has_hash, has_at) = tidy(url);
    if !slashes_denote_host
      && !has_hash
      && !has_at
      && let Some((pathname, search)) = simple_path(&rest)
    {
      made.pathname = Some(pathname.to_owned());
      made.set_search(ctx, search, parse_query)?;
      (made.path, made.href) = (Some(rest.clone()), Some(rest));
      return Ok(made);
    }

    let given = protocol_of(&rest).map(str::to_owned);
    let protocol = given.as_ref().map_or_default(|given| given.to_lowercase());
    if let Some(given) = &given {
      rest.drain(..given.len());
      made.protocol = Some(protocol.clone());
    }
    let mut slashes = false;
    if slashes_denote_host || given.is_some() || has_auth(&rest) {
      slashes = rest.starts_with("//");
      if slashes && !is_hostless(&protocol) {
        rest.drain(..2);
        made.slashes = Some(true);
      }
    }
    // What is not known to have slashes may still have a host without them.
    let assumed = given.as_ref().is_some_and(|given| !is_slashed(given));
    if !is_hostless(&protocol) && (slashes || assumed) {
      rest = made.take_host(ctx, &rest, url)?;
    }
    if !is_hostless(&protocol) {
      rest = escape(&rest);
    }

    let hash = rest.find('#').unwrap_or(rest.len());
    if hash < rest.len() {
      made.hash = Some(rest[hash..].to_owned());
    }
    let before = &rest[..hash];
    let question = before.find('?');
    made.set_search(ctx, question.map(|at| &before[at..]), parse_query)?;
    let pathname = &before[..question.unwrap_or(before.len())];
    if !pathname.is_empty() {
      made.pathname = Some(pathname.to_owned());
    }
    if is_slashed(&protocol) && filled(made.hostname.as_ref()).is_some() && made.pathname.is_none() {
      made.pathname = Some("/".to_owned());
    }
    made.set_path();
    made.href = Some(made.format(ctx)?);
    Ok(made)
  }

  /// Take the host off the front of `rest`. An `@` further on moves its start:
  /// `http://a@b@c/` is the user `a@b` at `c`.
  fn take_host(&mut self, ctx: &Ctx<'js>, rest: &str, url: &str) -> Result<String> {
    let mut rest = rest.to_owned();
    let end = rest.find(['#', '/', '?']).unwrap_or(rest.len());
    let mut host: String = rest[..end]
      .chars()
      .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
      .collect();
    rest.replace_range(..end, "");
    if let Some(at) = host.rfind('@') {
      let decode: Function<'js> = ctx.globals().get("decodeURIComponent")?;
      self.auth = Some(decode.call((&host[..at],))?);
      host.drain(..=at);
    }
    const NEVER: [char; 13] = [' ', '"', '%', '\'', ';', '<', '>', '\\', '^', '`', '{', '|', '}'];
    if let Some(at) = host.find(NEVER) {
      rest.insert_str(0, &host[at..]);
      host.truncate(at);
    }
    self.set_host(&host);
    let mut hostname = self.hostname.clone().unwrap_or_default();
    let v6 = is_v6(&hostname);
    if !v6 && hostname.contains(':') {
      let shown = "Invalid port in url".into_js(ctx)?;
      return Err(check::invalid_value(ctx, "TypeError", "url", &shown, url));
    }
    if hostname.encode_utf16().count() > LONGEST_HOST {
      hostname.clear();
    }
    hostname = hostname.to_lowercase();
    if !hostname.is_empty() {
      let mut forbidden = "\0\t\n\r #%/<>?@\\^|".to_owned();
      if !v6 {
        if !hostname.is_ascii() {
          hostname = super::domain_to_ascii(&hostname);
        }
        forbidden.push_str(":[]");
      }
      if hostname.is_empty() || hostname.contains(|c| forbidden.contains(c)) {
        let error = make_error(ctx, "TypeError", Some("ERR_INVALID_URL"), "Invalid URL")?;
        error.get::<Object<'js>>()?.set("input", url)?;
        return Err(ctx.throw(error));
      }
    }
    let port = filled(self.port.as_ref()).map_or_default(|port| format!(":{port}"));
    self.host = Some(format!("{hostname}{port}"));
    if v6 {
      hostname.pop();
      hostname.remove(0);
      if !rest.starts_with('/') {
        rest.insert(0, '/');
      }
    }
    self.hostname = Some(hostname);
    Ok(rest)
  }

  /// `parseHost()`
  fn set_host(&mut self, host: &str) {
    let mut name = host;
    if let Some(at) = host.rfind(':')
      && host[at + 1..].bytes().all(|byte| byte.is_ascii_digit())
    {
      name = &host[..at];
      if at + 1 < host.len() {
        self.port = Some(host[at + 1..].to_owned());
      }
    }
    if !name.is_empty() {
      self.hostname = Some(name.to_owned());
    }
  }

  fn format(&self, ctx: &Ctx<'js>) -> Result<String> {
    let auth = match filled(self.auth.as_ref()) {
      Some(auth) => escape_auth(auth) + "@",
      None => String::new(),
    };
    let mut protocol = self.protocol.clone().unwrap_or_default();
    if !protocol.is_empty() && !protocol.ends_with(':') {
      protocol.push(':');
    }
    let mut host = String::new();
    if let Some(given) = filled(self.host.as_ref()) {
      host = auth + given;
    } else if let Some(name) = filled(self.hostname.as_ref()) {
      host = if name.contains(':') && !is_v6(name) {
        format!("{auth}[{name}]")
      } else {
        auth + name
      };
      if let Some(port) = filled(self.port.as_ref()) {
        host = format!("{host}:{port}");
      }
    }
    let mut search = self.search.clone().unwrap_or_default();
    if search.is_empty() && self.query.is_object() {
      let query = text_of(&query_string(ctx, "stringify", self.query.clone())?)?;
      if !query.is_empty() {
        search = format!("?{query}");
      }
    }
    let mut pathname = self.pathname.clone().unwrap_or_default();
    pathname = pathname.replace('#', "%23").replace('?', "%3F");
    if self.slashes == Some(true) || is_slashed(&protocol) {
      if self.slashes == Some(true) || !host.is_empty() {
        if !pathname.is_empty() && !pathname.starts_with('/') {
          pathname.insert(0, '/');
        }
        host.insert_str(0, "//");
      } else if protocol.starts_with("file") {
        "//".clone_into(&mut host);
      }
    }
    search = search.replace('#', "%23");
    if !search.is_empty() && !search.starts_with('?') {
      search.insert(0, '?');
    }
    let mut hash = self.hash.clone().unwrap_or_default();
    if !hash.is_empty() && !hash.starts_with('#') {
      hash.insert(0, '#');
    }
    Ok(format!("{protocol}{host}{pathname}{search}{hash}"))
  }

  /// The host of a source without slashes, which its path began with.
  fn set_host_from(&mut self, host: Option<String>) {
    if let Some((auth, name)) = host
      .as_deref()
      .and_then(|host| host.split_once('@'))
      .filter(|(auth, _)| !auth.is_empty())
    {
      let name = name.split('@').next().map(str::to_owned);
      self.auth = Some(auth.to_owned());
      (self.host, self.hostname) = (name.clone(), name);
    } else {
      (self.host, self.hostname) = (host.clone(), host);
    }
  }

  fn done(mut self, ctx: &Ctx<'js>) -> Result<Self> {
    self.href = Some(self.format(ctx)?);
    Ok(self)
  }

  /// `source.resolveObject(relative)`, with `self` for the source.
  #[allow(clippy::too_many_lines)] // One rule after another, in Node's order.
  fn resolve(self, ctx: &Ctx<'js>, mut relative: Self) -> Result<Self> {
    let mut result = self;
    result.hash.clone_from(&relative.hash);
    if relative.href.as_deref() == Some("") {
      return result.done(ctx);
    }
    let protocol = relative.protocol.clone().filter(|protocol| !protocol.is_empty());
    if relative.slashes == Some(true) && protocol.is_none() {
      relative.protocol = result.protocol;
      if is_slashed(relative.protocol.as_deref().unwrap_or_default())
        && filled(relative.hostname.as_ref()).is_some()
        && relative.pathname.is_none()
      {
        relative.pathname = Some("/".to_owned());
        relative.path = Some("/".to_owned());
      }
      return relative.done(ctx);
    }
    if let Some(protocol) = protocol
      .clone()
      .filter(|protocol| Some(protocol) != result.protocol.as_ref())
    {
      if !is_slashed(&protocol) {
        return relative.done(ctx);
      }
      if filled(relative.host.as_ref()).is_none() && bare(&protocol) != "file" {
        // `http:host/path`, as some have written it.
        let pathname = relative.pathname.clone().unwrap_or_default();
        let mut parts: Vec<&str> = pathname.split('/').collect();
        let first = parts.iter().position(|part| !part.is_empty());
        let host = first.map_or_default(|at| parts[at].to_owned());
        parts.drain(..first.map_or(parts.len(), |at| at + 1));
        relative.host = Some(host);
        relative.hostname.get_or_insert_default();
        if parts.first() != Some(&"") {
          parts.insert(0, "");
        }
        if parts.len() < 2 {
          parts.insert(0, "");
        }
        result.pathname = Some(parts.join("/"));
      } else {
        result.pathname = relative.pathname;
      }
      result.protocol = Some(protocol);
      (result.search, result.query) = (relative.search, relative.query);
      result.hostname = relative
        .hostname
        .filter(|name| !name.is_empty())
        .or_else(|| relative.host.clone());
      result.host = Some(relative.host.unwrap_or_default());
      (result.auth, result.port) = (relative.auth, relative.port);
      result.set_path();
      if result.slashes != Some(true) {
        result.slashes = relative.slashes;
      }
      return result.done(ctx);
    }

    let begins = |path: Option<&String>| path.is_some_and(|path| path.starts_with('/'));
    let is_filled = |text: &Option<String>| filled(text.as_ref()).is_some();
    let relative_absolute = is_filled(&relative.host) || begins(relative.pathname.as_ref());
    let mut absolute = relative_absolute
      || begins(result.pathname.as_ref())
      || (is_filled(&result.host) && is_filled(&relative.pathname));
    let removes_dots = absolute;
    let split = |path: &Option<String>| -> Vec<String> {
      filled(path.as_ref()).map_or_default(|path| path.split('/').map(str::to_owned).collect())
    };
    let (mut source, mut path) = (split(&result.pathname), split(&relative.pathname));
    let put_host = |path: &mut Vec<String>, host: Option<String>| {
      if let Some(host) = host.filter(|host| !host.is_empty()) {
        match path.first_mut().filter(|first| first.is_empty()) {
          Some(first) => *first = host,
          None => path.insert(0, host),
        }
      }
    };
    // Without slashes, the host is the start of the path.
    let no_slashes = filled(result.protocol.as_ref()).is_some_and(|protocol| !is_slashed(protocol));
    if no_slashes {
      result.hostname = Some(String::new());
      result.port = None;
      put_host(&mut source, result.host.take());
      result.host = Some(String::new());
      if protocol.is_some() {
        (relative.hostname, relative.port, result.auth) = (None, None, None);
        put_host(&mut path, relative.host.take());
      }
      let is_rooted = |path: &[String]| path.first().is_some_and(String::is_empty);
      absolute = absolute && (is_rooted(&path) || is_rooted(&source));
    }

    if relative_absolute {
      if relative.host.is_some() {
        if result.host != relative.host {
          result.auth = None;
        }
        result.host.clone_from(&relative.host);
        result.port.clone_from(&relative.port);
      }
      if relative.hostname.is_some() {
        if result.hostname != relative.hostname {
          result.auth = None;
        }
        result.hostname.clone_from(&relative.hostname);
      }
      (result.search, result.query) = (relative.search.clone(), relative.query.clone());
      source = path;
    } else if !path.is_empty() {
      source.pop();
      source.append(&mut path);
      (result.search, result.query) = (relative.search.clone(), relative.query.clone());
    } else if relative.search.is_some() {
      if no_slashes {
        let host = (!source.is_empty()).then(|| source.remove(0));
        result.set_host_from(host);
      }
      (result.search, result.query) = (relative.search, relative.query);
      result.set_path();
      return result.done(ctx);
    }
    if source.is_empty() {
      result.pathname = None;
      result.path = result.search.as_ref().map(|search| format!("/{search}"));
      return result.done(ctx);
    }

    let last = source.last().map_or_default(String::as_str);
    let has_slash = last.is_empty()
      || (matches!(last, "." | "..") && (is_filled(&result.host) || is_filled(&relative.host) || source.len() > 1));
    let mut up = 0;
    for at in (0..source.len()).rev() {
      match source[at].as_str() {
        "." => {
          source.remove(at);
        },
        ".." => {
          source.remove(at);
          up += 1;
        },
        _ if up > 0 => {
          source.remove(at);
          up -= 1;
        },
        _ => {},
      }
    }
    if !absolute && !removes_dots {
      source.splice(0..0, std::iter::repeat_n("..".to_owned(), up));
    }
    if absolute && source.first().is_none_or(|first| !first.is_empty()) {
      source.insert(0, String::new());
    }
    if has_slash && !source.join("/").ends_with('/') {
      source.push(String::new());
    }
    let is_absolute = source.first().is_some_and(String::is_empty);
    if no_slashes {
      let host = if is_absolute || source.is_empty() {
        String::new()
      } else {
        source.remove(0)
      };
      result.set_host_from(Some(host));
    }
    absolute = absolute || (is_filled(&result.host) && !source.is_empty());
    if absolute && !is_absolute {
      source.insert(0, String::new());
    }
    if source.is_empty() {
      (result.pathname, result.path) = (None, None);
    } else {
      result.pathname = Some(source.join("/"));
    }
    result.set_path();
    if let Some(auth) = relative.auth.filter(|auth| !auth.is_empty()) {
      result.auth = Some(auth);
    }
    if result.slashes != Some(true) {
      result.slashes = relative.slashes;
    }
    result.done(ctx)
  }
}

// ---- what a script sees

/// The prototype of `Url`, by which an object is known to be one.
#[derive(rquickjs::JsLifetime)]
struct Legacy<'js>(Object<'js>);

fn prototype<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  if let Some(known) = ctx.userdata::<Legacy<'js>>() {
    return Ok(known.0.clone());
  }
  let made = Object::new(ctx.clone())?;
  methods(&made, true, METHODS)?;
  class(ctx, "Url", 0, &made, &[], URL)?;
  crate::utils::userdata::keep(ctx, Legacy(made.clone()));
  Ok(made)
}

const URL: Native = |call| {
  let Some(object) = made(&call, &prototype(call.ctx())?)? else {
    return call.undefined();
  };
  Url::empty(call.ctx()).put(&object)?;
  Ok(object.into_value())
};

fn object_of<'js>(ctx: &Ctx<'js>, url: Url<'js>) -> Result<Object<'js>> {
  let object = Object::new_proto(ctx.clone(), Some(&prototype(ctx)?))?;
  url.put(&object)?;
  Ok(object)
}

fn is_ours<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<bool> {
  let value = crate::utils::raw::Ref::of(value);
  let prototype = prototype(ctx)?;
  Ok(value.is_object() && value.inherits(crate::utils::raw::Ref::of(prototype.as_value()))?)
}

/// `urlParse(url, parseQueryString, slashesDenoteHost)`, as a [`Url`].
fn parsed<'js>(ctx: &Ctx<'js>, url: &Value<'js>, parse_query: bool, slashes: bool) -> Result<Url<'js>> {
  if is_ours(ctx, url)? {
    return Url::of(&url.get()?);
  }
  check::string(ctx, url, "url")?;
  Url::parse(ctx, &text_of(url)?, parse_query, slashes)
}

fn warn(ctx: &Ctx<'_>) -> Result<()> {
  crate::node::util::warn_once(
    ctx,
    "DEP0169",
    "`url.parse()` behavior is not standardized and prone to errors that have security implications. Use the \
     WHATWG URL API instead. CVEs are not issued for `url.parse()` vulnerabilities.",
  )
}

fn resolved<'js>(ctx: &Ctx<'js>, source: Url<'js>, relative: &Value<'js>) -> Result<Object<'js>> {
  let relative = match relative.as_object() {
    Some(relative) => Url::of(relative)?,
    None => parsed(ctx, relative, false, true)?,
  };
  object_of(ctx, source.resolve(ctx, relative)?)
}

const METHODS: &[(&str, i32, Native)] = &[
  ("parse", 3, |call| {
    let (query, slashes) = (check::truthy(&call.arg(1))?, check::truthy(&call.arg(2))?);
    check::string(call.ctx(), &call.arg(0), "url")?;
    Url::parse(call.ctx(), &text_of(&call.arg(0))?, query, slashes)?.put(&this(&call)?)?;
    Ok(call.this())
  }),
  ("format", 0, |call| {
    call.answer(Url::of(&this(&call)?)?.format(call.ctx())?)
  }),
  ("resolve", 1, |call| {
    let relative = parsed(call.ctx(), &call.arg(0), false, true)?;
    let source = Url::of(&this(&call)?)?;
    call.answer(source.resolve(call.ctx(), relative)?.format(call.ctx())?)
  }),
  ("resolveObject", 1, |call| {
    call.answer(resolved(call.ctx(), Url::of(&this(&call)?)?, &call.arg(0))?)
  }),
  ("parseHost", 0, |call| {
    let object = this(&call)?;
    let mut url = Url::of(&object)?;
    let host = url.host.clone().unwrap_or_default();
    url.set_host(&host);
    url.put(&object)?;
    call.undefined()
  }),
];

const FUNCTIONS: &[(&str, i32, Native)] = &[
  ("parse", 3, |call| {
    warn(call.ctx())?;
    if is_ours(call.ctx(), &call.arg(0))? {
      return Ok(call.arg(0));
    }
    let (query, slashes) = (check::truthy(&call.arg(1))?, check::truthy(&call.arg(2))?);
    let url = parsed(call.ctx(), &call.arg(0), query, slashes)?;
    call.answer(object_of(call.ctx(), url)?)
  }),
  ("resolve", 2, |call| {
    let (source, relative) = (call.arg(0), call.arg(1));
    let relative = parsed(call.ctx(), &relative, false, true)?;
    let source = parsed(call.ctx(), &source, false, true)?;
    call.answer(source.resolve(call.ctx(), relative)?.format(call.ctx())?)
  }),
  ("resolveObject", 2, |call| {
    if !check::truthy(&call.arg(0))? {
      return Ok(call.arg(1));
    }
    let source = parsed(call.ctx(), &call.arg(0), false, true)?;
    call.answer(resolved(call.ctx(), source, &call.arg(1))?)
  }),
];

/// `url.format` of what is not a `URL` of the standard's.
pub(super) fn format<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<String> {
  if value.is_string() {
    return Url::parse(ctx, &text_of(value)?, false, false)?.format(ctx);
  }
  match value.as_object() {
    Some(object) if !value.is_function() => Url::of(object)?.format(ctx),
    _ => {
      let expected = "one of type object or string";
      Err(check::invalid_type(ctx, "urlObject", expected, value))
    },
  }
}

pub(super) fn install<'js>(ctx: &Ctx<'js>, module: &Object<'js>) -> Result<()> {
  let class: Constructor<'js> = prototype(ctx)?.get("constructor")?;
  module.set("Url", class)?;
  methods(module, true, FUNCTIONS)
}
