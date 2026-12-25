//! Node's `internal/streams/pipeline`.

use rquickjs::function::Constructor;
use rquickjs::{Ctx, Object, Result, Value};

use super::destroy::{destroyer, stream_destroyed};
use super::finished::{Sides, eos};
use super::utils::{
  is_iterable, is_node, is_readable, is_readable_finished, is_readable_node, is_readable_web, is_transform_web, is_web,
  look,
};
use super::{K, Rec, compose, duplex, iterate, with, within};
use crate::events::event_target::follow_abort;
use crate::node::{check, coded};
use crate::utils::iterate::Iterated;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, apply, caught, native, native_raw};
use crate::utils::raw::{Own, Ref};
use crate::utils::routine::{self, settle};

const CALLBACK: usize = 0;
const ERROR: usize = 1;
const VALUE: usize = 2;
const CONTROLLER: usize = 3;
/// What ends each stream, and what stops waiting for the last of them.
const DESTROYS: usize = 4;
const CLEANUPS: usize = 5;
const SIGNAL: usize = 6;
const ABORT: usize = 7;

const TOLD: u32 = 1;

fn append(list: Ref<'_, '_>, one: Own<'_>) -> Result<()> {
  list.put(list.len()?, one)
}

/// Something is done, or has failed. The last one to be done ends it all.
fn finish(k: K<'_, '_>, record: &Rec<'_>, error: Ref<'_, '_>, last: bool) -> Result<()> {
  let known = record.slot(ERROR).get(k.engine());
  if error.is_true() {
    let weak = !known.by_ref().is_true() || {
      let (known, n) = (known.by_ref(), &k.s.n);
      known.is_object()
        && (is_text(k, known.get(n.code.id())?.by_ref(), "ERR_STREAM_PREMATURE_CLOSE")?
          || is_text(k, known.get(n.name.id())?.by_ref(), "AbortError")?)
    };
    if weak {
      record.slot(ERROR).put(error.to_own());
    }
  }
  let error = record.slot(ERROR).get(k.engine());
  let error = error.by_ref();
  if !error.is_true() && !last {
    return Ok(());
  }
  let destroys = record.slot(DESTROYS).get(k.engine());
  record.slot(DESTROYS).put(k.engine().list(&[])?);
  for at in 0..destroys.by_ref().len()? {
    k.call(destroys.by_ref().at(at)?.by_ref(), &[error])?;
  }
  let signal = record.slot(SIGNAL).take(k.engine());
  if signal.by_ref().is_object() {
    let abort = record.slot(ABORT).get(k.engine()).into_value(k.ctx);
    follow_abort(&signal.into_value(k.ctx).get()?, &abort, false)?;
  }
  let controller = record.slot(CONTROLLER).get(k.engine());
  controller.by_ref().invoke(k.s.n.abort.id(), &[])?;
  if last && !record.mark_once(TOLD) {
    if !error.is_true() {
      let cleanups = record.slot(CLEANUPS).get(k.engine());
      for at in 0..cleanups.by_ref().len()? {
        k.call(cleanups.by_ref().at(at)?.by_ref(), &[])?;
      }
    }
    let (callback, value) = (
      record.slot(CALLBACK).get(k.engine()),
      record.slot(VALUE).get(k.engine()),
    );
    k.tick_call(callback.by_ref(), &[error, value.by_ref()])?;
  }
  Ok(())
}

fn is_text(k: K<'_, '_>, value: Ref<'_, '_>, text: &str) -> Result<bool> {
  Ok(value.is_string() && crate::node::render::text_of(&value.to_value(k.ctx))? == text)
}

/// One of those that were counted is done.
fn finish_one(k: K<'_, '_>, record: &Rec<'_>, error: Ref<'_, '_>) -> Result<()> {
  let last = record.add(-1) == 0;
  finish(k, record, error, last)
}

/// Have a stream destroyed if the rest of the pipeline fails.
fn guard(k: K<'_, '_>, record: &Rec<'_>, stream: Ref<'_, '_>, reading: bool, writing: bool, last: bool) -> Result<()> {
  const OVER: u32 = 1;
  let guard = k.record(1)?;
  guard.slot(0).put(stream.to_own());
  let closed = k.over(&guard, 0, |call| {
    with!(call, k, k.recorded(&call)?.mark(OVER, true));
    call.undefined()
  })?;
  k.on(stream, &k.s.n.close, closed.by_ref())?;
  let done = k.over(&guard, 1, |call| {
    with!(call, k, k.recorded(&call)?.mark(OVER, !call.arg_ref(0).is_true()));
    call.undefined()
  })?;
  let sides = Sides {
    readable: Some(reading),
    writable: Some(writing),
  };
  let cleanup = eos(k, stream, Some(sides), done.by_ref())?;
  let destroy = k.over(&guard, 1, |call| {
    with!(call, k, {
      let guard = k.recorded(&call)?;
      if !guard.mark_once(OVER) {
        let stream = guard.slot(0).get(k.engine());
        let error = if call.arg_ref(0).is_true() {
          k.here(call.arg_ref(0)).to_own()
        } else {
          stream_destroyed(k, "pipe")?
        };
        destroyer(k, stream.by_ref(), error.by_ref())?;
      }
    });
    call.undefined()
  })?;
  append(record.slot(DESTROYS).get(k.engine()).by_ref(), destroy)?;
  if last {
    append(record.slot(CLEANUPS).get(k.engine()).by_ref(), cleanup)?;
  }
  Ok(())
}

/// An error a stream tells of ends the pipeline, unless it only says that the
/// stream was ended.
fn watch(k: K<'_, '_>, record: &Rec<'_>, stream: Ref<'_, '_>, last: bool) -> Result<()> {
  let on_error = k.over(record, 1, |call| {
    with!(call, k, {
      let error = k.here(call.arg_ref(0));
      let n = &k.s.n;
      if error.is_true()
        && !(error.is_object()
          && (is_text(k, error.get(n.name.id())?.by_ref(), "AbortError")?
            || is_text(k, error.get(n.code.id())?.by_ref(), "ERR_STREAM_PREMATURE_CLOSE")?))
      {
        finish(k, &k.recorded(&call)?, error, false)?;
      }
    });
    call.undefined()
  })?;
  k.on(stream, &k.s.n.error, on_error.by_ref())?;
  if last && is_readable(k, stream)? == Some(true) {
    let stop = native_raw(k.engine(), c"", 0, &[stream, on_error.by_ref()], |call| {
      with!(call, k, k.off(call.held_ref(0), &k.s.n.error, call.held_ref(1))?);
      call.undefined()
    })?;
    append(record.slot(CLEANUPS).get(k.engine()).by_ref(), stop)?;
  }
  Ok(())
}

fn invalid_return(k: K<'_, '_>, expected: &str, name: &str, value: Ref<'_, '_>) -> rquickjs::Error {
  let message = format!(
    "Expected {expected} to be returned from the \"{name}\" function but got {}.",
    crate::node::path::received(k.ctx, &value.to_value(k.ctx))
  );
  coded(k.ctx, "TypeError", "ERR_INVALID_RETURN_VALUE", &message)
}

pub(super) struct Options<'js> {
  pub signal: Option<Object<'js>>,
  pub end: bool,
}

/// Something that can be iterated, for a function to be given.
fn iterable<'a>(k: K<'a, '_>, value: Ref<'_, '_>) -> Result<Own<'a>> {
  if is_iterable(k, value, false)? {
    return Ok(k.here(value).to_own());
  }
  if is_readable_node(k, value, false)? {
    return iterate::iterator(k, value, None);
  }
  Err(check::invalid_type(
    k.ctx,
    "val",
    "an instance of Readable, Iterable, or AsyncIterable",
    &value.to_value(k.ctx),
  ))
}

/// The readable side of a transform of the web's, or the stream itself.
fn readable_of<'a>(k: K<'a, '_>, stream: Ref<'_, '_>) -> Result<Own<'a>> {
  let readable = look(k, stream).get(k.s.n.readable.id())?;
  Ok(if readable.by_ref().is_object() {
    readable
  } else {
    k.here(stream).to_own()
  })
}

/// Connect streams, functions and iterables. `callback` hears of the end once.
pub(super) fn pipeline<'a, 'js>(
  k: K<'a, 'js>,
  streams: Vec<Value<'js>>,
  callback: Ref<'_, '_>,
  options: &Options<'js>,
) -> Result<Own<'a>> {
  let mut streams = streams;
  if let [only] = streams.as_slice()
    && let Some(list) = only.as_array()
  {
    streams = list.iter().collect::<Result<_>>()?;
  }
  if streams.len() < 2 {
    return Err(check::missing(k.ctx, &["streams"]));
  }
  let engine = k.engine();
  let record = k.record(8)?;
  record.slot(CALLBACK).put(k.here(callback).to_own());
  record.slot(DESTROYS).put(engine.list(&[])?);
  record.slot(CLEANUPS).put(engine.list(&[])?);
  let controller: Constructor<'js> = k.ctx.globals().get("AbortController")?;
  let controller: Object<'js> = controller.construct(())?;
  let signal: Value<'js> = controller.read("signal")?;
  record
    .slot(CONTROLLER)
    .put(Own::from_value(controller.into_value(), engine));
  let given = Object::new(k.ctx.clone())?;
  given.write("signal", signal)?;
  let given = Own::from_value(given.into_value(), engine);

  let abort = k.over(&record, 0, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let signal = record.slot(SIGNAL).get(k.engine());
      let signal = signal.by_ref().is_object().then_some(signal);
      let error = k.abort_error(signal.as_ref().map(Own::by_ref))?;
      finish(k, &record, error.by_ref(), false)?;
    });
    call.undefined()
  })?;
  let aborted = check::is_aborted(options.signal.as_ref())?;
  if let Some(signal) = &options.signal {
    record.slot(SIGNAL).put(Ref::of(signal.as_value()).to_own());
    if !aborted {
      follow_abort(signal, &abort.by_ref().to_value(k.ctx), true)?;
    }
    record.slot(ABORT).put(abort.by_ref().to_own());
  }

  let count = streams.len();
  let mut current = engine.undefined();
  for (at, stream) in streams.iter().enumerate() {
    let stream = Ref::of(stream);
    let (reading, writing, last) = (at + 1 < count, at > 0, at + 1 == count);
    let end = reading || options.end;
    let node = is_node(k, stream)?;
    if node {
      if let Some(next) = streams.get(at + 1) {
        let next = look(k, Ref::of(next));
        if next.is(k.s.n.closed.id())? || next.is(k.s.n.destroyed.id())? {
          return Err(coded(
            k.ctx,
            "Error",
            "ERR_STREAM_UNABLE_TO_PIPE",
            "Cannot pipe to a closed or destroyed stream",
          ));
        }
      }
      if end {
        let last = last && is_readable(k, stream)? == Some(true);
        guard(k, &record, stream, reading, writing, last)?;
      }
      watch(k, &record, stream, last)?;
    }
    if at == 0 {
      current = first(k, stream, given.by_ref())?;
    } else if stream.is_function() {
      current = through(k, &record, stream, current, given.by_ref(), at, reading, end)?;
      if !reading {
        guard(k, &record, current.by_ref(), false, true, true)?;
      }
    } else if node {
      into_node(k, &record, current.by_ref(), stream, end, last)?;
      current = k.here(stream).to_own();
    } else if is_web(k, stream)? {
      record.add(1);
      let from = if is_readable_node(k, current.by_ref(), false)? {
        iterable(k, current.by_ref())?
      } else if is_readable_web(k, current.by_ref())? || is_iterable(k, current.by_ref(), false)? {
        current
      } else if is_transform_web(k, current.by_ref())? {
        readable_of(k, current.by_ref())?
      } else {
        return Err(not_readable(k, current.by_ref()));
      };
      pump_to_web(k, &record, from.by_ref(), stream, end)?;
      current = k.here(stream).to_own();
    } else {
      current = compose::duplexify(k, stream, "body")?;
    }
  }
  if aborted {
    k.tick_call(abort.by_ref(), &[])?;
  }
  Ok(current)
}

fn not_readable(k: K<'_, '_>, value: Ref<'_, '_>) -> rquickjs::Error {
  check::invalid_type(
    k.ctx,
    "val",
    "an instance of Readable, Iterable, AsyncIterable, ReadableStream, or TransformStream",
    &value.to_value(k.ctx),
  )
}

fn first<'a>(k: K<'a, '_>, stream: Ref<'_, '_>, given: Ref<'_, '_>) -> Result<Own<'a>> {
  if stream.is_function() {
    let made = k.call(stream, &[given])?;
    if !is_iterable(k, made.by_ref(), false)? {
      return Err(invalid_return(
        k,
        "Iterable, AsyncIterable or Stream",
        "source",
        made.by_ref(),
      ));
    }
    return Ok(made);
  }
  if is_iterable(k, stream, false)? || is_readable_node(k, stream, false)? || is_transform_web(k, stream)? {
    return Ok(k.here(stream).to_own());
  }
  compose::duplexify(k, stream, "body")
}

/// Pass what came so far through a function of the script's.
#[allow(clippy::too_many_arguments)] // The loop's own variables, in one place.
fn through<'a>(
  k: K<'a, '_>,
  record: &Rec<'_>,
  function: Ref<'_, '_>,
  from: Own<'a>,
  given: Ref<'_, '_>,
  at: usize,
  reading: bool,
  end: bool,
) -> Result<Own<'a>> {
  let from = if is_transform_web(k, from.by_ref())? {
    readable_of(k, from.by_ref())?
  } else {
    from
  };
  let from = iterable(k, from.by_ref())?;
  let made = k.call(function, &[from.by_ref(), given])?;
  let made_ref = made.by_ref();
  if reading {
    if !is_iterable(k, made_ref, true)? {
      let name = format!("transform[{}]", at - 1);
      return Err(invalid_return(k, "AsyncIterable", &name, made_ref));
    }
    return Ok(made);
  }
  // The last one: what it comes to is what the pipeline comes to.
  let options = Object::new(k.ctx.clone())?;
  options.write("objectMode", true)?;
  let pass = Own::from_value(duplex::pass_through(k, Some(&options))?.into_value(), k.engine());
  if made_ref.is_object() && look(k, made_ref).can(k.s.n.then.id())? {
    record.add(1);
    let ends = k.engine().bool(end);
    let held = [record.object(), pass.by_ref(), ends.by_ref()];
    let kept = native_raw(k.engine(), c"", 1, &held, |call| {
      with!(call, k, {
        let (record, pass, value) = (k.recorded(&call)?, k.here(call.held_ref(1)), call.arg_ref(0));
        record.slot(VALUE).put(value.to_own());
        if !value.is_nullish() {
          pass.invoke(k.s.n.write.id(), &[value])?;
        }
        if call.held_ref(2).is_true() {
          pass.invoke(k.s.n.end.id(), &[])?;
        }
        finish_later(k, &record, None)?;
      });
      call.undefined()
    })?;
    let broken = native_raw(k.engine(), c"", 1, &held, |call| {
      with!(call, k, {
        k.here(call.held_ref(1))
          .invoke(k.s.n.destroy.id(), &[call.arg_ref(0)])?;
        finish_later(k, &k.recorded(&call)?, Some(call.arg_ref(0)))?;
      });
      call.undefined()
    })?;
    made_ref.invoke(k.s.n.then.id(), &[kept.by_ref(), broken.by_ref()])?;
  } else if is_iterable(k, made_ref, true)? {
    record.add(1);
    pump_to_node(k, record, made_ref, pass.by_ref(), end)?;
  } else if is_readable_web(k, made_ref)? || is_transform_web(k, made_ref)? {
    record.add(1);
    pump_to_node(k, record, readable_of(k, made_ref)?.by_ref(), pass.by_ref(), end)?;
  } else {
    return Err(invalid_return(k, "AsyncIterable or Promise", "destination", made_ref));
  }
  Ok(pass)
}

fn finish_later(k: K<'_, '_>, record: &Rec<'_>, error: Option<Ref<'_, '_>>) -> Result<()> {
  let nothing = k.engine().undefined();
  let error = error.map_or_else(|| nothing.by_ref(), |error| k.here(error));
  k.tick(
    |ctx, args| {
      within!(ctx, k, {
        if let Some(record) = k.s.records.of(args[0].to_own()) {
          finish_one(k, &record, args[1])?;
        }
        Ok(())
      })
    },
    &[record.object(), error],
  )
}

fn into_node(
  k: K<'_, '_>,
  record: &Rec<'_>,
  from: Ref<'_, '_>,
  stream: Ref<'_, '_>,
  end: bool,
  last: bool,
) -> Result<()> {
  if is_readable_node(k, from, false)? {
    record.add(2);
    let cleanup = pipe(k, record, from, stream, end)?;
    if last && is_readable(k, stream)? == Some(true) {
      append(record.slot(CLEANUPS).get(k.engine()).by_ref(), cleanup)?;
    }
    return Ok(());
  }
  let from = if is_transform_web(k, from)? || is_readable_web(k, from)? {
    readable_of(k, from)?
  } else if is_iterable(k, from, false)? {
    k.here(from).to_own()
  } else {
    return Err(not_readable(k, from));
  };
  record.add(1);
  pump_to_node(k, record, from.by_ref(), stream, end)
}

/// `source.pipe(dest)`, with each side counted.
fn pipe<'a>(k: K<'a, '_>, record: &Rec<'_>, source: Ref<'_, '_>, dest: Ref<'_, '_>, end: bool) -> Result<Own<'a>> {
  const ENDED: u32 = 1;
  let n = &k.s.n;
  let own = k.record(2)?;
  own.slot(0).put(dest.to_own());
  own.slot(1).put(record.object().to_own());
  let closed = k.over(&own, 0, |call| {
    with!(call, k, {
      let own = k.recorded(&call)?;
      if !own.has(ENDED)
        && let Some(record) = k.s.records.of(own.slot(1).get(k.engine()))
      {
        let error = k.error("Error", "ERR_STREAM_PREMATURE_CLOSE", "Premature close")?;
        finish(k, &record, error.by_ref(), false)?;
      }
    });
    call.undefined()
  })?;
  k.on(dest, &n.close, closed.by_ref())?;
  let options = Object::new(k.ctx.clone())?;
  options.write("end", false)?;
  k.here(source)
    .invoke(n.pipe.id(), &[dest, Ref::of(options.as_value())])?;
  if end {
    let ended = k.over(&own, 0, |call| {
      with!(call, k, {
        let own = k.recorded(&call)?;
        own.mark(ENDED, true);
        own.slot(0).get(k.engine()).by_ref().invoke(k.s.n.end.id(), &[])?;
      });
      call.undefined()
    })?;
    if is_readable_finished(k, source, false)? == Some(true) {
      k.tick_call(ended.by_ref(), &[])?;
    } else {
      k.once(source, &n.end, ended.by_ref())?;
    }
  } else {
    finish_one(k, record, k.engine().undefined().by_ref())?;
  }
  let one = k.over(record, 1, |call| {
    with!(call, k, finish_one(k, &k.recorded(&call)?, call.arg_ref(0))?);
    call.undefined()
  })?;
  let read = native_raw(k.engine(), c"", 1, &[record.object(), source, one.by_ref()], |call| {
    with!(call, k, {
      let (source, error, n) = (k.here(call.held_ref(1)), k.here(call.arg_ref(0)), &k.s.n);
      let state = source.get(n.r.id())?;
      let state = look(k, state.by_ref());
      if error.is_object()
        && is_text(k, error.get(n.code.id())?.by_ref(), "ERR_STREAM_PREMATURE_CLOSE")?
        && state.is(n.ended.id())?
        && !state.is(n.errored.id())?
        && !state.is(n.error_emitted.id())?
      {
        // It closed with all of it read, and will still say so.
        k.once(source, &n.end, call.held_ref(2))?;
        k.once(source, &n.error, call.held_ref(2))?;
      } else {
        finish_one(k, &k.recorded(&call)?, error)?;
      }
    });
    call.undefined()
  })?;
  let reading = Sides {
    readable: Some(true),
    writable: Some(false),
  };
  eos(k, source, Some(reading), read.by_ref())?;
  let writing = Sides {
    readable: Some(false),
    writable: Some(true),
  };
  eos(k, dest, Some(writing), one.by_ref())
}

/// A function that tells the pipeline one of its parts is done.
fn teller<'js>(k: K<'_, 'js>, record: &Rec<'_>) -> Result<Value<'js>> {
  let tell = k.over(record, 1, |call| {
    with!(call, k, finish_one(k, &k.recorded(&call)?, call.arg_ref(0))?);
    call.undefined()
  })?;
  Ok(tell.into_value(k.ctx))
}

const RESOLVE: usize = 0;
const REJECT: usize = 1;
const FAILED: usize = 2;

/// Write all that can be iterated to a stream of ours.
fn pump_to_node(k: K<'_, '_>, record: &Rec<'_>, from: Ref<'_, '_>, stream: Ref<'_, '_>, end: bool) -> Result<()> {
  let n = &k.s.n;
  // Told by `drain`, and by the end of the stream, which may be a failure.
  let gate = k.record(3)?;
  let open = k.over(&gate, 1, |call| {
    with!(call, k, {
      let gate = k.recorded(&call)?;
      if call.arg_ref(0).is_true() {
        gate.slot(FAILED).put(call.arg_ref(0).to_own());
      }
      let (resolve, reject) = (gate.slot(RESOLVE).take(k.engine()), gate.slot(REJECT).take(k.engine()));
      if resolve.by_ref().is_function() {
        let failed = gate.slot(FAILED).get(k.engine());
        if failed.by_ref().is_true() {
          k.call(reject.by_ref(), &[failed.by_ref()])?;
        } else {
          k.call(resolve.by_ref(), &[])?;
        }
      }
    });
    call.undefined()
  })?;
  k.on(stream, &n.drain, open.by_ref())?;
  let writing = Sides {
    readable: Some(false),
    writable: None,
  };
  let stop = eos(k, stream, Some(writing), open.by_ref())?.into_value(k.ctx);
  let tell = teller(k, record)?;
  let gate = gate.object().to_value(k.ctx);
  let (ctx, from, stream) = (k.ctx.clone(), from.to_value(k.ctx), stream.to_value(k.ctx));
  let open = open.into_value(k.ctx);
  routine::start(k.ctx, async move {
    let done = write_all(&ctx, &from, &stream, &gate, end).await;
    let told = (|| {
      let nothing = Value::new_undefined(ctx.clone());
      let streams = super::streams(&ctx)?;
      let k = K { ctx: &ctx, s: &streams };
      match done {
        Ok(()) => apply(&tell, &nothing, &[])?,
        Err(error) => {
          let error = caught(&ctx, error)?;
          let failed = match k.s.records.of(Ref::of(&gate).to_own()) {
            Some(gate) => gate.slot(FAILED).get(k.engine()),
            None => k.engine().undefined(),
          };
          let error = k.both_errors(failed.by_ref(), Ref::of(&error))?;
          apply(&tell, &nothing, &[error.into_value(&ctx)])?
        },
      };
      apply(&stop, &nothing, &[])?;
      k.off(Ref::of(&stream), &k.s.n.drain, Ref::of(&open))
    })();
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
  Ok(())
}

/// Wait at the gate.
async fn wait<'js>(ctx: &Ctx<'js>, gate: &Value<'js>) -> Result<()> {
  let promise = {
    let streams = super::streams(ctx)?;
    let k = K { ctx, s: &streams };
    let Some(gate) = k.s.records.of(Ref::of(gate).to_own()) else {
      return Ok(());
    };
    let failed = gate.slot(FAILED).get(k.engine());
    if failed.by_ref().is_true() {
      return Err(k.throw(failed));
    }
    let (promise, resolve, reject) = k.engine().promise()?;
    gate.slot(RESOLVE).put(resolve);
    gate.slot(REJECT).put(reject);
    promise.into_value(ctx)
  };
  settle(promise).await.map(|_| ())
}

async fn write_all<'js>(
  ctx: &Ctx<'js>,
  from: &Value<'js>,
  stream: &Value<'js>,
  gate: &Value<'js>,
  end: bool,
) -> Result<()> {
  let Some(target) = stream.as_object() else {
    return Ok(());
  };
  if check::truthy(&target.read("writableNeedDrain")?)? {
    wait(ctx, gate).await?;
  }
  let mut chunks = Iterated::of(ctx, from)?;
  while let Some(chunk) = chunks.next().await? {
    let more = apply(&target.read("write")?, stream, &[chunk])?;
    if !check::truthy(&more)? {
      wait(ctx, gate).await?;
    }
  }
  if end {
    apply(&target.read("end")?, stream, &[])?;
    wait(ctx, gate).await?;
  }
  Ok(())
}

/// Write all of it to a stream of the web's.
fn pump_to_web<'js>(k: K<'_, 'js>, record: &Rec<'_>, from: Ref<'_, '_>, stream: Ref<'_, '_>, end: bool) -> Result<()> {
  let writable = if is_transform_web(k, stream)? {
    look(k, stream).get(k.s.n.writable.id())?
  } else {
    k.here(stream).to_own()
  };
  let writer: Object<'js> = writable
    .by_ref()
    .invoke(k.s.n.get_writer.id(), &[])?
    .into_value(k.ctx)
    .get()?;
  let tell = teller(k, record)?;
  let (ctx, from) = (k.ctx.clone(), from.to_value(k.ctx));
  routine::start(k.ctx, async move {
    let ask = |name: &str, args: &[Value<'js>]| apply(&writer.get(name)?, writer.as_value(), args);
    let write = async || -> Result<()> {
      let mut chunks = Iterated::of(&ctx, &from)?;
      while let Some(chunk) = chunks.next().await? {
        settle(writer.read("ready")?).await?;
        quietly(&ask("write", &[chunk])?)?;
      }
      settle(writer.read("ready")?).await?;
      if end {
        settle(ask("close", &[])?).await?;
      }
      Ok(())
    };
    let mut done = write().await;
    if let Err(error) = done {
      done = match caught(&ctx, error) {
        Ok(error) => {
          let aborted = match ask("abort", std::slice::from_ref(&error)) {
            Ok(promise) => settle(promise).await,
            Err(error) => Err(error),
          };
          match aborted {
            Ok(_) => Err(ctx.throw(error)),
            Err(other) => Err(other),
          }
        },
        Err(error) => Err(error),
      };
    }
    let nothing = Value::new_undefined(ctx.clone());
    let told = match done {
      Ok(()) => apply(&tell, &nothing, &[]),
      Err(error) => caught(&ctx, error).and_then(|error| apply(&tell, &nothing, &[error])),
    };
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
  Ok(())
}

/// Let a promise fail with nobody told: it is told of elsewhere.
pub(super) fn quietly(promise: &Value<'_>) -> Result<()> {
  let promise = Ref::of(promise);
  if promise.is_promise() {
    let nothing = promise.engine().undefined();
    let ignore = native_raw(promise.engine(), c"", 0, &[], |call| call.undefined())?;
    promise.then(nothing.by_ref(), ignore.by_ref())?;
  }
  Ok(())
}

/// A callback that hears only the first time.
fn hears_once<'a>(k: K<'a, '_>, callback: Ref<'_, '_>) -> Result<Own<'a>> {
  let record = k.record(1)?;
  record.slot(0).put(k.here(callback).to_own());
  k.over(&record, 2, |call| {
    with!(call, k, {
      let callback = k.recorded(&call)?.slot(0).take(k.engine());
      if callback.by_ref().is_function() {
        call.pass_on(callback.by_ref(), call.this_ref(), 0)?;
      }
    });
    call.undefined()
  })
}

fn later<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  with!(call, k, {
    let (promise, resolve, reject) = k.engine().promise()?;
    let done = (|| {
      let mut streams = call.args(0);
      let mut options = Options {
        signal: None,
        end: true,
      };
      if let Some(last) = streams.last()
        && last.is_object()
        && !last.is_function()
        && !last.is_array()
        && !is_node(k, Ref::of(last))?
        && !is_iterable(k, Ref::of(last), false)?
        && !is_web(k, Ref::of(last))?
        && let Some(given) = streams.pop().and_then(Value::into_object)
      {
        options.signal = check::abort_signal(k.ctx, &given.read("signal")?, "options.signal")?;
        options.end = given.read::<Value<'js>>("end")?.as_bool() != Some(false);
      }
      let last = match streams.as_slice() {
        [only] if only.is_array() => match only.as_array() {
          Some(list) if !list.is_empty() => Some(list.get::<Value<'js>>(list.len() - 1)?),
          _ => None,
        },
        all => all.last().cloned(),
      };
      let callback = native_raw(k.engine(), c"", 2, &[resolve.by_ref(), reject.by_ref()], |call| {
        with!(call, k, {
          if call.arg_ref(0).is_true() {
            k.call(call.held_ref(1), &[call.arg_ref(0)])?;
          } else {
            k.call(call.held_ref(0), &[call.arg_ref(1)])?;
          }
        });
        call.undefined()
      })?;
      let stream = pipeline(k, streams, callback.by_ref(), &options)?;
      // What a function made of it is there for nobody to read.
      if last.is_some_and(|last| last.is_function()) && look(k, stream.by_ref()).is(k.s.n.readable.id())? {
        stream.by_ref().invoke(k.s.n.resume.id(), &[])?;
      }
      Ok(())
    })();
    if let Err(error) = done {
      let error = k.caught(error)?;
      k.call(reject.by_ref(), &[error.by_ref()])?;
    }
    Ok(call.give(promise))
  })
}

/// `pipeline(...streams, callback)`
pub(super) fn with_callback<'a, 'js>(
  k: K<'a, 'js>,
  streams: Vec<Value<'js>>,
  callback: Ref<'_, '_>,
) -> Result<Own<'a>> {
  let callback = hears_once(k, callback)?;
  let options = Options {
    signal: None,
    end: true,
  };
  pipeline(k, streams, callback.by_ref(), &options)
}

pub(super) fn define<'js>(exports: &Object<'js>, promises: &Object<'js>) -> Result<()> {
  let ctx = exports.ctx();
  let make = native(ctx, "pipeline", 0, &[], |call| {
    with!(call, k, {
      let mut streams = call.args(0);
      let callback = streams.pop().unwrap_or(call.undefined()?);
      check::function(k.ctx, &callback, "streams[stream.length - 1]")?;
      Ok(call.give(with_callback(k, streams, Ref::of(&callback))?))
    })
  })?;
  let later = native(ctx, "pipeline", 0, &[], later)?;
  let symbol: rquickjs::Function<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get("for")?;
  make.set(
    symbol.call::<_, Value<'js>>(("nodejs.util.promisify.custom",))?,
    later.clone(),
  )?;
  promises.set("pipeline", later)?;
  exports.write("pipeline", make)
}
