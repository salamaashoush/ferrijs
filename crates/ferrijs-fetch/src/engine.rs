//! The one send engine.
//!
//! A single manual-redirect loop over `reqwest` handles every request:
//! `fetch` global, Playwright `request`, standalone or context-bound.
//! reqwest is only the per-hop transport (`redirect::Policy::none()`);
//! redirect following, cookie bridging, retries, the net-guard per-hop
//! check, and the timeout budget all live here. Cookies come from the
//! pool's own jar (standalone) or the browser context (bridged) — the
//! only difference between the two.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rustc_hash::FxHashMap;

use super::body::{ByteStream, RequestPayload};
use super::bridge::ContextBridge;
use super::cookie::{CookieJar, cookie_matches_url, parse_set_cookie_headers};
use super::error::FetchError;
use super::headers::Headers;
use super::model::{Credentials, RedirectMode, RemoteAddr, Request, Response, ResponseType, Timing};
use super::net_guard::{GuardedResolver, NetGuard, check_url, preflight};
use super::proxy::Proxy;

/// reqwest client-cache key: `(ignore_https, dns-guard filter)`. All
/// clients share the pool's redirect policy (`none`) and none carries a
/// cookie jar: the loop reads and writes cookies itself.
type ClientKey = (bool, Option<(bool, bool)>);

/// Type-erased pool internals so `ClientPool`'s `Send + Sync` auto-trait
/// proof stops at a single trait object rather than forcing downstream crates
/// to walk ~80 layers of `reqwest`/`tower`/`hyper`/`rustls` types.
trait ErasedPool: Send + Sync {
  fn proxy(&self) -> Option<&Proxy>;
  fn jar(&self) -> Option<&Arc<CookieJar>>;
  fn default_ignore_https(&self) -> bool;
  fn client(&self, ignore_https: bool, dns: Option<(bool, bool)>) -> Result<reqwest::Client, FetchError>;
}

struct PoolInner {
  /// Built on the first request rather than with the pool: a realm per
  /// request pays for a reqwest client (TLS roots, connector, proxy
  /// lookup from the environment) whether or not its script fetches.
  base: OnceLock<reqwest::Client>,
  /// `Some` for a standalone client (the pool owns the jar); `None` for
  /// a context-bound client (the browser is the jar).
  jar: Option<Arc<CookieJar>>,
  default_ignore_https: bool,
  variants: Mutex<FxHashMap<ClientKey, reqwest::Client>>,
  /// `None` leaves reqwest's own choice, the `HTTP(S)_PROXY`/`NO_PROXY`
  /// environment.
  proxy: Option<Proxy>,
}

impl ErasedPool for PoolInner {
  fn proxy(&self) -> Option<&Proxy> {
    self.proxy.as_ref()
  }

  fn jar(&self) -> Option<&Arc<CookieJar>> {
    self.jar.as_ref()
  }

  fn default_ignore_https(&self) -> bool {
    self.default_ignore_https
  }

  fn client(&self, ignore_https: bool, dns: Option<(bool, bool)>) -> Result<reqwest::Client, FetchError> {
    if ignore_https == self.default_ignore_https && dns.is_none() {
      if let Some(cached) = self.base.get() {
        return Ok(cached.clone());
      }
      let transport = self.proxy.as_ref().map(Proxy::to_transport).transpose()?;
      return Ok(
        self
          .base
          .get_or_init(|| build_client(self.default_ignore_https, None, transport))
          .clone(),
      );
    }
    let mut cache = self.variants.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cached) = cache.get(&(ignore_https, dns)) {
      return Ok(cached.clone());
    }
    let transport = self.proxy.as_ref().map(Proxy::to_transport).transpose()?;
    Ok(
      cache
        .entry((ignore_https, dns))
        .or_insert_with(|| build_client(ignore_https, dns, transport))
        .clone(),
    )
  }
}

/// A cache of `reqwest::Client`s that differ only in TLS posture and the
/// DNS-layer guard filter. Every client follows no redirects (the loop
/// does).
///
/// Internals are type-erased behind `Arc<dyn ErasedPool>` so cloning is a
/// single atomic increment and downstream crates do not pay deep `reqwest`
/// auto-trait proofs.
#[derive(Clone)]
pub struct ClientPool {
  inner: Arc<dyn ErasedPool>,
}

impl std::fmt::Debug for ClientPool {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ClientPool")
      .field("has_jar", &self.jar().is_some())
      .field("has_proxy", &self.proxy().is_some())
      .finish_non_exhaustive()
  }
}

impl ClientPool {
  /// A standalone pool with its own cookie jar.
  #[must_use]
  pub fn standalone(ignore_https: bool) -> Self {
    Self {
      inner: Arc::new(PoolInner {
        base: OnceLock::new(),
        jar: Some(Arc::new(CookieJar::default())),
        default_ignore_https: ignore_https,
        variants: Mutex::new(FxHashMap::default()),
        proxy: None,
      }),
    }
  }

  /// A context-bound pool: no jar (cookies live in the browser).
  #[must_use]
  pub fn bridged() -> Self {
    Self {
      inner: Arc::new(PoolInner {
        base: OnceLock::new(),
        jar: None,
        default_ignore_https: false,
        variants: Mutex::new(FxHashMap::default()),
        proxy: None,
      }),
    }
  }

  /// The same pool sending every request through `proxy`. Settings that do
  /// not describe a proxy fail each request with
  /// [`FetchError::InvalidUrl`]; [`Proxy::validate`] reports that earlier.
  ///
  /// The proxy resolves the names it is handed, so a [`NetGuard`]'s
  /// per-address check sees only the proxy's own address; its URL checks
  /// still run on every hop.
  #[must_use]
  pub fn with_proxy(self, proxy: Option<Proxy>) -> Self {
    Self {
      inner: Arc::new(PoolInner {
        base: OnceLock::new(),
        jar: self.inner.jar().cloned(),
        default_ignore_https: self.inner.default_ignore_https(),
        variants: Mutex::new(FxHashMap::default()),
        proxy,
      }),
    }
  }

  /// The proxy this pool sends through, if one was set.
  #[must_use]
  pub fn proxy(&self) -> Option<&Proxy> {
    self.inner.proxy()
  }

  /// The jar of a standalone pool, for a host that reads, fills or
  /// empties it. `None` for a context-bound pool, whose cookies are the
  /// host's own.
  #[must_use]
  pub fn jar(&self) -> Option<&Arc<CookieJar>> {
    self.inner.jar()
  }

  fn client(&self, ignore_https: bool, guard: Option<&NetGuard>) -> Result<reqwest::Client, FetchError> {
    self.inner.client(ignore_https, guard.and_then(NetGuard::dns_filter))
  }
}

/// Where a request's cookies live.
#[derive(Clone, Copy)]
enum Cookies<'a> {
  /// A host-owned jar, read and written through its bridge.
  Bridge(&'a Arc<dyn ContextBridge>),
  /// The pool's own jar.
  Jar(&'a CookieJar),
}

impl<'a> Cookies<'a> {
  fn of(bridge: Option<&'a Arc<dyn ContextBridge>>, pool: &'a ClientPool) -> Option<Self> {
    match (bridge, pool.jar()) {
      (Some(bridge), _) => Some(Self::Bridge(bridge)),
      (None, Some(jar)) => Some(Self::Jar(jar)),
      (None, None) => None,
    }
  }

  async fn cookie_header(self, url: &reqwest::Url) -> Result<Option<String>, FetchError> {
    match self {
      Self::Bridge(bridge) => {
        let list = bridge.cookies().await.map_err(|e| FetchError::Network(e.to_string()))?;
        let mut out = String::new();
        for cookie in list.iter().filter(|c| cookie_matches_url(c, url)) {
          if !out.is_empty() {
            out.push_str("; ");
          }
          out.push_str(&cookie.name);
          out.push('=');
          out.push_str(&cookie.value);
        }
        Ok((!out.is_empty()).then_some(out))
      },
      Self::Jar(jar) => Ok(jar.cookie_header(url)),
    }
  }
}

/// The phases of one hop on the wire, written by the resolver and the
/// connector as they finish and read back once the response head is in.
pub(crate) struct HopClock {
  started: tokio::time::Instant,
  dns_end: Mutex<Option<Duration>>,
  connect_end: Mutex<Option<Duration>>,
}

impl HopClock {
  fn start() -> Arc<Self> {
    Arc::new(Self {
      started: tokio::time::Instant::now(),
      dns_end: Mutex::new(None),
      connect_end: Mutex::new(None),
    })
  }

  fn mark(&self, phase: &Mutex<Option<Duration>>) {
    *phase.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(self.started.elapsed());
  }

  pub(crate) fn resolved(&self) {
    self.mark(&self.dns_end);
  }

  fn connected(&self) {
    self.mark(&self.connect_end);
  }

  fn timing(&self, start_time: std::time::SystemTime) -> Timing {
    let read = |phase: &Mutex<Option<Duration>>| *phase.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    Timing {
      start_time,
      dns_end: read(&self.dns_end),
      connect_end: read(&self.connect_end),
      response_start: self.started.elapsed(),
    }
  }
}

tokio::task_local! {
  /// The clock of the hop being sent on this task. The transport resolves
  /// and connects while the send future is polled, so both find it here;
  /// a connection the pool already had passes through neither.
  static HOP_CLOCK: Arc<HopClock>;
}

/// The clock of the hop this task is sending, if it is sending one.
pub(crate) fn current_hop() -> Option<Arc<HopClock>> {
  HOP_CLOCK.try_with(Arc::clone).ok()
}

/// Wraps the transport's connector to tell the hop when its connection,
/// TLS handshake included, was established.
#[derive(Clone)]
struct ConnectClock<S>(S);

impl<S, R> tower_service::Service<R> for ConnectClock<S>
where
  S: tower_service::Service<R>,
  S::Future: Send + 'static,
{
  type Response = S::Response;
  type Error = S::Error;
  type Future = std::pin::Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

  fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
    self.0.poll_ready(cx)
  }

  fn call(&mut self, request: R) -> Self::Future {
    let clock = current_hop();
    let connecting = self.0.call(request);
    Box::pin(async move {
      let connection = connecting.await;
      if let (Some(clock), Ok(_)) = (&clock, &connection) {
        clock.connected();
      }
      connection
    })
  }
}

#[derive(Clone)]
struct ConnectClockLayer;

impl<S> tower_layer::Layer<S> for ConnectClockLayer {
  type Service = ConnectClock<S>;

  fn layer(&self, inner: S) -> Self::Service {
    ConnectClock(inner)
  }
}

/// Give rustls the crypto library this crate was built with, unless the program chose one.
fn install_crypto_provider() {
  #[cfg(any(feature = "aws-lc-rs", feature = "ring"))]
  if rustls::crypto::CryptoProvider::get_default().is_none() {
    #[cfg(feature = "aws-lc-rs")]
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    #[cfg(not(feature = "aws-lc-rs"))]
    let provider = rustls::crypto::ring::default_provider();
    // An error means another thread was first, which is as good.
    let _ = provider.install_default();
  }
}

/// Build a no-redirect reqwest client. `dns` is the SSRF address filter.
fn build_client(ignore_https: bool, dns: Option<(bool, bool)>, proxy: Option<reqwest::Proxy>) -> reqwest::Client {
  install_crypto_provider();
  let (block_metadata, block_private) = dns.unwrap_or((false, false));
  let mut builder = reqwest::Client::builder()
    .redirect(reqwest::redirect::Policy::none())
    .tls_info(true)
    .connector_layer(ConnectClockLayer)
    .dns_resolver(Arc::new(GuardedResolver {
      block_metadata,
      block_private,
    }));
  if ignore_https {
    builder = builder.danger_accept_invalid_certs(true);
  }
  if let Some(proxy) = proxy {
    builder = builder.proxy(proxy);
  }
  builder.build().unwrap_or_else(|e| {
    // A default client would follow redirects, and the engine drives
    // redirects itself — so the fallback keeps `Policy::none()` and the
    // failure is logged rather than swallowed into different behaviour.
    tracing::error!("failed to build the HTTP client ({e}); falling back to a default TLS posture");
    reqwest::Client::builder()
      .redirect(reqwest::redirect::Policy::none())
      .build()
      .unwrap_or_else(|_| reqwest::Client::new())
  })
}

/// Whether an error message denotes a connection reset (the only class
/// Playwright retries — `maxRetries`, ECONNRESET).
fn is_reset_message(message: &str) -> bool {
  let m = message.to_ascii_lowercase();
  m.contains("connection reset") || m.contains("econnreset")
}

/// Whether a transport error is a connection reset. reqwest does not
/// surface the errno directly, so the source chain is inspected for a
/// `ConnectionReset` io error or a reset message.
fn is_connection_reset(err: &reqwest::Error) -> bool {
  let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
  while let Some(e) = source {
    if let Some(io) = e.downcast_ref::<std::io::Error>()
      && io.kind() == std::io::ErrorKind::ConnectionReset
    {
      return true;
    }
    if is_reset_message(&e.to_string()) {
      return true;
    }
    source = e.source();
  }
  false
}

/// Exponential backoff for retry attempt `n` (1-based): 250ms, 500ms,
/// 1s, … — mirrors Playwright's `_sendRequestWithRetries` schedule.
fn retry_backoff(attempt: u32) -> Duration {
  Duration::from_millis(250u64.saturating_mul(2u64.saturating_pow(attempt.saturating_sub(1))))
}

/// The redirect budget for a request: `None` = never follow (`manual` /
/// `error`, or `follow` with an explicit cap of 0); `Some(n)` = follow up
/// to `n`; `follow` with no cap defaults to 20 (Playwright's default).
fn follow_budget(redirect: RedirectMode, max_redirects: Option<u32>) -> Option<u32> {
  match redirect {
    RedirectMode::Manual | RedirectMode::Error => None,
    RedirectMode::Follow => match max_redirects {
      Some(0) => None,
      Some(n) => Some(n),
      None => Some(20),
    },
  }
}

/// The `Cookie` header for one hop.
///
/// `credentials: omit` sends none. Otherwise it is assembled from the
/// jar, except on the first hop when the caller set one explicitly.
async fn hop_headers(
  cookies: Option<Cookies<'_>>,
  credentials: Credentials,
  headers: &Headers,
  request_url: &reqwest::Url,
  keep_explicit_cookie: bool,
) -> Result<Headers, FetchError> {
  let mut hop = headers.clone();
  if credentials == Credentials::Omit {
    hop.remove("cookie");
    return Ok(hop);
  }
  let Some(cookies) = cookies else { return Ok(hop) };
  if keep_explicit_cookie {
    return Ok(hop);
  }
  hop.remove("cookie");
  if let Some(value) = cookies.cookie_header(request_url).await? {
    hop.set("cookie", value);
  }
  Ok(hop)
}

/// One hop over the wire, retrying a connection reset up to
/// `max_retries`.
///
/// `stream` is a single-use body: it is moved into the first attempt, so
/// a reset cannot be re-tried once it has been taken (retries are
/// skipped rather than silently re-sending an empty body).
#[allow(clippy::too_many_arguments)]
async fn send_hop(
  client: &reqwest::Client,
  method: &reqwest::Method,
  request_url: &reqwest::Url,
  headers: &Headers,
  body: Option<&bytes::Bytes>,
  mut stream: Option<ByteStream>,
  deadline: tokio::time::Instant,
  max_retries: u32,
  timeout_message: &str,
) -> Result<(reqwest::Response, Timing), FetchError> {
  let mut attempt = 0u32;
  loop {
    let timeout_left = deadline
      .checked_duration_since(tokio::time::Instant::now())
      .filter(|d| !d.is_zero())
      .ok_or_else(|| FetchError::Timeout(timeout_message.to_string()))?;
    let mut builder = client
      .request(method.clone(), request_url.clone())
      .timeout(timeout_left);
    for (k, v) in headers.iter() {
      builder = builder.header(k, v);
    }
    let streamed = stream.is_some();
    if let Some(stream) = stream.take() {
      builder = builder.body(reqwest::Body::wrap_stream(stream));
    } else if let Some(bytes) = body {
      builder = builder.body(bytes.clone());
    }
    let start_time = std::time::SystemTime::now();
    let clock = HopClock::start();
    match HOP_CLOCK.scope(Arc::clone(&clock), builder.send()).await {
      Ok(response) => return Ok((response, clock.timing(start_time))),
      Err(e) if !streamed && attempt < max_retries && is_connection_reset(&e) => {
        attempt += 1;
        tokio::time::sleep(retry_backoff(attempt)).await;
      },
      Err(e) => return Err(FetchError::Network(format!("request to {request_url} failed: {e}"))),
    }
  }
}

/// Write a hop's `Set-Cookie`s back into the browser context.
///
/// Playwright falls back to per-cookie adds when the batch fails
/// (oversized values, or here: a context with no open page).
async fn persist_set_cookies(
  bridge: &Arc<dyn ContextBridge>,
  request_url: &reqwest::Url,
  response: &reqwest::Response,
) {
  let set_cookies = parse_set_cookie_headers(request_url, response.headers());
  if set_cookies.is_empty() {
    return;
  }
  let Err(batch_err) = bridge.add_cookies(set_cookies.clone()).await else {
    return;
  };
  tracing::warn!("context-bound request: batch addCookies failed ({batch_err}), retrying individually");
  for cookie in set_cookies {
    let name = cookie.name.clone();
    if let Err(e) = bridge.add_cookies(vec![cookie]).await {
      tracing::warn!("context-bound request: dropping Set-Cookie {name:?}: {e}");
    }
  }
}

/// A request body as the hops send it: buffered bytes every hop
/// replays, or a stream the first hop consumes.
fn request_payload(body: super::body::Body) -> Result<(Option<bytes::Bytes>, Option<ByteStream>), FetchError> {
  match body.into_request_payload() {
    RequestPayload::Empty => Ok((None, None)),
    RequestPayload::Bytes(bytes) => Ok((Some(bytes), None)),
    RequestPayload::Stream(stream) => Ok((None, Some(stream))),
    RequestPayload::Invalid => Err(FetchError::Body(
      "a response body cannot be sent as a request body".to_string(),
    )),
  }
}

/// Keep a hop's `Set-Cookie`s where the request's cookies live.
/// `credentials: omit` stores none in the pool's own jar.
async fn store_set_cookies(
  cookies: Option<Cookies<'_>>,
  credentials: Credentials,
  request_url: &reqwest::Url,
  response: &reqwest::Response,
) {
  match cookies {
    Some(Cookies::Bridge(bridge)) => persist_set_cookies(bridge, request_url, response).await,
    Some(Cookies::Jar(jar)) if credentials != Credentials::Omit => {
      jar.add(parse_set_cookie_headers(request_url, response.headers()));
    },
    _ => {},
  }
}

/// The `Authorization` value to send this hop again with, when it was a
/// `401` Basic challenge to a request that carried none: the answer for
/// the URL that challenged, asked once. The header then travels as any
/// other does, kept on a same-origin redirect and dropped on a
/// cross-origin one.
fn challenge_answer(
  challenge: Option<&super::model::ChallengeAnswer>,
  request_url: &reqwest::Url,
  sent: &Headers,
  response: &reqwest::Response,
) -> Option<String> {
  if response.status() != reqwest::StatusCode::UNAUTHORIZED || sent.contains("authorization") {
    return None;
  }
  let scheme = response
    .headers()
    .get(reqwest::header::WWW_AUTHENTICATE)
    .and_then(|value| value.to_str().ok())?;
  if !scheme.trim_start().starts_with("Basic") {
    return None;
  }
  challenge?.answer(request_url)
}

/// The absolute URL a 3xx points at, or `None` when it carries no
/// `Location` (HTTP-redirect fetch step 4: return the response as-is).
fn redirect_target(
  request_url: &reqwest::Url,
  response: &reqwest::Response,
) -> Result<Option<reqwest::Url>, FetchError> {
  let Some(location) = response
    .headers()
    .get(reqwest::header::LOCATION)
    .and_then(|v| v.to_str().ok())
  else {
    return Ok(None);
  };
  request_url.join(location).map(Some).map_err(|_| {
    FetchError::InvalidUrl(format!(
      "uri requested responds with an invalid redirect URL: {location}"
    ))
  })
}

/// Apply HTTP-redirect fetch's request rewrites for one hop: 301/302
/// POST and 303 non-GET/HEAD become body-less GETs, the `Cookie` header
/// is always re-derived, and `Authorization` is dropped on a
/// cross-origin hop (credentials are origin-scoped).
fn rewrite_for_redirect(
  status: u16,
  request_url: &reqwest::Url,
  next_url: &reqwest::Url,
  method: &mut reqwest::Method,
  body: &mut Option<bytes::Bytes>,
  headers: &mut Headers,
) {
  let rewrite_to_get = ((status == 301 || status == 302) && *method == reqwest::Method::POST)
    || (status == 303 && *method != reqwest::Method::GET && *method != reqwest::Method::HEAD);
  if rewrite_to_get {
    *method = reqwest::Method::GET;
    *body = None;
    for name in [
      "content-encoding",
      "content-language",
      "content-length",
      "content-location",
      "content-type",
    ] {
      headers.remove(name);
    }
  }
  headers.remove("cookie");
  if next_url.origin() != request_url.origin() {
    headers.remove("authorization");
  }
}

/// Send a fully-resolved [`Request`] and return the [`Response`].
///
/// `bridge` present ⇒ the context-bound path (cookies read from / written
/// back to the browser per hop). Absent ⇒ the standalone path (the pool's
/// own jar carries cookies).
///
/// # Errors
///
/// Returns a [`FetchError`] for a transport failure, an SSRF-guard
/// denial, a redirect-budget overrun, a `redirect: error` 3xx, or a
/// timeout.
pub async fn send(
  pool: &ClientPool,
  bridge: Option<&Arc<dyn ContextBridge>>,
  req: Request,
) -> Result<Response, FetchError> {
  let Request {
    mut method,
    url,
    mut headers,
    body,
    redirect,
    credentials,
    max_redirects,
    max_retries,
    timeout,
    ignore_https_errors,
    net_guard,
    challenge,
  } = req;

  let method_str = method.to_string();
  let resolved_url = url.to_string();
  // A buffered body is replayed on every hop; a streamed one is moved
  // into the first hop and cannot be replayed, so a redirect that would
  // need to re-send it is a network error (WHATWG: a request whose body
  // is a `ReadableStream` cannot be redirected).
  let (mut body, mut pending_stream) = request_payload(body)?;
  let body_is_streamed = pending_stream.is_some();

  let guard = net_guard.as_ref().filter(|g| g.is_active());
  if let Some(g) = guard {
    preflight(&resolved_url, g).map_err(FetchError::from)?;
  }
  let client = pool.client(ignore_https_errors, guard)?;
  let cookies = Cookies::of(bridge, pool);

  let explicit_cookie_header = headers.contains("cookie");
  let mut remaining = follow_budget(redirect, max_redirects);
  let deadline = tokio::time::Instant::now() + timeout;
  let mut request_url = url;
  let mut first_hop = true;
  let mut hops_followed = 0u32;

  let (response, timing) = 'redirects: loop {
    if let Some(g) = guard {
      check_url(&request_url, g).map_err(FetchError::from)?;
    }

    let hop = hop_headers(
      cookies,
      credentials,
      &headers,
      &request_url,
      first_hop && explicit_cookie_header,
    )
    .await?;

    let (response, timing) = send_hop(
      &client,
      &method,
      &request_url,
      &hop,
      body.as_ref(),
      pending_stream.take(),
      deadline,
      max_retries,
      &format!("{method_str} {resolved_url} timed out"),
    )
    .await?;

    store_set_cookies(cookies, credentials, &request_url, &response).await;

    let status = response.status().as_u16();
    if matches!(status, 301 | 302 | 303 | 307 | 308)
      && let Some(budget) = remaining
    {
      if budget == 0 {
        return Err(FetchError::TooManyRedirects(
          follow_budget(redirect, max_redirects).unwrap_or(0),
        ));
      }
      // HTTP-redirect fetch step 4: no Location = return the response.
      let Some(next_url) = redirect_target(&request_url, &response)? else {
        break 'redirects (response, timing);
      };
      // A streamed body was consumed by the hop just sent. Following the
      // redirect would re-send the request with NO body, which the
      // server would silently accept as an empty payload — so refuse
      // instead. 303 is exempt: it rewrites to a body-less GET anyway.
      if body_is_streamed && status != 303 {
        return Err(FetchError::RedirectRefused(format!(
          "{method_str} {resolved_url}: cannot follow a redirect for a request with a streaming body"
        )));
      }
      rewrite_for_redirect(status, &request_url, &next_url, &mut method, &mut body, &mut headers);
      request_url = next_url;
      remaining = Some(budget - 1);
      first_hop = false;
      hops_followed += 1;
      continue;
    }

    // A streamed body is gone and cannot be sent again.
    if !body_is_streamed
      && let Some(authorization) = challenge_answer(challenge.as_ref(), &request_url, &hop, &response)
    {
      headers.set("authorization", authorization);
      continue;
    }

    break 'redirects (response, timing);
  };

  if redirect == RedirectMode::Error && response.status().is_redirection() {
    return Err(FetchError::RedirectRefused(format!(
      "{method_str} {resolved_url}: unexpected redirect (redirect: \"error\")"
    )));
  }
  Ok(into_response(response, &request_url, redirect, hops_followed, timing))
}

/// Turn the final reqwest response into the typed [`Response`], applying
/// the WHATWG response-type filter (`manual` + 3xx = opaque redirect).
fn into_response(
  response: reqwest::Response,
  request_url: &reqwest::Url,
  redirect: RedirectMode,
  hops_followed: u32,
  timing: Timing,
) -> Response {
  let status = response.status().as_u16();
  let status_text = response.status().canonical_reason().unwrap_or("Unknown").to_string();
  let server_addr = response.remote_addr().map(|addr| RemoteAddr {
    ip_address: addr.ip().to_string(),
    port: addr.port(),
  });
  let headers: Headers = response
    .headers()
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
    .collect::<Vec<_>>()
    .into();
  let unfollowed_redirect = redirect == RedirectMode::Manual && response.status().is_redirection();
  let peer_certificate = response
    .extensions()
    .get::<reqwest::tls::TlsInfo>()
    .and_then(reqwest::tls::TlsInfo::peer_certificate)
    .map(<[u8]>::to_vec);
  Response {
    status,
    status_text,
    url: request_url.to_string(),
    headers,
    body: super::body::Body::from_response(response),
    redirected: hops_followed > 0,
    unfollowed_redirect,
    server_addr,
    type_: ResponseType::Basic,
    timing,
    peer_certificate,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn reset_message_detection() {
    assert!(is_reset_message(
      "error sending request: Connection reset by peer (os error 54)"
    ));
    assert!(is_reset_message("ECONNRESET"));
    assert!(!is_reset_message("connection closed before message completed"));
    assert!(!is_reset_message("404 Not Found"));
  }

  #[test]
  fn retry_backoff_is_exponential() {
    assert_eq!(retry_backoff(1), Duration::from_millis(250));
    assert_eq!(retry_backoff(2), Duration::from_millis(500));
    assert_eq!(retry_backoff(3), Duration::from_secs(1));
  }

  #[test]
  fn follow_budget_maps_modes() {
    assert_eq!(follow_budget(RedirectMode::Follow, None), Some(20));
    assert_eq!(follow_budget(RedirectMode::Follow, Some(0)), None);
    assert_eq!(follow_budget(RedirectMode::Follow, Some(3)), Some(3));
    assert_eq!(follow_budget(RedirectMode::Manual, None), None);
    assert_eq!(follow_budget(RedirectMode::Error, Some(5)), None);
  }
}
