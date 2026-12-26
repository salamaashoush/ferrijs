//! `node:http2`, without the protocol.
//!
//! An HTTP client loads it beside `node:http` and reads its constants, whichever of
//! the two it goes on to use. What would speak HTTP/2 is refused with
//! `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, and `node:tls` does not offer the protocol
//! to a server where the client would also speak HTTP/1.1.

use rquickjs::function::Constructor;
use rquickjs::{Ctx, Object, Result};

use super::bundled::bundled_module;
use super::unavailable;
use crate::utils::native::{Native, class, methods};

const NUMBERS: &[(&str, i64)] = &[
  ("NGHTTP2_ERR_FRAME_SIZE_ERROR", -522),
  ("NGHTTP2_SESSION_SERVER", 0),
  ("NGHTTP2_SESSION_CLIENT", 1),
  ("NGHTTP2_STREAM_STATE_IDLE", 1),
  ("NGHTTP2_STREAM_STATE_OPEN", 2),
  ("NGHTTP2_STREAM_STATE_RESERVED_LOCAL", 3),
  ("NGHTTP2_STREAM_STATE_RESERVED_REMOTE", 4),
  ("NGHTTP2_STREAM_STATE_HALF_CLOSED_LOCAL", 5),
  ("NGHTTP2_STREAM_STATE_HALF_CLOSED_REMOTE", 6),
  ("NGHTTP2_STREAM_STATE_CLOSED", 7),
  ("NGHTTP2_FLAG_NONE", 0),
  ("NGHTTP2_FLAG_END_STREAM", 1),
  ("NGHTTP2_FLAG_END_HEADERS", 4),
  ("NGHTTP2_FLAG_ACK", 1),
  ("NGHTTP2_FLAG_PADDED", 8),
  ("NGHTTP2_FLAG_PRIORITY", 32),
  ("DEFAULT_SETTINGS_HEADER_TABLE_SIZE", 4096),
  ("DEFAULT_SETTINGS_ENABLE_PUSH", 1),
  ("DEFAULT_SETTINGS_MAX_CONCURRENT_STREAMS", 4_294_967_295),
  ("DEFAULT_SETTINGS_INITIAL_WINDOW_SIZE", 4_194_304),
  ("DEFAULT_SETTINGS_MAX_FRAME_SIZE", 16_384),
  ("DEFAULT_SETTINGS_MAX_HEADER_LIST_SIZE", 65_535),
  ("DEFAULT_SETTINGS_ENABLE_CONNECT_PROTOCOL", 0),
  ("MAX_MAX_FRAME_SIZE", 16_777_215),
  ("MIN_MAX_FRAME_SIZE", 16_384),
  ("MAX_INITIAL_WINDOW_SIZE", 2_147_483_647),
  ("NGHTTP2_SETTINGS_HEADER_TABLE_SIZE", 1),
  ("NGHTTP2_SETTINGS_ENABLE_PUSH", 2),
  ("NGHTTP2_SETTINGS_MAX_CONCURRENT_STREAMS", 3),
  ("NGHTTP2_SETTINGS_INITIAL_WINDOW_SIZE", 4),
  ("NGHTTP2_SETTINGS_MAX_FRAME_SIZE", 5),
  ("NGHTTP2_SETTINGS_MAX_HEADER_LIST_SIZE", 6),
  ("NGHTTP2_SETTINGS_ENABLE_CONNECT_PROTOCOL", 8),
  ("PADDING_STRATEGY_NONE", 0),
  ("PADDING_STRATEGY_ALIGNED", 1),
  ("PADDING_STRATEGY_MAX", 2),
  ("PADDING_STRATEGY_CALLBACK", 1),
  ("NGHTTP2_NO_ERROR", 0),
  ("NGHTTP2_PROTOCOL_ERROR", 1),
  ("NGHTTP2_INTERNAL_ERROR", 2),
  ("NGHTTP2_FLOW_CONTROL_ERROR", 3),
  ("NGHTTP2_SETTINGS_TIMEOUT", 4),
  ("NGHTTP2_STREAM_CLOSED", 5),
  ("NGHTTP2_FRAME_SIZE_ERROR", 6),
  ("NGHTTP2_REFUSED_STREAM", 7),
  ("NGHTTP2_CANCEL", 8),
  ("NGHTTP2_COMPRESSION_ERROR", 9),
  ("NGHTTP2_CONNECT_ERROR", 10),
  ("NGHTTP2_ENHANCE_YOUR_CALM", 11),
  ("NGHTTP2_INADEQUATE_SECURITY", 12),
  ("NGHTTP2_HTTP_1_1_REQUIRED", 13),
  ("NGHTTP2_DEFAULT_WEIGHT", 16),
];

/// After `HTTP2_HEADER_`. The value is the name in small letters, with dashes, and
/// after a colon for the first of them.
const HEADERS: &[&str] = &[
  "STATUS",
  "METHOD",
  "AUTHORITY",
  "SCHEME",
  "PATH",
  "PROTOCOL",
  "ACCEPT_ENCODING",
  "ACCEPT_LANGUAGE",
  "ACCEPT_RANGES",
  "ACCEPT",
  "ACCESS_CONTROL_ALLOW_CREDENTIALS",
  "ACCESS_CONTROL_ALLOW_HEADERS",
  "ACCESS_CONTROL_ALLOW_METHODS",
  "ACCESS_CONTROL_ALLOW_ORIGIN",
  "ACCESS_CONTROL_EXPOSE_HEADERS",
  "ACCESS_CONTROL_REQUEST_HEADERS",
  "ACCESS_CONTROL_REQUEST_METHOD",
  "AGE",
  "AUTHORIZATION",
  "CACHE_CONTROL",
  "CONNECTION",
  "CONTENT_DISPOSITION",
  "CONTENT_ENCODING",
  "CONTENT_LENGTH",
  "CONTENT_TYPE",
  "COOKIE",
  "DATE",
  "ETAG",
  "FORWARDED",
  "HOST",
  "IF_MODIFIED_SINCE",
  "IF_NONE_MATCH",
  "IF_RANGE",
  "LAST_MODIFIED",
  "LINK",
  "LOCATION",
  "RANGE",
  "REFERER",
  "SERVER",
  "SET_COOKIE",
  "STRICT_TRANSPORT_SECURITY",
  "TRANSFER_ENCODING",
  "TE",
  "UPGRADE_INSECURE_REQUESTS",
  "UPGRADE",
  "USER_AGENT",
  "VARY",
  "X_CONTENT_TYPE_OPTIONS",
  "X_FRAME_OPTIONS",
  "KEEP_ALIVE",
  "PROXY_CONNECTION",
  "X_XSS_PROTECTION",
  "ALT_SVC",
  "CONTENT_SECURITY_POLICY",
  "EARLY_DATA",
  "EXPECT_CT",
  "ORIGIN",
  "PURPOSE",
  "TIMING_ALLOW_ORIGIN",
  "X_FORWARDED_FOR",
  "PRIORITY",
  "ACCEPT_CHARSET",
  "ACCESS_CONTROL_MAX_AGE",
  "ALLOW",
  "CONTENT_LANGUAGE",
  "CONTENT_LOCATION",
  "CONTENT_MD5",
  "CONTENT_RANGE",
  "DNT",
  "EXPECT",
  "EXPIRES",
  "FROM",
  "IF_MATCH",
  "IF_UNMODIFIED_SINCE",
  "MAX_FORWARDS",
  "PREFER",
  "PROXY_AUTHENTICATE",
  "PROXY_AUTHORIZATION",
  "REFRESH",
  "RETRY_AFTER",
  "TRAILER",
  "TK",
  "VIA",
  "WARNING",
  "WWW_AUTHENTICATE",
  "HTTP2_SETTINGS",
];
const PSEUDO_HEADERS: usize = 6;

/// After `HTTP2_METHOD_`. The value is the name with dashes.
const METHODS: &[&str] = &[
  "ACL",
  "BASELINE_CONTROL",
  "BIND",
  "CHECKIN",
  "CHECKOUT",
  "CONNECT",
  "COPY",
  "DELETE",
  "GET",
  "HEAD",
  "LABEL",
  "LINK",
  "LOCK",
  "MERGE",
  "MKACTIVITY",
  "MKCALENDAR",
  "MKCOL",
  "MKREDIRECTREF",
  "MKWORKSPACE",
  "MOVE",
  "OPTIONS",
  "ORDERPATCH",
  "PATCH",
  "POST",
  "PRI",
  "PROPFIND",
  "PROPPATCH",
  "PUT",
  "REBIND",
  "REPORT",
  "SEARCH",
  "TRACE",
  "UNBIND",
  "UNCHECKOUT",
  "UNLINK",
  "UNLOCK",
  "UPDATE",
  "UPDATEREDIRECTREF",
  "VERSION_CONTROL",
];

/// After `HTTP_STATUS_`.
const STATUSES: &[(&str, i32)] = &[
  ("CONTINUE", 100),
  ("SWITCHING_PROTOCOLS", 101),
  ("PROCESSING", 102),
  ("EARLY_HINTS", 103),
  ("OK", 200),
  ("CREATED", 201),
  ("ACCEPTED", 202),
  ("NON_AUTHORITATIVE_INFORMATION", 203),
  ("NO_CONTENT", 204),
  ("RESET_CONTENT", 205),
  ("PARTIAL_CONTENT", 206),
  ("MULTI_STATUS", 207),
  ("ALREADY_REPORTED", 208),
  ("IM_USED", 226),
  ("MULTIPLE_CHOICES", 300),
  ("MOVED_PERMANENTLY", 301),
  ("FOUND", 302),
  ("SEE_OTHER", 303),
  ("NOT_MODIFIED", 304),
  ("USE_PROXY", 305),
  ("TEMPORARY_REDIRECT", 307),
  ("PERMANENT_REDIRECT", 308),
  ("BAD_REQUEST", 400),
  ("UNAUTHORIZED", 401),
  ("PAYMENT_REQUIRED", 402),
  ("FORBIDDEN", 403),
  ("NOT_FOUND", 404),
  ("METHOD_NOT_ALLOWED", 405),
  ("NOT_ACCEPTABLE", 406),
  ("PROXY_AUTHENTICATION_REQUIRED", 407),
  ("REQUEST_TIMEOUT", 408),
  ("CONFLICT", 409),
  ("GONE", 410),
  ("LENGTH_REQUIRED", 411),
  ("PRECONDITION_FAILED", 412),
  ("PAYLOAD_TOO_LARGE", 413),
  ("URI_TOO_LONG", 414),
  ("UNSUPPORTED_MEDIA_TYPE", 415),
  ("RANGE_NOT_SATISFIABLE", 416),
  ("EXPECTATION_FAILED", 417),
  ("TEAPOT", 418),
  ("MISDIRECTED_REQUEST", 421),
  ("UNPROCESSABLE_ENTITY", 422),
  ("LOCKED", 423),
  ("FAILED_DEPENDENCY", 424),
  ("TOO_EARLY", 425),
  ("UPGRADE_REQUIRED", 426),
  ("PRECONDITION_REQUIRED", 428),
  ("TOO_MANY_REQUESTS", 429),
  ("REQUEST_HEADER_FIELDS_TOO_LARGE", 431),
  ("UNAVAILABLE_FOR_LEGAL_REASONS", 451),
  ("INTERNAL_SERVER_ERROR", 500),
  ("NOT_IMPLEMENTED", 501),
  ("BAD_GATEWAY", 502),
  ("SERVICE_UNAVAILABLE", 503),
  ("GATEWAY_TIMEOUT", 504),
  ("HTTP_VERSION_NOT_SUPPORTED", 505),
  ("VARIANT_ALSO_NEGOTIATES", 506),
  ("INSUFFICIENT_STORAGE", 507),
  ("LOOP_DETECTED", 508),
  ("BANDWIDTH_LIMIT_EXCEEDED", 509),
  ("NOT_EXTENDED", 510),
  ("NETWORK_AUTHENTICATION_REQUIRED", 511),
];

const MEMBERS: &[(&str, i32, Native)] = &[
  ("connect", 3, |call| Err(unavailable(call.ctx(), "http2.connect"))),
  ("createServer", 2, |call| {
    Err(unavailable(call.ctx(), "http2.createServer"))
  }),
  ("createSecureServer", 2, |call| {
    Err(unavailable(call.ctx(), "http2.createSecureServer"))
  }),
  ("getDefaultSettings", 0, |call| {
    let settings = Object::new(call.ctx().clone())?;
    settings.set("headerTableSize", 4096)?;
    settings.set("enablePush", true)?;
    settings.set("initialWindowSize", 4_194_304)?;
    settings.set("maxFrameSize", 16_384)?;
    settings.set("maxConcurrentStreams", f64::from(u32::MAX))?;
    settings.set("maxHeaderSize", 65_535)?;
    settings.set("maxHeaderListSize", 65_535)?;
    settings.set("enableConnectProtocol", false)?;
    call.answer(settings)
  }),
];

fn constants<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let constants = Object::new(ctx.clone())?;
  for (name, value) in NUMBERS {
    constants.set(*name, *value)?;
  }
  for (at, name) in HEADERS.iter().enumerate() {
    let colon = if at < PSEUDO_HEADERS { ":" } else { "" };
    let value = name.to_ascii_lowercase().replace('_', "-");
    constants.set(format!("HTTP2_HEADER_{name}"), format!("{colon}{value}"))?;
  }
  for name in METHODS {
    constants.set(format!("HTTP2_METHOD_{name}"), name.replace('_', "-"))?;
  }
  for (name, value) in STATUSES {
    constants.set(format!("HTTP_STATUS_{name}"), *value)?;
  }
  Ok(constants)
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let exports = Object::new(ctx.clone())?;
  methods(&exports, true, MEMBERS)?;
  exports.set("constants", constants(ctx)?)?;
  let symbol: Constructor<'js> = ctx.globals().get("Symbol")?;
  let sensitive: rquickjs::Value<'js> = symbol.call(("sensitiveHeaders",))?;
  exports.set("sensitiveHeaders", sensitive)?;
  // Servers ask whether a request is one of these before they read it.
  for (name, length) in [("Http2ServerRequest", 4), ("Http2ServerResponse", 2)] {
    let made = class(ctx, name, length, &Object::new(ctx.clone())?, &[], |call| {
      Err(unavailable(call.ctx(), "http2"))
    })?;
    exports.set(name, made)?;
  }
  Ok(exports)
}

bundled_module!(
  /// `import http2 from 'node:http2'`.
  Http2Module,
  build,
  [
    "connect",
    "createServer",
    "createSecureServer",
    "getDefaultSettings",
    "constants",
    "sensitiveHeaders",
    "Http2ServerRequest",
    "Http2ServerResponse"
  ]
);
