//! `node:path` — pure string operations, in both of Node's flavours.
//!
//! `join`, `resolve`, `dirname`, `basename`, `extname`, `normalize`,
//! `relative`, `isAbsolute`, `parse`, `format`, `toNamespacedPath`,
//! `sep`, `delimiter`, and `posix` / `win32` reaching either flavour from
//! the other. The module itself is the host's flavour, as in Node: a path
//! the runtime hands to JS on Windows is a Windows path, and code that
//! takes it apart has to read it as one. `resolve` roots at
//! `process.cwd()` — the sandbox root this runtime reports, not the real
//! process directory.
//!
//! Both flavours are ports of Node's `lib/path.js` (`posix.rs`,
//! `win32.rs`), checked against Node's own `test/parallel/test-path*.js`;
//! the helpers the two share sit here. Every entry point validates its
//! arguments as Node does, so a non-string throws `ERR_INVALID_ARG_TYPE`.

use std::borrow::Cow;
use std::ffi::c_char;
use std::sync::Arc;

use rquickjs::function::{Opt, Rest};
use rquickjs::{Ctx, Function, JsLifetime, Object, Value, qjs};

mod posix;
mod win32;

/// What `process.cwd()` answers, kept where `resolve` can read it
/// without calling into JS.
///
/// `resolve` and `relative` need the working directory on every call,
/// and reaching it through `globalThis.process.cwd()` is a global
/// lookup, a property lookup and a JS call each time. The realm's cwd
/// is fixed at build time (there is no `chdir` in this sandbox), so the
/// process shim stores it here and the path module reads it directly.
#[derive(Clone)]
pub struct Cwd(pub Arc<str>);

// SAFETY: owns only an `Arc<str>`; no borrowed JS values, so restating
// the unused `'js` lifetime is sound.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Cwd {
  type Changed<'to> = Cwd;
}

/// `path` from `base`, which is absolute, without a `.` or `..` in it.
pub(crate) fn resolved(base: &str, path: &str) -> String {
  resolved_as(cfg!(windows), base, path)
}

/// The same for paths of Windows or of the others, wherever this runs.
pub(crate) fn resolved_as(windows: bool, base: &str, path: &str) -> String {
  let path = [path.to_owned()];
  if windows {
    win32::resolve(base, &mut |_| None, &path)
  } else {
    posix::resolve(base, &path)
  }
}

/// Record what `process.cwd()` answers for this realm.
pub fn set_cwd(ctx: &Ctx<'_>, cwd: &str) {
  crate::utils::userdata::keep(ctx, Cwd(Arc::from(cwd)));
}

/// The realm's working directory, falling back to the JS `process.cwd()`
/// for a realm whose host installed a `process` of its own, and to `/`
/// for one with no `process` at all.
#[must_use]
pub fn cwd(ctx: &Ctx<'_>) -> Arc<str> {
  if let Some(c) = ctx.userdata::<Cwd>() {
    return Arc::clone(&c.0);
  }
  let from_js: rquickjs::Result<String> = (|| {
    let process: Object<'_> = ctx.globals().get("process")?;
    let cwd_fn: rquickjs::Function<'_> = process.get("cwd")?;
    cwd_fn.call(())
  })();
  Arc::from(from_js.unwrap_or_else(|_| "/".to_string()))
}

/// Node's `normalizeString`: resolve `.` and `..` in a path with its root
/// removed, joining what is kept with `separator`, appending into `res`.
/// `prefix_len` is the number of leading bytes already written to `res`
/// (e.g. `1` when an absolute `/` was prepended before normalizing), which
/// avoids a second `format!("/{tail}")` allocation.
fn normalize_string_into(
  path: &str,
  allow_above_root: bool,
  separator: char,
  is_sep: fn(u8) -> bool,
  res: &mut String,
) {
  let base_len = res.len();
  let bytes = path.as_bytes();
  let mut last_segment_length = 0usize;
  let mut last_slash: Option<usize> = None;
  let mut dots = 0i32;
  let mut code = 0u8;
  for index in 0..=bytes.len() {
    if index < bytes.len() {
      code = bytes[index];
    } else if is_sep(code) {
      break;
    } else {
      code = b'/';
    }
    if is_sep(code) {
      if last_slash.map_or(index == 0, |slash| slash + 1 == index) || dots == 1 {
        // A doubled separator or a `.` segment adds nothing.
      } else if dots == 2 {
        let written = res.len() - base_len;
        if !res[base_len..].ends_with("..") || last_segment_length != 2 {
          if written > 2 {
            // The last segment is everything after the separator before it.
            if last_segment_length >= written {
              res.truncate(base_len);
              last_segment_length = 0;
            } else {
              res.truncate(res.len() - last_segment_length - 1);
              let cur = &res[base_len..];
              last_segment_length = cur.len() - cur.rfind(separator).map_or(0, |at| at + separator.len_utf8());
            }
            last_slash = Some(index);
            dots = 0;
            continue;
          } else if written > 0 {
            res.truncate(base_len);
            last_segment_length = 0;
            last_slash = Some(index);
            dots = 0;
            continue;
          }
        }
        if allow_above_root {
          if res.len() > base_len {
            res.push(separator);
          }
          res.push_str("..");
          last_segment_length = 2;
        }
      } else {
        let segment = &path[last_slash.map_or(0, |slash| slash + 1)..index];
        if res.len() > base_len {
          res.push(separator);
        }
        res.push_str(segment);
        last_segment_length = segment.len();
      }
      last_slash = Some(index);
      dots = 0;
    } else if code == b'.' && dots != -1 {
      dots += 1;
    } else {
      dots = -1;
    }
  }
}

fn normalize_string(path: &str, allow_above_root: bool, separator: char, is_sep: fn(u8) -> bool) -> String {
  let mut res = String::with_capacity(path.len());
  normalize_string_into(path, allow_above_root, separator, is_sep, &mut res);
  res
}

/// What `extname` and `parse` both find in the last component, scanning
/// down to `lower`: where the component starts (`start_part` when no
/// separator stops the scan), where its trailing separators begin, and
/// the dot its extension starts at, if it has one.
struct LastComponent {
  start: usize,
  end: Option<usize>,
  dot: Option<usize>,
}

fn last_component(bytes: &[u8], lower: usize, start_part: usize, is_sep: fn(u8) -> bool) -> LastComponent {
  let mut start = start_part;
  let mut start_dot: Option<usize> = None;
  let mut end: Option<usize> = None;
  let mut matched_slash = true;
  // 0: nothing seen before the dot; 1: only dots; -1: a name.
  let mut pre_dot_state = 0i8;
  for i in (lower..bytes.len()).rev() {
    let byte = bytes[i];
    if is_sep(byte) {
      if !matched_slash {
        start = i + 1;
        break;
      }
      continue;
    }
    if end.is_none() {
      matched_slash = false;
      end = Some(i + 1);
    }
    if byte == b'.' {
      if start_dot.is_none() {
        start_dot = Some(i);
      } else if pre_dot_state != 1 {
        pre_dot_state = 1;
      }
    } else if start_dot.is_some() {
      pre_dot_state = -1;
    }
  }
  // No extension when nothing names the component before its dot, or when
  // the component is exactly `..`.
  let dot = match (start_dot, end) {
    (Some(dot), Some(end)) if pre_dot_state != 0 && !(pre_dot_state == 1 && dot + 1 == end && dot == start + 1) => {
      Some(dot)
    },
    _ => None,
  };
  LastComponent { start, end, dot }
}

fn utf16(text: &str) -> Vec<u16> {
  text.encode_utf16().collect()
}

/// `units[start..end]` as a string, empty where JS `slice` would be.
fn from_utf16(units: &[u16], start: usize, end: usize) -> String {
  let end = end.min(units.len());
  if start >= end {
    return String::new();
  }
  String::from_utf16_lossy(&units[start..end])
}

/// Node's `basename`, from `start` (past a drive on win32). It compares
/// the suffix in UTF-16 units, as Node does.
fn basename_with(path: &str, suffix: Option<&str>, start: usize, is_sep: fn(u8) -> bool) -> String {
  let units = utf16(path);
  let is_sep16 = |unit: u16| u8::try_from(unit).is_ok_and(is_sep);
  let mut start = start;
  let mut end: Option<usize> = None;
  let mut matched_slash = true;

  if let Some(suffix) = suffix
    .map(utf16)
    .filter(|suffix| !suffix.is_empty() && suffix.len() <= units.len())
  {
    if suffix == units {
      return String::new();
    }
    let mut ext_index = Some(suffix.len() - 1);
    let mut first_non_slash_end: Option<usize> = None;
    for i in (start..units.len()).rev() {
      let unit = units[i];
      if is_sep16(unit) {
        if !matched_slash {
          start = i + 1;
          break;
        }
      } else {
        if first_non_slash_end.is_none() {
          matched_slash = false;
          first_non_slash_end = Some(i + 1);
        }
        if let Some(ext) = ext_index {
          if unit == suffix[ext] {
            if ext == 0 {
              end = Some(i);
            }
            ext_index = ext.checked_sub(1);
          } else {
            ext_index = None;
            end = first_non_slash_end;
          }
        }
      }
    }
    let end = if end == Some(start) { first_non_slash_end } else { end };
    return from_utf16(&units, start, end.unwrap_or(units.len()));
  }

  for i in (start..units.len()).rev() {
    if is_sep16(units[i]) {
      if !matched_slash {
        start = i + 1;
        break;
      }
    } else if end.is_none() {
      matched_slash = false;
      end = Some(i + 1);
    }
  }
  end.map_or_else(String::new, |end| from_utf16(&units, start, end))
}

/// `path.parse`'s five fields.
#[derive(Debug, Default, PartialEq, Eq)]
struct Parsed {
  root: String,
  dir: String,
  base: String,
  ext: String,
  name: String,
}

/// Node's `_format`: `dir` wins over `root`, and `base` over
/// `name`+`ext`; a `dir` that is only the root takes no separator.
fn format_str(sep: char, root: &str, dir: &str, base: &str, name: &str, ext: &str) -> String {
  let dir = if dir.is_empty() { root } else { dir };
  let base = if base.is_empty() {
    let mut b = String::with_capacity(name.len() + ext.len() + 1);
    b.push_str(name);
    if !ext.is_empty() && !ext.starts_with('.') {
      b.push('.');
    }
    b.push_str(ext);
    b
  } else {
    base.to_string()
  };
  if dir.is_empty() {
    base
  } else if dir == root {
    format!("{dir}{base}")
  } else {
    format!("{dir}{sep}{base}")
  }
}

/// What Node's `determineSpecificType` says a rejected argument was.
pub(crate) fn received(ctx: &Ctx<'_>, value: &Value<'_>) -> String {
  if value.is_null() {
    return "null".into();
  }
  if value.is_undefined() {
    return "undefined".into();
  }
  if let Some(flag) = value.as_bool() {
    return format!("type boolean ({flag})");
  }
  if let Some(number) = value.as_number() {
    if number == 0.0 && number.is_sign_negative() {
      return "type number (-0)".into();
    }
    let text = value
      .get::<rquickjs::convert::Coerced<String>>()
      .map_or_else(|_| number.to_string(), |c| c.0);
    return format!("type number ({text})");
  }
  if value.is_big_int() {
    let text = value
      .get::<rquickjs::convert::Coerced<String>>()
      .map_or_default(|c| c.0);
    return format!("type bigint ({text}n)");
  }
  if let Some(text) = value.as_string().and_then(|text| text.to_string().ok()) {
    let units = utf16(&text);
    let shown = if units.len() > 28 {
      format!("{}...", from_utf16(&units, 0, 25))
    } else {
      text
    };
    return if shown.contains('\'') {
      format!(
        "type string ({})",
        ctx
          .json_stringify(shown.as_str())
          .ok()
          .flatten()
          .and_then(|json| json.to_string().ok())
          .unwrap_or(shown)
      )
    } else {
      format!("type string ('{shown}')")
    };
  }
  if let Some(function) = value.as_function() {
    let name: String = function.get("name").unwrap_or_default();
    return format!("function {name}");
  }
  if let Some(object) = value.as_object() {
    let constructor = super::async_context::constructor_of(object)
      .ok()
      .and_then(Value::into_object)
      .and_then(|constructor| constructor.get::<_, Option<String>>("name").ok().flatten());
    if let Some(name) = constructor {
      return format!("an instance of {name}");
    }
    let mut out = String::new();
    if crate::node::inspect::Inspector::new(false)
      .with_depth(0)
      .value(&mut out, value, 0)
      .is_ok()
    {
      return out;
    }
  }
  if value.is_symbol() {
    let text = value
      .as_symbol()
      .and_then(|symbol| symbol.description().ok())
      .and_then(|description| description.as_string().and_then(|text| text.to_string().ok()))
      .unwrap_or_default();
    return format!("type symbol (Symbol({text}))");
  }
  "an unknown value".into()
}

fn invalid_arg_type(ctx: &Ctx<'_>, name: &str, expected: &str, value: &Value<'_>) -> rquickjs::Error {
  crate::node::coded(
    ctx,
    "TypeError",
    "ERR_INVALID_ARG_TYPE",
    &format!(
      "The \"{name}\" argument must be of type {expected}. Received {}",
      received(ctx, value)
    ),
  )
}

/// Borrowed UTF-8 view over a `QuickJS` string, freed on drop.
/// Avoids heap-allocating a `String` for every JS path argument.
#[allow(unsafe_code)]
struct JsStr {
  ctx: *mut qjs::JSContext,
  ptr: *const c_char,
  len: usize,
}

#[allow(unsafe_code)]
impl JsStr {
  fn from_value(ctx: &Ctx<'_>, value: &Value<'_>, name: impl FnOnce() -> Cow<'static, str>) -> rquickjs::Result<Self> {
    if !value.is_string() {
      let n = name();
      return Err(invalid_arg_type(ctx, &n, "string", value));
    }
    let raw_ctx = ctx.as_raw().as_ptr();
    let mut len: qjs::size_t = 0;
    let ptr = unsafe { qjs::JS_ToCStringLen2(raw_ctx, &raw mut len, value.as_raw(), false) };
    if ptr.is_null() {
      return Err(rquickjs::Error::Exception);
    }
    Ok(Self {
      ctx: raw_ctx,
      ptr,
      len: usize::try_from(len).unwrap_or(0),
    })
  }

  fn as_str(&self) -> Cow<'_, str> {
    let bytes = unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) };
    String::from_utf8_lossy(bytes)
  }
}

#[allow(unsafe_code)]
impl Drop for JsStr {
  fn drop(&mut self) {
    unsafe { qjs::JS_FreeCString(self.ctx, self.ptr) };
  }
}

/// Node's `validateString`; a missing argument is `undefined`.
fn string_arg(ctx: &Ctx<'_>, value: Option<&Value<'_>>, name: &str) -> rquickjs::Result<String> {
  match value {
    Some(value) => match value.as_string() {
      Some(_) => super::render::text_of(value),
      None => Err(invalid_arg_type(ctx, name, "string", value)),
    },
    None => Err(invalid_arg_type(
      ctx,
      name,
      "string",
      &Value::new_undefined(ctx.clone()),
    )),
  }
}

fn string_args(ctx: &Ctx<'_>, values: &[Value<'_>], name: impl Fn(usize) -> String) -> rquickjs::Result<Vec<String>> {
  values
    .iter()
    .enumerate()
    .map(|(index, value)| string_arg(ctx, Some(value), &name(index)))
    .collect()
}

/// What `path.posix` resolves against: on Windows, Node's `posixCwd`, the
/// working directory with its separators turned and its drive dropped.
fn posix_cwd(cwd: &str) -> Cow<'_, str> {
  if !cfg!(windows) {
    return Cow::Borrowed(cwd);
  }
  let turned = cwd.replace('\\', "/");
  match turned.find('/') {
    Some(at) => Cow::Owned(turned[at..].to_string()),
    // `slice(indexOf('/'))` with no `/` keeps the last character.
    None => Cow::Owned(turned.chars().last().map_or_default(String::from)),
  }
}

/// Windows' per-drive working directory, `process.env['=C:']`, which
/// `cmd.exe` keeps and Node consults for a drive-relative path.
fn drive_cwd(ctx: &Ctx<'_>, drive: &str) -> Option<String> {
  let process: Object<'_> = ctx.globals().get("process").ok()?;
  let env: Object<'_> = process.get("env").ok()?;
  env
    .get::<_, Option<String>>(format!("={drive}"))
    .ok()
    .flatten()
    .filter(|dir| !dir.is_empty())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavour {
  Posix,
  Win32,
}

impl Flavour {
  fn resolve(self, ctx: &Ctx<'_>, args: &[String]) -> String {
    let cwd = cwd(ctx);
    match self {
      Self::Posix => posix::resolve(&posix_cwd(&cwd), args),
      Self::Win32 => win32::resolve(&cwd, &mut |drive| drive_cwd(ctx, drive), args),
    }
  }

  fn relative(self, ctx: &Ctx<'_>, from: &str, to: &str) -> String {
    let cwd = cwd(ctx);
    match self {
      Self::Posix => posix::relative(&posix_cwd(&cwd), from, to),
      Self::Win32 => win32::relative(&cwd, &mut |drive| drive_cwd(ctx, drive), from, to),
    }
  }

  fn parse(self, path: &str) -> Parsed {
    match self {
      Self::Posix => posix::parse(path),
      Self::Win32 => win32::parse(path),
    }
  }

  fn sep(self) -> char {
    match self {
      Self::Posix => '/',
      Self::Win32 => '\\',
    }
  }
}

/// Zero-alloc raw `QuickJS` C function for `path.posix.join`.
/// Avoids `Rest<Value>` `Vec` allocation, `JS_DupValue`/`JS_FreeValue` per arg,
/// and Rust heap allocations for paths up to 512 bytes.
#[allow(unsafe_code)]
unsafe extern "C" fn posix_join_cfunc(
  raw_ctx: *mut qjs::JSContext,
  _this: qjs::JSValue,
  argc: std::ffi::c_int,
  argv: *mut qjs::JSValue,
) -> qjs::JSValue {
  let Some(nn) = std::ptr::NonNull::new(raw_ctx) else {
    return qjs::JS_EXCEPTION;
  };
  let n = usize::try_from(argc).unwrap_or(0);
  if n == 0 {
    return unsafe { qjs::JS_NewStringLen(raw_ctx, c".".as_ptr(), 1) };
  }
  // Stack buffer for the joined input (falls back to Vec for long paths).
  const STACK_CAP: usize = 512;
  let mut stack_buf = [0u8; STACK_CAP];
  let mut stack_len = 0usize;
  let mut heap_buf: Vec<u8> = Vec::new();
  let mut use_heap = false;
  let mut non_empty = false;

  for i in 0..n {
    let raw_val = unsafe { *argv.add(i) };
    let tag = unsafe { qjs::JS_VALUE_GET_TAG(raw_val) };
    if tag != qjs::JS_TAG_STRING && tag != qjs::JS_TAG_STRING_ROPE {
      let ctx = unsafe { Ctx::from_raw(nn) };
      let dup = if unsafe { qjs::JS_VALUE_HAS_REF_COUNT(raw_val) } {
        unsafe { qjs::JS_DupValue(raw_ctx, raw_val) }
      } else {
        raw_val
      };
      let v = unsafe { Value::from_raw(ctx.clone(), dup) };
      let _ = invalid_arg_type(&ctx, "path", "string", &v);
      return qjs::JS_EXCEPTION;
    }
    let mut slen: qjs::size_t = 0;
    let ptr = unsafe { qjs::JS_ToCStringLen2(raw_ctx, &raw mut slen, raw_val, false) };
    if ptr.is_null() {
      return qjs::JS_EXCEPTION;
    }
    let blen = usize::try_from(slen).unwrap_or(0);
    if blen > 0 {
      let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), blen) };
      let need_sep = usize::from(non_empty);
      if !use_heap && stack_len + need_sep + blen <= STACK_CAP {
        if non_empty {
          stack_buf[stack_len] = b'/';
          stack_len += 1;
        }
        stack_buf[stack_len..stack_len + blen].copy_from_slice(bytes);
        stack_len += blen;
      } else {
        if !use_heap {
          heap_buf.reserve(stack_len + need_sep + blen + 64);
          heap_buf.extend_from_slice(&stack_buf[..stack_len]);
          use_heap = true;
        }
        if non_empty {
          heap_buf.push(b'/');
        }
        heap_buf.extend_from_slice(bytes);
      }
      non_empty = true;
    }
    unsafe { qjs::JS_FreeCString(raw_ctx, ptr) };
  }

  if !non_empty {
    return unsafe { qjs::JS_NewStringLen(raw_ctx, c".".as_ptr(), 1) };
  }
  let joined_bytes = if use_heap {
    heap_buf.as_slice()
  } else {
    &stack_buf[..stack_len]
  };
  let joined_str = String::from_utf8_lossy(joined_bytes);
  let normalized = posix::normalize(&joined_str);
  unsafe { qjs::JS_NewStringLen(raw_ctx, normalized.as_ptr().cast::<c_char>(), normalized.len() as _) }
}

/// Zero-alloc raw `QuickJS` C function for `path.posix.resolve`.
#[allow(unsafe_code)]
unsafe extern "C" fn posix_resolve_cfunc(
  raw_ctx: *mut qjs::JSContext,
  _this: qjs::JSValue,
  argc: std::ffi::c_int,
  argv: *mut qjs::JSValue,
) -> qjs::JSValue {
  let Some(nn) = std::ptr::NonNull::new(raw_ctx) else {
    return qjs::JS_EXCEPTION;
  };
  let ctx = unsafe { Ctx::from_raw(nn) };
  let n = usize::try_from(argc).unwrap_or(0);
  // Validate every argument is a string first (matching Node's left-to-right check).
  let mut guards: [Option<JsStr>; 8] = [const { None }; 8];
  let mut vec_guards: Vec<JsStr> = Vec::new();
  let use_vec = n > guards.len();
  if use_vec {
    vec_guards.reserve(n);
  }
  for i in 0..n {
    let raw_val = unsafe { *argv.add(i) };
    let tag = unsafe { qjs::JS_VALUE_GET_TAG(raw_val) };
    if tag != qjs::JS_TAG_STRING && tag != qjs::JS_TAG_STRING_ROPE {
      let dup = if unsafe { qjs::JS_VALUE_HAS_REF_COUNT(raw_val) } {
        unsafe { qjs::JS_DupValue(raw_ctx, raw_val) }
      } else {
        raw_val
      };
      let v = unsafe { Value::from_raw(ctx.clone(), dup) };
      let _ = invalid_arg_type(&ctx, &format!("paths[{i}]"), "string", &v);
      return qjs::JS_EXCEPTION;
    }
    let mut slen: qjs::size_t = 0;
    let ptr = unsafe { qjs::JS_ToCStringLen2(raw_ctx, &raw mut slen, raw_val, false) };
    if ptr.is_null() {
      return qjs::JS_EXCEPTION;
    }
    let guard = JsStr {
      ctx: raw_ctx,
      ptr,
      len: usize::try_from(slen).unwrap_or(0),
    };
    if use_vec {
      vec_guards.push(guard);
    } else if let Some(slot) = guards.get_mut(i) {
      *slot = Some(guard);
    }
  }
  let cwd = cwd(&ctx);
  let pcwd = posix_cwd(&cwd);
  let resolved = if use_vec {
    let cows: Vec<Cow<'_, str>> = vec_guards.iter().map(JsStr::as_str).collect();
    let slices: Vec<&str> = cows.iter().map(Cow::as_ref).collect();
    posix::resolve_slices(&pcwd, &slices)
  } else {
    let mut cows: [Cow<'_, str>; 8] = [const { Cow::Borrowed("") }; 8];
    let mut slices = [""; 8];
    for i in 0..n {
      if let Some(g) = &guards[i] {
        cows[i] = g.as_str();
      }
    }
    for i in 0..n {
      slices[i] = cows[i].as_ref();
    }
    posix::resolve_slices(&pcwd, &slices[..n])
  };
  unsafe { qjs::JS_NewStringLen(raw_ctx, resolved.as_ptr().cast::<c_char>(), resolved.len() as _) }
}

/// One flavour's functions on a fresh object.
#[allow(unsafe_code)]
fn flavour_object<'js>(ctx: &Ctx<'js>, flavour: Flavour) -> rquickjs::Result<Object<'js>> {
  let o = Object::new(ctx.clone())?;
  o.set("sep", flavour.sep().to_string())?;
  o.set("delimiter", if flavour == Flavour::Win32 { ";" } else { ":" })?;

  if flavour == Flavour::Posix {
    let raw_ctx = ctx.as_raw().as_ptr();
    let join_raw = unsafe {
      qjs::JS_NewCFunction2(
        raw_ctx,
        Some(posix_join_cfunc),
        c"join".as_ptr(),
        0,
        qjs::JSCFunctionEnum_JS_CFUNC_generic,
        0,
      )
    };
    o.set("join", unsafe { Value::from_raw(ctx.clone(), join_raw) })?;
    let resolve_raw = unsafe {
      qjs::JS_NewCFunction2(
        raw_ctx,
        Some(posix_resolve_cfunc),
        c"resolve".as_ptr(),
        0,
        qjs::JSCFunctionEnum_JS_CFUNC_generic,
        0,
      )
    };
    o.set("resolve", unsafe { Value::from_raw(ctx.clone(), resolve_raw) })?;
  } else {
    o.set(
      "join",
      Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<String> {
          let args = string_args(&ctx, &args.0, |_| "path".to_string())?;
          Ok(win32::join(&args))
        },
      )?
      .with_name("join")?,
    )?;
    o.set(
      "resolve",
      Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<String> {
          let args = string_args(&ctx, &args.0, |index| format!("paths[{index}]"))?;
          Ok(flavour.resolve(&ctx, &args))
        },
      )?
      .with_name("resolve")?,
    )?;
  }
  o.set(
    "normalize",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, path: Opt<Value<'js>>| -> rquickjs::Result<String> {
        let val = path.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
        let js_str = JsStr::from_value(&ctx, &val, || Cow::Borrowed("path"))?;
        let path = js_str.as_str();
        Ok(match flavour {
          Flavour::Posix => posix::normalize(&path),
          Flavour::Win32 => win32::normalize(&path),
        })
      },
    )?
    .with_name("normalize")?,
  )?;
  o.set(
    "isAbsolute",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, path: Opt<Value<'js>>| -> rquickjs::Result<bool> {
        let val = path.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
        let js_str = JsStr::from_value(&ctx, &val, || Cow::Borrowed("path"))?;
        let path = js_str.as_str();
        Ok(match flavour {
          Flavour::Posix => posix::is_absolute(&path),
          Flavour::Win32 => win32::is_absolute(&path),
        })
      },
    )?
    .with_name("isAbsolute")?,
  )?;
  o.set(
    "relative",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, from: Opt<Value<'js>>, to: Opt<Value<'js>>| -> rquickjs::Result<String> {
        let from = string_arg(&ctx, from.0.as_ref(), "from")?;
        let to = string_arg(&ctx, to.0.as_ref(), "to")?;
        Ok(flavour.relative(&ctx, &from, &to))
      },
    )?
    .with_name("relative")?,
  )?;
  o.set(
    "matchesGlob",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, path: Opt<Value<'js>>, pattern: Opt<Value<'js>>| -> rquickjs::Result<bool> {
        use crate::fs::glob::{Pattern, Separators};

        let path = string_arg(&ctx, path.0.as_ref(), "path")?;
        let pattern = string_arg(&ctx, pattern.0.as_ref(), "pattern")?;
        let separators = match flavour {
          Flavour::Posix => Separators::Slash,
          Flavour::Win32 => Separators::Both,
        };
        match Pattern::new(&pattern) {
          Ok(pattern) => Ok(pattern.matches(&path, separators)),
          Err(wrong) => Err(rquickjs::Exception::throw_type(&ctx, wrong.message())),
        }
      },
    )?
    .with_name("matchesGlob")?,
  )?;
  o.set(
    "dirname",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, path: Opt<Value<'js>>| -> rquickjs::Result<String> {
        let path = string_arg(&ctx, path.0.as_ref(), "path")?;
        Ok(match flavour {
          Flavour::Posix => posix::dirname(&path),
          Flavour::Win32 => win32::dirname(&path),
        })
      },
    )?
    .with_name("dirname")?,
  )?;
  o.set(
    "basename",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, path: Opt<Value<'js>>, suffix: Opt<Value<'js>>| -> rquickjs::Result<String> {
        let suffix = match suffix.0.filter(|suffix| !suffix.is_undefined()) {
          Some(suffix) => Some(string_arg(&ctx, Some(&suffix), "suffix")?),
          None => None,
        };
        let path = string_arg(&ctx, path.0.as_ref(), "path")?;
        Ok(match flavour {
          Flavour::Posix => posix::basename(&path, suffix.as_deref()),
          Flavour::Win32 => win32::basename(&path, suffix.as_deref()),
        })
      },
    )?
    .with_name("basename")?,
  )?;
  o.set(
    "extname",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, path: Opt<Value<'js>>| -> rquickjs::Result<String> {
        let path = string_arg(&ctx, path.0.as_ref(), "path")?;
        Ok(match flavour {
          Flavour::Posix => posix::extname(&path),
          Flavour::Win32 => win32::extname(&path),
        })
      },
    )?
    .with_name("extname")?,
  )?;
  o.set(
    "parse",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, path: Opt<Value<'js>>| -> rquickjs::Result<Object<'js>> {
        let parsed = flavour.parse(&string_arg(&ctx, path.0.as_ref(), "path")?);
        let o = Object::new(ctx)?;
        o.set("root", parsed.root)?;
        o.set("dir", parsed.dir)?;
        o.set("base", parsed.base)?;
        o.set("ext", parsed.ext)?;
        o.set("name", parsed.name)?;
        Ok(o)
      },
    )?
    .with_name("parse")?,
  )?;
  o.set(
    "format",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, bag: Opt<Value<'js>>| -> rquickjs::Result<String> {
        // Node's `validateObject`: an object, not null, not an array.
        let bag = bag.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
        let object = bag
          .as_object()
          .filter(|object| !object.is_array() && !bag.is_function())
          .cloned()
          .ok_or_else(|| invalid_arg_type(&ctx, "pathObject", "object", &bag))?;
        let field = |k: &str| -> String { object.get::<_, Option<String>>(k).ok().flatten().unwrap_or_default() };
        Ok(format_str(
          flavour.sep(),
          &field("root"),
          &field("dir"),
          &field("base"),
          &field("name"),
          &field("ext"),
        ))
      },
    )?
    .with_name("format")?,
  )?;
  o.set(
    "toNamespacedPath",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, path: Opt<Value<'js>>| -> rquickjs::Result<Value<'js>> {
        let path = path.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
        // Anything but a non-empty string comes back as it went in.
        let Some(text) = path.as_string().map(rquickjs::String::to_string).transpose()? else {
          return Ok(path);
        };
        if flavour == Flavour::Posix || text.is_empty() {
          return Ok(path);
        }
        let cwd = cwd(&ctx);
        let long = win32::to_namespaced_path(&cwd, &mut |drive| drive_cwd(&ctx, drive), &text);
        Ok(rquickjs::String::from_str(ctx.clone(), &long)?.into_value())
      },
    )?
    .with_name("toNamespacedPath")?,
  )?;
  Ok(o)
}

/// The realm's one `path` object, so every `require('path')`, the ES
/// module and `path/posix` / `path/win32` hand out the same objects, as
/// Node's do.
struct PathNamespace(rquickjs::Persistent<Object<'static>>);

// SAFETY: holds only a `Persistent`, which is lifetime-erased by
// construction.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for PathNamespace {
  type Changed<'to> = PathNamespace;
}

/// The `path` module object: the host's flavour, each flavour reaching
/// the other as Node's do. Built once per realm.
pub fn path_object<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  if let Some(held) = ctx.userdata::<PathNamespace>()
    && let Ok(path) = held.0.clone().restore(ctx)
  {
    return Ok(path);
  }
  let posix = flavour_object(ctx, Flavour::Posix)?;
  let win32 = flavour_object(ctx, Flavour::Win32)?;
  for flavour in [&posix, &win32] {
    flavour.set("posix", posix.clone())?;
    flavour.set("win32", win32.clone())?;
    // Node's legacy alias (DEP0080).
    flavour.set("_makeLong", flavour.get::<_, Value<'_>>("toNamespacedPath")?)?;
  }
  let path = if cfg!(windows) { win32 } else { posix };
  crate::utils::userdata::keep(ctx, PathNamespace(rquickjs::Persistent::save(ctx, path.clone())));
  Ok(path)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn format_follows_node_precedence() {
    assert_eq!(
      format_str('/', "/", "/home/user", "file.txt", "", ""),
      "/home/user/file.txt"
    );
    assert_eq!(format_str('/', "/", "", "", "file", ".txt"), "/file.txt");
    // Node joins a `dir` that is not the `root` with a separator, even `/`.
    assert_eq!(format_str('/', "", "/", "index.js", "", ""), "//index.js");
    assert_eq!(format_str('/', "", "", "", "x", "png"), "x.png");
    assert_eq!(
      format_str('\\', "C:\\", "C:\\path\\dir", "file.txt", "", ""),
      "C:\\path\\dir\\file.txt"
    );
  }

  #[test]
  fn posix_resolves_against_a_windows_cwd_without_its_drive() {
    if cfg!(windows) {
      assert_eq!(posix_cwd("C:\\fd\\ferridriver"), "/fd/ferridriver");
    } else {
      assert_eq!(posix_cwd("/fd/ferridriver"), "/fd/ferridriver");
    }
  }
}
