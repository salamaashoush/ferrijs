//! Between a `file:` URL and the path it is of.

use std::borrow::Cow;

use rquickjs::{Class, Ctx, IntoJs as _, Object, Result, Value};
use url::Url;

use super::url_class::URL;
use super::url_search_params::text;
use crate::node::{check, coded, make_error, path as node_path};
use crate::utils::native::Call;

/// Whether paths are to be those of Windows.
fn is_windows(call: &Call<'_, '_>) -> Result<bool> {
  let given = call.arg(1);
  let Some(options) = given.as_object() else {
    return Ok(cfg!(windows));
  };
  let windows: Value<'_> = options.get("windows")?;
  if windows.is_undefined() || windows.is_null() {
    return Ok(cfg!(windows));
  }
  check::truthy(&windows)
}

/// The URL that was given: one of ours, text, or what looks like one.
fn url_of<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<Url> {
  if let Some(url) = crate::utils::instance::instance::<URL<'js>>(given) {
    return Ok(url.borrow().read(Clone::clone));
  }
  let href = if given.is_string() {
    given.clone()
  } else {
    let part = |name: &str| {
      given
        .as_object()
        .map(|object| object.get::<_, Value<'js>>(name))
        .transpose()
    };
    let has = |name: &str| part(name)?.map_or(Ok(false), |part| check::truthy(&part));
    let is_absent = |name: &str| rquickjs::Result::Ok(part(name)?.is_some_and(|part| part.is_undefined()));
    if !(has("href")? && has("protocol")? && is_absent("auth")? && is_absent("path")?) {
      let expected = "of type string or an instance of URL";
      return Err(check::invalid_type(ctx, "path", expected, given));
    }
    part("href")?.unwrap_or_else(|| given.clone())
  };
  let url = URL::new(
    ctx.clone(),
    rquickjs::function::Opt(Some(href)),
    rquickjs::function::Opt(None),
  )?;
  Ok(url.read(Clone::clone))
}

/// What the path of a `file:` URL says, still encoded, and the host it is on.
fn file(call: &Call<'_, '_>, windows: bool) -> Result<(Url, Option<String>)> {
  let ctx = call.ctx();
  let url = url_of(ctx, &call.arg(0))?;
  if url.scheme() != "file" {
    let message = "The URL must be of scheme file";
    return Err(coded(ctx, "TypeError", "ERR_INVALID_URL_SCHEME", message));
  }
  let host = url.host_str().filter(|host| !host.is_empty()).map(str::to_owned);
  if host.is_some() && !windows {
    let platform = crate::utils::sysinfo::PLATFORM;
    let message = format!("File URL host must be \"localhost\" or empty on {platform}");
    return Err(coded(ctx, "TypeError", "ERR_INVALID_FILE_URL_HOST", &message));
  }
  Ok((url, host))
}

/// `ERR_INVALID_FILE_URL_PATH`
fn wrong_path<'js>(ctx: &Ctx<'js>, reason: &str, url: &Url) -> rquickjs::Error {
  let message = format!("File URL path {reason}");
  let made = make_error(ctx, "TypeError", Some("ERR_INVALID_FILE_URL_PATH"), &message).and_then(|error| {
    let object: Object<'js> = error.get()?;
    object.set("input", Class::instance(ctx.clone(), URL::of(url.clone()))?)?;
    Ok(error)
  });
  match made {
    Ok(error) => ctx.throw(error),
    Err(error) => error,
  }
}

/// `C:\dir` for the path `/C:/dir` once decoded, and `\\host\dir` on a host.
fn of_windows(ctx: &Ctx<'_>, url: &Url, host: Option<&str>, path: &[u8]) -> Result<Vec<u8>> {
  let path: Vec<u8> = path
    .iter()
    .map(|byte| if *byte == b'/' { b'\\' } else { *byte })
    .collect();
  if let Some(host) = host {
    let mut whole = format!("\\\\{}", super::domain_to_unicode(host)).into_bytes();
    whole.extend(path);
    return Ok(whole);
  }
  let has_drive = path.get(1).is_some_and(u8::is_ascii_alphabetic) && path.get(2) == Some(&b':');
  if !has_drive {
    return Err(wrong_path(ctx, "must be absolute", url));
  }
  Ok(path[1..].to_vec())
}

/// Whether a path has a separator that is written as `%2F`, which would name another
/// file once it is decoded.
fn hides_separator(path: &str, windows: bool) -> bool {
  let hidden = |code: &[u8]| code.eq_ignore_ascii_case(b"%2f") || (windows && code.eq_ignore_ascii_case(b"%5c"));
  path.as_bytes().windows(3).any(hidden)
}

/// `fileURLToPath(url, options)`
pub(super) fn to_path<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let windows = is_windows(&call)?;
  let (url, host) = file(&call, windows)?;
  let path = url.path();
  if hides_separator(path, windows) {
    let reason = if windows {
      "must not include encoded \\ or / characters"
    } else {
      "must not include encoded / characters"
    };
    return Err(wrong_path(ctx, reason, &url));
  }
  let decoded = decoded(path).ok_or_else(|| match make_error(ctx, "URIError", None, "URI malformed") {
    Ok(error) => ctx.throw(error),
    Err(error) => error,
  })?;
  if !windows {
    return decoded.into_js(ctx);
  }
  let path = of_windows(ctx, &url, host.as_deref(), decoded.as_bytes())?;
  String::from_utf8_lossy(&path).into_js(ctx)
}

/// `decodeURIComponent`, which takes nothing that is no text or no code.
fn decoded(path: &str) -> Option<Cow<'_, str>> {
  let is_code = |rest: &[u8]| rest.len() >= 2 && rest[..2].iter().all(u8::is_ascii_hexdigit);
  let bytes = path.as_bytes();
  let has_wrong = memchr::memchr_iter(b'%', bytes).any(|at| !is_code(&bytes[at + 1..]));
  if has_wrong {
    return None;
  }
  percent_encoding::percent_decode_str(path).decode_utf8().ok()
}

/// `fileURLToPathBuffer(url, options)`, for a path that is no text.
pub(super) fn to_path_buffer<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let windows = is_windows(&call)?;
  let (url, host) = file(&call, windows)?;
  let mut path: Vec<u8> = percent_encoding::percent_decode_str(url.path()).collect();
  if windows {
    path = of_windows(ctx, &url, host.as_deref(), &path)?;
  }
  crate::buffer::Buffer(path).into_js(ctx)
}

/// `pathToFileURL(path, options)`
pub(super) fn of_path<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let windows = is_windows(&call)?;
  let given = call.arg(0);
  check::string(ctx, &given, "path")?;
  let given = text(ctx, &given)?;
  let made = if windows {
    let is_unc = |path: &str| path.starts_with("\\\\");
    let path = if is_unc(&given) {
      given.clone()
    } else {
      let cwd = node_path::cwd(ctx);
      node_path::resolved_as(true, &cwd, &given)
    };
    let ends_open = given.ends_with(['/', '\\']) && !path.ends_with('\\');
    let path = if ends_open { path + "\\" } else { path };
    if is_unc(&path) {
      let rest = path.strip_prefix("\\\\?\\UNC\\").unwrap_or(&path[2..]);
      let wrong = |reason: &str| {
        let shown = rquickjs::String::from_str(ctx.clone(), &path)?.into_value();
        Err(check::invalid_value(ctx, "TypeError", "path", &shown, reason))
      };
      match rest.split_once('\\') {
        None => return wrong("Missing UNC resource path"),
        Some(("", _)) => return wrong("Empty UNC servername"),
        Some((host, rest)) => {
          // Nothing after one of these is of the host any more.
          let host = host.split(['#', '?', '/']).next().unwrap_or_default();
          format!("file://{host}/{}", encoded(rest, true))
        },
      }
    } else {
      format!("file:///{}", encoded(&path, true))
    }
  } else {
    // From where the process is, as `fs` has it.
    let base = std::env::current_dir().map_or_else(|_| "/".into(), |base| base.to_string_lossy().into_owned());
    let mut path = node_path::resolved_as(false, &base, &given);
    if given.ends_with('/') && !path.ends_with('/') {
      path.push('/');
    }
    format!("file://{}", encoded(&path, false))
  };
  match Url::parse(&made) {
    Ok(url) => Ok(Class::instance(ctx.clone(), URL::of(url))?.into_value()),
    Err(_) => Err(super::url_class::invalid(ctx, &made, None)),
  }
}

/// A path as the parser takes it for one: without what means something else to it.
fn encoded(path: &str, windows: bool) -> String {
  let mut out = String::with_capacity(path.len());
  for c in path.chars() {
    match c {
      '\\' if windows => out.push('/'),
      '%' | '\\' | '\n' | '\r' | '\t' | '?' | '#' => {
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{:02X}", u32::from(c)));
      },
      c => out.push(c),
    }
  }
  out
}
