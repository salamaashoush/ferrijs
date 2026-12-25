//! The operations that read and write.

use rquickjs::{Ctx, IntoJs as _, Object, Result, Value};

use super::args::{
  Encoding, Given, Options, answer_bytes, data, encoding, is_absent, is_view, mode, not_data, options, path,
  text_bytes, view_bytes, view_memory,
};
use super::files::{self, Flags, with};
use super::work::{Failure, Work, done, number, value, values};
use crate::buffer::Buffer;
use crate::node::check;

/// The most one read asks for. A script picks the length, and a failed
/// allocation would end the process.
const MOST: usize = 64 * 1024 * 1024;
const DEFAULT: usize = 16 * 1024;

/// `validatePosition`: `None` for where the file is.
fn position(ctx: &Ctx<'_>, value: &Value<'_>, length: usize) -> Result<Option<u64>> {
  if is_absent(value) {
    return Ok(None);
  }
  if value.type_of() == rquickjs::Type::BigInt {
    let most = i128::from(i64::MAX) - i128::try_from(length).unwrap_or(0);
    let text: rquickjs::Coerced<String> = value.get()?;
    let at: i128 = text.0.parse().unwrap_or(i128::MAX);
    if at < -1 || at > most {
      let range = format!(">= -1 && <= {most}");
      return Err(check::out_of_range(ctx, "position", &range, value));
    }
    return Ok(u64::try_from(at).ok());
  }
  if !value.is_number() {
    return Err(check::invalid_type(ctx, "position", "of type bigint or integer", value));
  }
  let at = check::integer(ctx, value, "position", -1.0)?;
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and not negative.
  Ok((at >= 0.0).then_some(at as u64))
}

/// A position of a write, where anything but a number is where the file is.
fn write_position(value: &Value<'_>) -> Option<u64> {
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Not negative.
  value.as_number().filter(|at| *at >= 0.0).map(|at| at as u64)
}

/// `length | 0`
fn int32(value: &Value<'_>) -> Result<i64> {
  let number: rquickjs::Coerced<f64> = value.get()?;
  if !number.0.is_finite() {
    return Ok(0);
  }
  #[allow(clippy::cast_possible_truncation)] // Of the remainder, which fits.
  Ok(i64::from((number.0.trunc() % 4_294_967_296.0) as i64 as i32))
}

/// Where a read goes: `(buffer, offset, length, position)`, some of which may
/// come in an object.
fn read_into<'js>(given: &Given<'js>, makes_own: bool) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let fd = given.fd(0)?;
  let mut buffer = given.at(1);
  let mut offset = given.at(2);
  let mut length = given.at(3);
  let mut at = given.at(4);
  let mut within = None;
  if makes_own && !is_view(&buffer) {
    if !is_absent(&buffer) && (!buffer.is_object() || buffer.is_array() || buffer.is_function()) {
      return Err(check::invalid_type(ctx, "options", "of type object", &buffer));
    }
    let options = buffer.as_object().cloned();
    buffer = match &options {
      Some(options) => options.get("buffer")?,
      None => Value::new_undefined(ctx.clone()),
    };
    if buffer.is_undefined() {
      buffer = Buffer(vec![0; DEFAULT]).into_js(ctx)?;
    }
    within = Some(options);
  } else if let Some(options) = offset.as_object().filter(|_| !offset.is_function()) {
    within = Some(Some(options.clone()));
  }
  if !is_view(&buffer) {
    let expected = "an instance of Buffer, TypedArray, or DataView";
    return Err(check::invalid_type(ctx, "buffer", expected, &buffer));
  }
  if let Some(options) = within {
    let part = |name: &str| match &options {
      Some(options) => options.get(name),
      None => Ok(Value::new_undefined(ctx.clone())),
    };
    (offset, length, at) = (part("offset")?, part("length")?, part("position")?);
  }
  let size = view_memory(&buffer).map_or(0, |(_, size)| size);
  #[allow(clippy::cast_possible_truncation)] // Whole, and within what a double holds.
  let offset = if is_absent(&offset) {
    0
  } else {
    check::integer(ctx, &offset, "offset", 0.0)? as i64
  };
  let whole = i64::try_from(size).unwrap_or(i64::MAX);
  let length = if is_absent(&length) {
    whole - offset
  } else {
    int32(&length)?
  };
  let answer = move |ctx: &Ctx<'js>, count: usize, buffer: Value<'js>| Ok(vec![number(ctx, count)?, buffer]);
  if length == 0 {
    return Ok(done(answer(ctx, 0, buffer)?));
  }
  if size == 0 {
    let reason = "is empty and cannot be written";
    return Err(check::invalid_value(ctx, "TypeError", "buffer", &buffer, reason));
  }
  #[allow(clippy::cast_precision_loss)] // For the message.
  let refused = |range: &str| {
    let shown = (length as f64).into_js(ctx)?;
    Err(check::out_of_range(ctx, "length", range, &shown))
  };
  if length < 0 {
    return refused(">= 0");
  }
  if offset + length > whole {
    return refused(&format!("<= {}", whole - offset));
  }
  let (offset, length) = (
    usize::try_from(offset).unwrap_or(0),
    usize::try_from(length).unwrap_or(0),
  );
  let at = position(ctx, &at, length)?;
  if fd == 0 {
    // The host's standard input is not the script's to read.
    return Ok(done(answer(ctx, 0, buffer)?));
  }
  let file = files::get(ctx, fd);
  Ok(values(
    move || {
      let mut bytes = vec![0; length.min(MOST)];
      let count = with(file, "read", |file| files::read(file, &mut bytes, at))?;
      bytes.truncate(count);
      Ok(bytes)
    },
    move |ctx, bytes| {
      fill(&buffer, offset, &bytes);
      answer(ctx, bytes.len(), buffer)
    },
  ))
}

/// Put bytes into a view, as far as it still reaches.
#[allow(unsafe_code)]
fn fill(buffer: &Value<'_>, offset: usize, bytes: &[u8]) {
  let Some((start, size)) = view_memory(buffer) else {
    return;
  };
  let count = bytes.len().min(size.saturating_sub(offset));
  // SAFETY: within the memory of the view, as it is now.
  unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), start.add(offset.min(size)), count) };
}

pub(super) fn read_sync<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  // Fewer than four are the descriptor, the buffer and options.
  let third = given.at(2);
  if given.count() <= 3 && !is_absent(&third) && (!third.is_object() || third.is_array() || third.is_function()) {
    return Err(check::invalid_type(&given.ctx, "options", "of type object", &third));
  }
  if let Some(options) = third.as_object() {
    let offset: Value<'js> = options.get("offset")?;
    if offset.is_null() {
      return Err(check::invalid_type(&given.ctx, "offset", "of type number", &offset));
    }
  }
  read_into(given, false)
}

/// With a callback, it may bring no buffer where there are no more arguments
/// than options.
pub(super) fn read<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  read_into(given, given.count() <= 2)
}

pub(super) fn read_handle<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  read_into(given, true)
}

/// `validateBufferArray`
fn views<'js>(given: &Given<'js>) -> Result<Vec<Value<'js>>> {
  let list = given.at(1);
  let refused = || check::invalid_type(&given.ctx, "buffers", "an ArrayBufferView[]", &list);
  let views: Vec<Value<'js>> = list.as_array().ok_or_else(refused)?.iter().collect::<Result<_>>()?;
  if views.iter().all(is_view) {
    Ok(views)
  } else {
    Err(refused())
  }
}

pub(super) fn readv<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let fd = given.fd(0)?;
  let views = views(given)?;
  let at = write_position(&given.at(2));
  let list = given.at(1);
  let sizes: Vec<usize> = views
    .iter()
    .map(|view| view_memory(view).map_or(0, |(_, size)| size))
    .collect();
  let file = files::get(&given.ctx, fd);
  Ok(values(
    move || {
      let whole = sizes.iter().sum::<usize>();
      let mut bytes = vec![0; whole.min(MOST)];
      let count = with(file, "read", |file| files::read(file, &mut bytes, at))?;
      bytes.truncate(count);
      Ok(bytes)
    },
    move |ctx, bytes| {
      let mut rest = &bytes[..];
      for view in &views {
        let size = view_memory(view).map_or(0, |(_, size)| size).min(rest.len());
        let (part, more) = rest.split_at(size);
        fill(view, 0, part);
        rest = more;
      }
      Ok(vec![number(ctx, bytes.len())?, list])
    },
  ))
}

/// The bytes to write and where: `(view, offset, length, position)` or
/// `(text, position, encoding)`.
fn to_write(given: &Given<'_>) -> Result<(Vec<u8>, Option<u64>)> {
  let ctx = &given.ctx;
  let source = given.at(1);
  if source.is_string() {
    let named = given.at(3);
    let Ok(encoding) = encoding(ctx, &named) else {
      ctx.catch();
      let message = format!("Unknown encoding: {}", crate::node::render::text_of(&named)?);
      return Err(crate::node::coded(ctx, "TypeError", "ERR_UNKNOWN_ENCODING", &message));
    };
    let bytes = text_bytes(&source, encoding.as_ref())?;
    let text: String = if encoding == Some(Encoding::Text(crate::buffer::coding::Coding::Hex)) {
      source.get()?
    } else {
      String::new()
    };
    if !text.len().is_multiple_of(2) {
      let reason = format!("is invalid for data of length {}", text.len());
      return Err(check::invalid_value(
        ctx,
        "TypeError",
        "encoding",
        &given.at(3),
        &reason,
      ));
    }
    return Ok((bytes, write_position(&given.at(2))));
  }
  let Some((_, size)) = view_memory(&source) else {
    return Err(not_data(ctx, &source, "buffer"));
  };
  let (mut offset, mut length, mut at) = (given.at(2), given.at(3), given.at(4));
  if let Some(options) = offset.clone().as_object().filter(|_| !offset.is_function()) {
    (offset, length, at) = (options.get("offset")?, options.get("length")?, options.get("position")?);
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and not negative.
  let start = if is_absent(&offset) || offset.is_function() {
    0
  } else {
    check::integer(ctx, &offset, "offset", 0.0)? as usize
  };
  if start > size {
    return Err(check::out_of_range(ctx, "offset", &format!("<= {size}"), &offset));
  }
  let room = size - start;
  let count = match length.as_number() {
    None => room,
    #[allow(clippy::cast_precision_loss)] // No memory is that large.
    Some(count) if count > room as f64 => {
      return Err(check::out_of_range(ctx, "length", &format!("<= {room}"), &length));
    },
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and no more than there is.
    Some(_) => check::between(ctx, &length, "length", 0.0, f64::from(i32::MAX))? as usize,
  };
  let bytes = view_bytes(&source).unwrap_or_default();
  Ok((bytes[start..start + count].to_vec(), write_position(&at)))
}

/// The standard streams are the host's, reached as `process.stdout` is.
pub(super) fn to_standard<'js>(ctx: &Ctx<'js>, fd: i32, bytes: &[u8]) -> Result<bool> {
  if fd != 1 && fd != 2 {
    return Ok(false);
  }
  let name = if fd == 1 { "stdout" } else { "stderr" };
  let stream: Object<'js> = crate::node::process::process_object(ctx)?.get(name)?;
  let write: rquickjs::Function<'js> = stream.get("write")?;
  let text = String::from_utf8_lossy(bytes);
  write.call::<_, Value<'js>>((rquickjs::function::This(stream), text.as_ref()))?;
  Ok(true)
}

pub(super) fn write<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let fd = given.fd(0)?;
  let source = given.at(1);
  let (bytes, at) = to_write(given)?;
  if to_standard(ctx, fd, &bytes)? {
    return Ok(done(vec![number(ctx, bytes.len())?, source]));
  }
  let file = files::get(ctx, fd);
  Ok(values(
    move || with(file, "write", |file| files::write(file, &bytes, at)),
    move |ctx, count| Ok(vec![number(ctx, count)?, source]),
  ))
}

pub(super) fn writev<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let fd = given.fd(0)?;
  let bytes = views(given)?
    .iter()
    .flat_map(|view| view_bytes(view).unwrap_or_default().iter().copied())
    .collect::<Vec<u8>>();
  let list = given.at(1);
  let at = write_position(&given.at(2));
  if to_standard(ctx, fd, &bytes)? {
    return Ok(done(vec![number(ctx, bytes.len())?, list]));
  }
  let file = files::get(ctx, fd);
  Ok(values(
    move || with(file, "write", |file| files::write(file, &bytes, at)),
    move |ctx, count| Ok(vec![number(ctx, count)?, list]),
  ))
}

pub(super) fn refuse_aborted<'js>(ctx: &Ctx<'js>, signal: Option<&Object<'js>>) -> Result<()> {
  if check::is_aborted(signal)? {
    return Err(ctx.throw(check::abort_error(ctx, signal)?));
  }
  Ok(())
}

/// What a whole file is read from or written to.
pub(super) enum Whole {
  Path(std::path::PathBuf, Flags, u32),
  Open(Option<std::sync::Arc<std::fs::File>>),
}

impl Whole {
  pub fn of<'js>(given: &Given<'js>, options: &Options<'js>, default: &str) -> Result<Self> {
    let ctx = &given.ctx;
    let file = given.at(0);
    if let Some(fd) = file.as_number()
      && fd >= 0.0
      && fd.fract() == 0.0
    {
      return Ok(Self::Open(files::get(ctx, given.fd(0)?)));
    }
    let mode = mode(ctx, &options.get("mode")?, "mode", Some(0o666))?;
    let flag = options.get("flag")?;
    let flags = if check::truthy(&flag)? {
      Flags::parse(ctx, &flag, "options.flag", default)?
    } else {
      Flags::parse(ctx, &Value::new_undefined(ctx.clone()), "options.flag", default)?
    };
    let path = path(ctx, &file, "path")?;
    flags.check(ctx, &path)?;
    Ok(Self::Path(path, flags, mode))
  }

  pub fn open(self, syscall: &'static str) -> std::result::Result<std::sync::Arc<std::fs::File>, Failure> {
    match self {
      Self::Path(path, flags, mode) => flags.open(&path, mode).map(std::sync::Arc::new),
      Self::Open(file) => file.ok_or_else(|| Failure::call(files::bad(), syscall)),
    }
  }
}

/// Set when `signal` is aborted, for a read that may never come to an end.
fn giving_up<'js>(
  ctx: &Ctx<'js>,
  signal: Option<&Object<'js>>,
) -> Result<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> {
  let Some(signal) = signal else {
    return Ok(None);
  };
  let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
  let set = std::sync::Arc::clone(&flag);
  let listener = rquickjs::Function::new(ctx.clone(), move || {
    set.store(true, std::sync::atomic::Ordering::Relaxed);
  })?;
  crate::events::event_target::follow_abort(signal, listener.as_value(), true)?;
  Ok(Some(flag))
}

pub(super) fn read_file<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let options = given.options(1)?;
  let signal = options.signal()?;
  refuse_aborted(&given.ctx, signal.as_ref())?;
  if given.at(0).as_number() == Some(0.0) {
    let nothing = answer_bytes(&given.ctx, Vec::new(), options.encoding.as_ref())?;
    return Ok(done(vec![nothing]));
  }
  let whole = Whole::of(given, &options, "r")?;
  let encoding = options.encoding;
  let given_up = giving_up(&given.ctx, signal.as_ref())?;
  Ok(value(
    move || files::read_all(&*whole.open("read")?, given_up.as_deref()),
    move |ctx, bytes| {
      // What was aborted meanwhile is, though the bytes are there.
      refuse_aborted(ctx, signal.as_ref())?;
      answer_bytes(ctx, bytes, encoding.as_ref())
    },
  ))
}

pub(super) fn write_file<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  write_whole(given, "w")
}

pub(super) fn append_file<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  write_whole(given, "a")
}

fn write_whole<'js>(given: &Given<'js>, default: &str) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let options = options(ctx, &given.at(2))?;
  let flush = options.get("flush")?;
  let flush = !is_absent(&flush) && check::boolean(ctx, &flush, "options.flush")?;
  let bytes = data(ctx, &given.at(1), options.encoding.as_ref(), "data")?;
  let signal = options.signal()?;
  refuse_aborted(ctx, signal.as_ref())?;
  if let Some(fd) = crate::node::check::int(&given.at(0))
    && to_standard(ctx, fd, &bytes)?
  {
    return Ok(done(Vec::new()));
  }
  let whole = Whole::of(given, &options, default)?;
  let run = move || {
    let file = whole.open("write")?;
    files::write_all(&file, &bytes, None).map_err(|error| Failure::call(error, "write"))?;
    if flush {
      file.sync_all().map_err(|error| Failure::call(error, "fsync"))?;
    }
    Ok(())
  };
  Ok(values(run, move |ctx, ()| {
    refuse_aborted(ctx, signal.as_ref())?;
    Ok(Vec::new())
  }))
}

pub(super) fn open_as_blob<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  if given.at(1).is_null() {
    return Err(check::invalid_type(ctx, "options", "of type object", &given.at(1)));
  }
  let options = check::options(ctx, &given.at(1), "options")?;
  let kind: Value<'js> = match &options {
    Some(options) => options.get("type")?,
    None => Value::new_undefined(ctx.clone()),
  };
  let kind = if kind.is_undefined() {
    String::new()
  } else {
    check::string(ctx, &kind, "options.type")?;
    kind.get()?
  };
  let path = given.path(0)?;
  crate::permissions::check_read(ctx, &path)?;
  Ok(value(
    move || {
      let file = std::fs::File::open(&path).map_err(|error| Failure::on(error, "stat", &path))?;
      files::read_all(&file, None)
    },
    move |ctx, bytes| {
      let class: rquickjs::function::Constructor<'js> = ctx.globals().get("Blob")?;
      let options = Object::new(ctx.clone())?;
      options.set("type", kind)?;
      class.construct((vec![Buffer(bytes).into_js(ctx)?], options))
    },
  ))
}
