//! Between Node's streams and the web's: `fromWeb` and `toWeb`.

use rquickjs::function::Constructor;
use rquickjs::{Class, Function, Object, Result, Value};

use super::compose::tell;
use super::destroy::destroyer;
use super::finished::{Sides, eos};
use super::pipeline::quietly;
use super::readable::call_push;
use super::utils::{is_destroyed, is_readable, is_readable_web, is_writable, is_writable_web, look};
use super::{K, Rec, duplex, readable, with, writable};
use crate::events::event_target::follow_abort;
use crate::node::check;
use crate::stream_web::{
  ReadableStream, ReadableStreamControllerClass, ReadableStreamState, WritableStream, WritableStreamState,
};
use crate::utils::native::{Call, Native, apply, methods, native, native_raw};
use crate::utils::raw::{Own, Ref};
use crate::utils::routine::{self, settle};

/// Fail a stream of the web's from outside, as its controller would.
pub(super) fn fail(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>) -> Result<()> {
  let stream = stream.to_value(k.ctx);
  let Some(object) = stream.as_object() else {
    return Ok(());
  };
  let controller = if let Some(stream) = Class::<ReadableStream<'_>>::from_object(object) {
    match &stream.borrow().controller {
      ReadableStreamControllerClass::ReadableStreamDefaultController(one) => Some(one.clone().into_value()),
      ReadableStreamControllerClass::ReadableStreamByteController(one) => Some(one.clone().into_value()),
      ReadableStreamControllerClass::Uninitialised => None,
    }
  } else if let Some(stream) = Class::<WritableStream<'_>>::from_object(object) {
    let controller = stream.borrow().controller.clone();
    controller.map(Class::into_value)
  } else {
    None
  };
  if let Some(controller) = controller {
    let fails: Value<'_> = controller.get::<Object<'_>>()?.get("error")?;
    apply(&fails, &controller, &[error.to_value(k.ctx)])?;
  }
  Ok(())
}

/// `finished` for a stream of the web's.
pub(super) fn when_closed<'a, 'js>(
  k: K<'a, 'js>,
  stream: Ref<'_, '_>,
  signal: Option<&Object<'js>>,
  callback: Ref<'_, '_>,
) -> Result<Own<'a>> {
  let record = k.record(4)?;
  record.slot(0).put(stream.to_own());
  record.slot(1).put(super::finished::within_context(k, callback)?);
  let done = k.over(&record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      if !record.mark_once(1) {
        let signal = record.slot(2).take(k.engine());
        if signal.by_ref().is_object() {
          let abort = record.slot(3).take(k.engine()).into_value(k.ctx);
          follow_abort(&signal.into_value(k.ctx).get()?, &abort, false)?;
        }
        let (stream, callback) = (record.slot(0).take(k.engine()), record.slot(1).take(k.engine()));
        call.pass_on(callback.by_ref(), stream.by_ref(), 0)?;
      }
    });
    call.undefined()
  })?;
  if let Some(signal) = signal {
    let abort = native_raw(
      k.engine(),
      c"",
      0,
      &[done.by_ref(), Ref::of(signal.as_value())],
      |call| {
        with!(call, k, {
          let error = k.abort_error(Some(call.held_ref(1)))?;
          k.call(call.held_ref(0), &[error.by_ref()])?;
        });
        call.undefined()
      },
    )?;
    if check::is_aborted(Some(signal))? {
      k.tick_call(abort.by_ref(), &[])?;
    } else {
      follow_abort(signal, &abort.by_ref().to_value(k.ctx), true)?;
      record.slot(2).put(Ref::of(signal.as_value()).to_own());
      record.slot(3).put(abort);
    }
  }
  let value = stream.to_value(k.ctx);
  let watcher: Function<'js> = done.by_ref().to_value(k.ctx).get()?;
  // `None` while it is open, and else with its error if it had one.
  let over = match value.as_object() {
    Some(object) => {
      if let Some(stream) = Class::<ReadableStream<'js>>::from_object(object) {
        let mut stream = stream.borrow_mut();
        match &stream.state {
          ReadableStreamState::Readable => {
            stream.watchers.add(watcher);
            None
          },
          ReadableStreamState::Closed => Some(None),
          ReadableStreamState::Errored(error) => Some(Some(error.clone())),
        }
      } else if let Some(stream) = Class::<WritableStream<'js>>::from_object(object) {
        let mut stream = stream.borrow_mut();
        match &stream.state {
          WritableStreamState::Writable | WritableStreamState::Erroring(_) => {
            stream.watchers.add(watcher);
            None
          },
          WritableStreamState::Closed => Some(None),
          WritableStreamState::Errored(error) => Some(Some(error.clone())),
        }
      } else {
        None
      }
    },
    None => None,
  };
  if let Some(error) = over {
    let args: Vec<_> = error.iter().map(Ref::of).collect();
    k.tick_call(done.by_ref(), &args)?;
  }
  native_raw(k.engine(), c"", 0, &[], |call| call.undefined())
}

/// An error as the web's streams are told of it.
fn known<'a>(k: K<'a, '_>, error: Ref<'_, '_>) -> Result<Own<'a>> {
  if error.is_object() {
    let code = k.here(error).get(k.s.n.code.id())?.into_value(k.ctx);
    if code.is_string() && crate::node::render::text_of(&code)? == "ERR_STREAM_PREMATURE_CLOSE" {
      let cause = Object::new(k.ctx.clone())?;
      cause.set("reason", error.to_value(k.ctx))?;
      return k.abort_error(Some(Ref::of(cause.as_value())));
    }
  }
  Ok(k.here(error).to_own())
}

fn construct<'js>(k: K<'_, 'js>, class: &str, args: &[Value<'js>]) -> Result<Object<'js>> {
  let class: Constructor<'js> = k.ctx.globals().get(class)?;
  let mut all = rquickjs::function::Args::new(k.ctx.clone(), args.len());
  all.push_args(args.iter().cloned())?;
  class.construct_args(all)
}

fn call_on<'js>(object: &Object<'js>, name: &str, args: &[Value<'js>]) -> Result<Value<'js>> {
  apply(&object.get(name)?, object.as_value(), args)
}

const CONTROLLER: usize = 0;
const STREAM: usize = 1;
/// Resolve and reject of what `write` waits for, and of `close`.
const DRAIN: usize = 2;
const CLOSE: usize = 4;

/// A function that keeps the controller an underlying source or sink is given.
fn start<'js>(k: K<'_, 'js>, record: &Rec<'_>) -> Result<Value<'js>> {
  let start = k.over(record, 1, |call| {
    with!(
      call,
      k,
      k.recorded(&call)?.slot(CONTROLLER).put(call.arg_ref(0).to_own())
    );
    call.undefined()
  })?;
  Ok(start.into_value(k.ctx))
}

fn writable_to_web<'js>(k: K<'_, 'js>, stream: Ref<'_, '_>) -> Result<Value<'js>> {
  let n = &k.s.n;
  let of = look(k, stream);
  if !of.can(n.write.id())? || !of.can(n.on.id())? {
    return Err(check::invalid_type(
      k.ctx,
      "streamWritable",
      "an instance of stream.Writable",
      &stream.to_value(k.ctx),
    ));
  }
  if is_destroyed(k, stream)? == Some(true) || is_writable(k, stream)? != Some(true) {
    let closed = construct(k, "WritableStream", &[])?;
    quietly(&call_on(&closed, "close", &[])?)?;
    return Ok(closed.into_value());
  }
  let stream = k.here(stream);
  let mark = stream.get(k.s.n.writable_high_water_mark.id())?.into_value(k.ctx);
  let mut strategy = Object::new(k.ctx.clone())?;
  strategy.set("highWaterMark", mark)?;
  if of.is(n.writable_object_mode.id())? {
    strategy = construct(k, "CountQueuingStrategy", &[strategy.into_value()])?;
  } else {
    strategy.set(
      "size",
      native(k.ctx, "size", 1, &[], |call| {
        let chunk = call.arg(0);
        if let Some(object) = chunk.as_object() {
          for name in ["byteLength", "length"] {
            let size: Value<'_> = object.get(name)?;
            if !size.is_undefined() && !size.is_null() {
              return Ok(size);
            }
          }
        } else if chunk.is_string() {
          return call.answer(call.arg_ref(0).len()?);
        }
        call.answer(1)
      })?,
    )?;
  }
  let record = k.record(6)?;
  record.slot(STREAM).put(stream.to_own());
  let over = k.over(&record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let error = known(k, call.arg_ref(0))?;
      let error = error.by_ref();
      let stream = record.slot(STREAM).get(k.engine());
      ignore_errors(k, stream.by_ref())?;
      let controller = record.slot(CONTROLLER).take(k.engine());
      let failed = !error.is_nullish();
      if failed {
        settle_pair(k, &record, DRAIN, Some(error))?;
      }
      let closing = !record.slot(CLOSE).is_empty();
      settle_pair(k, &record, CLOSE, failed.then_some(error))?;
      if (failed || !closing) && controller.by_ref().is_object() {
        let error = if failed { error.to_own() } else { k.abort_error(None)? };
        controller.by_ref().invoke(k.s.n.error.id(), &[error.by_ref()])?;
      }
    });
    call.undefined()
  })?;
  eos(k, stream, None, over.by_ref())?;
  let drained = k.over(&record, 0, |call| {
    with!(call, k, settle_pair(k, &k.recorded(&call)?, DRAIN, None)?);
    call.undefined()
  })?;
  k.on(stream, &n.drain, drained.by_ref())?;

  let sink = Object::new(k.ctx.clone())?;
  sink.set("start", start(k, &record)?)?;
  let parts: &[(&str, Native)] = &[
    ("write", |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let stream = record.slot(STREAM).get(k.engine());
        let stream = stream.by_ref();
        let mut chunk = call.arg(0);
        if !look(k, stream).is(k.s.n.writable_object_mode.id())?
          && let Some(buffer) = chunk
            .as_object()
            .and_then(|chunk| rquickjs::ArrayBuffer::from_object(chunk.clone()))
        {
          chunk = construct(k, "Uint8Array", &[buffer.into_value()])?.into_value();
        }
        stream.invoke(k.s.n.write.id(), &[Ref::of(&chunk)])?;
        if look(k, stream).is(k.s.n.writable_need_drain.id())? {
          return Ok(call.give(wait_pair(k, &record, DRAIN)?));
        }
      });
      call.undefined()
    }),
    ("abort", |call| {
      with!(call, k, {
        let stream = k.recorded(&call)?.slot(STREAM).get(k.engine());
        destroyer(k, stream.by_ref(), call.arg_ref(0))?;
      });
      call.undefined()
    }),
    ("close", |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let stream = record.slot(STREAM).get(k.engine());
        if record.slot(CLOSE).is_empty() && !look(k, stream.by_ref()).is(k.s.n.writable_ended.id())? {
          let closed = wait_pair(k, &record, CLOSE)?;
          stream.by_ref().invoke(k.s.n.end.id(), &[])?;
          return Ok(call.give(closed));
        }
        record.slot(CONTROLLER).clear(k.engine());
      });
      call.undefined()
    }),
  ];
  for (name, body) in parts {
    sink.set(*name, k.over(&record, 1, *body)?.into_value(k.ctx))?;
  }
  let made = construct(k, "WritableStream", &[sink.into_value(), strategy.into_value()])?;
  Ok(made.into_value())
}

/// Whatever it still says of errors is known already.
fn ignore_errors(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<()> {
  let nop = native_raw(k.engine(), c"", 0, &[], |call| call.undefined())?;
  k.on(stream, &k.s.n.error, nop.by_ref())
}

fn wait_pair<'a>(k: K<'a, '_>, record: &Rec<'_>, at: usize) -> Result<Own<'a>> {
  let (promise, resolve, reject) = k.engine().promise()?;
  record.slot(at).put(resolve);
  record.slot(at + 1).put(reject);
  Ok(promise)
}

fn settle_pair(k: K<'_, '_>, record: &Rec<'_>, at: usize, error: Option<Ref<'_, '_>>) -> Result<()> {
  let (resolve, reject) = (record.slot(at).take(k.engine()), record.slot(at + 1).take(k.engine()));
  if resolve.by_ref().is_function() {
    match error {
      Some(error) => k.call(reject.by_ref(), &[error])?,
      None => k.call(resolve.by_ref(), &[])?,
    };
  }
  Ok(())
}

/// Call `done` once a promise is settled, with its error if it failed and
/// `tells` asks for it, and with `given` else.
fn then_done<'js>(
  ctx: &rquickjs::Ctx<'js>,
  promise: Value<'js>,
  done: Value<'js>,
  given: Option<Value<'js>>,
  tells: bool,
) {
  let own = ctx.clone();
  routine::start(ctx, async move {
    let went = settle(promise).await;
    let went = match (went, given) {
      (Err(error), None) if tells => Err(error),
      (went, given) => {
        if went.is_err() {
          let _ = own.catch();
        }
        given
          .filter(|given| !given.is_null() && !given.is_undefined())
          .map_or(Ok(()), |given| Err(own.throw(given)))
      },
    };
    tell(&own, &done, went);
  });
}

/// The options both directions take, as a stream of ours takes them.
fn copy_options<'js>(k: K<'_, 'js>, given: Option<&Object<'js>>, names: &[&str]) -> Result<Object<'js>> {
  let options = Object::new(k.ctx.clone())?;
  if let Some(given) = given {
    for name in names {
      let value: Value<'js> = given.get(*name)?;
      if value.is_undefined() {
        continue;
      }
      if matches!(*name, "objectMode" | "decodeStrings") {
        check::boolean(k.ctx, &value, &format!("options.{name}"))?;
      }
      if *name == "encoding" && !k.is_encoding(Ref::of(&value))? {
        let shown: String = crate::node::util::inspect_function(k.ctx)?.call((value,))?;
        let message = format!("The property 'options.encoding' is invalid. Received {shown}");
        return Err(crate::node::coded(
          k.ctx,
          "TypeError",
          "ERR_INVALID_ARG_VALUE",
          &message,
        ));
      }
      options.set(*name, value)?;
    }
  }
  Ok(options)
}

/// The methods that write to a writer. Held: the writer.
fn write_methods<'js>(k: K<'_, 'js>, options: &Object<'js>, writer: &Object<'js>) -> Result<()> {
  let held = [writer.clone().into_value()];
  let write = native(k.ctx, "write", 3, &held, |call| {
    let writer: Object<'_> = call.held_as(0)?;
    let promise = call_on(&writer, "write", &[call.arg(0)])?;
    then_done(call.ctx(), promise, call.arg(2), None, true);
    call.undefined()
  })?;
  options.set("write", write)?;
  let writev = native(k.ctx, "writev", 2, &held, |call| {
    let writer: Object<'_> = call.held_as(0)?;
    let mut promises = Vec::new();
    for write in call.arg(0).get::<rquickjs::Array<'_>>()?.iter::<Object<'_>>() {
      promises.push(call_on(&writer, "write", &[write?.get("chunk")?])?);
    }
    let all: Object<'_> = call.ctx().globals().get("Promise")?;
    let promise: Value<'_> = all
      .get::<_, Function<'_>>("all")?
      .call((rquickjs::function::This(all.clone()), promises))?;
    then_done(call.ctx(), promise, call.arg(1), None, true);
    call.undefined()
  })?;
  options.set("writev", writev)
}

/// Follow the `closed` promise of a reader or writer.
fn watch<'js>(k: K<'_, 'js>, lock: &Object<'js>, record: &Rec<'_>, kept: Native, broken: Native) -> Result<()> {
  let closed: Value<'js> = lock.get("closed")?;
  let (kept, broken) = (k.over(record, 0, kept)?, k.over(record, 1, broken)?);
  Ref::of(&closed).then(kept.by_ref(), broken.by_ref())?;
  Ok(())
}

const READ_CLOSED: u32 = 1;
const WRITE_CLOSED: u32 = 1 << 1;
const READER: usize = 0;
const WRITER: usize = 2;

fn closed_early(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  record.mark(WRITE_CLOSED, true);
  let stream = record.slot(STREAM).get(k.engine());
  if !look(k, stream.by_ref()).is(k.s.n.writable_ended.id())? {
    let error = k.error("Error", "ERR_STREAM_PREMATURE_CLOSE", "Premature close")?;
    destroyer(k, stream.by_ref(), error.by_ref())?;
  }
  Ok(())
}

const WRITER_CLOSED: Native = |call| {
  with!(call, k, closed_early(k, &k.recorded(&call)?)?);
  call.undefined()
};

const READER_CLOSED: Native = |call| {
  with!(call, k, k.recorded(&call)?.mark(READ_CLOSED, true));
  call.undefined()
};

const LOCK_FAILED: Native = |call| {
  with!(call, k, {
    let record = k.recorded(&call)?;
    record.mark(READ_CLOSED | WRITE_CLOSED, true);
    let stream = record.slot(STREAM).get(k.engine());
    destroyer(k, stream.by_ref(), call.arg_ref(0))?;
  });
  call.undefined()
};

/// `_final`: close the writer.
const FINAL: Native = |call| {
  with!(call, k, {
    let record = k.recorded(&call)?;
    if !record.has(WRITE_CLOSED) {
      let writer: Object<'_> = record.slot(WRITER).get(k.engine()).into_value(k.ctx).get()?;
      let promise = call_on(&writer, "close", &[])?;
      then_done(k.ctx, promise, call.arg(0), None, true);
    }
  });
  call.undefined()
};

/// `_destroy`: let go of whatever is still held.
const DESTROY: Native = |call| {
  with!(call, k, {
    let record = k.recorded(&call)?;
    let (error, done) = (call.arg(0), call.arg(1));
    let failed = !error.is_null() && !error.is_undefined();
    let mut waits = Vec::new();
    let (reader, writer) = (record.slot(READER).get(k.engine()), record.slot(WRITER).get(k.engine()));
    if writer.by_ref().is_object() && !record.has(WRITE_CLOSED) {
      let both = reader.by_ref().is_object();
      let writer: Object<'_> = writer.into_value(k.ctx).get()?;
      waits.push(if failed || both {
        call_on(&writer, "abort", std::slice::from_ref(&error))?
      } else {
        call_on(&writer, "close", &[])?
      });
    }
    if reader.by_ref().is_object() && !record.has(READ_CLOSED) {
      let reader: Object<'_> = reader.into_value(k.ctx).get()?;
      waits.push(call_on(&reader, "cancel", std::slice::from_ref(&error))?);
    }
    if waits.is_empty() {
      k.call(Ref::of(&done), &[Ref::of(&error)])?;
    } else {
      let all: Object<'_> = k.ctx.globals().get("Promise")?;
      let settled: Function<'_> = all.get("allSettled")?;
      let promise: Value<'_> = settled.call((rquickjs::function::This(all), waits))?;
      then_done(k.ctx, promise, done, Some(error), false);
    }
  });
  call.undefined()
};

/// `_read`: ask the reader for one chunk.
const READ: Native = |call| {
  with!(call, k, {
    let record = k.recorded(&call)?;
    let reader: Object<'_> = record.slot(READER).get(k.engine()).into_value(k.ctx).get()?;
    let step = Own::from_value(call_on(&reader, "read", &[])?, k.engine());
    let kept = k.over(&record, 1, |call| {
      with!(call, k, {
        let stream = k.recorded(&call)?.slot(STREAM).get(k.engine());
        let step = k.here(call.arg_ref(0));
        let null = k.engine().null();
        let value = step.get(k.s.n.value.id())?;
        let done = step.get(k.s.n.done.id())?.by_ref().is_true();
        call_push(k, stream.by_ref(), if done { null.by_ref() } else { value.by_ref() })?;
      });
      call.undefined()
    })?;
    let broken = k.over(&record, 1, |call| {
      with!(call, k, {
        let stream = k.recorded(&call)?.slot(STREAM).get(k.engine());
        destroyer(k, stream.by_ref(), call.arg_ref(0))?;
      });
      call.undefined()
    })?;
    step.by_ref().then(kept.by_ref(), broken.by_ref())?;
  });
  call.undefined()
};

pub(super) fn writable_from<'a, 'js>(
  k: K<'a, 'js>,
  stream: Ref<'_, '_>,
  given: Option<&Object<'js>>,
) -> Result<Own<'a>> {
  if !is_writable_web(k, stream)? {
    return Err(check::invalid_type(
      k.ctx,
      "writableStream",
      "an instance of WritableStream",
      &stream.to_value(k.ctx),
    ));
  }
  let options = copy_options(k, given, &["highWaterMark", "decodeStrings", "objectMode", "signal"])?;
  let writer: Object<'js> = k
    .here(stream)
    .invoke(k.s.n.get_writer.id(), &[])?
    .into_value(k.ctx)
    .get()?;
  let record = k.record(3)?;
  record.slot(WRITER).put(Ref::of(writer.as_value()).to_own());
  write_methods(k, &options, &writer)?;
  options.set("final", k.over(&record, 1, FINAL)?.into_value(k.ctx))?;
  options.set("destroy", k.over(&record, 2, DESTROY)?.into_value(k.ctx))?;
  let made = Object::new_proto(k.ctx.clone(), Some(&k.s.writable))?;
  writable::init(k, &made, Some(&options))?;
  let made = Own::from_value(made.into_value(), k.engine());
  record.slot(STREAM).put(made.by_ref().to_own());
  watch(k, &writer, &record, WRITER_CLOSED, LOCK_FAILED)?;
  Ok(made)
}

pub(super) fn readable_from<'a, 'js>(
  k: K<'a, 'js>,
  stream: Ref<'_, '_>,
  given: Option<&Object<'js>>,
) -> Result<Own<'a>> {
  if !is_readable_web(k, stream)? {
    return Err(check::invalid_type(
      k.ctx,
      "readableStream",
      "an instance of ReadableStream",
      &stream.to_value(k.ctx),
    ));
  }
  let options = copy_options(k, given, &["highWaterMark", "encoding", "objectMode", "signal"])?;
  let reader: Object<'js> = k
    .here(stream)
    .invoke(k.s.n.get_reader.id(), &[])?
    .into_value(k.ctx)
    .get()?;
  let record = k.record(3)?;
  record.slot(READER).put(Ref::of(reader.as_value()).to_own());
  options.set("read", k.over(&record, 1, READ)?.into_value(k.ctx))?;
  options.set("destroy", k.over(&record, 2, DESTROY)?.into_value(k.ctx))?;
  let made = Object::new_proto(k.ctx.clone(), Some(&k.s.readable))?;
  readable::init(k, &made, Some(&options))?;
  let made = Own::from_value(made.into_value(), k.engine());
  record.slot(STREAM).put(made.by_ref().to_own());
  watch(k, &reader, &record, READER_CLOSED, LOCK_FAILED)?;
  Ok(made)
}

/// A readable and a writable of the web's as one duplex.
pub(super) fn duplex_from<'a, 'js>(k: K<'a, 'js>, pair: Ref<'_, '_>, given: Option<&Object<'js>>) -> Result<Own<'a>> {
  let n = &k.s.n;
  check::object(k.ctx, &pair.to_value(k.ctx), "pair")?;
  let (r, w) = (look(k, pair).get(n.readable.id())?, look(k, pair).get(n.writable.id())?);
  for (stream, is, name, kind) in [
    (&r, is_readable_web(k, r.by_ref())?, "pair.readable", "ReadableStream"),
    (&w, is_writable_web(k, w.by_ref())?, "pair.writable", "WritableStream"),
  ] {
    if !is {
      let expected = format!("an instance of {kind}");
      return Err(check::invalid_type(
        k.ctx,
        name,
        &expected,
        &stream.by_ref().to_value(k.ctx),
      ));
    }
  }
  let options = copy_options(
    k,
    given,
    &[
      "allowHalfOpen",
      "highWaterMark",
      "objectMode",
      "encoding",
      "decodeStrings",
      "signal",
    ],
  )?;
  if given.is_none_or(|given| !given.contains_key("allowHalfOpen").unwrap_or(false)) {
    options.set("allowHalfOpen", false)?;
  }
  let writer: Object<'js> = w.by_ref().invoke(n.get_writer.id(), &[])?.into_value(k.ctx).get()?;
  let reader: Object<'js> = r.by_ref().invoke(n.get_reader.id(), &[])?.into_value(k.ctx).get()?;
  let record = k.record(3)?;
  record.slot(READER).put(Ref::of(reader.as_value()).to_own());
  record.slot(WRITER).put(Ref::of(writer.as_value()).to_own());
  write_methods(k, &options, &writer)?;
  options.set("final", k.over(&record, 1, FINAL)?.into_value(k.ctx))?;
  options.set("read", k.over(&record, 1, READ)?.into_value(k.ctx))?;
  options.set("destroy", k.over(&record, 2, DESTROY)?.into_value(k.ctx))?;
  let made = Own::from_value(duplex::new(k, Some(&options))?.into_value(), k.engine());
  record.slot(STREAM).put(made.by_ref().to_own());
  watch(k, &writer, &record, WRITER_CLOSED, LOCK_FAILED)?;
  watch(k, &reader, &record, READER_CLOSED, LOCK_FAILED)?;
  Ok(made)
}

const CANCELLED: u32 = 1;
const BYTES: u32 = 1 << 1;

fn readable_to_web<'js>(k: K<'_, 'js>, stream: Ref<'_, '_>, given: Option<&Object<'js>>) -> Result<Value<'js>> {
  let n = &k.s.n;
  let of = look(k, stream);
  if !of.get(n.r.id())?.by_ref().is_object() {
    return Err(check::invalid_type(
      k.ctx,
      "streamReadable",
      "an instance of stream.Readable",
      &stream.to_value(k.ctx),
    ));
  }
  let kind: Value<'js> = match given {
    Some(given) => given.get("type")?,
    None => Value::new_undefined(k.ctx.clone()),
  };
  let bytes = !kind.is_undefined();
  if bytes && (!kind.is_string() || crate::node::render::text_of(&kind)? != "bytes") {
    let shown: String = crate::node::util::inspect_function(k.ctx)?.call((kind,))?;
    let message = format!("The property 'options.type' must be one of: 'bytes', undefined. Received {shown}");
    return Err(crate::node::coded(
      k.ctx,
      "TypeError",
      "ERR_INVALID_ARG_VALUE",
      &message,
    ));
  }
  let stream = k.here(stream);
  let record = k.record(2)?;
  record.slot(STREAM).put(stream.to_own());
  record.mark(BYTES, bytes);
  let source = Object::new(k.ctx.clone())?;
  if bytes {
    source.set("type", "bytes")?;
  }
  source.set("start", start(k, &record)?)?;
  let cancel = k.over(&record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      record.mark(CANCELLED, true);
      let stream = record.slot(STREAM).get(k.engine());
      destroyer(k, stream.by_ref(), call.arg_ref(0))?;
    });
    call.undefined()
  })?;
  source.set("cancel", cancel.into_value(k.ctx))?;
  let reads = is_readable(k, stream)? == Some(true);
  let mut args = Vec::new();
  if reads {
    let pull = k.over(&record, 0, |call| {
      with!(call, k, {
        let stream = k.recorded(&call)?.slot(STREAM).get(k.engine());
        stream.by_ref().invoke(k.s.n.resume.id(), &[])?;
      });
      call.undefined()
    })?;
    source.set("pull", pull.into_value(k.ctx))?;
    let mark = Object::new(k.ctx.clone())?;
    mark.set(
      "highWaterMark",
      stream.get(n.readable_high_water_mark.id())?.into_value(k.ctx),
    )?;
    let own: Value<'js> = match given {
      Some(given) => given.get("strategy")?,
      None => Value::new_undefined(k.ctx.clone()),
    };
    args.push(if bytes {
      mark.into_value()
    } else if own.is_undefined() || own.is_null() {
      let objects = of.is(n.readable_object_mode.id())?;
      let class = if objects {
        "CountQueuingStrategy"
      } else {
        "ByteLengthQueuingStrategy"
      };
      construct(k, class, &[mark.into_value()])?.into_value()
    } else {
      own
    });
  }
  args.insert(0, source.into_value());
  let made = construct(k, "ReadableStream", &args)?;
  let over = k.over(&record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let stream = record.slot(STREAM).get(k.engine());
      ignore_errors(k, stream.by_ref())?;
      if !record.mark_once(CANCELLED) {
        let controller = record.slot(CONTROLLER).get(k.engine());
        let controller = controller.by_ref();
        let error = known(k, call.arg_ref(0))?;
        if error.by_ref().is_true() {
          controller.invoke(k.s.n.error.id(), &[error.by_ref()])?;
        } else {
          controller.invoke(k.s.n.close.id(), &[])?;
          if record.has(BYTES) {
            let controller: Object<'_> = controller.to_value(k.ctx).get()?;
            // Whoever waits with a buffer of its own is told there is no more.
            if let Some(request) = controller.get::<_, Option<Object<'_>>>("byobRequest")? {
              call_on(&request, "respond", &[Value::new_int(k.ctx.clone(), 0)])?;
            }
          }
        }
      }
    });
    call.undefined()
  })?;
  let sides = Sides {
    readable: None,
    writable: Some(false),
  };
  eos(k, stream, Some(sides), over.by_ref())?;
  if reads {
    stream.invoke(n.pause.id(), &[])?;
    let data = k.over(&record, 1, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        if record.has(CANCELLED) {
          return call.undefined();
        }
        let stream = record.slot(STREAM).get(k.engine());
        let mut chunk = call.arg(0);
        if k.is_buffer(call.arg_ref(0))? && !look(k, stream.by_ref()).is(k.s.n.readable_object_mode.id())? {
          chunk = construct(k, "Uint8Array", &[chunk])?.into_value();
        }
        let controller: Object<'_> = record.slot(CONTROLLER).get(k.engine()).into_value(k.ctx).get()?;
        call_on(&controller, "enqueue", &[chunk])?;
        if controller.get::<_, Option<f64>>("desiredSize")?.unwrap_or(0.0) <= 0.0 {
          stream.by_ref().invoke(k.s.n.pause.id(), &[])?;
        }
      });
      call.undefined()
    })?;
    k.on(stream, &n.data, data.by_ref())?;
  }
  Ok(made.into_value())
}

fn duplex_to_web<'js>(k: K<'_, 'js>, stream: Ref<'_, '_>, given: Option<&Object<'js>>) -> Result<Value<'js>> {
  let n = &k.s.n;
  let of = look(k, stream);
  if !of.get(n.r.id())?.by_ref().is_object() || !of.get(n.w.id())?.by_ref().is_object() {
    return Err(check::invalid_type(
      k.ctx,
      "duplex",
      "an instance of stream.Duplex",
      &stream.to_value(k.ctx),
    ));
  }
  let options = Object::new(k.ctx.clone())?;
  if let Some(given) = given {
    let mut kind: Value<'js> = given.get("readableType")?;
    if kind.is_undefined() || kind.is_null() {
      kind = given.get("type")?;
    }
    if !kind.is_undefined() && !kind.is_null() {
      options.set("type", kind)?;
    }
  }
  let dead = is_destroyed(k, stream)? == Some(true);
  let writable = if !dead && is_writable(k, stream)? == Some(true) {
    writable_to_web(k, stream)?
  } else {
    let closed = construct(k, "WritableStream", &[])?;
    quietly(&call_on(&closed, "close", &[])?)?;
    closed.into_value()
  };
  let readable = if !dead && is_readable(k, stream)? == Some(true) {
    readable_to_web(k, stream, Some(&options))?
  } else {
    let closed = construct(k, "ReadableStream", &[options.into_value()])?;
    quietly(&call_on(&closed, "cancel", &[])?)?;
    closed.into_value()
  };
  let pair = Object::new(k.ctx.clone())?;
  pair.set("readable", readable)?;
  pair.set("writable", writable)?;
  Ok(pair.into_value())
}

fn options_of<'js>(call: &Call<'_, 'js>) -> Result<Option<Object<'js>>> {
  check::options(call.ctx(), &call.arg(1), "options")
}

pub(super) fn define(exports: &Object<'_>) -> Result<()> {
  let class = |name: &str| exports.get::<_, Object<'_>>(name);
  methods(
    &class("Readable")?,
    true,
    &[
      ("fromWeb", 2, |call| {
        let options = options_of(&call)?;
        with!(
          call,
          k,
          readable_from(k, call.arg_ref(0), options.as_ref()).map(|made| call.give(made))
        )
      }),
      ("toWeb", 2, |call| {
        let options = options_of(&call)?;
        with!(call, k, readable_to_web(k, call.arg_ref(0), options.as_ref()))
      }),
    ],
  )?;
  methods(
    &class("Writable")?,
    true,
    &[
      ("fromWeb", 2, |call| {
        let options = options_of(&call)?;
        with!(
          call,
          k,
          writable_from(k, call.arg_ref(0), options.as_ref()).map(|made| call.give(made))
        )
      }),
      ("toWeb", 1, |call| with!(call, k, writable_to_web(k, call.arg_ref(0)))),
    ],
  )?;
  methods(
    &class("Duplex")?,
    true,
    &[
      ("fromWeb", 2, |call| {
        let options = options_of(&call)?;
        with!(
          call,
          k,
          duplex_from(k, call.arg_ref(0), options.as_ref()).map(|made| call.give(made))
        )
      }),
      ("toWeb", 2, |call| {
        let options = options_of(&call)?;
        with!(call, k, duplex_to_web(k, call.arg_ref(0), options.as_ref()))
      }),
    ],
  )
}
