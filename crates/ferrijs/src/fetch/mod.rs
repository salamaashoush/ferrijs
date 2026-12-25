//! `fetch`, `Headers`, `Request` and `Response`, after the Fetch Standard and as
//! Node has them. They are a surface over the `ferrijs-fetch` engine, reached through
//! a [`FetchBackend`] the host chooses: one HTTP stack, and one place where the net
//! policy applies.
//!
//! A body is on its connection until it is read. `Response.body` pulls it from there
//! a chunk at a time, `text()` and the others read it to its end, and `clone()` has
//! two readers of one connection. Everything that takes a body takes it through
//! [`body_init`], and `Headers` is a view of the list the engine sends, so neither
//! can differ between a script and the host.
//!
//! A host makes and reads these objects through [`crate::web`].
//!
//! Net policy: `fetch` hands the realm's container to the engine as the
//! request's [`NetGuard`], which checks the initial URL and every
//! redirect hop against it. The container only ever narrows, so a check
//! made later in the request is never looser than one made at the call.
//! A refusal is thrown as the `PermissionDeniedError` it is.

pub mod backend;
pub mod body_init;
mod headers;
mod members;
mod message;
pub mod multipart;
mod request;
mod response;
pub mod streams;
mod websocket;

pub use backend::{Client, FetchBackend, FetchFuture, FetchRequest};
/// The engine underneath, for a host implementing its own backend.
pub use ferrijs_fetch as engine;

use std::sync::Arc;

use ferrijs_fetch::{Credentials, NetGuard, RedirectMode};
use ferrijs_std::abort::AbortSignal;
use rquickjs::class::JsClass;
use rquickjs::function::Opt;
use rquickjs::object::Property;
use rquickjs::promise::Promised;
use rquickjs::{Class, Ctx, IntoJs, Result, Value};

use crate::host;

pub(crate) use self::headers::{HeadersJs, combined, list_of};
use self::message::settled;
pub(crate) use self::message::{Body, Taken};
pub(crate) use self::request::FetchRequestJs;
pub(crate) use self::response::{FetchResponseJs, Init, Parts, json_bytes, redirect_status};

/// That the classes are complete in this realm.
struct Ready;

/// Complete the classes, so that there can be objects of them. They need not be on
/// `globalThis` for that.
pub(crate) fn ready(ctx: &Ctx<'_>) -> Result<()> {
  if host::with(ctx, |_: &mut Ready| ()).is_some() {
    return Ok(());
  }
  host::set(ctx, Ready);
  headers::define(ctx)?;
  response::define(ctx)?;
  request::define(ctx)
}

/// The constructor of one of the classes.
pub(crate) fn constructor<'js, C: JsClass<'js>>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  ready(ctx)?;
  match Class::<C>::prototype(ctx)? {
    Some(prototype) => prototype.get("constructor"),
    None => Ok(Value::new_undefined(ctx.clone())),
  }
}

/// Put `Headers`, `Request` and `Response` on `globalThis`, without `fetch`: for a host
/// whose scripts answer requests and may not send any.
///
/// # Errors
///
/// Propagates the class definitions.
pub fn define_classes(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();
  let put = |name, class| globals.prop(name, Property::from(class).writable().configurable());
  put("Headers", constructor::<HeadersJs>(ctx)?)?;
  put("Request", constructor::<FetchRequestJs<'_>>(ctx)?)?;
  put("Response", constructor::<FetchResponseJs<'_>>(ctx)?)
}

/// Install only the WHATWG `Headers` class on `globalThis`, without installing
/// `fetch`, `Request`, or `Response` (useful for hosts like mock servers that
/// disable outbound `fetch` while still speaking standard `Headers`).
///
/// # Errors
///
/// Propagates the class definition.
pub fn install_headers(ctx: &Ctx<'_>) -> Result<()> {
  let headers = Property::from(constructor::<HeadersJs>(ctx)?);
  ctx.globals().prop("Headers", headers.writable().configurable())
}

/// Install `globalThis.fetch` over `backend`, with the classes it speaks, and
/// `WebSocket`, which connects through it as well. A realm's `net` grant applies to every request it sends.
///
/// # Errors
///
/// Propagates the global writes.
pub fn install(ctx: &Ctx<'_>, backend: Arc<dyn FetchBackend>) -> Result<()> {
  define_classes(ctx)?;
  let f = function(ctx, Arc::clone(&backend))?;
  ctx.globals().set("fetch", f)?;
  ferrijs_std::web::websocket::install(ctx, std::rc::Rc::new(websocket::Through(backend)))
}

/// Register `fetch`, `Headers`, `Request`, `Response` and `WebSocket` behind lazy global
/// accessors so a realm that never touches Fetch skips constructing the three
/// class prototypes and closure at startup.
///
/// # Errors
///
/// Propagates the accessor definitions.
pub fn install_lazy(ctx: &Ctx<'_>, backend: Arc<dyn FetchBackend>) -> Result<()> {
  let names = ["fetch", "Headers", "Request", "Response", "WebSocket"];
  ferrijs_std::lazy::define_platform(ctx, &names, move |ctx| install(ctx, backend))
}

/// A `fetch` function over `backend`, not installed anywhere: for a
/// host handing a caller an attenuated capability rather than the
/// global.
///
/// # Errors
///
/// Propagates the function creation.
pub fn function<'js>(ctx: &Ctx<'js>, backend: Arc<dyn FetchBackend>) -> Result<rquickjs::Function<'js>> {
  // Forward into a generic fn so `Ctx`/`Value`/return share one `'js`
  // (an inline closure gives each arg its own lifetime and the returned
  // promise Value cannot be proven to outlive them).
  rquickjs::Function::new(ctx.clone(), move |ctx, input, init| {
    do_fetch(ctx, input, init, backend.clone())
  })
}

/// The realm's `fetch` as an [`crate::Extension`], over `backend`.
pub struct FetchExtension {
  backend: Arc<dyn FetchBackend>,
}

impl FetchExtension {
  #[must_use]
  pub fn new(backend: Arc<dyn FetchBackend>) -> Self {
    Self { backend }
  }
}

impl Default for FetchExtension {
  fn default() -> Self {
    Self::new(Arc::new(Client::new()))
  }
}

impl crate::extension::Extension for FetchExtension {
  fn name(&self) -> &'static str {
    "fetch"
  }

  fn install(&self, ctx: &Ctx<'_>) -> Result<()> {
    install(ctx, Arc::clone(&self.backend))
  }
}

fn do_fetch<'js>(
  ctx: Ctx<'js>,
  input: Value<'js>,
  init: Opt<Value<'js>>,
  backend: Arc<dyn FetchBackend>,
) -> Result<Value<'js>> {
  let answer = send(&ctx, &input, init.0, backend).and_then(|answer| answer.into_js(&ctx));
  match answer {
    Ok(answer) => Ok(answer),
    Err(error) => settled(&ctx, Err(error)),
  }
}

type Answer<'js, F> = Result<Promised<F>>;

fn send<'js>(
  ctx: &Ctx<'js>,
  input: &Value<'js>,
  init: Option<Value<'js>>,
  backend: Arc<dyn FetchBackend>,
) -> Answer<'js, impl Future<Output = Result<FetchResponseJs<'js>>> + use<'js>> {
  // An address that is none by itself is the backend's to refuse, or to put after
  // the one it has for its base.
  let resolve = |_: &Ctx<'js>, given: &str| Ok(url::Url::parse(given).map_or_else(|_| given.to_owned(), Into::into));
  let mut request = FetchRequestJs::made(ctx, input, init, resolve)?;
  if let Some(signal) = &request.signal
    && signal.borrow().aborted()
  {
    return Err(reason_of(ctx, signal));
  }
  let body = match request.body.take(ctx)? {
    Taken::Bytes(bytes) if bytes.is_empty() => ferrijs_fetch::Body::empty(),
    Taken::Bytes(bytes) => ferrijs_fetch::Body::from_bytes(bytes),
    // Pumped onto the socket a chunk at a time, so it need not fit in memory. Only
    // this thread may read the stream, so the pump is made here.
    Taken::Stream(stream) => ferrijs_fetch::Body::from_stream(streams::to_byte_stream(ctx, &stream)?),
    Taken::Net(net) => {
      let stream = streams::from_net(ctx, net)?;
      ferrijs_fetch::Body::from_stream(streams::to_byte_stream(ctx, &stream)?)
    },
  };
  let net_guard = guard(ctx, &*backend);
  let wire = FetchRequest {
    headers: request.headers.take().into_pairs(),
    body,
    // "manual" answers with the 3xx itself, readable, as Node, Deno and Bun do. A
    // browser hides it because a page must not read what another origin answers;
    // here is no such origin.
    redirect: match request.redirect() {
      "manual" => RedirectMode::Manual,
      "error" => RedirectMode::Error,
      _ => RedirectMode::Follow,
    },
    credentials: match request.credentials() {
      "omit" => Credentials::Omit,
      "include" => Credentials::Include,
      _ => Credentials::SameOrigin,
    },
    url: request.url,
    method: request.method,
    net_guard,
    timeout: None,
  };
  let signal = request.signal;
  let ctx = ctx.clone();
  Ok(Promised::from(async move {
    let answer = backend.fetch(wire);
    let answer = match &signal {
      None => answer.await,
      Some(signal) => {
        let mut heard = signal.borrow_mut().subscribe();
        tokio::select! {
          answer = answer => answer,
          // It ends without having aborted only with the signal, which is held here.
          Ok(_) = heard.wait_for(|aborted| *aborted) => return Err(reason_of(&ctx, signal)),
        }
      },
    };
    answer
      .map(FetchResponseJs::answered)
      .map_err(|error| fetch_failure(&ctx, error))
  }))
}

/// The realm's container with whatever the backend adds, taken inside the call so that
/// the backend sees the caller's context. The metadata endpoints of the clouds are closed
/// to a script whatever it was granted; loopback is not, for the servers of one's own.
fn guard(ctx: &Ctx<'_>, backend: &dyn FetchBackend) -> Option<NetGuard> {
  ferrijs_std::permissions::container(ctx).map(|container| NetGuard {
    policy: Some(backend.net_policy(ctx, container)),
    block_metadata: true,
    block_private: false,
  })
}

/// The reason a signal aborted for, thrown.
fn reason_of<'js>(ctx: &Ctx<'js>, signal: &Class<'js, AbortSignal<'js>>) -> rquickjs::Error {
  let reason = signal.borrow().reason();
  ctx.throw(reason.unwrap_or_else(|| Value::new_undefined(ctx.clone())))
}

/// The realm's own `DOMException` named `AbortError`. Not
/// `Exception::throw_dom`, which builds the engine's intrinsic one, and
/// the realm is made without it.
fn abort_error(ctx: &Ctx<'_>, message: String) -> rquickjs::Error {
  use ferrijs_std::exceptions::{DOMException, DOMExceptionName};
  match DOMException::new_with_name(ctx, DOMExceptionName::AbortError, message).and_then(|e| e.into_js(ctx)) {
    Ok(error) => ctx.throw(error),
    Err(error) => error,
  }
}

/// An engine failure on its way to JS: a permission refusal stays the
/// `PermissionDeniedError` it is, an abort is an `AbortError`, and
/// anything else is the WHATWG `TypeError`.
fn fetch_failure(ctx: &Ctx<'_>, error: ferrijs_fetch::FetchError) -> rquickjs::Error {
  match error {
    ferrijs_fetch::FetchError::Denied(denied) => ferrijs_std::permissions::throw_denied(ctx, &denied),
    ferrijs_fetch::FetchError::Abort(reason) => abort_error(ctx, reason),
    other => crate::value::type_error(ctx, other.to_string()),
  }
}
