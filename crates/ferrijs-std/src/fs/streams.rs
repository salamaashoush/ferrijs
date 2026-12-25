//! `ReadStream` and `WriteStream`, after Node 27's `internal/fs/streams`.
//!
//! What they keep is in properties, which libraries read and write. They call the
//! functions of the `fs` they were given, if they were, and read and write
//! themselves otherwise.

use rquickjs::object::Property;
use rquickjs::{Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Symbol, Value};

use super::args::{Given, is_absent, mode, options, path};
use super::handle::{emit, fd_of, read_chunk};
use super::work::{tell_when_done, value};
use super::{data, files, ops};
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, accessor, apply, class, knowing_itself, methods, native};

/// The properties of a stream that are nobody else's business.
struct Hidden<'js> {
  /// The `fs` that was given.
  fs: Symbol<'js>,
  handle: Symbol<'js>,
  /// Whether something is being read or written, and the event that it is not.
  busy: Symbol<'js>,
  idle: Symbol<'js>,
}

#[derive(Clone)]
struct Loaded<'js>(std::rc::Rc<Hidden<'js>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

fn hidden<'js>(ctx: &Ctx<'js>) -> Result<std::rc::Rc<Hidden<'js>>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(std::rc::Rc::clone(&loaded.0));
  }
  let make: Function<'js> = ctx.globals().get("Symbol")?;
  let symbol = |name: &str| make.call::<_, Symbol<'js>>((name,));
  let made = std::rc::Rc::new(Hidden {
    fs: symbol("kFs")?,
    handle: symbol("kHandle")?,
    busy: symbol("kIsPerformingIO")?,
    idle: symbol("kIoDone")?,
  });
  crate::utils::userdata::keep(ctx, Loaded(std::rc::Rc::clone(&made)));
  Ok(made)
}

/// Stand the classes on those of `node:stream`, which load with the first.
fn stand<'js>(ctx: &Ctx<'js>, own: &Object<'js>, on: &str) -> Result<Object<'js>> {
  let base: Object<'js> = crate::node::stream::stream_namespace(ctx)?.get(on)?;
  if own.get_prototype().is_none_or(|prototype| prototype != base) {
    own.set_prototype(Some(&base))?;
    let prototype: Object<'js> = own.get("prototype")?;
    prototype.set_prototype(Some(&base.get("prototype")?))?;
  }
  Ok(base)
}

fn copied<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Object<'js>> {
  options(ctx, value)?;
  let copy = Object::new(ctx.clone())?;
  if value.is_string() {
    copy.set("encoding", value.clone())?;
  } else if let Some(given) = value.as_object().filter(|_| !value.is_function()) {
    // What it inherits too, as Node's `for in` has it.
    let mut line = vec![given.clone()];
    while let Some(next) = line.last().and_then(Object::get_prototype) {
      line.push(next);
    }
    for object in line.iter().rev() {
      for entry in object.props::<Value<'js>, Value<'js>>() {
        let (name, _) = entry?;
        let value: Value<'js> = given.get(name.clone())?;
        copy.set(name, value)?;
      }
    }
  }
  Ok(copy)
}

fn function_of<'js>(ctx: &Ctx<'js>, fs: &Object<'js>, name: &str) -> Result<()> {
  check::function(ctx, &fs.get(name)?, &format!("options.fs.{name}"))
}

/// What both kinds do about their file: a path to open or a descriptor.
fn attach<'js>(
  ctx: &Ctx<'js>,
  this: &Object<'js>,
  file: &Value<'js>,
  options: &Object<'js>,
  flags: &str,
) -> Result<Object<'js>> {
  let hidden = hidden(ctx)?;
  let own =
    |name: &Symbol<'js>, value: Value<'js>| this.prop(name.clone(), Property::from(value).configurable().writable());
  let fd: Value<'js> = options.get("fd")?;
  let windows: Value<'js> = options.get("windowsHandle")?;
  if !is_absent(&windows) {
    if !is_absent(&fd) {
      let message = "Option \"windowsHandle\" cannot be used in combination with option \"fd\"";
      return Err(coded(ctx, "TypeError", "ERR_INCOMPATIBLE_OPTION_PAIR", message));
    }
    let message =
      "The feature windowsHandle is unavailable on the current platform, which is being used to run Node.js";
    return Err(coded(ctx, "TypeError", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message));
  }
  let given: Value<'js> = options.get("fs")?;
  let ours = super::fs_object(ctx)?;
  let fs = match given.as_object() {
    Some(fs) => fs.clone(),
    None => ours,
  };
  own(&hidden.busy, Value::new_bool(ctx.clone(), false))?;
  if is_absent(&fd) {
    own(&hidden.fs, fs.clone().into_value())?;
    this.set("fd", Value::new_null(ctx.clone()))?;
    function_of(ctx, &fs, "open")?;
    let named = path(ctx, file, "path")?;
    let shown = if file.is_object() && crate::utils::raw::Ref::of(file).bytes().is_none() {
      super::args::answer_name(ctx, named.as_os_str(), None)?
    } else {
      file.clone()
    };
    this.set("path", shown)?;
    let asked: Value<'js> = options.get("flags")?;
    if asked.is_undefined() {
      this.set("flags", flags)?;
    } else {
      this.set("flags", asked)?;
    }
    this.set("mode", mode(ctx, &options.get("mode")?, "options.mode", Some(0o666))?)?;
    return Ok(fs);
  }
  let number = if let Some(number) = fd_of(&fd) {
    if !is_absent(&given) {
      let message = "The FileHandle with fs method is not implemented";
      return Err(coded(ctx, "Error", "ERR_METHOD_NOT_IMPLEMENTED", message));
    }
    own(&hidden.handle, fd.clone())?;
    number
  } else if fd.is_number() {
    super::args::fd(ctx, &fd, "fd")?
  } else {
    let expected = "of type number or an instance of FileHandle";
    return Err(check::invalid_type(ctx, "options.fd", expected, &fd));
  };
  own(&hidden.fs, fs.clone().into_value())?;
  this.set("fd", number)?;
  Ok(fs)
}

/// Make it a stream, which may refuse, and have the end of its handle be its own.
fn found<'js>(this: &Object<'js>, base: &Object<'js>, options: Object<'js>) -> Result<()> {
  let ctx = this.ctx();
  let Some(handle) = handle_of(this)? else {
    return apply(base.as_value(), this.as_value(), &[options.into_value()]).map(drop);
  };
  let ends = native(ctx, "", 0, &[this.clone().into_value()], |call| {
    let stream: Object<'_> = call.held_as(0)?;
    let close: Function<'_> = stream.get("close")?;
    close.call((rquickjs::function::This(stream),))
  })?;
  let handle: Object<'js> = handle.get()?;
  apply(base.as_value(), this.as_value(), &[options.into_value()])?;
  let on: Function<'js> = handle.get("on")?;
  on.call::<_, Value<'js>>((rquickjs::function::This(handle), "close", ends))?;
  Ok(())
}

fn ends<'js>(options: &Object<'js>) -> Result<bool> {
  let auto: Value<'js> = options.get("autoClose")?;
  let auto = if auto.is_undefined() {
    true
  } else {
    check::truthy(&auto)?
  };
  options.set("autoDestroy", auto)?;
  Ok(auto)
}

fn whole<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<()> {
  check::integer(ctx, value, name, 0.0).map(drop)
}

fn instance<'js>(call: &Call<'_, 'js>) -> Result<std::result::Result<Object<'js>, Value<'js>>> {
  let prototype: Object<'js> = call.held_as(0)?;
  let this = call.this();
  let own: Object<'js> = prototype.get("constructor")?;
  let is_ours = this.as_object().is_some_and(|this| {
    if this.is_function() {
      return true;
    }
    let mut line = this.get_prototype();
    while let Some(one) = line {
      if one == prototype {
        return true;
      }
      line = one.get_prototype();
    }
    false
  });
  if is_ours && let Some(made) = call.made(&prototype)? {
    return Ok(Ok(made));
  }
  let class: rquickjs::function::Constructor<'js> = own.into_value().get()?;
  Ok(Err(class.construct((call.arg(0), call.arg(1)))?))
}

const READ_STREAM: Native = |call| {
  let ctx = call.ctx();
  let prototype: Object<'_> = call.held_as(0)?;
  let base = stand(ctx, &prototype.get("constructor")?, "Readable")?;
  let this = match instance(&call)? {
    Ok(this) => this,
    Err(made) => return Ok(made),
  };
  let options = copied(ctx, &call.arg(1))?;
  if options.get::<_, Value<'_>>("highWaterMark")?.is_undefined() {
    let mark = crate::node::streams::user_high_water_mark(ctx)?.unwrap_or(65_536.0);
    options.set("highWaterMark", mark)?;
  }
  let fs = attach(ctx, &this, &call.arg(0), &options, "r")?;
  let closes = ends(&options)?;
  function_of(ctx, &fs, "read")?;
  if closes {
    function_of(ctx, &fs, "close")?;
  }
  let (start, end): (Value<'_>, Value<'_>) = (options.get("start")?, options.get("end")?);
  this.set("start", start.clone())?;
  this.set("end", end.clone())?;
  this.set("pos", rquickjs::Undefined)?;
  this.set("bytesRead", 0)?;
  if !start.is_undefined() {
    whole(ctx, &start, "start")?;
    this.set("pos", start.clone())?;
  }
  if end.is_undefined() {
    this.set("end", f64::INFINITY)?;
  } else if end.as_number() != Some(f64::INFINITY) {
    whole(ctx, &end, "end")?;
    if let (Some(from), Some(to)) = (start.as_number(), end.as_number())
      && from > to
    {
      return Err(check::out_of_range(
        ctx,
        "start",
        &format!("<= \"end\" (here: {to})"),
        &start,
      ));
    }
  }
  found(&this, &base, options)?;
  Ok(this.into_value())
};

const WRITE_STREAM: Native = |call| {
  let ctx = call.ctx();
  let prototype: Object<'_> = call.held_as(0)?;
  let base = stand(ctx, &prototype.get("constructor")?, "Writable")?;
  let this = match instance(&call)? {
    Ok(this) => this,
    Err(made) => return Ok(made),
  };
  let options = copied(ctx, &call.arg(1))?;
  options.set("decodeStrings", true)?;
  let fs = attach(ctx, &this, &call.arg(0), &options, "w")?;
  let closes = ends(&options)?;
  let (write, writev): (Value<'_>, Value<'_>) = (fs.get("write")?, fs.get("writev")?);
  if !check::truthy(&write)? && !check::truthy(&writev)? {
    return Err(check::invalid_type(ctx, "options.fs.write", "of type function", &write));
  }
  for (name, function, own) in [("write", &write, "_write"), ("writev", &writev, "_writev")] {
    if check::truthy(function)? {
      function_of(ctx, &fs, name)?;
    } else {
      this.set(own, Value::new_null(ctx.clone()))?;
    }
  }
  if closes {
    function_of(ctx, &fs, "close")?;
  }
  let flush: Value<'_> = options.get("flush")?;
  if is_absent(&flush) {
    this.set("flush", false)?;
  } else {
    check::boolean(ctx, &flush, "options.flush")?;
    function_of(ctx, &fs, "fsync")?;
    this.set("flush", flush)?;
  }
  let start: Value<'_> = options.get("start")?;
  this.set("start", start.clone())?;
  this.set("pos", rquickjs::Undefined)?;
  this.set("bytesWritten", 0)?;
  if !start.is_undefined() {
    whole(ctx, &start, "start")?;
    this.set("pos", start)?;
  }
  let encoding: Value<'_> = options.get("encoding")?;
  let is_buffer = encoding.get::<String>().is_ok_and(|encoding| encoding == "buffer");
  if is_buffer && handle_of(&this)?.is_some() {
    let message = "Unknown encoding: buffer";
    return Err(coded(ctx, "TypeError", "ERR_UNKNOWN_ENCODING", message));
  }
  found(&this, &base, options)?;
  if check::truthy(&encoding)? {
    let set: Function<'_> = this.get("setDefaultEncoding")?;
    set.call::<_, Value<'_>>((rquickjs::function::This(this.clone()), encoding))?;
  }
  Ok(this.into_value())
};

/// The `fs` of a stream, unless it is ours with the function `name` as it was.
fn other<'js>(this: &Object<'js>, name: &str) -> Result<Option<Object<'js>>> {
  let ctx = this.ctx();
  let fs: Object<'js> = this.get(hidden(ctx)?.fs.clone())?;
  let function: Value<'js> = fs.get(name)?;
  Ok((!super::is_original(ctx, name, &function)?).then_some(fs))
}

fn handle_of<'js>(this: &Object<'js>) -> Result<Option<Value<'js>>> {
  let handle: Value<'js> = this.get(hidden(this.ctx())?.handle.clone())?;
  Ok((!is_absent(&handle)).then_some(handle))
}

const CONSTRUCT: Native = |call| {
  let ctx = call.ctx();
  let this: Object<'_> = call.this().get()?;
  let callback = call.arg(0);
  if this.get::<_, Value<'_>>("fd")?.is_number() {
    apply(&callback, this.as_value(), &[])?;
    return call.undefined();
  }
  let opens: Value<'_> = this.get("open")?;
  if opens.is_function() {
    // Older libraries open the file themselves and say so with an event.
    let held = [this.clone().into_value(), callback, this.get("emit")?];
    let emit = native(ctx, "emit", 1, &held, |call| {
      let this: Object<'_> = call.held_as(0)?;
      let (callback, original) = (call.held(1), call.held(2));
      let name: Option<String> = call.arg(0).get().ok();
      match name.as_deref() {
        Some("open") => {
          this.set("emit", original.clone())?;
          apply(&callback, this.as_value(), &[])?;
          apply(&original, this.as_value(), &call.args(0))
        },
        Some("error") => {
          this.set("emit", original)?;
          apply(&callback, this.as_value(), &[call.arg(1)])
        },
        _ => apply(&original, this.as_value(), &call.args(0)),
      }
    })?;
    this.set("emit", emit)?;
    apply(&opens, this.as_value(), &[])?;
    return call.undefined();
  }
  let held = [this.clone().into_value(), callback];
  let opened = native(ctx, "", 2, &held, |call| {
    let this: Object<'_> = call.held_as(0)?;
    let (error, callback) = (call.arg(0), call.held(1));
    if check::truthy(&error)? {
      return apply(&callback, this.as_value(), &[error]);
    }
    this.set("fd", call.arg(1))?;
    apply(&callback, this.as_value(), &[])?;
    let send: Function<'_> = this.get("emit")?;
    send.call::<_, Value<'_>>((
      rquickjs::function::This(this.clone()),
      "open",
      this.get::<_, Value<'_>>("fd")?,
    ))?;
    emit(this.as_value(), "ready")?;
    call.undefined()
  })?;
  let args = [this.get("path")?, this.get("flags")?, this.get("mode")?];
  if let Some(fs) = other(&this, "open")? {
    let open: Value<'_> = fs.get("open")?;
    let [path, flags, mode] = args;
    apply(&open, fs.as_value(), &[path, flags, mode, opened.into_value()])?;
    return call.undefined();
  }
  super::work_or_tell(ctx, ops::open(&Given::new(ctx, args.to_vec())), opened)?;
  call.undefined()
};

fn set_busy(this: &Object<'_>, busy: bool) -> Result<()> {
  this.set(hidden(this.ctx())?.busy.clone(), busy)
}

fn is_destroyed(this: &Object<'_>) -> Result<bool> {
  check::truthy(&this.get("destroyed")?)
}

/// Say that what kept a destroyed stream from closing is over.
fn say_idle<'js>(this: &Object<'js>, error: Value<'js>) -> Result<()> {
  let send: Function<'js> = this.get("emit")?;
  let idle = hidden(this.ctx())?.idle.clone();
  send.call::<_, Value<'js>>((rquickjs::function::This(this.clone()), idle, error))?;
  Ok(())
}

const READ: Native = |call| {
  const MOST: f64 = 64.0 * 1024.0 * 1024.0;
  let ctx = call.ctx();
  let this: Object<'_> = call.this().get()?;
  let asked = call.arg(0).as_number().filter(|size| *size > 0.0).unwrap_or(65_536.0);
  let (end, at): (f64, Value<'_>) = (this.get("end")?, this.get("pos")?);
  let left = match at.as_number() {
    Some(at) => end - at + 1.0,
    None => end - this.get::<_, f64>("bytesRead")? + 1.0,
  };
  let size = left.min(asked).min(MOST);
  if size <= 0.0 {
    push(&this, Value::new_null(ctx.clone()))?;
    return call.undefined();
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Between nothing and `MOST`.
  let length = size as usize;
  let read = native(ctx, "", 3, &[this.clone().into_value()], |call| {
    let ctx = call.ctx();
    let this: Object<'_> = call.held_as(0)?;
    set_busy(&this, false)?;
    let (error, count, buffer) = (call.arg(0), call.arg(1), call.arg(2));
    if is_destroyed(&this)? {
      say_idle(&this, error)?;
      return call.undefined();
    }
    if check::truthy(&error)? {
      crate::node::streams::error_or_destroy(ctx, &this, &error)?;
      return call.undefined();
    }
    let count = count.as_number().unwrap_or(0.0);
    if count <= 0.0 {
      push(&this, Value::new_null(ctx.clone()))?;
      return call.undefined();
    }
    if let Some(at) = this.get::<_, Value<'_>>("pos")?.as_number() {
      this.set("pos", at + count)?;
    }
    this.set("bytesRead", this.get::<_, f64>("bytesRead")? + count)?;
    let object: Object<'_> = buffer.get()?;
    let chunk = if (object.get::<_, f64>("length")? - count).abs() < 1.0 {
      buffer
    } else {
      let cut: Function<'_> = object.get("subarray")?;
      cut.call((rquickjs::function::This(object), 0, count))?
    };
    push(&this, chunk)?;
    call.undefined()
  })?;
  set_busy(&this, true)?;
  if let Some(fs) = other(&this, "read")? {
    let buffer = crate::buffer::Buffer(vec![0; length]).into_js(ctx)?;
    let args = [
      this.get("fd")?,
      buffer,
      0.into_js(ctx)?,
      size.into_js(ctx)?,
      at,
      read.into_value(),
    ];
    apply(&fs.get("read")?, fs.as_value(), &args)?;
    return call.undefined();
  }
  if let Some(handle) = handle_of(&this)?
    && let Some(method) = super::handle::replaced(&handle, "read")?
  {
    let buffer = crate::buffer::Buffer(vec![0; length]).into_js(ctx)?;
    let args = [buffer, 0.into_js(ctx)?, size.into_js(ctx)?, at];
    through_handle(&handle, &method, &args, ("bytesRead", "buffer"), read.into_value())?;
    return call.undefined();
  }
  let position = position(&at);
  let fd = crate::node::check::int(&this.get::<_, Value<'_>>("fd")?).unwrap_or(-1);
  tell_when_done(ctx, read_chunk(ctx, fd, length, position), read);
  call.undefined()
};

/// Call a method that a script put on a handle, and tell `callback` what its
/// promise came to.
fn through_handle<'js>(
  handle: &Value<'js>,
  method: &Value<'js>,
  args: &[Value<'js>],
  (count, of): (&str, &str),
  callback: Value<'js>,
) -> Result<()> {
  let ctx = handle.ctx();
  let promise: Object<'js> = apply(method, handle, args)?.get()?;
  let held = [callback, count.into_js(ctx)?, of.into_js(ctx)?];
  let kept = native(ctx, "", 1, &held, |call| {
    let answer: Object<'_> = call.arg(0).get()?;
    let args = [
      Value::new_null(call.ctx().clone()),
      answer.get(call.held(1))?,
      answer.get(call.held(2))?,
    ];
    apply(&call.held(0), &call.undefined()?, &args)
  })?;
  let broken = native(ctx, "", 1, &held[..1], |call| {
    apply(&call.held(0), &call.undefined()?, &[call.arg(0)])
  })?;
  let then: Function<'js> = promise.get("then")?;
  then.call::<_, Value<'js>>((rquickjs::function::This(promise), kept, broken))?;
  Ok(())
}

fn position(at: &Value<'_>) -> Option<u64> {
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Not negative.
  at.as_number().filter(|at| *at >= 0.0).map(|at| at as u64)
}

fn push<'js>(this: &Object<'js>, chunk: Value<'js>) -> Result<()> {
  let push: Function<'js> = this.get("push")?;
  push.call::<_, Value<'js>>((rquickjs::function::This(this.clone()), chunk))?;
  Ok(())
}

const DESTROY: Native = |call| {
  let this: Object<'_> = call.this().get()?;
  let (error, callback) = (call.arg(0), call.arg(1));
  let hidden = hidden(call.ctx())?;
  if !check::truthy(&this.get(hidden.busy.clone())?)? {
    close(&this, error, callback)?;
    return call.undefined();
  }
  let held = [this.clone().into_value(), error, callback];
  let later = native(call.ctx(), "", 1, &held, |call| {
    let error = call.held(1);
    let error = if check::truthy(&error)? { error } else { call.arg(0) };
    close(&call.held_as(0)?, error, call.held(2))?;
    call.undefined()
  })?;
  let once: Function<'_> = this.get("once")?;
  once.call::<_, Value<'_>>((rquickjs::function::This(this), hidden.idle.clone(), later))?;
  call.undefined()
};

/// Close the file, after making it safe where that was asked for.
fn close<'js>(this: &Object<'js>, error: Value<'js>, callback: Value<'js>) -> Result<()> {
  let ctx = this.ctx();
  let fd: Value<'js> = this.get("fd")?;
  if is_absent(&fd) {
    apply(&callback, this.as_value(), &[error])?;
    return Ok(());
  }
  if check::truthy(&this.get("flush")?)? {
    let held = [this.clone().into_value(), error, callback];
    let flushed = native(ctx, "", 1, &held, |call| {
      let error = call.held(1);
      let error = if check::truthy(&error)? { error } else { call.arg(0) };
      close_file(&call.held_as(0)?, error, call.held(2))?;
      call.undefined()
    })?;
    if let Some(fs) = other(this, "fsync")? {
      apply(&fs.get("fsync")?, fs.as_value(), &[fd, flushed.into_value()])?;
    } else {
      super::work_or_tell(ctx, ops::fsync(&Given::new(ctx, vec![fd])), flushed)?;
    }
    return Ok(());
  }
  close_file(this, error, callback)
}

fn close_file<'js>(this: &Object<'js>, error: Value<'js>, callback: Value<'js>) -> Result<()> {
  let ctx = this.ctx();
  let fd: Value<'js> = this.get("fd")?;
  let done = native(ctx, "", 1, &[error, callback], |call| {
    let own = call.arg(0);
    let error = if check::truthy(&own)? { own } else { call.held(0) };
    apply(&call.held(1), &call.undefined()?, &[error])
  })?;
  let gone = || this.set("fd", Value::new_null(ctx.clone()));
  if let Some(handle) = handle_of(this)? {
    gone()?;
    // The handle closes the file, and may have been told to already.
    let closed: rquickjs::Object<'js> = super::handle::close(ctx, &handle)?.get()?;
    let then: Function<'js> = closed.get("then")?;
    let kept = native(ctx, "", 0, &[done.clone().into_value()], |call| {
      apply(&call.held(0), &call.undefined()?, &[])
    })?;
    then.call::<_, Value<'js>>((rquickjs::function::This(closed), kept, done))?;
    return Ok(());
  }
  if let Some(fs) = other(this, "close")? {
    // It may look at the stream, which has its descriptor until this returns.
    apply(&fs.get("close")?, fs.as_value(), &[fd, done.into_value()])?;
    return gone();
  }
  gone()?;
  super::work_or_tell(ctx, ops::close(&Given::new(ctx, vec![fd])), done)
}

/// The chunks as one, and how to say that they are written.
fn write_chunks<'js>(this: &Object<'js>, chunks: Vec<Value<'js>>, callback: Value<'js>, vectored: bool) -> Result<()> {
  let ctx = this.ctx();
  let mut size = 0;
  for chunk in &chunks {
    size += super::args::view_bytes(chunk).map_or(0, <[u8]>::len);
  }
  let at: Value<'js> = this.get("pos")?;
  let size = number(size);
  if let Some(at) = at.as_number() {
    this.set("pos", at + size)?;
  }
  let done = native(ctx, "", 1, &[this.clone().into_value(), callback], |call| {
    let this: Object<'_> = call.held_as(0)?;
    set_busy(&this, false)?;
    let error = call.arg(0);
    let destroyed = is_destroyed(&this)?;
    let args = if error.is_undefined() {
      vec![]
    } else {
      vec![error.clone()]
    };
    apply(&call.held(1), this.as_value(), &args)?;
    if destroyed {
      say_idle(&this, error)?;
    }
    call.undefined()
  })?;
  set_busy(this, true)?;
  let name = if vectored { "writev" } else { "write" };
  if let Some(fs) = other(this, name)? {
    return write_through(this, &fs, chunks, size, at, done.into_value(), vectored);
  }
  if let Some(handle) = handle_of(this)?
    && let Some(method) = super::handle::replaced(&handle, name)?
  {
    let args = if vectored {
      vec![chunks.into_js(ctx)?, at]
    } else {
      let chunk = chunks.into_iter().next();
      vec![chunk.into_js(ctx)?, 0.into_js(ctx)?, size.into_js(ctx)?, at]
    };
    let of = if vectored { "buffers" } else { "buffer" };
    let answered = native(ctx, "", 1, &[done.into_value()], |call| {
      let error = call.arg(0);
      let args = if is_absent(&error) { vec![] } else { vec![error] };
      apply(&call.held(0), &call.undefined()?, &args)
    })?;
    return through_handle(&handle, &method, &args, ("bytesWritten", of), answered.into_value());
  }
  let bytes: Vec<u8> = chunks
    .iter()
    .flat_map(|chunk| super::args::view_bytes(chunk).unwrap_or_default().iter().copied())
    .collect();
  let fd = crate::node::check::int(&this.get::<_, Value<'js>>("fd")?).unwrap_or(-1);
  if data::to_standard(ctx, fd, &bytes)? {
    crate::uncaught::queue(ctx, &done, &[])?;
    return Ok(());
  }
  let file = files::get(ctx, fd);
  let position = position(&at);
  let whose = this.clone();
  let work = value(
    move || files::with(file, "write", |file| files::write_all(file, &bytes, position)),
    move |ctx, ()| {
      whose.set("bytesWritten", whose.get::<_, f64>("bytesWritten")? + size)?;
      Ok(Value::new_undefined(ctx.clone()))
    },
  );
  let answered = native(ctx, "", 1, &[done.into_value()], |call| {
    let error = call.arg(0);
    let args = if is_absent(&error) { vec![] } else { vec![error] };
    apply(&call.held(0), &call.undefined()?, &args)
  })?;
  tell_when_done(ctx, work, answered);
  Ok(())
}

#[allow(clippy::cast_precision_loss)] // No memory is that large.
fn number(size: usize) -> f64 {
  size as f64
}

/// Write through a given `fs`, which may write less than it is asked to.
fn write_through<'js>(
  this: &Object<'js>,
  fs: &Object<'js>,
  chunks: Vec<Value<'js>>,
  size: f64,
  at: Value<'js>,
  done: Value<'js>,
  vectored: bool,
) -> Result<()> {
  let ctx = this.ctx();
  let held = [
    this.clone().into_value(),
    fs.clone().into_value(),
    size.into_js(ctx)?,
    at.clone(),
    done,
    vectored.into_js(ctx)?,
    0.into_js(ctx)?,
  ];
  let written = knowing_itself(ctx, "", 3, &held, |call| {
    let ctx = call.ctx();
    let this: Object<'_> = call.held_as(0)?;
    let (mut error, mut count) = (call.arg(0), call.arg(1).as_number().unwrap_or(0.0));
    if let Some(object) = error.as_object()
      && object
        .get::<_, Value<'_>>("code")?
        .get::<String>()
        .is_ok_and(|code| code == "EAGAIN")
    {
      error = Value::new_null(ctx.clone());
      count = 0.0;
    }
    if check::truthy(&error)? || is_destroyed(&this)? {
      let error = if check::truthy(&error)? {
        error
      } else {
        let name = if call.held_ref(5).is_true() { "writev" } else { "write" };
        let message = format!("Cannot call {name} after a stream was destroyed");
        crate::node::make_error(ctx, "Error", Some("ERR_STREAM_DESTROYED"), &message)?
      };
      return apply(&call.held(4), &call.undefined()?, &[error]);
    }
    this.set("bytesWritten", this.get::<_, f64>("bytesWritten")? + count)?;
    let tries = if count > 0.0 {
      0
    } else {
      call.held(6).as_int().unwrap_or(0) + 1
    };
    let left = call.held(2).as_number().unwrap_or(0.0) - count;
    if tries > 5 {
      let name = if call.held_ref(5).is_true() { "writev" } else { "write" };
      let message = format!("A system error occurred: {name} failed");
      let error = crate::node::make_error(ctx, "Error", Some("ERR_SYSTEM_ERROR"), &message)?;
      return apply(&call.held(4), &call.undefined()?, &[error]);
    }
    if left <= 0.0 {
      return apply(&call.held(4), &call.undefined()?, &[]);
    }
    call.hold(2, left.into_js(ctx)?);
    call.hold(6, tries.into_js(ctx)?);
    if let Some(at) = call.held(3).as_number() {
      call.hold(3, (at + count).into_js(ctx)?);
    }
    let vectored = call.held_ref(5).is_true();
    let rest = if vectored {
      let buffer: Object<'_> = ctx.globals().get("Buffer")?;
      let joined: Object<'_> = buffer.get::<_, Function<'_>>("concat")?.call((call.arg(2),))?;
      rest_of(&joined, count)?
    } else {
      rest_of(&call.arg(2).get()?, count)?
    };
    hand_over(
      &call.held_as(1)?,
      &this,
      vec![rest],
      left,
      &call.held(3),
      &call.held(7),
      vectored,
    )?;
    call.undefined()
  })?;
  hand_over(fs, this, chunks, size, &at, written.as_value(), vectored)
}

fn rest_of<'js>(buffer: &Object<'js>, from: f64) -> Result<Value<'js>> {
  let cut: Function<'js> = buffer.get("subarray")?;
  cut.call((rquickjs::function::This(buffer.clone()), from))
}

fn hand_over<'js>(
  fs: &Object<'js>,
  this: &Object<'js>,
  chunks: Vec<Value<'js>>,
  size: f64,
  at: &Value<'js>,
  callback: &Value<'js>,
  vectored: bool,
) -> Result<()> {
  let ctx = this.ctx();
  let fd: Value<'js> = this.get("fd")?;
  if vectored {
    let args = [fd, chunks.into_js(ctx)?, at.clone(), callback.clone()];
    apply(&fs.get("writev")?, fs.as_value(), &args)?;
    return Ok(());
  }
  let chunk = chunks
    .into_iter()
    .next()
    .unwrap_or_else(|| Value::new_undefined(ctx.clone()));
  let args = [
    fd,
    chunk,
    0.into_js(ctx)?,
    size.into_js(ctx)?,
    at.clone(),
    callback.clone(),
  ];
  apply(&fs.get("write")?, fs.as_value(), &args)?;
  Ok(())
}

const WRITE: Native = |call| {
  write_chunks(&call.this().get()?, vec![call.arg(0)], call.arg(2), false)?;
  call.undefined()
};

const WRITEV: Native = |call| {
  let entries: Vec<Object<'_>> = call.arg(0).get()?;
  let chunks = entries.iter().map(|entry| entry.get("chunk")).collect::<Result<_>>()?;
  write_chunks(&call.this().get()?, chunks, call.arg(1), true)?;
  call.undefined()
};

const CLOSE_READ: Native = |call| {
  let this: Object<'_> = call.this().get()?;
  let callback = call.arg(0);
  if callback.is_function() {
    let finished: Function<'_> = crate::node::stream::stream_namespace(call.ctx())?.get("finished")?;
    finished.call::<_, Value<'_>>((this.clone(), callback))?;
  }
  let destroy: Function<'_> = this.get("destroy")?;
  destroy.call::<_, Value<'_>>((rquickjs::function::This(this),))?;
  call.undefined()
};

const CLOSE_WRITE: Native = |call| {
  let this: Object<'_> = call.this().get()?;
  let callback = call.arg(0);
  if callback.is_function() {
    if check::truthy(&this.get("closed")?)? {
      crate::uncaught::queue(call.ctx(), &callback.get()?, &[])?;
      return call.undefined();
    }
    let on: Function<'_> = this.get("on")?;
    on.call::<_, Value<'_>>((rquickjs::function::This(this.clone()), "close", callback))?;
  }
  // Without `autoDestroy` ending it does not close it.
  if !check::truthy(&this.get("autoClose")?)? {
    let destroy: Value<'_> = this.get("destroy")?;
    let on: Function<'_> = this.get("on")?;
    on.call::<_, Value<'_>>((rquickjs::function::This(this.clone()), "finish", destroy))?;
  }
  let end: Function<'_> = this.get("end")?;
  end.call::<_, Value<'_>>((rquickjs::function::This(this),))?;
  call.undefined()
};

/// Set the two classes up; their bases come with the first instance.
pub(super) fn define(fs: &Object<'_>) -> Result<()> {
  let ctx = fs.ctx();
  let reader = Object::new(ctx.clone())?;
  let writer = Object::new(ctx.clone())?;
  methods(
    &reader,
    true,
    &[
      ("_construct", 1, CONSTRUCT),
      ("_read", 1, READ),
      ("_destroy", 2, DESTROY),
      ("close", 1, CLOSE_READ),
    ],
  )?;
  methods(
    &writer,
    true,
    &[
      ("_construct", 1, CONSTRUCT),
      ("_write", 3, WRITE),
      ("_writev", 2, WRITEV),
      ("_destroy", 2, DESTROY),
      ("close", 1, CLOSE_WRITE),
      ("destroySoon", 0, |call| {
        let this: Object<'_> = call.this().get()?;
        let end: Value<'_> = this.get("end")?;
        apply(&end, this.as_value(), &call.args(0))
      }),
    ],
  )?;
  for (prototype, state) in [(&reader, "_readableState"), (&writer, "_writableState")] {
    let held = [state.into_js(ctx)?];
    accessor(
      prototype,
      false,
      "autoClose",
      &held,
      |call| {
        let this: Object<'_> = call.this().get()?;
        let state: Value<'_> = this.get(call.held(0))?;
        let Some(state) = state.as_object() else {
          let message = "Value of \"this\" must be a stream of node:fs";
          return Err(coded(call.ctx(), "TypeError", "ERR_INVALID_THIS", message));
        };
        state.get("autoDestroy")
      },
      Some(|call| {
        let this: Object<'_> = call.this().get()?;
        let state: Object<'_> = this.get(call.held(0))?;
        state.set("autoDestroy", call.arg(0))?;
        call.undefined()
      }),
    )?;
    crate::utils::native::getter(prototype, false, "pending", |call| {
      let this: Object<'_> = call.this().get()?;
      call.answer(this.get::<_, Value<'_>>("fd")?.is_null())
    })?;
  }
  let read = class(ctx, "ReadStream", 2, &reader, &[], READ_STREAM)?;
  let write = class(ctx, "WriteStream", 2, &writer, &[], WRITE_STREAM)?;
  for (name, class) in [("ReadStream", &read), ("WriteStream", &write)] {
    let prototype = if name == "ReadStream" { &reader } else { &writer };
    prototype.set("constructor", class.clone())?;
    fs.set(name, class.clone())?;
    fs.set(format!("File{name}"), class.clone())?;
    let create = native(
      ctx,
      &format!("create{name}"),
      2,
      &[class.clone().into_value()],
      |call| {
        let class: rquickjs::function::Constructor<'_> = call.held_as(0)?;
        class.construct((call.arg(0), call.arg(1)))
      },
    )?;
    // `new fs.createReadStream()` is about, and Node lets it be.
    crate::utils::native::constructible(&create);
    fs.set(format!("create{name}"), create)?;
  }
  Ok(())
}
