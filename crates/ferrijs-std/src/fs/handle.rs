//! `FileHandle`: a descriptor with its operations for methods.

use std::cell::Cell;

use rquickjs::object::Property;
use rquickjs::{Ctx, IntoJs as _, JsLifetime, Object, Result, Value, qjs};

use super::args::Given;
use super::work::{Op, Work, number, promise, promised, promised_as, value};
use super::{data, files, ops};
use crate::buffer::Buffer;
use crate::node::events::emitter::emitters;
use crate::node::{check, coded};
use crate::utils::kept::{Held, Kept, Kind, Slot};
use crate::utils::native::{Call, Native, class, getter, methods, native};
use crate::utils::raw::{Engine, Own, Ref};
use crate::utils::routine;

const CLOSED: i32 = -1;

pub(super) struct Handle {
  fd: Cell<i32>,
  /// The promise of a `close()` that is under way.
  closing: Slot,
  /// A web stream reads it.
  locked: Cell<bool>,
}

impl Held for Handle {
  const NAME: &'static std::ffi::CStr = c"FileHandle";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    visit(self.closing.raw());
  }
}

struct Handles<'js> {
  kind: Kind<Handle>,
  prototype: Object<'js>,
}

#[derive(Clone)]
struct Loaded<'js>(std::rc::Rc<Handles<'js>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

fn handles<'js>(ctx: &Ctx<'js>) -> Result<std::rc::Rc<Handles<'js>>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(std::rc::Rc::clone(&loaded.0));
  }
  crate::modules::events_namespace(ctx)?;
  let prototype = Object::new_proto(ctx.clone(), Some(&emitters(ctx)?.prototype))?;
  define(ctx, &prototype)?;
  let made = std::rc::Rc::new(Handles {
    kind: Kind::define(ctx)?,
    prototype,
  });
  crate::utils::userdata::keep(ctx, Loaded(std::rc::Rc::clone(&made)));
  Ok(made)
}

/// The descriptor of a `FileHandle`, -1 for one that is closed; `None` for
/// anything else.
pub(super) fn fd_of(value: &Value<'_>) -> Option<i32> {
  let ctx = value.ctx();
  if !value.is_object() || ctx.userdata::<Loaded<'_>>().is_none() {
    return None;
  }
  let handles = handles(ctx).ok()?;
  let engine = Engine::new(ctx);
  handles
    .kind
    .of(Own::from_value(value.clone(), engine))
    .map(|handle| handle.fd.get())
}

fn state<'a>(engine: Engine<'a>, handles: &Handles<'_>, this: Ref<'_, '_>) -> Option<Kept<'a, Handle>> {
  // SAFETY: there is one context, and the value is alive for the call.
  #[allow(unsafe_code)]
  let this = unsafe { Ref::from_raw(engine, this.raw()) };
  handles.kind.of(this.to_own())
}

pub(super) fn open<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let path = given.path(0)?;
  let flags = files::Flags::parse(ctx, &given.at(1), "flags", "r")?;
  let mode = given.mode(2, Some(0o666))?;
  flags.check(ctx, &path)?;
  Ok(value(move || flags.open(&path, mode), make))
}

pub(super) fn mkstemp<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  ops::opened_temporary(given, make, "handle")
}

fn make<'js>(ctx: &Ctx<'js>, file: std::fs::File) -> Result<Value<'js>> {
  let fd = files::add(ctx, file)?;
  let handles = handles(ctx)?;
  let handle = Handle {
    fd: Cell::new(fd),
    closing: Slot::default(),
    locked: Cell::new(false),
  };
  let made = handles
    .kind
    .make(Engine::new(ctx), Ref::of(handles.prototype.as_value()), handle)?
    .into_object();
  emitters(ctx)?.init_fresh(made.by_ref())?;
  let made = made.into_value(ctx);
  // Node has it on each, for `const { close } = handle`.
  let close = native(ctx, "close", 0, std::slice::from_ref(&made), |call| {
    close(call.ctx(), &call.held(0))
  })?;
  let object: Object<'_> = made.get()?;
  object.prop("close", Property::from(close).configurable().writable())?;
  Ok(made)
}

/// `handle.name(...args)`, as the operation on its descriptor.
fn on_fd<'js>(call: &Call<'_, 'js>, name: &str) -> Result<(Value<'js>, Vec<Value<'js>>)> {
  let ctx = call.ctx();
  let this = call.this();
  let fd = fd_of(&this).ok_or_else(|| {
    let message = "Value of \"this\" must be of type FileHandle";
    coded(ctx, "TypeError", "ERR_INVALID_THIS", message)
  })?;
  if fd == CLOSED {
    return Err(ctx.throw(closed(ctx, name)?));
  }
  let mut args = vec![fd.into_js(ctx)?];
  args.extend(call.args(0));
  Ok((this, args))
}

fn closed<'js>(ctx: &Ctx<'js>, syscall: &str) -> Result<Value<'js>> {
  let error = rquickjs::Exception::from_message(ctx.clone(), "file closed")?;
  error.set("code", "EBADF")?;
  error.set("syscall", syscall)?;
  Ok(error.into_value())
}

fn method<'js>(call: &Call<'_, 'js>, name: &str, op: Op) -> Result<Value<'js>> {
  match on_fd(call, name) {
    Ok((_, args)) => promise(call.ctx(), args, op),
    Err(error) => promised(call.ctx(), Err(error)),
  }
}

/// One that answers with a count and with what it was given.
fn counted<'js>(call: &Call<'_, 'js>, name: &str, op: Op, count: &'static str, of: &'static str) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let work = on_fd(call, name).and_then(|(_, args)| op(&Given::new(ctx, args)));
  promised_as(ctx, work, move |ctx, values| counts(ctx, values, count, of))
}

/// `{ bytesRead, buffer }` and its like.
pub(super) fn counts<'js>(ctx: &Ctx<'js>, values: Vec<Value<'js>>, count: &str, of: &str) -> Result<Value<'js>> {
  let made = Object::new_proto(ctx.clone(), None)?;
  let mut values = values.into_iter();
  made.set(count, values.next())?;
  made.set(of, values.next())?;
  Ok(made.into_value())
}

const METHODS: &[(&str, i32, Native)] = &[
  ("getAsyncId", 0, |call| call.answer(0)),
  ("appendFile", 2, |call| {
    super::whole(
      &call,
      on_fd(&call, "writeFile").map(|(_, args)| args),
      data::append_file,
    )
  }),
  ("chmod", 1, |call| method(&call, "fchmod", ops::fchmod)),
  ("chown", 2, |call| method(&call, "fchown", ops::fchown)),
  ("datasync", 0, |call| method(&call, "fdatasync", ops::fdatasync)),
  ("sync", 0, |call| method(&call, "fsync", ops::fsync)),
  ("read", 4, |call| {
    counted(&call, "read", data::read_handle, "bytesRead", "buffer")
  }),
  ("readv", 2, |call| {
    counted(&call, "readv", data::readv, "bytesRead", "buffers")
  }),
  ("readFile", 1, |call| method(&call, "readFile", data::read_file)),
  ("stat", 1, |call| method(&call, "fstat", ops::fstat)),
  ("truncate", 0, |call| method(&call, "ftruncate", ops::ftruncate)),
  ("utimes", 2, |call| method(&call, "futimes", ops::futimes)),
  ("write", 4, |call| {
    counted(&call, "write", data::write, "bytesWritten", "buffer")
  }),
  ("writev", 2, |call| {
    counted(&call, "writev", data::writev, "bytesWritten", "buffers")
  }),
  ("writeFile", 2, |call| {
    super::whole(&call, on_fd(&call, "writeFile").map(|(_, args)| args), data::write_file)
  }),
  ("readableWebStream", 0, web_stream),
  ("createReadStream", 0, |call| over(&call, "ReadStream")),
  ("createWriteStream", 0, |call| over(&call, "WriteStream")),
];

fn define<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>) -> Result<()> {
  class(ctx, "FileHandle", 1, prototype, &[], |call| {
    let message = "Illegal constructor";
    Err(coded(call.ctx(), "TypeError", "ERR_ILLEGAL_CONSTRUCTOR", message))
  })?;
  methods(prototype, false, METHODS)?;
  getter(prototype, false, "fd", |call| {
    call.answer(fd_of(&call.this()).unwrap_or(CLOSED))
  })?;
  let dispose: Value<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get("asyncDispose")?;
  if dispose.is_symbol() {
    let method = native(ctx, "[Symbol.asyncDispose]", 0, &[], |call| {
      let this: Object<'_> = call.this().get()?;
      let close: rquickjs::Function<'_> = this.get("close")?;
      close.call(())
    })?;
    prototype.prop(dispose, Property::from(method).configurable().writable())?;
  }
  Ok(())
}

pub(super) fn close<'js>(ctx: &Ctx<'js>, this: &Value<'js>) -> Result<Value<'js>> {
  let handles = handles(ctx)?;
  let engine = Engine::new(ctx);
  let Some(handle) = state(engine, &handles, Ref::of(this)) else {
    return Ok(Value::new_undefined(ctx.clone()));
  };
  if !handle.closing.is_empty() {
    return Ok(handle.closing.get(engine).into_value(ctx));
  }
  let fd = handle.fd.replace(CLOSED);
  if fd == CLOSED {
    return promised(ctx, Ok(super::work::done(Vec::new())));
  }
  let work = ops::close(&Given::new(ctx, vec![fd.into_js(ctx)?]));
  let whose = this.clone();
  let promise = promised_as(ctx, work, move |ctx, _| {
    let handles = self::handles(ctx)?;
    let engine = Engine::new(ctx);
    if let Some(handle) = state(engine, &handles, Ref::of(&whose)) {
      handle.closing.clear(engine);
    }
    Ok(Value::new_undefined(ctx.clone()))
  })?;
  handle.closing.put(Ref::of(&promise).to_own());
  emit(this, "close")?;
  Ok(promise)
}

/// The method a script put in the place of one of a handle's.
pub(super) fn replaced<'js>(handle: &Value<'js>, name: &str) -> Result<Option<Value<'js>>> {
  let object: Object<'js> = handle.get()?;
  let method: Value<'js> = object.get(name)?;
  let own: Value<'js> = handles(handle.ctx())?.prototype.get(name)?;
  Ok((method != own).then_some(method))
}

pub(super) fn emit(this: &Value<'_>, name: &str) -> Result<()> {
  let object: Object<'_> = this.get()?;
  let emit: rquickjs::Function<'_> = object.get("emit")?;
  emit.call::<_, Value<'_>>((rquickjs::function::This(object), name))?;
  Ok(())
}

/// A stream of `fs` over the handle.
fn over<'js>(call: &Call<'_, 'js>, class: &str) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let options = Object::new(ctx.clone())?;
  if let Some(given) = call.arg(0).as_object() {
    for entry in given.props::<Value<'js>, Value<'js>>() {
      let (name, value) = entry?;
      options.set(name, value)?;
    }
  }
  options.set("fd", call.this())?;
  let class: rquickjs::function::Constructor<'js> = super::fs_object(ctx)?.get(class)?;
  class.construct((rquickjs::Undefined, options))
}

/// `readableWebStream`: bytes, read as they are asked for.
fn web_stream<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let this = call.this();
  let handles = handles(ctx)?;
  let refuse = |what: &str| {
    let message = format!("Invalid state: The FileHandle is {what}");
    coded(ctx, "Error", "ERR_INVALID_STATE", &message)
  };
  let handle = state(Engine::new(ctx), &handles, Ref::of(&this)).ok_or_else(|| refuse("closed"))?;
  if !handle.closing.is_empty() {
    return Err(refuse("closing"));
  }
  if handle.fd.get() == CLOSED {
    return Err(refuse("closed"));
  }
  if handle.locked.replace(true) {
    return Err(refuse("locked"));
  }
  let options = check::options(ctx, &call.arg(0), "options")?;
  let closes = match &options {
    Some(options) => {
      let closes: Value<'js> = options.get("autoClose")?;
      !closes.is_undefined() && check::boolean(ctx, &closes, "options.autoClose")?
    },
    None => false,
  };
  let source = Object::new(ctx.clone())?;
  source.set("type", "bytes")?;
  source.set("autoAllocateChunkSize", 16_384)?;
  let held = [this.clone(), closes.into_js(ctx)?];
  let pull = native(ctx, "pull", 1, &held, |call| {
    let (ctx, this, closes) = (call.ctx().clone(), call.held(0), call.held_ref(1).is_true());
    let controller: Object<'_> = call.arg(0).get()?;
    routine::promise(call.ctx(), async move {
      let request: Object<'_> = controller.get("byobRequest")?;
      let view: Value<'_> = request.get("view")?;
      let fd = fd_of(&this).unwrap_or(CLOSED);
      if fd == CLOSED {
        return Err(ctx.throw(closed(&ctx, "read")?));
      }
      let args = vec![fd.into_js(&ctx)?, view];
      let work = data::read(&Given::new(&ctx, args));
      let read = routine::settle(promised(&ctx, work)?).await?;
      let count = read.as_number().unwrap_or(0.0);
      if count == 0.0 {
        let end: rquickjs::Function<'_> = controller.get("close")?;
        end.call::<_, ()>((rquickjs::function::This(controller.clone()),))?;
        if closes {
          routine::settle(close(&ctx, &this)?).await?;
        }
      }
      let respond: rquickjs::Function<'_> = request.get("respond")?;
      respond.call::<_, ()>((rquickjs::function::This(request), count))?;
      Ok(Value::new_undefined(ctx))
    })
  })?;
  source.set("pull", pull)?;
  let cancel = native(ctx, "cancel", 1, &held, |call| {
    if call.held_ref(1).is_true() {
      return close(call.ctx(), &call.held(0));
    }
    call.undefined()
  })?;
  source.set("cancel", cancel)?;
  let class: rquickjs::function::Constructor<'js> = ctx.globals().get("ReadableStream")?;
  let stream: Value<'js> = class.construct((source,))?;
  // Closing the handle ends the stream.
  let ends = native(ctx, "", 0, std::slice::from_ref(&stream), |call| {
    let stream = call.held(0);
    if let Some(stream) = crate::stream_web::ReadableStream::of(&stream) {
      stream.end()?;
    }
    call.undefined()
  })?;
  let object: Object<'js> = this.get()?;
  let once: rquickjs::Function<'js> = object.get("once")?;
  once.call::<_, Value<'js>>((rquickjs::function::This(object), "close", ends))?;
  Ok(stream)
}

/// A chunk for a stream: as many bytes as there are, in memory of their own.
pub(super) fn read_chunk<'js>(ctx: &Ctx<'js>, fd: i32, length: usize, position: Option<u64>) -> Work<'js> {
  let file = files::get(ctx, fd);
  super::work::values(
    move || {
      let mut bytes = vec![0; length];
      let count = files::with(file, "read", |file| files::read(file, &mut bytes, position))?;
      bytes.truncate(count);
      Ok(bytes)
    },
    |ctx, bytes| {
      let count = number(ctx, bytes.len())?;
      Ok(vec![count, Buffer(bytes).into_js(ctx)?])
    },
  )
}

/// Whether an argument stands for a file by itself: a descriptor or a handle.
pub(super) fn as_fd<'js>(ctx: &Ctx<'js>, value: &Value<'js>, syscall: &str) -> Result<Option<Value<'js>>> {
  match fd_of(value) {
    Some(CLOSED) => Err(ctx.throw(closed(ctx, syscall)?)),
    Some(fd) => Ok(Some(fd.into_js(ctx)?)),
    None => Ok(None),
  }
}
