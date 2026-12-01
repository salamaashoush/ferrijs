//! A spec-faithful WHATWG Fetch model and the single send engine over
//! reqwest. A JS `fetch` global and a host's own HTTP client API both
//! marshal into the same `Request`, go through the same `send` path,
//! and read back the same `Response` — there is no second code path.
//!
//! Disable default features (`default-features = false`) to pull only the
//! pure [`headers`] and [`multipart`] modules without `reqwest` or any HTTP
//! transport stack.
//!
//! Layout:
//! - [`headers`] — the WHATWG header list (always available).
//! - [`multipart`] — `multipart/form-data` serialization and parsing (always available).
//! - `body` (`client`) — request/response body (`Empty` / `Bytes` / stream).
//! - `model` (`client`) — `Request` / `Response` + enums and `RemoteAddr`.
//! - `error` (`client`) — the typed `FetchError`.
//! - `engine` (`client`) — the type-erased client pool and manual-redirect send loop.
//! - `net_guard` (`client`) — SSRF policy (allow-list, metadata/private blocking).
//! - `cookie` (`client`) — RFC 6265 parsing/matching, and the standalone jar.
//! - `proxy` (`client`) — the HTTP or SOCKS proxy a pool's requests leave through.
//! - `bridge` (`client`) — two-way cookie/defaults bridge to a host-owned jar.

#[cfg(feature = "client")]
pub mod body;
#[cfg(feature = "client")]
pub mod bridge;
#[cfg(feature = "client")]
pub mod cookie;
#[cfg(feature = "client")]
pub mod engine;
#[cfg(feature = "client")]
pub mod error;
pub mod headers;
#[cfg(feature = "client")]
pub mod model;
pub mod multipart;
#[cfg(feature = "client")]
pub mod net_guard;
#[cfg(feature = "client")]
pub mod proxy;

#[cfg(feature = "client")]
pub use body::{Body, ByteStream, channel_stream};
#[cfg(feature = "client")]
pub use bridge::{BridgeFuture, ContextBridge, ContextDefaults};
#[cfg(feature = "client")]
pub use cookie::{Cookie, CookieJar, SameSite};
#[cfg(feature = "client")]
pub use engine::{ClientPool, send};
#[cfg(feature = "client")]
pub use error::FetchError;
pub use headers::Headers;
#[cfg(feature = "client")]
pub use model::{ChallengeAnswer, Credentials, RedirectMode, RemoteAddr, Request, Response, ResponseType, Timing};
pub use multipart::{
  MultipartField, MultipartValue, multipart_boundary, multipart_boundary_of, parse_multipart, serialize_multipart,
};
#[cfg(feature = "client")]
pub use net_guard::{GuardError, NetGuard, NetPolicy, check_url, preflight};
#[cfg(feature = "client")]
pub use proxy::Proxy;
/// The transport crate, for a host that needs its `Url` / `Method`.
#[cfg(feature = "client")]
pub use reqwest;
