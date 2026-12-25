//! What the functions of `fs` take, checked as Node's `internal/fs/utils` does.

use std::path::PathBuf;

use rquickjs::{Ctx, Object, Result, Value};

use crate::buffer::Buffer;
use crate::encoding::Encoder;
use crate::node::check;
use crate::node::render::with_text;
use crate::utils::raw::Ref;

/// The arguments of a call. One that was not passed is `undefined`.
pub(super) struct Given<'js> {
  pub ctx: Ctx<'js>,
  args: Vec<Value<'js>>,
}

/// How bytes or a name are answered.
#[derive(Clone, PartialEq)]
pub(super) enum Encoding {
  Buffer,
  Text(Encoder),
}

/// An options argument that is an object, a string for its encoding, or nothing.
pub(super) struct Options<'js> {
  ctx: Ctx<'js>,
  pub object: Option<Object<'js>>,
  pub encoding: Option<Encoding>,
}

impl<'js> Options<'js> {
  /// A member, `undefined` where there is none.
  pub fn get(&self, name: &str) -> Result<Value<'js>> {
    match &self.object {
      Some(object) => object.get(name),
      None => Ok(Value::new_undefined(self.ctx.clone())),
    }
  }

  /// Whether a member that must be a boolean is set.
  pub fn flag(&self, name: &str) -> Result<bool> {
    let value = self.get(name)?;
    if value.is_undefined() {
      return Ok(false);
    }
    check::boolean(&self.ctx, &value, &format!("options.{name}"))
  }

  /// Whether a member is anything that counts as true.
  pub fn truthy(&self, name: &str) -> Result<bool> {
    check::truthy(&self.get(name)?)
  }

  pub fn signal(&self) -> Result<Option<Object<'js>>> {
    check::abort_signal(&self.ctx, &self.get("signal")?, "options.signal")
  }
}

pub(super) fn is_absent(value: &Value<'_>) -> bool {
  value.is_undefined() || value.is_null()
}

impl<'js> Given<'js> {
  pub fn new(ctx: &Ctx<'js>, args: Vec<Value<'js>>) -> Self {
    Self { ctx: ctx.clone(), args }
  }

  pub fn at(&self, index: usize) -> Value<'js> {
    self
      .args
      .get(index)
      .cloned()
      .unwrap_or_else(|| Value::new_undefined(self.ctx.clone()))
  }

  pub fn count(&self) -> usize {
    self.args.len()
  }

  pub fn path(&self, index: usize) -> Result<PathBuf> {
    path(&self.ctx, &self.at(index), "path")
  }

  pub fn fd(&self, index: usize) -> Result<i32> {
    fd(&self.ctx, &self.at(index), "fd")
  }

  pub fn options(&self, index: usize) -> Result<Options<'js>> {
    options(&self.ctx, &self.at(index))
  }

  /// `parseFileMode`
  pub fn mode(&self, index: usize, default: Option<u32>) -> Result<u32> {
    mode(&self.ctx, &self.at(index), "mode", default)
  }
}

/// `getOptions`
pub(super) fn options<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Options<'js>> {
  let ctx = ctx.clone();
  if is_absent(value) || value.is_function() {
    return Ok(Options {
      ctx,
      object: None,
      encoding: None,
    });
  }
  if value.is_string() {
    let encoding = encoding(&ctx, value)?;
    return Ok(Options {
      ctx,
      object: None,
      encoding,
    });
  }
  let Some(object) = value.as_object() else {
    let expected = "of type string or an instance of Object";
    return Err(check::invalid_type(&ctx, "options", expected, value));
  };
  let encoding = encoding(&ctx, &object.get("encoding")?)?;
  Ok(Options {
    ctx,
    object: Some(object.clone()),
    encoding,
  })
}

/// `assertEncoding`, of whatever counts as true.
pub(super) fn encoding(ctx: &Ctx<'_>, value: &Value<'_>) -> Result<Option<Encoding>> {
  if !check::truthy(value)? {
    return Ok(None);
  }
  let known = match value.as_string() {
    Some(name) => match name.to_string()?.as_str() {
      "buffer" => Some(Encoding::Buffer),
      name => Encoder::from_str(name).ok().map(Encoding::Text),
    },
    None => None,
  };
  known
    .map(Some)
    .ok_or_else(|| check::invalid_value(ctx, "TypeError", "encoding", value, "is invalid encoding"))
}

/// `getValidatedPath`: a string, a `Uint8Array` of one, or a `file:` URL.
pub(super) fn path(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> Result<PathBuf> {
  let refused = || {
    let expected = "of type string or an instance of Buffer or URL";
    check::invalid_type(ctx, name, expected, value)
  };
  let bytes = if value.is_string() {
    with_text(value, <[u8]>::to_vec)?
  } else if let Some(bytes) = Ref::of(value).bytes() {
    bytes.to_vec()
  } else {
    // Node's `isURL`: an object with an `href` and a `protocol`.
    let Some(object) = value.as_object() else {
      return Err(refused());
    };
    let (href, protocol): (Value<'_>, Value<'_>) = (object.get("href")?, object.get("protocol")?);
    if !href.is_string() || !protocol.is_string() || !object.get::<_, Value<'_>>("auth")?.is_undefined() {
      return Err(refused());
    }
    file_url(ctx, &href.get::<String>()?, &protocol.get::<String>()?)?.into_bytes()
  };
  if bytes.contains(&0) {
    let reason = "must be a string, Uint8Array, or URL without null bytes";
    return Err(check::invalid_value(ctx, "TypeError", name, value, reason));
  }
  Ok(path_of(bytes))
}

#[cfg(unix)]
fn path_of(bytes: Vec<u8>) -> PathBuf {
  use std::os::unix::ffi::OsStringExt as _;
  std::ffi::OsString::from_vec(bytes).into()
}
#[cfg(not(unix))]
fn path_of(bytes: Vec<u8>) -> PathBuf {
  String::from_utf8_lossy(&bytes).into_owned().into()
}

/// `url.fileURLToPath(href)`
fn file_url(ctx: &Ctx<'_>, href: &str, protocol: &str) -> Result<String> {
  let refuse = |code: &str, message: &str| crate::node::coded(ctx, "TypeError", code, message);
  if protocol != "file:" {
    return Err(refuse("ERR_INVALID_URL_SCHEME", "The URL must be of scheme file"));
  }
  let url = url::Url::parse(href).map_err(|_| refuse("ERR_INVALID_URL", "Invalid URL"))?;
  let encoded = url.path().to_ascii_lowercase();
  if encoded.contains("%2f") || (cfg!(windows) && encoded.contains("%5c")) {
    let message = if cfg!(windows) {
      "File URL path must not include encoded \\ or / characters"
    } else {
      "File URL path must not include encoded / characters"
    };
    return Err(refuse("ERR_INVALID_FILE_URL_PATH", message));
  }
  url
    .to_file_path()
    .map(|path| path.to_string_lossy().into_owned())
    .map_err(|()| {
      let host = if cfg!(target_os = "macos") {
        "darwin"
      } else {
        std::env::consts::OS
      };
      let message = format!("File URL host must be \"localhost\" or empty on {host}");
      refuse("ERR_INVALID_FILE_URL_HOST", &message)
    })
}

/// `getValidatedFd`
pub(super) fn fd(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> Result<i32> {
  let fd = check::between(ctx, value, name, 0.0, f64::from(i32::MAX))?;
  #[allow(clippy::cast_possible_truncation)] // Within an `i32`, as just checked.
  let fd = fd as i32;
  Ok(fd)
}

/// `parseFileMode`: a number, or a string of octal digits.
pub(super) fn mode(ctx: &Ctx<'_>, value: &Value<'_>, name: &str, default: Option<u32>) -> Result<u32> {
  if let Some(default) = default
    && is_absent(value)
  {
    return Ok(default);
  }
  if let Some(text) = value.as_string() {
    let text = text.to_string()?;
    return u32::from_str_radix(&text, 8)
      .ok()
      .filter(|_| text.bytes().all(|digit| digit.is_ascii_digit()))
      .ok_or_else(|| {
        let reason = "must be a 32-bit unsigned integer or an octal string";
        check::invalid_value(ctx, "TypeError", name, value, reason)
      });
  }
  let mode = check::between(ctx, value, name, 0.0, f64::from(i32::MAX))?;
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within a `u32`, as just checked.
  let mode = mode as u32;
  Ok(mode)
}

/// A time in seconds: a number, a string of one, or a `Date`.
pub(super) enum Time {
  At(f64),
  Now,
  Omit,
}

/// `toUnixTimestamp`
pub(super) fn time(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> Result<Time> {
  if value.is_symbol() {
    let known: Object<'_> = super::fs_object(value.ctx())?.get("constants")?;
    for (constant, time) in [("UTIME_NOW", Time::Now), ("UTIME_OMIT", Time::Omit)] {
      if known.get::<_, Value<'_>>(constant)? == *value {
        return Ok(time);
      }
    }
  }
  let number = if value.is_string() {
    let number: rquickjs::Coerced<f64> = value.get()?;
    Some(number.0)
  } else if let Some(number) = value.as_number() {
    Some(number)
  } else if let Some(date) = value.as_object().filter(|object| is_date(object)) {
    let get: rquickjs::Function<'_> = date.get("getTime")?;
    let time: f64 = get.call((rquickjs::function::This(date.clone()),))?;
    return Ok(Time::At(time / 1000.0));
  } else {
    None
  };
  match number.filter(|number| number.is_finite()) {
    Some(number) if number < 0.0 && !value.is_string() => Ok(Time::Now),
    Some(number) => Ok(Time::At(number)),
    None => {
      let expected = "an instance of Date or Time in seconds";
      Err(check::invalid_type(ctx, name, expected, value))
    },
  }
}

#[allow(unsafe_code)]
fn is_date(object: &Object<'_>) -> bool {
  // SAFETY: a live value, whose class is all that is looked at.
  unsafe { rquickjs::qjs::JS_IsDate(object.as_raw()) }
}

/// Bytes a script gave: a view, or text in an encoding.
pub(super) fn data(ctx: &Ctx<'_>, value: &Value<'_>, encoding: Option<&Encoding>, name: &str) -> Result<Vec<u8>> {
  if value.is_string() {
    return text_bytes(ctx, value, encoding);
  }
  view_bytes(value)
    .map(<[u8]>::to_vec)
    .ok_or_else(|| not_data(ctx, value, name))
}

pub(super) fn not_data(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> rquickjs::Error {
  let expected = "of type string or an instance of Buffer, TypedArray, or DataView";
  check::invalid_type(ctx, name, expected, value)
}

pub(super) fn text_bytes(ctx: &Ctx<'_>, value: &Value<'_>, encoding: Option<&Encoding>) -> Result<Vec<u8>> {
  match encoding {
    None | Some(Encoding::Buffer | Encoding::Text(Encoder::Utf8)) => with_text(value, |bytes| {
      // Half of a surrogate pair is no UTF-8.
      match std::str::from_utf8(bytes) {
        Ok(_) => bytes.to_vec(),
        Err(_) => crate::utils::bytes::get_lossy_string(value.clone()).map_or_default(String::into_bytes),
      }
    }),
    Some(Encoding::Text(encoder)) => encoder
      .decode_from_string(value.get()?)
      .map_err(|message| rquickjs::Exception::throw_type(ctx, &message)),
  }
}

/// The memory behind a view of any class. It is good until anything runs that
/// could change it.
#[allow(unsafe_code)]
pub(super) fn view_memory(value: &Value<'_>) -> Option<(*mut u8, usize)> {
  use rquickjs::qjs;
  let ctx = value.ctx().as_raw().as_ptr();
  let object = value.as_object()?;
  // SAFETY: a live view of this context, and room for what the engine answers. A
  // buffer without memory answers with none, and an error that is dropped.
  unsafe {
    let (buffer, offset, length) = if qjs::JS_GetTypedArrayType(value.as_raw()) >= 0 {
      let (mut offset, mut length, mut element) = (0, 0, 0);
      let buffer = qjs::JS_GetTypedArrayBuffer(ctx, value.as_raw(), &raw mut offset, &raw mut length, &raw mut element);
      if qjs::JS_IsException(buffer) {
        value.ctx().catch();
        return Some((std::ptr::NonNull::dangling().as_ptr(), 0));
      }
      (Value::from_raw(value.ctx().clone(), buffer), offset, length)
    } else {
      let class: Object<'_> = value.ctx().globals().get("DataView").ok()?;
      if !object.is_instance_of(&class) {
        return None;
      }
      let number = |name: &str| object.get::<_, f64>(name).ok();
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Lengths of the engine's.
      let (offset, length) = (number("byteOffset")? as _, number("byteLength")? as _);
      (object.get::<_, Value<'_>>("buffer").ok()?, offset, length)
    };
    let mut size = 0;
    let start = qjs::JS_GetArrayBuffer(ctx, &raw mut size, buffer.as_raw());
    if start.is_null() {
      value.ctx().catch();
      return Some((std::ptr::NonNull::dangling().as_ptr(), 0));
    }
    Some((
      start.add(usize::try_from(offset).unwrap_or(0)),
      usize::try_from(length).unwrap_or(0),
    ))
  }
}

pub(super) fn view_bytes<'a>(value: &'a Value<'_>) -> Option<&'a [u8]> {
  let (start, length) = view_memory(value)?;
  // SAFETY: memory of the engine's, which nothing changes while this is used:
  // the callers copy it, or write it out, before a script runs again.
  #[allow(unsafe_code)]
  Some(unsafe { std::slice::from_raw_parts(start, length) })
}

pub(super) fn is_view(value: &Value<'_>) -> bool {
  view_memory(value).is_some()
}

/// Bytes as the caller asked for them.
pub(super) fn answer_bytes<'js>(ctx: &Ctx<'js>, bytes: Vec<u8>, encoding: Option<&Encoding>) -> Result<Value<'js>> {
  use rquickjs::IntoJs as _;
  match encoding {
    None | Some(Encoding::Buffer) => Buffer(bytes).into_js(ctx),
    Some(Encoding::Text(Encoder::Utf8)) => match String::from_utf8(bytes) {
      Ok(text) => text.into_js(ctx),
      Err(error) => String::from_utf8_lossy(error.as_bytes()).into_js(ctx),
    },
    Some(Encoding::Text(encoder)) => encoder
      .encode_to_string(&bytes, true)
      .map_err(|message| rquickjs::Exception::throw_message(ctx, &message))?
      .into_js(ctx),
  }
}

/// A name of a file as the caller asked for it: text, unless told otherwise.
pub(super) fn answer_name<'js>(
  ctx: &Ctx<'js>,
  name: &std::ffi::OsStr,
  encoding: Option<&Encoding>,
) -> Result<Value<'js>> {
  let utf8 = Encoding::Text(Encoder::Utf8);
  answer_bytes(ctx, name.as_encoded_bytes().to_vec(), Some(encoding.unwrap_or(&utf8)))
}
