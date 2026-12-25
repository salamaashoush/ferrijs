//! `node:url` and the global `URL` and `URLSearchParams`.

mod file;
mod legacy;
pub mod url_class;
pub mod url_search_params;

use rquickjs::convert::Coerced;
use rquickjs::function::{Func, Opt};
use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Class, Ctx, Object, Result, Value};
use url::{Url, quirks};

use self::url_class::URL;
use crate::utils::native::{Call, methods};

/// Returns whether the given scheme is a [special scheme](https://url.spec.whatwg.org/#special-scheme).
#[must_use]
pub fn is_special_scheme(scheme: &str) -> bool {
  matches!(scheme, "http" | "https" | "ftp" | "ws" | "wss" | "file")
}

#[must_use]
pub fn domain_to_unicode(domain: &str) -> String {
  quirks::domain_to_unicode(domain)
}

#[must_use]
pub fn domain_to_ascii(domain: &str) -> String {
  quirks::domain_to_ascii(domain)
}

/// `url.format(url, options)`, of either kind of URL.
fn format<'js>(ctx: Ctx<'js>, url: Value<'js>, options: Opt<Value<'js>>) -> Result<String> {
  let Some(standard) = crate::utils::instance::instance::<URL<'js>>(&url) else {
    return legacy::format(&ctx, &url);
  };
  let options = match &options.0 {
    Some(options) if crate::node::check::truthy(options)? => {
      Some(crate::node::check::object(&ctx, options, "options")?)
    },
    _ => None,
  };
  url_format(&standard, options.as_ref())
}

fn url_format<'js>(url: &Class<'js, URL<'js>>, options: Option<&Object<'js>>) -> Result<String> {
  let is = |name: &str, default: bool| -> Result<bool> {
    let value: Option<Value<'js>> = options.map(|options| options.get(name)).transpose()?;
    match value.filter(|value| !value.is_undefined() && !value.is_null()) {
      Some(value) => crate::node::check::truthy(&value),
      None => Ok(default),
    }
  };
  let (unicode, auth) = (is("unicode", false)?, is("auth", true)?);
  let (fragment, search) = (is("fragment", true)?, is("search", true)?);
  let mut url = url.borrow().read(Clone::clone);
  if !fragment {
    url.set_fragment(None);
  }
  if !search {
    url.set_query(None);
  }
  if !auth {
    let _ = url.set_username("");
    let _ = url.set_password(None);
  }
  let whole = String::from(url.as_str());
  let Some(host) = url.host_str().filter(|_| unicode) else {
    return Ok(whole);
  };
  // The host follows the credentials, if there are any, and is nowhere before.
  let start = &url[..url::Position::BeforeHost];
  Ok(format!(
    "{start}{}{}",
    domain_to_unicode(host),
    &whole[start.len() + host.len()..]
  ))
}

/// `urlToHttpOptions(url)`
fn to_http_options<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let url = crate::node::check::object(ctx, &call.arg(0), "url")?;
  let get = |name: &str| url.get::<_, Value<'js>>(name);
  let part = |name: &str| -> Result<String> {
    let value = get(name)?;
    if crate::node::check::truthy(&value)? {
      crate::utils::webidl::text(ctx, &value)
    } else {
      Ok(String::new())
    }
  };
  let options = Object::new_proto(ctx.clone(), None)?;
  // What a script added to a URL goes along, and of nothing else.
  if crate::utils::instance::instance::<URL<'js>>(url.as_value()).is_some() {
    crate::utils::native::assign(&options, url.as_value())?;
  }
  let (host, path, search) = (part("hostname")?, part("pathname")?, part("search")?);
  options.set("protocol", get("protocol")?)?;
  // A socket takes an address without the brackets.
  let bare = host.strip_prefix('[').and_then(|host| host.strip_suffix(']'));
  options.set("hostname", bare.unwrap_or(&host))?;
  options.set("hash", get("hash")?)?;
  options.set("search", get("search")?)?;
  options.set("pathname", get("pathname")?)?;
  options.set("path", format!("{path}{search}"))?;
  options.set("href", get("href")?)?;
  let port = get("port")?;
  if !port.is_string() || !part("port")?.is_empty() {
    options.set("port", port.get::<Coerced<f64>>()?.0)?;
  }
  let (name, password) = (part("username")?, part("password")?);
  if !name.is_empty() || !password.is_empty() {
    let plain = |part: &str| {
      percent_encoding::percent_decode_str(part)
        .decode_utf8_lossy()
        .into_owned()
    };
    options.set("auth", format!("{}:{}", plain(&name), plain(&password)))?;
  }
  Ok(options.into_value())
}

/// A function of a domain, which is made text of.
fn of_domain<'js>(call: &Call<'_, 'js>, body: fn(&str) -> String) -> Result<Value<'js>> {
  if call.count() == 0 {
    return Err(crate::node::check::missing(call.ctx(), &["domain"]));
  }
  call.answer(body(&crate::utils::webidl::text(call.ctx(), &call.arg(0))?))
}

/// Encode trailing space as `%20` in opaque paths before a setter runs.
///
/// Also before the query is written that `searchParams` changed.
pub fn convert_trailing_space(url: &mut Url) {
  if is_special_scheme(url.scheme()) {
    return;
  }

  let path = url.path();
  let has_remaining = url.fragment().is_some() || url.query().is_some();

  #[allow(clippy::manual_strip)]
  if path.ends_with(' ') && has_remaining {
    let new_path = [&path[..path.len() - 1], "%20"].concat();
    url.set_path(&new_path);
  }
}

/// Per WHATWG URL spec §4.5.3 ("URL serializer"), the `/.` path sentinel is
/// only inserted when a URL has no host AND its path starts with `//`. The
/// `url` crate inserts the sentinel during parsing and can leave it in the
/// serialization even after a host is set, breaking WPT `url-setters`
/// subtests like `<non-spec:/.//p>.hostname = 'h'`.
///
/// This strips the sentinel whenever the URL has a non-empty host and the
/// path begins with `/./`.
/// Per WHATWG URL spec §4.2, a file URL path segment matching `[A-Za-z]|`
/// followed by `/`, `\`, `?`, `#`, or end-of-path is a Windows drive letter.
/// Parsers normalize the `|` to `:`. The `url` crate doesn't perform this
/// rewrite itself, so we do it after parsing (WPT `url-constructor.any.js`
/// "Parsing: <file:///w|/m>").
/// When a `file://HOST/C:/...` string is parsed, the `url` crate drops
/// HOST (normalizing to `file:///C:/...`). Per WHATWG URL spec the host
/// must be preserved when non-empty (drive-letter state only applies when
/// host is null). Extract the host from the original source string and
/// re-set it on the parsed URL so downstream `join()` sees the host.
#[must_use]
pub fn preserve_file_url_host(source: &str, mut url: Url) -> Url {
  if url.scheme() != "file" {
    return url;
  }
  if url.host_str().is_some_and(|h| !h.is_empty()) {
    return url;
  }
  // Look for `file://HOST/...` in the original string.
  let Some(rest) = source.strip_prefix("file://") else {
    return url;
  };
  let Some((host, _)) = rest.split_once('/') else {
    return url;
  };
  if host.is_empty() {
    return url;
  }
  let _ = url.set_host(Some(host));
  url
}

/// When resolving a relative URL against a file:// base whose first path
/// segment is a Windows drive letter (e.g. `file://h/C:/a/b`), the url crate
/// loses the host during `join`. Per WHATWG URL spec the host must be
/// preserved (WPT `url-constructor.any.js` "<file://h/C:/a/b>" base).
/// Patch the joined URL by restoring the base's host.
pub fn restore_file_url_host(base: &Url, joined: &mut Url) {
  if base.scheme() != "file" || joined.scheme() != "file" {
    return;
  }
  // Only when base had a host and joined has none / empty.
  let Some(base_host) = base.host_str() else {
    return;
  };
  if base_host.is_empty() {
    return;
  }
  if joined.host_str().is_some_and(|h| !h.is_empty()) {
    return;
  }
  // Only when base's first path segment is a Windows drive letter — that's
  // the code path that the url crate mishandles.
  let base_path = base.path();
  let is_drive_letter_first_seg = base_path.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic)
    && base_path.as_bytes().get(2) == Some(&b':')
    && matches!(base_path.as_bytes().get(3), Some(&b'/') | None);
  if !is_drive_letter_first_seg {
    return;
  }
  let _ = joined.set_host(Some(base_host));
}

pub fn normalize_windows_drive_letter(url: &mut Url) {
  if url.scheme() != "file" {
    return;
  }
  let path = url.path();
  let bytes = path.as_bytes();
  // Expect path like "/<letter>|/..." — 4+ bytes, leading slash, letter,
  // pipe, trailing slash.
  if bytes.len() < 4 || bytes[0] != b'/' || !bytes[1].is_ascii_alphabetic() || bytes[2] != b'|' || bytes[3] != b'/' {
    return;
  }
  let new_path = ["/", &path[1..2], ":", &path[3..]].concat();
  url.set_path(&new_path);
}

/// Per WHATWG URL spec, a non-special URL with an empty host can have its
/// path erased (WPT `url-setters.any.js`). The `url` crate keeps a trailing
/// `/` after the authority; reparse the serialization with it stripped when
/// the caller has explicitly set an empty pathname on such a URL.
pub fn erase_empty_host_path(url: &mut Url) {
  if is_special_scheme(url.scheme()) {
    return;
  }
  if url.path() != "/" {
    return;
  }
  let serialized = url.as_str();
  // Serialized form must be `<scheme>://` + `/` to qualify. (`scheme:/`,
  // without authority, isn't eligible — the extra `/` is not a sentinel
  // but a real path character.)
  let Some(scheme_end) = serialized.find("://") else {
    return;
  };
  let authority_and_path = &serialized[scheme_end + 3..];
  // After "://": optional userinfo + host + port, then the path. If the
  // path is just "/" and everything before is empty, the full
  // authority_and_path is "/".
  if authority_and_path != "/" {
    return;
  }
  // Strip the trailing `/`.
  let stripped = &serialized[..serialized.len() - 1];
  if let Ok(reparsed) = Url::parse(stripped) {
    *url = reparsed;
  }
}

pub fn strip_path_sentinel(url: &mut Url) {
  if is_special_scheme(url.scheme()) {
    return;
  }
  // Path starting with `//` is what triggers the `/.` sentinel in the url
  // crate's serialization — but the sentinel is only spec-correct when
  // there's no authority. If the URL has `://` and its serialization still
  // contains `/./` at the path boundary, reparse with it stripped.
  if !url.path().starts_with("//") {
    return;
  }
  let serialized = url.as_str();
  // Authority is present iff serialization contains "://".
  let Some(auth_start) = serialized.find("://") else {
    return;
  };
  let after_auth = auth_start + 3;
  // Look for next `/` that starts the path region.
  let Some(path_start_rel) = serialized[after_auth..].find('/') else {
    return;
  };
  let path_idx = after_auth + path_start_rel;
  if serialized[path_idx..].starts_with("/./") {
    let stripped = [&serialized[..path_idx], &serialized[path_idx + 2..]].concat();
    if let Ok(reparsed) = Url::parse(&stripped) {
      *url = reparsed;
    }
  }
}

pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  url_search_params::define(ctx)?;
  crate::lazy::define_class::<URL<'_>>(ctx)?;
  if let Some(prototype) = Class::<URL<'_>>::prototype(ctx)? {
    url_search_params::tag(&prototype, "URL")?;
    let class: Object<'_> = prototype.get("constructor")?;
    // As a script finds those of every class of the web.
    for (holder, names) in [(&prototype, ["toString", "toJSON"]), (&class, ["canParse", "parse"])] {
      for name in names {
        let method: Value<'_> = holder.get(name)?;
        let method = rquickjs::object::Property::from(method).enumerable();
        holder.prop(name, method.writable().configurable())?;
      }
    }
  }
  Ok(())
}

/// What a realm that loaded the module keeps.
#[derive(rquickjs::JsLifetime)]
struct Loaded<'js>(rquickjs::Object<'js>);

/// `require('node:url')`
pub(crate) fn namespace<'js>(ctx: &Ctx<'js>) -> Result<rquickjs::Object<'js>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(loaded.0.clone());
  }
  let module = rquickjs::Object::new(ctx.clone())?;
  legacy::install(ctx, &module)?;
  for name in ["URL", "URLSearchParams", "URLPattern"] {
    let class: Value<'js> = ctx.globals().get(name)?;
    if !class.is_undefined() {
      module.set(name, class)?;
    }
  }
  methods(
    &module,
    true,
    &[
      ("urlToHttpOptions", 1, to_http_options),
      ("domainToUnicode", 1, |call| of_domain(&call, domain_to_unicode)),
      ("domainToASCII", 1, |call| of_domain(&call, domain_to_ascii)),
      ("fileURLToPath", 1, file::to_path),
      ("fileURLToPathBuffer", 1, file::to_path_buffer),
      ("pathToFileURL", 1, file::of_path),
    ],
  )?;
  module.set("format", Func::from(format))?;
  crate::utils::userdata::keep(ctx, Loaded(module.clone()));
  Ok(module)
}

const EXPORTS: &[&str] = &[
  "URL",
  #[cfg(feature = "urlpattern")]
  "URLPattern",
  "URLSearchParams",
  "Url",
  "domainToASCII",
  "domainToUnicode",
  "fileURLToPath",
  "fileURLToPathBuffer",
  "format",
  "parse",
  "pathToFileURL",
  "resolve",
  "resolveObject",
  "urlToHttpOptions",
];

pub struct UrlModule;

impl ModuleDef for UrlModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare("default")?;
    EXPORTS.iter().try_for_each(|name| declare.declare(*name).map(drop))
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    let module = namespace(ctx)?;
    for name in EXPORTS {
      exports.export(*name, module.get::<_, Value<'js>>(*name)?)?;
    }
    exports.export("default", module)?;
    Ok(())
  }
}
