//! `Request`, after the Fetch Standard. `fetch` makes one of what it is given, and
//! sends that.

use ferrijs_fetch::Headers as List;
use ferrijs_fetch::headers::is_valid_name;
use ferrijs_std::abort::AbortSignal;
use ferrijs_std::utils::instance::instance;
use ferrijs_std::utils::native::{Call, Native, getter, methods};
use ferrijs_std::utils::webidl::{byte_string, dictionary, member, text};
use rquickjs::class::Trace;
use rquickjs::function::{Opt, This};
use rquickjs::{Class, Coerced, Ctx, Exception, Null, Object, Result, Value};
use url::Url;

use super::body_init::{BodySource, apply_content_type, extract_body};
use super::headers::{Held, combined, list_of};
use super::members::{class, constructed, lives, on, tag};
use super::message::{self, Body, Taken, body_members};

/// `Request`.
#[derive(Trace)]
#[rquickjs::class(rename = "Request")]
pub struct FetchRequestJs<'js> {
  #[qjs(skip_trace)]
  pub(super) url: String,
  #[qjs(skip_trace)]
  pub(super) method: String,
  pub(super) headers: Held<'js>,
  pub(super) body: Body<'js>,
  #[qjs(skip_trace)]
  options: Options,
  /// The very signal that was passed.
  pub(super) signal: Option<Class<'js, AbortSignal<'js>>>,
}

lives!(FetchRequestJs);

/// What is said of a request and answered back. Only `redirect` and `credentials`
/// change how it is sent.
#[derive(Clone)]
struct Options {
  redirect: &'static str,
  credentials: &'static str,
  cache: &'static str,
  mode: &'static str,
  referrer_policy: &'static str,
  referrer: String,
  integrity: String,
  keepalive: bool,
}

impl Default for Options {
  fn default() -> Self {
    Self {
      redirect: "follow",
      credentials: "same-origin",
      cache: "default",
      mode: "cors",
      referrer_policy: "",
      referrer: "about:client".to_owned(),
      integrity: String::new(),
      keepalive: false,
    }
  }
}

const REDIRECTS: &[&str] = &["follow", "error", "manual"];
const CREDENTIALS: &[&str] = &["omit", "same-origin", "include"];
const CACHES: &[&str] = &[
  "default",
  "no-store",
  "reload",
  "no-cache",
  "force-cache",
  "only-if-cached",
];
const MODES: &[&str] = &["navigate", "same-origin", "no-cors", "cors"];
const REFERRER_POLICIES: &[&str] = &[
  "",
  "no-referrer",
  "no-referrer-when-downgrade",
  "same-origin",
  "origin",
  "strict-origin",
  "origin-when-cross-origin",
  "strict-origin-when-cross-origin",
  "unsafe-url",
];

/// An option that is one of a few words.
fn choice<'js>(ctx: &Ctx<'js>, init: &Object<'js>, name: &str, all: &[&'static str]) -> Result<Option<&'static str>> {
  let Some(value) = member(Some(init), name)? else {
    return Ok(None);
  };
  let given = text(ctx, &value)?;
  if let Some(one) = all.iter().find(|one| **one == given) {
    return Ok(Some(one));
  }
  let message = format!(
    "RequestInit: {given} is not an accepted type. Expected one of {}.",
    all.join(", ")
  );
  Err(Exception::throw_type(ctx, &message))
}

impl Options {
  fn read<'js>(&mut self, ctx: &Ctx<'js>, init: &Object<'js>) -> Result<()> {
    if let Some(referrer) = member(Some(init), "referrer")? {
      self.referrer = text(ctx, &referrer)?;
      let is_known = self.referrer.is_empty() || self.referrer == "about:client";
      if !is_known && Url::parse(&self.referrer).is_err() {
        let message = format!("Referrer \"{}\" is not a valid URL.", self.referrer);
        return Err(Exception::throw_type(ctx, &message));
      }
    }
    if let Some(policy) = choice(ctx, init, "referrerPolicy", REFERRER_POLICIES)? {
      self.referrer_policy = policy;
    }
    if let Some(mode) = choice(ctx, init, "mode", MODES)? {
      if mode == "navigate" {
        let message = "Request constructor: invalid request mode navigate.";
        return Err(Exception::throw_type(ctx, message));
      }
      self.mode = mode;
    }
    if let Some(credentials) = choice(ctx, init, "credentials", CREDENTIALS)? {
      self.credentials = credentials;
    }
    if let Some(cache) = choice(ctx, init, "cache", CACHES)? {
      self.cache = cache;
    }
    if self.cache == "only-if-cached" && self.mode != "same-origin" {
      let message = "'only-if-cached' can be set only with 'same-origin' mode";
      return Err(Exception::throw_type(ctx, message));
    }
    if let Some(redirect) = choice(ctx, init, "redirect", REDIRECTS)? {
      self.redirect = redirect;
    }
    if let Some(integrity) = member(Some(init), "integrity")? {
      self.integrity = text(ctx, &integrity)?;
    }
    if let Some(keepalive) = member(Some(init), "keepalive")? {
      self.keepalive = keepalive.get::<Coerced<bool>>()?.0;
    }
    Ok(())
  }
}

pub(super) fn parsed_url(ctx: &Ctx<'_>, given: &str) -> Result<Url> {
  Url::parse(given).map_err(|_| Exception::throw_type(ctx, &format!("Failed to parse URL from {given}")))
}

fn method_of<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<String> {
  let method = byte_string(ctx, value)?;
  let upper = method.to_ascii_uppercase();
  match upper.as_str() {
    "GET" | "HEAD" | "POST" | "PUT" | "DELETE" | "OPTIONS" => Ok(upper),
    "CONNECT" | "TRACE" | "TRACK" => Err(Exception::throw_type(
      ctx,
      &format!("'{method}' HTTP method is unsupported."),
    )),
    // Any other is sent as it was written.
    _ if is_valid_name(&method) => Ok(method),
    _ => Err(Exception::throw_type(
      ctx,
      &format!("'{method}' is not a valid HTTP method."),
    )),
  }
}

#[rquickjs::methods]
impl<'js> FetchRequestJs<'js> {
  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'js>, this: This<Value<'js>>, input: Opt<Value<'js>>, init: Opt<Value<'js>>) -> Result<Self> {
    constructed(&ctx, &this, "Request")?;
    let Some(input) = input.0 else {
      let message = "Request constructor: 1 argument required, but only 0 present.";
      return Err(Exception::throw_type(&ctx, message));
    };
    Self::made(&ctx, &input, init.0, parsed_url)
  }
}

impl<'js> FetchRequestJs<'js> {
  /// What `new Request(input, init)` makes. `resolve` reads an address.
  pub(super) fn made<U: Into<String>>(
    ctx: &Ctx<'js>,
    input: &Value<'js>,
    init: Option<Value<'js>>,
    resolve: impl FnOnce(&Ctx<'js>, &str) -> Result<U>,
  ) -> Result<Self> {
    let init = dictionary(ctx, init, "Request constructor")?;
    let from = instance::<Self>(input);
    let mut request = if let Some(from) = &from {
      let from = from.borrow();
      Self {
        url: from.url.clone(),
        method: from.method.clone(),
        headers: Held::new(from.headers.list()),
        body: Body::default(),
        options: from.options.clone(),
        signal: from.signal.clone(),
      }
    } else {
      let address = address_of(ctx, input)?;
      let url: String = resolve(ctx, &address)?.into();
      if Url::parse(&url).is_ok_and(|url| !url.username().is_empty() || url.password().is_some()) {
        let message = format!("Request cannot be constructed from a URL that includes credentials: {url}");
        return Err(Exception::throw_type(ctx, &message));
      }
      Self::plain(url)
    };

    let mut body = None;
    if let Some(init) = &init {
      request.options.read(ctx, init)?;
      if let Some(method) = member(Some(init), "method")? {
        request.method = method_of(ctx, &method)?;
      }
      if let Some(signal) = member(Some(init), "signal")? {
        request.signal = match instance::<AbortSignal<'js>>(&signal) {
          None if !signal.is_null() => {
            let message = "Failed to construct 'Request': member signal is not of type AbortSignal.";
            return Err(Exception::throw_type(ctx, message));
          },
          signal => signal,
        };
      }
      if let Some(headers) = member(Some(init), "headers")? {
        request.headers = Held::new(list_of(ctx, &headers)?);
      }
      if let Some(given) = member(Some(init), "body")? {
        body = extract_body(ctx, &given)?;
      }
      // Node refuses a stream without it. Deno and Bun do not, and there is only one
      // way to send it.
      choice(ctx, init, "duplex", &["half"])?;
    }

    let is_bodyless = matches!(request.method.as_str(), "GET" | "HEAD");
    let inherits = body.is_none() && from.as_ref().is_some_and(|from| !from.borrow().body.is_null());
    if is_bodyless && (body.is_some() || inherits) {
      let message = "Request with GET/HEAD method cannot have body.";
      return Err(Exception::throw_type(ctx, message));
    }
    if let Some(body) = body {
      let mut list = request.headers.take();
      apply_content_type(&mut list, Some(&body));
      request.headers = Held::new(list);
      request.body = match body.source {
        BodySource::Bytes(bytes) => Body::of_bytes(bytes),
        BodySource::Stream(stream) => Body::of_stream(stream),
      };
    } else if inherits && let Some(from) = &from {
      if from.borrow().body.is_unusable() {
        let message = "Cannot construct a Request with a Request object that has already been used.";
        return Err(Exception::throw_type(ctx, message));
      }
      request.body = match from.borrow_mut().body.take(ctx)? {
        Taken::Bytes(bytes) => Body::of_bytes(bytes),
        // The stream is the new one's, and what the old one shows of it is that it
        // was read.
        Taken::Stream(stream) => Body::of_stream(stream),
        Taken::Net(net) => Body::of_net(net),
      };
    }
    Ok(request)
  }

  /// One that somebody sent.
  pub(crate) fn received(method: String, url: String, headers: Vec<(String, String)>, body: bytes::Bytes) -> Self {
    // One with neither a length nor a body has none.
    let body = if body.is_empty() && matches!(method.as_str(), "GET" | "HEAD") {
      Body::default()
    } else {
      Body::of_bytes(body)
    };
    Self {
      method,
      headers: Held::new(combined(headers)),
      body,
      ..Self::plain(url)
    }
  }

  fn plain(url: String) -> Self {
    Self {
      url,
      method: "GET".to_owned(),
      headers: Held::new(List::new()),
      body: Body::default(),
      options: Options::default(),
      signal: None,
    }
  }

  pub(super) fn redirect(&self) -> &'static str {
    self.options.redirect
  }

  pub(super) fn credentials(&self) -> &'static str {
    self.options.credentials
  }
}

/// The address in something that is no `Request`. An object with a `url` stands for
/// a request that is of another kind, such as a page's.
fn address_of<'js>(ctx: &Ctx<'js>, input: &Value<'js>) -> Result<String> {
  if let Some(object) = input.as_object() {
    let url: Value<'js> = object.get("url")?;
    if url.is_string() {
      return text(ctx, &url);
    }
  }
  text(ctx, input)
}

body_members!(FetchRequestJs);

/// Getters for what a request only answers back.
macro_rules! told {
  ($($name:literal: $request:ident => $value:expr),+ $(,)?) => {
    &[$(($name, |call| {
      let request = on::<FetchRequestJs<'_>>(&call)?;
      let $request = request.borrow();
      call.answer($value)
    })),+]
  };
}

const GETTERS: &[(&str, Native)] = told![
  "method": request => request.method.as_str(),
  "url": request => request.url.as_str(),
  // Nobody but a browser fetches for a `script` or an `image`, or goes back a page.
  "destination": _request => "",
  "referrer": request => request.options.referrer.as_str(),
  "referrerPolicy": request => request.options.referrer_policy,
  "mode": request => request.options.mode,
  "credentials": request => request.options.credentials,
  "cache": request => request.options.cache,
  "redirect": request => request.options.redirect,
  "integrity": request => request.options.integrity.as_str(),
  "keepalive": request => request.options.keepalive,
  "isReloadNavigation": _request => false,
  "isHistoryNavigation": _request => false,
  "duplex": _request => "half",
];

const SIGNAL: Native = |call| {
  let request = on::<FetchRequestJs<'_>>(&call)?;
  let mut request = request.borrow_mut();
  if request.signal.is_none() {
    request.signal = Some(Class::instance(call.ctx().clone(), AbortSignal::new())?);
  }
  call.answer(request.signal.clone())
};

const METHODS: &[(&str, i32, Native)] = &[("clone", 0, |call| {
  let request = on::<FetchRequestJs<'_>>(&call)?;
  let mut request = request.borrow_mut();
  let body = request.body.copy(call.ctx(), "Request")?;
  let copy = FetchRequestJs {
    url: request.url.clone(),
    method: request.method.clone(),
    headers: request.headers.copy(),
    body,
    options: request.options.clone(),
    signal: request.signal.clone(),
  };
  drop(request);
  Ok(Class::instance(call.ctx().clone(), copy)?.into_value())
})];

pub(super) fn define(ctx: &Ctx<'_>) -> Result<()> {
  let (_, prototype) = class::<FetchRequestJs<'_>>(ctx, 1)?;
  for (name, body) in GETTERS.iter().chain(BODY_GETTERS) {
    getter(&prototype, true, name, *body)?;
  }
  getter(&prototype, true, "signal", SIGNAL)?;
  methods(&prototype, true, METHODS)?;
  methods(&prototype, true, BODY_METHODS)?;
  tag(&prototype, "Request")
}
