//! `v8.serialize` and `v8.deserialize`, and the classes under them, which a script may
//! extend with what the format has no form for.

#![allow(unsafe_code)] // To read the memory of a view where it is.

use rquickjs::class::Trace;
use rquickjs::object::Property;
use rquickjs::{Class, Coerced, Ctx, Error, JsLifetime, Object, Result, Value};

use crate::buffer::Buffer;
use crate::node::coded;
use crate::node::util::types::{Class as Kind, kind};
use crate::utils::native::{Call, Native, apply, class, methods};
use crate::utils::raw::Ref;
use crate::web::wire::{self, ReadHost, Unread, WriteHost, Written};

/// What Node calls each kind of view, by its place here. The one without a name is a
/// `Buffer`.
const VIEWS: &[Option<Kind>] = &[
  Some(Kind::Int8Array),
  Some(Kind::Uint8Array),
  Some(Kind::Uint8ClampedArray),
  Some(Kind::Int16Array),
  Some(Kind::Uint16Array),
  Some(Kind::Int32Array),
  Some(Kind::Uint32Array),
  Some(Kind::Float32Array),
  Some(Kind::Float64Array),
  Some(Kind::DataView),
  None,
  Some(Kind::BigInt64Array),
  Some(Kind::BigUint64Array),
  Some(Kind::Float16Array),
];

fn width(kind: Option<Kind>) -> usize {
  match kind {
    Some(Kind::Int16Array | Kind::Uint16Array | Kind::Float16Array) => 2,
    Some(Kind::Int32Array | Kind::Uint32Array | Kind::Float32Array) => 4,
    Some(Kind::Float64Array | Kind::BigInt64Array | Kind::BigUint64Array) => 8,
    _ => 1,
  }
}

/// Write a view as Node does: the part of the memory that it is of, and no more. What a
/// small `Buffer` is in has much else in it.
fn write_view<'js>(
  ctx: &Ctx<'js>,
  to: &mut Written,
  view: &Value<'js>,
  refuse: impl FnOnce(String) -> Error,
) -> Result<()> {
  let is = kind(ctx, Ref::of(view));
  let object: Object<'js> = view.get()?;
  let class: Value<'js> = ctx.globals().get("Buffer")?;
  let own = if is == Kind::Uint8Array && object.get::<_, Value<'js>>("constructor")? == class {
    None
  } else {
    Some(is)
  };
  let Some(index) = VIEWS.iter().position(|known| *known == own) else {
    let mut shown = String::new();
    crate::node::inspect::Inspector::verbatim(false)
      .quoted()
      .value(&mut shown, view, 0)?;
    return Err(refuse(format!("Unserializable host object: {shown}")));
  };
  to.number(ctx, index as u64)?;
  let (start, length) = crate::buffer::any_bytes(view)?.unwrap_or((std::ptr::null_mut(), 0));
  to.number(ctx, length as u64)?;
  to.room(ctx, length)?;
  // SAFETY: the memory of a live view, which nothing touches before it is copied.
  to.raw(ctx, unsafe { crate::buffer::coding::memory((start, length)) })
}

/// Make a view over `buffer`, which the bytes were copied from, as Node does.
fn read_view<'js>(ctx: &Ctx<'js>, from: &mut Unread, buffer: &Value<'js>) -> Result<Value<'js>> {
  let failed = |what: &str| rquickjs::Exception::throw_message(ctx, &format!("{what}() failed"));
  let index = from.small().ok_or_else(|| failed("ReadUint32"))?;
  let length = from.small().ok_or_else(|| failed("ReadUint32"))? as usize;
  let at = from.skip(length).ok_or_else(|| failed("ReadRawBytes"))?;
  let Some(own) = VIEWS.get(index as usize) else {
    return Err(Error::Unknown);
  };
  let buffer: Object<'js> = buffer.get()?;
  let start: usize = buffer.get::<_, usize>("byteOffset")? + at;
  let memory: Value<'js> = buffer.get("buffer")?;
  let Some(own) = own else {
    return crate::buffer::over_part(ctx, &memory, start, length);
  };
  let width = width(Some(*own));
  let class: rquickjs::function::Constructor<'js> = ctx.globals().get(own.view().unwrap_or_default())?;
  if start.is_multiple_of(width) {
    return class.construct((memory, start, length / width));
  }
  let copy = rquickjs::ArrayBuffer::new_copy(ctx.clone(), &from.bytes[at..at + length])?;
  class.construct((copy, 0, length / width))
}

/// The host of `v8.serialize`.
struct Plain;

impl<'js> WriteHost<'js> for Plain {
  fn write(&mut self, ctx: &Ctx<'js>, to: &mut Written, value: &Value<'js>) -> Result<()> {
    write_view(ctx, to, value, |message| {
      rquickjs::Exception::throw_message(ctx, &message)
    })
  }

  fn refuse(&mut self, ctx: &Ctx<'js>, message: String) -> Error {
    rquickjs::Exception::throw_message(ctx, &message)
  }
}

pub(super) fn serialize<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let mut to = Written::default();
  to.views_are_hosts = true;
  to.header(ctx)?;
  wire::write(ctx, &mut to, &call.arg(0), &mut Plain, &mut Vec::new())?;
  call.answer(Buffer(to.bytes))
}

/// The host of `v8.deserialize`, over what is read.
struct Over<'js>(Value<'js>);

impl<'js> ReadHost<'js> for Over<'js> {
  fn read(&mut self, ctx: &Ctx<'js>, from: &mut Unread) -> Result<Value<'js>> {
    read_view(ctx, from, &self.0)
  }
}

fn read_header(ctx: &Ctx<'_>, from: &mut Unread) -> Result<()> {
  if from.header() {
    return Ok(());
  }
  let message = "Unable to deserialize cloned data due to invalid or unsupported version.";
  Err(wire::unreadable(ctx, message))
}

pub(super) fn deserialize<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let (ctx, buffer) = (call.ctx(), call.arg(0));
  let mut from = Unread::new(source(ctx, &buffer)?);
  read_header(ctx, &mut from)?;
  let objects = rquickjs::Array::new(ctx.clone())?.into_value();
  wire::read(ctx, &mut from, &objects, &mut Over(buffer))
}

/// What a program sends one it forked, in which Node says of each object of a host
/// whether it is a view or not.
struct Sent<'js> {
  /// What was made to be sent in place of something else.
  kept: Vec<Value<'js>>,
}

const IS_VIEW: u64 = 0;
const IS_NO_VIEW: u64 = 1;

impl<'js> WriteHost<'js> for Sent<'js> {
  fn write(&mut self, ctx: &Ctx<'js>, to: &mut Written, value: &Value<'js>) -> Result<()> {
    if kind(ctx, Ref::of(value)).view().is_some() {
      to.number(ctx, IS_VIEW)?;
      return Plain.write(ctx, to, value);
    }
    to.number(ctx, IS_NO_VIEW)?;
    let (from, copy) = (value.get::<Object<'js>>()?, Object::new(ctx.clone())?);
    for entry in from.props::<Value<'js>, Value<'js>>() {
      let (name, value) = entry?;
      copy.set(name, value)?;
    }
    let mut kept = Vec::new();
    let written = wire::write(ctx, to, copy.as_value(), self, &mut kept);
    self.kept.extend(kept.into_iter().map(|object| object.into_value(ctx)));
    written
  }

  fn refuse(&mut self, ctx: &Ctx<'js>, message: String) -> Error {
    Plain.refuse(ctx, message)
  }
}

/// A message for a program that was forked with `serialization: 'advanced'`, or for the
/// one that forked it.
pub(crate) fn to_message<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Vec<u8>> {
  let mut to = Written::default();
  to.views_are_hosts = true;
  to.header(ctx)?;
  wire::write(ctx, &mut to, value, &mut Sent { kept: Vec::new() }, &mut Vec::new())?;
  Ok(to.bytes)
}

struct Received<'js> {
  buffer: Value<'js>,
  objects: Value<'js>,
}

impl<'js> ReadHost<'js> for Received<'js> {
  fn read(&mut self, ctx: &Ctx<'js>, from: &mut Unread) -> Result<Value<'js>> {
    match from.number() {
      Some(IS_VIEW) => read_view(ctx, from, &self.buffer),
      Some(IS_NO_VIEW) => {
        let objects = self.objects.clone();
        wire::read(ctx, from, &objects, self)
      },
      _ => Err(coded(ctx, "Error", "ERR_INVALID_STATE", "Invalid host object tag")),
    }
  }
}

/// The value that such a message is of.
pub(crate) fn from_message<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Value<'js>> {
  let buffer = rquickjs::IntoJs::into_js(Buffer(bytes.to_vec()), ctx)?;
  let mut from = Unread::new(bytes.to_vec());
  read_header(ctx, &mut from)?;
  let objects = rquickjs::Array::new(ctx.clone())?.into_value();
  let mut host = Received {
    buffer,
    objects: objects.clone(),
  };
  wire::read(ctx, &mut from, &objects, &mut host)
}

/// A copy of what is to be read, which a script could change while it is.
fn source(ctx: &Ctx<'_>, buffer: &Value<'_>) -> Result<Vec<u8>> {
  if !buffer.is_object() || kind(ctx, Ref::of(buffer)).view().is_none() {
    return Err(not_a_view(ctx, "buffer"));
  }
  let (start, length) = crate::buffer::any_bytes(buffer)?.unwrap_or((std::ptr::null_mut(), 0));
  crate::utils::weight::check_room(ctx, length)?;
  // SAFETY: the memory of a live view, which nothing touches before it is copied.
  Ok(unsafe { crate::buffer::coding::memory((start, length)) }.to_vec())
}

fn not_a_view(ctx: &Ctx<'_>, name: &str) -> Error {
  let message = format!("{name} must be a TypedArray or a DataView");
  coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message)
}

/// `new v8.Serializer()`.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
struct Serializer<'js> {
  #[qjs(skip_trace)]
  written: Written,
  /// All that was written, so that each goes on having a number of its own.
  kept: Vec<Value<'js>>,
}

/// `new v8.Deserializer(buffer)`.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
struct Deserializer<'js> {
  #[qjs(skip_trace)]
  from: Unread,
  objects: Value<'js>,
  /// The buffers that go by a number of the script's.
  #[qjs(skip_trace)]
  names: Vec<u32>,
  transfers: Vec<Value<'js>>,
}

type Writes<'js> = Class<'js, Serializer<'js>>;
type Reads<'js> = Class<'js, Deserializer<'js>>;

fn this<'js, C: rquickjs::class::JsClass<'js>>(call: &Call<'_, 'js>) -> Result<Class<'js, C>> {
  Class::from_value(&call.this()).map_err(|_| rquickjs::Exception::throw_type(call.ctx(), "Illegal invocation"))
}

/// A serializer's own methods, which say what becomes of what it cannot write.
struct Script<'js> {
  own: Writes<'js>,
}

impl<'js> Script<'js> {
  fn method(&self, name: &str) -> Result<Value<'js>> {
    self.own.as_inner().get(name)
  }
}

impl<'js> WriteHost<'js> for Script<'js> {
  fn write(&mut self, ctx: &Ctx<'js>, to: &mut Written, value: &Value<'js>) -> Result<()> {
    let method = self.method("_writeHostObject")?;
    if !method.is_function() {
      let message = format!("{} could not be cloned.", wire::shown(ctx, value));
      return Err(self.refuse(ctx, message));
    }
    // It writes through the serializer, which is to have all that there is so far.
    std::mem::swap(to, &mut self.own.borrow_mut().written);
    let written = apply(&method, self.own.as_value(), std::slice::from_ref(value));
    std::mem::swap(to, &mut self.own.borrow_mut().written);
    written.map(drop)
  }

  fn shared(&mut self, ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<u32>> {
    let method = self.method("_getSharedArrayBufferId")?;
    if !method.is_function() {
      let message = format!("{} could not be cloned.", wire::shown(ctx, value));
      return Err(self.refuse(ctx, message));
    }
    let number = apply(&method, self.own.as_value(), std::slice::from_ref(value))?;
    Ok(Some(unsigned(&number)?))
  }

  fn refuse(&mut self, ctx: &Ctx<'js>, message: String) -> Error {
    let error = self.method("_getDataCloneError").and_then(|method| {
      let message = rquickjs::String::from_str(ctx.clone(), &message)?;
      apply(&method, self.own.as_value(), &[message.into_value()])
    });
    match error {
      Ok(error) => ctx.throw(error),
      Err(error) => error,
    }
  }
}

fn unsigned(value: &Value<'_>) -> Result<u32> {
  Ok(value.get::<Coerced<i32>>()?.0.cast_unsigned())
}

fn without_new(ctx: &Ctx<'_>, name: &str) -> Error {
  let message = format!("Class constructor {name} cannot be invoked without 'new'");
  coded(ctx, "TypeError", "ERR_CONSTRUCT_CALL_REQUIRED", &message)
}

/// The instance that `new` answers with, of whichever class of the line it was for.
fn instance<'js, C: rquickjs::class::JsClass<'js>>(call: &Call<'_, 'js>, value: C) -> Result<Value<'js>> {
  let asked: Object<'js> = call
    .this()
    .get::<Object<'js>>()?
    .get(rquickjs::atom::PredefinedAtom::Prototype)?;
  let made = Class::instance(call.ctx().clone(), value)?;
  made.set_prototype(Some(&asked))?;
  Ok(made.into_value())
}

fn make_writer<'js>(call: &Call<'_, 'js>, name: &str, views_are_hosts: bool) -> Result<Value<'js>> {
  if !call.is_new()? {
    return Err(without_new(call.ctx(), name));
  }
  let mut written = Written::default();
  written.views_are_hosts = views_are_hosts;
  let kept = Vec::new();
  instance(call, Serializer { written, kept })
}

fn make_reader<'js>(call: &Call<'_, 'js>, name: &str) -> Result<Value<'js>> {
  let ctx = call.ctx();
  if !call.is_new()? {
    return Err(without_new(ctx, name));
  }
  let buffer = call.arg(0);
  let made = instance(
    call,
    Deserializer {
      from: Unread::new(source(ctx, &buffer)?),
      objects: rquickjs::Array::new(ctx.clone())?.into_value(),
      names: Vec::new(),
      transfers: Vec::new(),
    },
  )?;
  if let Some(made) = made.as_object() {
    made.set("buffer", buffer)?;
  }
  Ok(made)
}

fn write_value<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let own: Writes<'js> = this(&call)?;
  let ctx = call.ctx();
  let mut written = std::mem::take(&mut own.borrow_mut().written);
  let mut kept = Vec::new();
  let mut host = Script { own: own.clone() };
  let done = wire::write(ctx, &mut written, &call.arg(0), &mut host, &mut kept);
  let mut own = own.borrow_mut();
  own.written = written;
  own.kept.extend(kept.into_iter().map(|object| object.into_value(ctx)));
  drop(own);
  done?;
  call.answer(true)
}

const WRITES: &[(&str, i32, Native)] = &[
  ("writeHeader", 0, |call| {
    this::<Serializer<'_>>(&call)?.borrow_mut().written.header(call.ctx())?;
    call.undefined()
  }),
  ("writeValue", 0, write_value),
  ("releaseBuffer", 0, |call| {
    let bytes = std::mem::take(&mut this::<Serializer<'_>>(&call)?.borrow_mut().written.bytes);
    call.answer(Buffer(bytes))
  }),
  ("transferArrayBuffer", 0, |call| {
    let (own, number) = (this::<Serializer<'_>>(&call)?, unsigned(&call.arg(0))?);
    let buffer = call.arg(1);
    if kind(call.ctx(), call.arg_ref(1)) != Kind::ArrayBuffer {
      let message = "arrayBuffer must be an ArrayBuffer";
      return Err(coded(call.ctx(), "TypeError", "ERR_INVALID_ARG_TYPE", message));
    }
    let place = call.arg_ref(1).address() as usize;
    let mut own = own.borrow_mut();
    own.written.transfers.insert(place, number);
    own.kept.push(buffer);
    call.undefined()
  }),
  ("writeUint32", 0, |call| {
    let number = unsigned(&call.arg(0))?;
    let own: Writes<'_> = this(&call)?;
    own.borrow_mut().written.number(call.ctx(), u64::from(number))?;
    call.undefined()
  }),
  ("writeUint64", 0, |call| {
    let (high, low) = (unsigned(&call.arg(0))?, unsigned(&call.arg(1))?);
    let own: Writes<'_> = this(&call)?;
    let number = u64::from(high) << 32 | u64::from(low);
    own.borrow_mut().written.number(call.ctx(), number)?;
    call.undefined()
  }),
  ("writeDouble", 0, |call| {
    let number = call.arg(0).get::<Coerced<f64>>()?.0;
    let own: Writes<'_> = this(&call)?;
    own.borrow_mut().written.double(call.ctx(), number)?;
    call.undefined()
  }),
  ("writeRawBytes", 0, |call| {
    let own: Writes<'_> = this(&call)?;
    let (ctx, given) = (call.ctx(), call.arg(0));
    if !given.is_object() || kind(ctx, call.arg_ref(0)).view().is_none() {
      return Err(not_a_view(ctx, "source"));
    }
    let (start, length) = crate::buffer::any_bytes(&given)?.unwrap_or((std::ptr::null_mut(), 0));
    own.borrow_mut().written.room(ctx, length)?;
    // SAFETY: the memory of a live view, which nothing touches before it is copied.
    let bytes = unsafe { crate::buffer::coding::memory((start, length)) };
    own.borrow_mut().written.raw(ctx, bytes)?;
    call.undefined()
  }),
  ("_setTreatArrayBufferViewsAsHostObjects", 0, |call| {
    let on = crate::node::check::truthy(&call.arg(0))?;
    this::<Serializer<'_>>(&call)?.borrow_mut().written.views_are_hosts = on;
    call.undefined()
  }),
];

/// A deserializer's own methods.
struct Reading<'js> {
  own: Reads<'js>,
}

impl<'js> ReadHost<'js> for Reading<'js> {
  fn read(&mut self, ctx: &Ctx<'js>, from: &mut Unread) -> Result<Value<'js>> {
    let method: Value<'js> = self.own.as_inner().get("_readHostObject")?;
    if !method.is_function() {
      return Err(Error::Unknown);
    }
    std::mem::swap(from, &mut self.own.borrow_mut().from);
    let read = apply(&method, self.own.as_value(), &[]);
    std::mem::swap(from, &mut self.own.borrow_mut().from);
    let read = read?;
    if read.is_object() {
      return Ok(read);
    }
    let message = "readHostObject must return an object";
    Err(rquickjs::Exception::throw_type(ctx, message))
  }

  fn shared(&mut self, ctx: &Ctx<'js>, number: u32) -> Result<Option<Value<'js>>> {
    self.transferred(ctx, number)
  }

  fn transferred(&mut self, _: &Ctx<'js>, number: u32) -> Result<Option<Value<'js>>> {
    let own = self.own.borrow();
    let at = own.names.iter().rposition(|name| *name == number);
    Ok(at.map(|at| own.transfers[at].clone()))
  }
}

fn read_value<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let own: Reads<'js> = this(&call)?;
  let (mut from, objects) = {
    let mut own = own.borrow_mut();
    (
      std::mem::replace(&mut own.from, Unread::new(Vec::new())),
      own.objects.clone(),
    )
  };
  let mut host = Reading { own: own.clone() };
  let read = wire::read(call.ctx(), &mut from, &objects, &mut host);
  own.borrow_mut().from = from;
  read
}

/// One of the pieces that a deserializer reads by itself.
fn piece<'js, T>(call: &Call<'_, 'js>, name: &str, read: impl FnOnce(&mut Unread) -> Option<T>) -> Result<T> {
  let own: Reads<'js> = this(call)?;
  let read = read(&mut own.borrow_mut().from);
  read.ok_or_else(|| rquickjs::Exception::throw_message(call.ctx(), &format!("{name}() failed")))
}

fn skip(call: &Call<'_, '_>) -> Result<(usize, usize)> {
  let length = call.arg(0).get::<Coerced<f64>>()?.0;
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // What is below zero is too long.
  let length = if length < 0.0 { usize::MAX } else { length as usize };
  Ok((piece(call, "ReadRawBytes", |from| from.skip(length))?, length))
}

const READS: &[(&str, i32, Native)] = &[
  ("readHeader", 0, |call| {
    let own: Reads<'_> = this(&call)?;
    read_header(call.ctx(), &mut own.borrow_mut().from)?;
    call.answer(true)
  }),
  ("readValue", 0, read_value),
  ("getWireFormatVersion", 0, |call| {
    let version = this::<Deserializer<'_>>(&call)?.borrow().from.version;
    call.answer(version)
  }),
  ("transferArrayBuffer", 0, |call| {
    let (own, number) = (this::<Deserializer<'_>>(&call)?, unsigned(&call.arg(0))?);
    if !matches!(
      kind(call.ctx(), call.arg_ref(1)),
      Kind::ArrayBuffer | Kind::SharedArrayBuffer
    ) {
      let message = "arrayBuffer must be an ArrayBuffer or SharedArrayBuffer";
      return Err(coded(call.ctx(), "TypeError", "ERR_INVALID_ARG_TYPE", message));
    }
    let mut own = own.borrow_mut();
    own.names.push(number);
    own.transfers.push(call.arg(1));
    call.undefined()
  }),
  ("readUint32", 0, |call| {
    call.answer(f64::from(piece(&call, "ReadUint32", Unread::small)?))
  }),
  ("readUint64", 0, |call| {
    let number = piece(&call, "ReadUint64", Unread::number)?;
    #[allow(clippy::cast_possible_truncation)] // Its lower half.
    call.answer(vec![f64::from((number >> 32) as u32), f64::from(number as u32)])
  }),
  ("readDouble", 0, |call| {
    call.answer(piece(&call, "ReadDouble", Unread::double)?)
  }),
  ("_readRawBytes", 0, |call| call.answer(skip(&call)?.0)),
  ("readRawBytes", 1, |call| {
    let (at, length) = skip(&call)?;
    let buffer: Object<'_> = call.this().get::<Object<'_>>()?.get("buffer")?;
    let start = buffer.get::<_, usize>("byteOffset")? + at;
    crate::buffer::over_part(call.ctx(), &buffer.get("buffer")?, start, length)
  }),
];

/// Add the four classes.
pub(super) fn install<'js>(exports: &Object<'js>) -> Result<()> {
  let ctx = exports.ctx();
  let writes = Object::new(ctx.clone())?;
  methods(&writes, true, WRITES)?;
  let error: Value<'js> = ctx.globals().get("Error")?;
  let plain = Property::from(error).writable().enumerable().configurable();
  writes.prop("_getDataCloneError", plain)?;
  let writer = class(ctx, "Serializer", 0, &writes, &[], |call| {
    make_writer(&call, "Serializer", false)
  })?;

  let reads = Object::new(ctx.clone())?;
  methods(&reads, true, READS)?;
  let reader = class(ctx, "Deserializer", 1, &reads, &[], |call| {
    make_reader(&call, "Deserializer")
  })?;

  let prototype = Object::new_proto(ctx.clone(), Some(&writes))?;
  methods(
    &prototype,
    false,
    &[("_writeHostObject", 1, |call| {
      let own: Writes<'_> = this(&call)?;
      let ctx = call.ctx();
      let mut written = std::mem::take(&mut own.borrow_mut().written);
      let done = write_view(ctx, &mut written, &call.arg(0), |message| {
        let made = own.as_inner().get("_getDataCloneError").and_then(|class: Value<'_>| {
          let message = rquickjs::String::from_str(ctx.clone(), &message)?.into_value();
          let made = Ref::of(&class).construct(&[Ref::of(&message)])?;
          Ok(made.into_value(ctx))
        });
        made.map_or_else(|error| error, |made| ctx.throw(made))
      });
      own.borrow_mut().written = written;
      done?;
      call.undefined()
    })],
  )?;
  let default_writer = class(ctx, "DefaultSerializer", 0, &prototype, &[], |call| {
    make_writer(&call, "DefaultSerializer", true)
  })?;
  default_writer.set_prototype(Some(&writer))?;

  let prototype = Object::new_proto(ctx.clone(), Some(&reads))?;
  methods(
    &prototype,
    false,
    &[("_readHostObject", 0, |call| {
      let own: Reads<'_> = this(&call)?;
      let buffer: Value<'_> = own.as_inner().get("buffer")?;
      let mut from = std::mem::replace(&mut own.borrow_mut().from, Unread::new(Vec::new()));
      let read = read_view(call.ctx(), &mut from, &buffer);
      own.borrow_mut().from = from;
      read
    })],
  )?;
  let default_reader = class(ctx, "DefaultDeserializer", 0, &prototype, &[], |call| {
    make_reader(&call, "DefaultDeserializer")
  })?;
  default_reader.set_prototype(Some(&reader))?;

  exports.set("Serializer", writer)?;
  exports.set("Deserializer", reader)?;
  exports.set("DefaultSerializer", default_writer)?;
  exports.set("DefaultDeserializer", default_reader)
}
