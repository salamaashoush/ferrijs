//! `Gzip` and the other classes of `node:zlib`, which are transform streams.

use std::future::Future;
use std::sync::Arc;

use rquickjs::class::{Trace, Tracer};
use rquickjs::{Class, Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use super::engine::{Engine, Fault, Moved, all_with};
use super::options::{Options, buffer_too_large, small};
use super::{throw, trailing_junk};
use crate::buffer::Buffer;
use crate::buffer::coding::{memory, place};
use crate::node::check;
use crate::node::net::args::{invoke, is, made};
use crate::utils::native::{Native, apply, caught, getter, methods, spread};
use crate::utils::raw::Ref;

/// What the prototypes of the classes inherit.
pub(super) struct Base<'js> {
  pub any: Object<'js>,
  pub zlib: Object<'js>,
}

pub(super) fn prototypes<'js>(ctx: &Ctx<'js>) -> Result<Base<'js>> {
  let any = Object::new(ctx.clone())?;
  if crate::node::stream::is_loaded(ctx) {
    stand(ctx, &any)?;
  }
  methods(
    &any,
    false,
    &[
      ("reset", 0, RESET),
      ("_flush", 1, |call| {
        let empty = Buffer(Vec::new()).into_js(call.ctx())?;
        begin(&call.this().get()?, &empty, call.arg(0))
      }),
      ("_final", 1, |call| apply(&call.arg(0), &call.undefined()?, &[])),
      ("flush", 2, FLUSH),
      ("close", 1, CLOSE),
      ("_destroy", 2, |call| {
        close(&call.this().get()?)?;
        apply(&call.arg(1), &call.undefined()?, &[call.arg(0)])
      }),
      ("_transform", 3, |call| {
        begin(&call.this().get()?, &call.arg(0), call.arg(2))
      }),
      ("_read", 1, READ),
      ("_processChunk", 3, PROCESS_CHUNK),
    ],
  )?;
  getter(&any, false, "_closed", |call| {
    let this: Object<'_> = call.this().get()?;
    call.answer(working(&this)?.is_none())
  })?;
  // Every stream of Node's has them, which here nothing but such a package asks for.
  getter(&any, false, "_outOffset", |call| call.answer(0))?;
  getter(&any, false, "_outBuffer", |call| {
    let this: Object<'_> = call.this().get()?;
    let made = match working(&this)? {
      Some(held) => Buffer(vec![0; held.borrow().chunk]).into_js(call.ctx())?,
      None => return call.undefined(),
    };
    this.prop(
      "_outBuffer",
      rquickjs::object::Property::from(made.clone()).configurable().writable(),
    )?;
    Ok(made)
  })?;
  let zlib = Object::new_proto(ctx.clone(), Some(&any))?;
  methods(&zlib, false, &[("params", 3, PARAMS)])?;
  Ok(Base { any, zlib })
}

/// Stand the classes on `Transform`, which loads with the first stream.
fn stand<'js>(ctx: &Ctx<'js>, any: &Object<'js>) -> Result<Object<'js>> {
  let transform: Object<'js> = crate::node::stream::stream_namespace(ctx)?.get("Transform")?;
  let prototype: Object<'js> = transform.get("prototype")?;
  if any.get_prototype().is_none_or(|own| own != prototype) {
    any.set_prototype(Some(&prototype))?;
  }
  Ok(transform)
}

/// A chunk on its way, and how far it is.
#[derive(JsLifetime)]
struct Pass<'js> {
  chunk: Value<'js>,
  at: usize,
  flush: i32,
  done: Value<'js>,
  /// The level to go on with once this is through.
  then: Option<i32>,
}

/// What a stream works with, which it has until it is closed.
#[rquickjs::class]
#[derive(JsLifetime)]
pub struct Working<'js> {
  /// Away while a thread works with it.
  engine: Option<Engine>,
  chunk: usize,
  flush: i32,
  finish: i32,
  full: i32,
  last: i32,
  most: usize,
  strict: bool,
  is_closed: bool,
  /// The level that was asked for last, which may still be on its way.
  asked: [i32; 2],
  /// What waits for the other side to have room.
  waiting: Option<Pass<'js>>,
}

impl<'js> Trace<'js> for Working<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    if let Some(pass) = &self.waiting {
      pass.chunk.trace(tracer);
      pass.done.trace(tracer);
    }
  }
}

/// What Node's own handle has that packages call, such as those that unpack an image at
/// once: `stream._handle.writeSync(...)`.
#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> Working<'js> {
  /// Unpack or pack `size` bytes of `from` into `room` bytes of `to`, and answer how many
  /// of each are left over. Node writes that to the stream's `_writeState`, as it did not
  /// always: whoever reads it there looks at the answer first.
  #[allow(clippy::too_many_arguments)] // Node's.
  pub fn write_sync(
    &mut self,
    ctx: Ctx<'js>,
    flush: i32,
    from: Value<'js>,
    start: usize,
    size: usize,
    to: Value<'js>,
    offset: usize,
    room: usize,
  ) -> Result<Vec<usize>> {
    let part = |value: &Value<'js>, start: usize, size: usize| {
      let (place, length) = place(Ref::of(value)).unwrap_or((std::ptr::null_mut(), 0));
      if start.checked_add(size).is_none_or(|end| end > length) {
        return Err(rquickjs::Exception::throw_range(
          &ctx,
          "The part is out of the buffer's bounds",
        ));
      }
      Ok(if size == 0 {
        (std::ptr::null_mut(), 0)
      } else {
        (place.wrapping_add(start), size)
      })
    };
    let (from, to) = (part(&from, start, size)?, part(&to, offset, room)?);
    let Some(engine) = &mut self.engine else {
      let message = "zlib binding closed, or a write is in progress";
      return Err(crate::node::coded(&ctx, "Error", "ERR_INTERNAL_ASSERTION", message));
    };
    let is_apart = from.0.wrapping_add(from.1) <= to.0 || to.0.wrapping_add(to.1) <= from.0;
    // SAFETY: within two live buffers, and no script runs before they are done with. What
    // is written is nowhere in what is read.
    #[allow(unsafe_code)]
    let moved = unsafe {
      if is_apart {
        engine.run(memory(from), memory(to), flush)
      } else {
        let copy = memory(from).to_vec();
        engine.run(&copy, memory(to), flush)
      }
    };
    let moved = moved.map_err(|fault| throw(&ctx, &fault))?;
    Ok(vec![size - moved.taken, room - moved.given])
  }

  pub fn close(&mut self) {
    self.is_closed = true;
    self.engine = None;
    self.waiting = None;
  }
}

type Held<'js> = Class<'js, Working<'js>>;

fn working<'js>(stream: &Object<'js>) -> Result<Option<Held<'js>>> {
  let handle: Value<'js> = stream.get("_handle")?;
  Ok(
    handle
      .as_object()
      .and_then(Class::from_object)
      .filter(|held: &Held<'js>| !held.borrow().is_closed),
  )
}

pub(super) fn close(stream: &Object<'_>) -> Result<()> {
  if let Some(held) = working(stream)? {
    let mut own = held.borrow_mut();
    own.is_closed = true;
    let gone = (own.engine.take(), own.waiting.take());
    drop(own);
    drop(gone);
  }
  stream.set("_handle", Value::new_null(stream.ctx().clone()))
}

pub(super) const NEW: Native = |call| {
  let ctx = call.ctx();
  let prototype: Object<'_> = call.held_as(0)?;
  let (name, _, mode) = super::KINDS[call.held_as::<usize>(1)?];
  let transform = stand(ctx, &call.held_as(2)?)?;
  let given = call.arg(0);
  let Some(this) = made(&call, &prototype)? else {
    let message = format!("Class constructor {name} cannot be invoked without 'new'");
    return Err(rquickjs::Exception::throw_type(ctx, &message));
  };
  let asked = Options::read(ctx, &given, mode)?;
  let engine = Engine::new(asked.setup.clone()).map_err(|fault| throw(ctx, &fault))?;
  let options = spread(ctx, &given)?;
  if options.get::<_, Value<'_>>("autoDestroy")?.is_undefined() {
    options.set("autoDestroy", true)?;
  }
  if given.is_object() {
    // It takes bytes and gives bytes, whatever is said.
    options.set("encoding", Value::new_null(ctx.clone()))?;
    options.set("objectMode", false)?;
    options.set("writableObjectMode", false)?;
    options.set("decodeStrings", true)?;
  }
  apply(transform.as_value(), this.as_value(), &[options.into_value()])?;
  let family = mode.family();
  let (level, strategy) = (asked.setup.level, asked.setup.strategy);
  let held = Class::instance(
    ctx.clone(),
    Working {
      engine: Some(engine),
      chunk: asked.chunk,
      flush: asked.flush,
      finish: asked.finish,
      full: family.flushes()[2],
      last: family.last_flush(),
      most: asked.most,
      strict: asked.setup.strict,
      is_closed: false,
      asked: [level, strategy],
      waiting: None,
    },
  )?;
  this.set("bytesWritten", 0)?;
  this.set("_handle", held)?;
  this.set("_chunkSize", asked.chunk)?;
  this.set("_defaultFlushFlag", asked.flush)?;
  this.set("_finishFlushFlag", asked.finish)?;
  this.set("_defaultFullFlushFlag", family.flushes()[2])?;
  this.set("_info", asked.info)?;
  this.set("_maxOutputLength", asked.most)?;
  if family == super::engine::Family::Zlib {
    this.set("_level", level)?;
    this.set("_strategy", strategy)?;
    #[allow(clippy::cast_possible_wrap)] // Eleven at most.
    this.set("_mode", mode as i32)?;
  }
  Ok(this.into_value())
};

/// The stronger of two flushes.
fn stronger(one: i32, other: i32) -> i32 {
  // By their numbers but for the one that only ends a block.
  let rank = |flush: i32| if flush == 5 { 1 } else { flush * 2 };
  if rank(one) > rank(other) { one } else { other }
}

/// What a write of nothing stands for, which `flush` and `params` queue.
const FLAG: &str = "_flushFlag";
const LEVEL: &str = "_level";

fn begin<'js>(stream: &Object<'js>, chunk: &Value<'js>, done: Value<'js>) -> Result<Value<'js>> {
  let ctx = stream.ctx();
  let nothing = Value::new_undefined(ctx.clone());
  let Some(held) = working(stream)? else {
    let done = done.as_function().cloned();
    if let Some(done) = done {
      crate::uncaught::queue(ctx, &done, &[])?;
    }
    return Ok(nothing);
  };
  let length = Ref::of(chunk).bytes().map_or(0, <[u8]>::len);
  let (mut flush, mut then) = (held.borrow().flush, None);
  if length == 0
    && let Some(chunk) = chunk.as_object()
  {
    if let Some(flag) = check::int(&chunk.get(FLAG)?) {
      flush = flag;
    }
    then = check::int(&chunk.get(LEVEL)?);
  }
  if is(stream, "writableEnded")? && check::int(&stream.get("writableLength")?) == i32::try_from(length).ok() {
    flush = stronger(flush, held.borrow().finish);
  }
  let pass = Pass {
    chunk: chunk.clone(),
    at: 0,
    flush,
    done,
    then,
  };
  go_on(stream, &held, pass)?;
  Ok(nothing)
}

/// More than this takes long enough that a thread should do it.
const MUCH: usize = 8 * 1024;
/// How many pieces a thread makes before it asks whether anybody wants more.
const PIECES: usize = 8;

fn go_on<'js>(stream: &Object<'js>, held: &Held<'js>, pass: Pass<'js>) -> Result<()> {
  let (engine, size) = {
    let mut own = held.borrow_mut();
    (own.engine.take(), own.chunk)
  };
  let Some(mut engine) = engine else {
    return Ok(());
  };
  let bytes = Ref::of(&pass.chunk).bytes().unwrap_or_default();
  let left = bytes.get(pass.at..).unwrap_or_default();
  if left.len() > MUCH {
    let input = Arc::from(left);
    aside(stream, held, pass, engine, input);
    return Ok(());
  }
  let mut out = vec![0; size];
  let (made, fault) = match engine.run(left, &mut out, pass.flush) {
    Ok(moved) => {
      out.truncate(moved.given);
      (vec![(out, moved)], None)
    },
    Err(fault) => (Vec::new(), Some(fault)),
  };
  // It is done, and heard of like what takes longer: not before the write that
  // asked for it returns.
  let work = std::future::ready(Ok((engine, made, fault)));
  later(stream, held, pass, size, work);
  Ok(())
}

fn failed(stream: &Object<'_>, fault: &Fault) -> Result<()> {
  let error = super::fault(stream.ctx(), fault)?;
  close(stream)?;
  invoke(stream, "destroy", &[error]).map(drop)
}

/// What a piece of work came to. Answers with the pass where there is more to do
/// for it at once.
fn given<'js>(
  stream: &Object<'js>,
  held: &Held<'js>,
  mut pass: Pass<'js>,
  out: Option<Vec<u8>>,
  moved: Moved,
  room: usize,
) -> Result<Option<Pass<'js>>> {
  let ctx = stream.ctx();
  let nothing = Value::new_undefined(ctx.clone());
  let before: f64 = stream.get("bytesWritten")?;
  #[allow(clippy::cast_precision_loss)] // The length of something in memory.
  stream.set("bytesWritten", before + moved.taken as f64)?;
  pass.at += moved.taken;
  let mut is_full = false;
  if let Some(out) = out.filter(|out| !out.is_empty()) {
    let pushed = invoke(stream, "push", &[Buffer(out).into_js(ctx)?])?;
    is_full = pushed.as_bool() == Some(false);
  }
  if is(stream, "destroyed")? {
    apply(&pass.done, &nothing, &[])?;
    return Ok(None);
  }
  if moved.given == room {
    if !is_full {
      return Ok(Some(pass));
    }
    // Until somebody reads what there is: a small input can come to a great deal.
    held.borrow_mut().waiting = Some(pass);
    return Ok(None);
  }
  let length = Ref::of(&pass.chunk).bytes().map_or(0, <[u8]>::len);
  if pass.at < length {
    // It ended before what it was given did.
    if held.borrow().strict {
      let error = caught(ctx, trailing_junk(ctx))?;
      invoke(stream, "destroy", std::slice::from_ref(&error))?;
      apply(&pass.done, &nothing, &[error])?;
      return Ok(None);
    }
    invoke(stream, "push", &[Value::new_null(ctx.clone())])?;
  }
  if let Some(level) = pass.then {
    if let Some(engine) = &mut held.borrow_mut().engine {
      engine.set_level(level);
    }
    stream.set("_level", level)?;
    let strategy = held.borrow().asked[1];
    stream.set("_strategy", strategy)?;
  }
  apply(&pass.done, &nothing, &[])?;
  Ok(None)
}

/// The same on a thread, a few pieces at a time.
fn aside<'js>(stream: &Object<'js>, held: &Held<'js>, pass: Pass<'js>, mut engine: Engine, input: Arc<[u8]>) {
  let (size, flush) = (held.borrow().chunk, pass.flush);
  let pieces = pieces_wanted(stream, size);
  let work = tokio::task::spawn_blocking(move || {
    let (mut made, mut at) = (Vec::with_capacity(pieces), 0);
    let fault = loop {
      let mut out = vec![0; size];
      match engine.run(&input[at..], &mut out, flush) {
        Ok(moved) => {
          at += moved.taken;
          out.truncate(moved.given);
          made.push((out, moved));
          if moved.given < size || made.len() == pieces {
            break None;
          }
        },
        Err(fault) => break Some(fault),
      }
    };
    (engine, made, fault)
  });
  later(stream, held, pass, size, work);
}

/// How many pieces there is room for on the other side, and one at least.
fn pieces_wanted(stream: &Object<'_>, size: usize) -> usize {
  let length = |name: &str| stream.get::<_, f64>(name).unwrap_or(0.0);
  let room = length("readableHighWaterMark") - length("readableLength");
  #[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
  )] // A handful.
  let pieces = (room / size as f64).ceil() as usize;
  pieces.clamp(1, PIECES)
}

type Done = std::result::Result<(Engine, Vec<(Vec<u8>, Moved)>, Option<Fault>), tokio::task::JoinError>;

/// Tell the stream what came of `work` once it is there.
fn later<'js>(
  stream: &Object<'js>,
  held: &Held<'js>,
  pass: Pass<'js>,
  size: usize,
  work: impl Future<Output = Done> + 'js,
) {
  let (stream, held) = (stream.clone(), held.clone());
  let ctx = stream.ctx().clone();
  crate::background::start(&ctx.clone(), async move {
    let done = work.await;
    crate::background::turn(&ctx).await;
    let told = (|| {
      let (engine, made, fault) =
        done.map_err(|error| rquickjs::Exception::throw_internal(&ctx, &error.to_string()))?;
      if held.borrow().is_closed {
        return apply(&pass.done, &Value::new_undefined(ctx.clone()), &[]).map(drop);
      }
      held.borrow_mut().engine = Some(engine);
      let mut pass = Some(pass);
      let count = made.len();
      for (index, (out, moved)) in made.into_iter().enumerate() {
        let Some(own) = pass.take() else { break };
        if index + 1 == count && fault.is_none() {
          pass = given(&stream, &held, own, Some(out), moved, size)?;
          break;
        }
        // There is more, so that this one was full: only the last can be full up.
        pass = pushed(&stream, own, out, moved)?;
      }
      if let Some(fault) = fault {
        return if is(&stream, "destroyed")? {
          Ok(())
        } else {
          failed(&stream, &fault)
        };
      }
      match pass {
        Some(pass) => go_on(&stream, &held, pass),
        None => Ok(()),
      }
    })();
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
}

/// A piece that another follows.
fn pushed<'js>(stream: &Object<'js>, mut pass: Pass<'js>, out: Vec<u8>, moved: Moved) -> Result<Option<Pass<'js>>> {
  let ctx = stream.ctx();
  let before: f64 = stream.get("bytesWritten")?;
  #[allow(clippy::cast_precision_loss)] // The length of something in memory.
  stream.set("bytesWritten", before + moved.taken as f64)?;
  pass.at += moved.taken;
  invoke(stream, "push", &[Buffer(out).into_js(ctx)?])?;
  if is(stream, "destroyed")? {
    apply(&pass.done, &Value::new_undefined(ctx.clone()), &[])?;
    return Ok(None);
  }
  Ok(Some(pass))
}

const READ: Native = |call| {
  let this: Object<'_> = call.this().get()?;
  if let Some(held) = working(&this)? {
    let waiting = held.borrow_mut().waiting.take();
    if let Some(pass) = waiting {
      go_on(&this, &held, pass)?;
    }
  }
  let transform: Object<'_> = crate::node::stream::stream_namespace(call.ctx())?.get("Transform")?;
  let read: Value<'_> = transform.get::<_, Object<'_>>("prototype")?.get("_read")?;
  apply(&read, this.as_value(), &call.args(0))
};

const RESET: Native = |call| {
  let ctx = call.ctx();
  let this: Object<'_> = call.this().get()?;
  let held = working(&this)?;
  let held = held.ok_or_else(|| crate::node::coded(ctx, "Error", "ERR_INTERNAL_ASSERTION", "zlib binding closed"))?;
  let mut own = held.borrow_mut();
  let Some(engine) = &mut own.engine else {
    let message = "Cannot reset zlib stream while a write is in progress";
    return Err(rquickjs::Exception::throw_message(ctx, message));
  };
  engine.reset().map_err(|fault| throw(ctx, &fault))?;
  drop(own);
  call.undefined()
};

/// Write nothing, which says what is to be done instead.
fn queue<'js>(stream: &Object<'js>, flush: i32, level: Option<i32>, callback: Value<'js>) -> Result<()> {
  let ctx = stream.ctx();
  let nothing = Buffer(Vec::new()).into_js(ctx)?;
  if let Some(nothing) = nothing.as_object() {
    nothing.prop(FLAG, flush)?;
    if let Some(level) = level {
      nothing.prop(LEVEL, level)?;
    }
  }
  let encoding = "".into_js(ctx)?;
  invoke(stream, "write", &[nothing, encoding, callback]).map(drop)
}

const FLUSH: Native = |call| {
  let ctx = call.ctx();
  let this: Object<'_> = call.this().get()?;
  let (mut kind, mut callback) = (call.arg(0), call.arg(1));
  if kind.is_function() {
    callback = std::mem::replace(&mut kind, call.undefined()?);
  }
  let (full, last) = match working(&this)? {
    Some(held) => (held.borrow().full, held.borrow().last),
    None => (check::int(&this.get("_defaultFullFlushFlag")?).unwrap_or(3), 5),
  };
  let kind = small(ctx, &kind, "kind", [0, last], full)?;
  if is(&this, "writableFinished")? {
    if let Some(callback) = callback.as_function() {
      crate::uncaught::queue(ctx, callback, &[])?;
    }
  } else if is(&this, "writableEnded")? {
    if check::truthy(&callback)? {
      invoke(&this, "once", &["end".into_js(ctx)?, callback])?;
    }
  } else {
    queue(&this, kind, None, callback)?;
  }
  call.undefined()
};

const PARAMS: Native = |call| {
  let ctx = call.ctx();
  let this: Object<'_> = call.this().get()?;
  let callback = call.arg(2);
  let level = small(ctx, &call.arg(0), "level", [-1, 9], -1)?;
  let strategy = small(ctx, &call.arg(1), "strategy", [0, 4], 0)?;
  let changes = match working(&this)? {
    Some(held) => {
      let before = std::mem::replace(&mut held.borrow_mut().asked, [level, strategy]);
      before != [level, strategy]
    },
    None => false,
  };
  if changes {
    queue(&this, 2, Some(level), callback)?;
  } else if let Some(callback) = callback.as_function() {
    crate::uncaught::queue(ctx, callback, &[])?;
  }
  call.undefined()
};

const CLOSE: Native = |call| {
  let this: Object<'_> = call.this().get()?;
  let callback = call.arg(0);
  if check::truthy(&callback)? {
    let finished: Value<'_> = crate::node::stream::stream_namespace(call.ctx())?.get("finished")?;
    apply(&finished, &call.undefined()?, &[this.clone().into_value(), callback])?;
  }
  invoke(&this, "destroy", &[])?;
  call.undefined()
};

/// Left for what was written before there were streams of this kind.
const PROCESS_CHUNK: Native = |call| {
  let ctx = call.ctx();
  let this: Object<'_> = call.this().get()?;
  let (chunk, flush) = (call.arg(0), check::int(&call.arg(1)).unwrap_or(0));
  let Some(held) = working(&this)? else {
    return call.undefined();
  };
  if call.arg(2).is_function() {
    let pass = Pass {
      chunk,
      at: 0,
      flush,
      done: call.arg(2),
      then: None,
    };
    go_on(&this, &held, pass)?;
    return call.undefined();
  }
  let (engine, most, strict) = {
    let mut own = held.borrow_mut();
    (own.engine.take(), own.most, own.strict)
  };
  let Some(mut engine) = engine else {
    return call.undefined();
  };
  let bytes = Ref::of(&chunk).bytes().unwrap_or_default().to_vec();
  close(&this)?;
  match all_with(&mut engine, &bytes, most, flush, &mut Vec::new()) {
    Ok(Some((_, taken))) if strict && taken < bytes.len() => Err(trailing_junk(ctx)),
    Ok(Some((out, taken))) => {
      this.set("bytesWritten", taken)?;
      Buffer(out).into_js(ctx)
    },
    Ok(None) => Err(buffer_too_large(ctx, most)),
    Err(fault) => Err(throw(ctx, &fault)),
  }
};
