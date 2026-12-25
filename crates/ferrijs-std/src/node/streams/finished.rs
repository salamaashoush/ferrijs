//! Node's `internal/streams/end-of-stream`: `finished`.

use rquickjs::{Object, Result, Value};

use super::utils::{
  errored, is_closed, is_node, is_readable, is_readable_finished, is_readable_node, is_readable_web, is_writable,
  is_writable_finished, is_writable_node, is_writable_web, look, will_emit_close,
};
use super::{K, Rec, with, within};
use crate::events::event_target::follow_abort;
use crate::node::check;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Native, native, native_raw};
use crate::utils::raw::{Name, Own, Ref};

/// What is waited for.
#[derive(Clone, Copy, Default)]
pub(super) struct Sides {
  /// Which sides, or as the stream has them.
  pub readable: Option<bool>,
  pub writable: Option<bool>,
}

struct Options<'js> {
  sides: Sides,
  errors: bool,
  signal: Option<Object<'js>>,
}

const STREAM: usize = 0;
const CALLBACK: usize = 1;
const SIGNAL: usize = 2;
const ABORT: usize = 3;
const ON_FINISH: usize = 4;
const ON_END: usize = 5;
const ON_ERROR: usize = 6;
const ON_CLOSE: usize = 7;
const ON_REQUEST: usize = 8;
const ON_LEGACY: usize = 9;
const ON_ABORTED: usize = 10;

const READABLE: u32 = 1;
const WRITABLE: u32 = 1 << 1;
const READABLE_DONE: u32 = 1 << 2;
const WRITABLE_DONE: u32 = 1 << 3;
const WILL_CLOSE: u32 = 1 << 4;
const TOLD: u32 = 1 << 5;

/// Call back once the stream is over, however that comes about. Answers what
/// stops waiting.
pub(super) fn eos<'a>(
  k: K<'a, '_>,
  stream: Ref<'_, '_>,
  sides: Option<Sides>,
  callback: Ref<'_, '_>,
) -> Result<Own<'a>> {
  let options = Options {
    sides: sides.unwrap_or_default(),
    errors: true,
    signal: None,
  };
  wait(k, stream, &options, callback)
}

fn is_request(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  Ok(of.is(n.set_header.id())? && of.can(n.abort.id())?)
}

/// Why it closed, if that was not because it was over.
fn why_closed<'a>(k: K<'a, '_>, stream: Ref<'_, '_>, record: &Rec<'_>) -> Result<Option<Own<'a>>> {
  let error = errored(k, stream)?;
  if error.by_ref().is_true() && !error.by_ref().is_bool() {
    return Ok(Some(error));
  }
  let early = (record.has(READABLE)
    && !record.has(READABLE_DONE)
    && is_readable_node(k, stream, true)?
    && is_readable_finished(k, stream, true)? != Some(true))
    || (record.has(WRITABLE) && !record.has(WRITABLE_DONE) && is_writable_finished(k, stream, true)? != Some(true));
  if early {
    return k
      .error("Error", "ERR_STREAM_PREMATURE_CLOSE", "Premature close")
      .map(Some);
  }
  Ok(None)
}

/// Whether `end` is still to come: all is read, and nobody was told.
fn is_end_pending(k: K<'_, '_>, stream: Ref<'_, '_>, record: &Rec<'_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  if of.is(n.destroyed.id())? || !record.has(READABLE) || record.has(READABLE_DONE) {
    return Ok(false);
  }
  let state = of.get(n.r.id())?;
  let state = look(k, state.by_ref());
  Ok(
    state.flag(n.ended.id())? == Some(true)
      && !state.is(n.errored.id())?
      && (!record.has(WRITABLE) || record.has(WRITABLE_DONE)),
  )
}

fn wait<'a, 'js>(k: K<'a, 'js>, stream: Ref<'_, '_>, options: &Options<'js>, callback: Ref<'_, '_>) -> Result<Own<'a>> {
  let stream = k.here(stream);
  if is_readable_web(k, stream)? || is_writable_web(k, stream)? {
    return super::web::when_closed(k, stream, options.signal.as_ref(), callback);
  }
  if !is_node(k, stream)? {
    return Err(check::invalid_type(
      k.ctx,
      "stream",
      "an instance of ReadableStream, WritableStream, or Stream",
      &stream.to_value(k.ctx),
    ));
  }
  let (n, of) = (&k.s.n, look(k, stream));
  let (is_r, is_w) = (is_readable_node(k, stream, false)?, is_writable_node(k, stream)?);
  let (readable, writable) = (
    options.sides.readable.unwrap_or(is_r),
    options.sides.writable.unwrap_or(is_w),
  );
  let will_close = will_emit_close(k, stream)? && is_r == readable && is_w == writable;
  let record = k.record(11)?;
  record.slot(STREAM).put(stream.to_own());
  record.slot(CALLBACK).put(within_context(k, callback)?);
  record.mark(READABLE, readable);
  record.mark(WRITABLE, writable);
  record.mark(WILL_CLOSE, will_close);
  record.mark(READABLE_DONE, is_readable_finished(k, stream, true)? == Some(true));
  record.mark(WRITABLE_DONE, is_writable_finished(k, stream, true)? == Some(true));
  let (w, r) = (of.get(n.w.id())?, of.get(n.r.id())?);
  let (ws, rs) = (look(k, w.by_ref()), look(k, r.by_ref()));

  // Whether it is over already: `Some`, with the error if there was one.
  let over = if is_closed(k, stream)? == Some(true) {
    if is_end_pending(k, stream, &record)? {
      None
    } else {
      Some(why_closed(k, stream, &record)?)
    }
  } else {
    let own_error = || -> Result<Option<Own<'a>>> {
      let error = errored(k, stream)?;
      Ok((error.by_ref().is_true() && !error.by_ref().is_bool()).then_some(error))
    };
    let waits = ws.get(n.pendingcb.id())?;
    let told = ws.is(n.error_emitted.id())? || rs.is(n.error_emitted.id())?;
    let writable_over = !readable
      && (!will_close || is_readable(k, stream)? == Some(true))
      && (record.has(WRITABLE_DONE) || is_writable(k, stream)? == Some(false))
      && matches!(waits.by_ref().as_number(), None | Some(0.0));
    let readable_over = !writable
      && (!will_close || is_writable(k, stream)? == Some(true))
      && (record.has(READABLE_DONE) || is_readable(k, stream)? == Some(false));
    if told {
      if will_close { None } else { Some(own_error()?) }
    } else if writable_over || readable_over || (r.by_ref().is_true() && of.is(n.req.id())? && of.is(n.aborted.id())?) {
      Some(own_error()?)
    } else {
      None
    }
  };
  let mut over = over;
  if over.is_some() {
    if options.errors {
      let nop = native_raw(k.engine(), c"", 0, &[], |call| call.undefined())?;
      k.on(stream, &n.error, nop.by_ref())?;
      record.slot(ON_ERROR).put(nop);
    }
  } else if check::is_aborted(options.signal.as_ref())? {
    let signal = options.signal.as_ref().map(|signal| Ref::of(signal.as_value()));
    over = Some(Some(k.abort_error(signal)?));
  }
  if let Some(error) = over {
    let error = error.unwrap_or_else(|| k.engine().undefined());
    k.tick(
      |ctx, args| {
        within!(ctx, k, {
          if let Some(record) = k.s.records.of(args[0].to_own()) {
            tell(k, &record, (!args[1].is_undefined()).then_some(args[1]))?;
          }
          Ok(())
        })
      },
      &[record.object(), error.by_ref()],
    )?;
    return k.over(&record, 0, STOP);
  }
  let listen = |at: usize, names: &[&Name<'js>], body: Native| -> Result<()> {
    let listener = k.over(&record, 0, body)?;
    for name in names {
      k.on(stream, name, listener.by_ref())?;
    }
    record.slot(at).put(listener);
    Ok(())
  };
  let is_asked = is_request(k, stream)?;
  if is_asked {
    listen(ON_FINISH, &[&n.complete, &n.finish], FINISH)?;
  } else {
    listen(ON_FINISH, &[&n.finish], FINISH)?;
    if writable && !w.by_ref().is_true() {
      listen(ON_LEGACY, &[&n.end, &n.close], |call| {
        with!(call, k, {
          let record = k.recorded(&call)?;
          let stream = record.slot(STREAM).get(k.engine());
          if !look(k, stream.by_ref()).is(k.s.n.writable.id())? {
            finish(k, &record)?;
          }
        });
        call.undefined()
      })?;
    }
  }
  listen(ON_END, &[&n.end], |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      record.mark(READABLE_DONE, true);
      if !still_closes(k, &record, &k.s.n.writable, WRITABLE)? && (!record.has(WRITABLE) || record.has(WRITABLE_DONE)) {
        tell(k, &record, None)?;
      }
    });
    call.undefined()
  })?;
  if options.errors {
    listen(ON_ERROR, &[&n.error], |call| {
      with!(call, k, tell(k, &k.recorded(&call)?, Some(call.arg_ref(0)))?);
      call.undefined()
    })?;
  }
  if is_asked && !will_close {
    listen(ON_CLOSE, &[&n.abort, &n.close], CLOSE)?;
  } else {
    listen(ON_CLOSE, &[&n.close], CLOSE)?;
  }
  if is_asked {
    let request = of.get(n.req.id())?;
    if request.by_ref().is_true() {
      let finish = record.slot(ON_FINISH).get(k.engine());
      k.on(request.by_ref(), &n.finish, finish.by_ref())?;
    } else {
      listen(ON_REQUEST, &[&n.request], REQUEST)?;
    }
  }
  if !will_close && of.flag(n.aborted.id())?.is_some() {
    listen(ON_ABORTED, &[&n.aborted], |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let stream = record.slot(STREAM).get(k.engine());
        if !is_end_pending(k, stream.by_ref(), &record)? {
          closed(k, &record)?;
        }
      });
      call.undefined()
    })?;
  }
  if let Some(signal) = &options.signal {
    let abort = k.over(&record, 0, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let signal = record.slot(SIGNAL).get(k.engine());
        let error = k.abort_error(Some(signal.by_ref()))?;
        let callback = record.slot(CALLBACK).get(k.engine());
        stop(k, &record)?;
        let stream = record.slot(STREAM).get(k.engine());
        if !record.mark_once(TOLD) {
          callback.by_ref().call(stream.by_ref(), &[error.by_ref()])?;
        }
      });
      call.undefined()
    })?;
    follow_abort(signal, &abort.by_ref().to_value(k.ctx), true)?;
    record.slot(SIGNAL).put(Ref::of(signal.as_value()).to_own());
    record.slot(ABORT).put(abort);
  }
  k.over(&record, 0, STOP)
}

/// A callback that runs in the asynchronous context of now.
pub(super) fn within_context<'a>(k: K<'a, '_>, callback: Ref<'_, '_>) -> Result<Own<'a>> {
  let frame = crate::node::async_context::frame(k.ctx);
  if frame.is_undefined() {
    return Ok(k.here(callback).to_own());
  }
  native_raw(k.engine(), c"", 1, &[callback, Ref::of(&frame)], |call| {
    let answer = crate::node::async_context::within(call.ctx(), call.held(1), || {
      call.pass_on(call.held_ref(0), call.this_ref(), 0)
    })?;
    Ok(call.give(answer))
  })
}

const FINISH: Native = |call| {
  with!(call, k, finish(k, &k.recorded(&call)?)?);
  call.undefined()
};

const CLOSE: Native = |call| {
  with!(call, k, closed(k, &k.recorded(&call)?)?);
  call.undefined()
};

const REQUEST: Native = |call| {
  with!(call, k, {
    let record = k.recorded(&call)?;
    let stream = record.slot(STREAM).get(k.engine());
    let request = stream.by_ref().get(k.s.n.req.id())?;
    let finish = record.slot(ON_FINISH).get(k.engine());
    k.on(request.by_ref(), &k.s.n.finish, finish.by_ref())?;
  });
  call.undefined()
};

const STOP: Native = |call| {
  with!(call, k, stop(k, &k.recorded(&call)?)?);
  call.undefined()
};

fn finish(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  record.mark(WRITABLE_DONE, true);
  if !still_closes(k, record, &k.s.n.readable, READABLE)? && (!record.has(READABLE) || record.has(READABLE_DONE)) {
    tell(k, record, None)?;
  }
  Ok(())
}

/// Whether a `close` that says the same is still to come.
fn still_closes<'js>(k: K<'_, 'js>, record: &Rec<'_>, other: &Name<'js>, side: u32) -> Result<bool> {
  let stream = record.slot(STREAM).get(k.engine());
  let of = look(k, stream.by_ref());
  if of.is(k.s.n.destroyed.id())? {
    record.mark(WILL_CLOSE, false);
  }
  Ok(record.has(WILL_CLOSE) && (!of.is(other.id())? || record.has(side)))
}

fn closed(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  let stream = record.slot(STREAM).get(k.engine());
  let error = why_closed(k, stream.by_ref(), record)?;
  tell(k, record, error.as_ref().map(Own::by_ref))
}

fn tell(k: K<'_, '_>, record: &Rec<'_>, error: Option<Ref<'_, '_>>) -> Result<()> {
  if record.mark_once(TOLD) {
    return Ok(());
  }
  let signal = record.slot(SIGNAL).get(k.engine());
  if signal.by_ref().is_object() {
    let abort = record.slot(ABORT).get(k.engine()).into_value(k.ctx);
    follow_abort(&signal.into_value(k.ctx).get()?, &abort, false)?;
  }
  let (stream, callback) = (
    record.slot(STREAM).get(k.engine()),
    record.slot(CALLBACK).get(k.engine()),
  );
  let args: Vec<_> = error.into_iter().map(|error| k.here(error)).collect();
  callback.by_ref().call(stream.by_ref(), &args)?;
  Ok(())
}

fn stop(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  let n = &k.s.n;
  let stream = record.slot(STREAM).get(k.engine());
  let stream = stream.by_ref();
  let told = record.mark_once(TOLD);
  let off = |at: usize, names: &[&Name<'_>]| -> Result<()> {
    let listener = record.slot(at).take(k.engine());
    if listener.by_ref().is_function() {
      for name in names {
        stream.invoke(n.remove_listener.id(), &[Ref::of(name.value()), listener.by_ref()])?;
      }
      if at == ON_FINISH {
        let request = stream.get(n.req.id())?;
        if request.by_ref().is_true() {
          k.off(request.by_ref(), &n.finish, listener.by_ref())?;
        }
      }
    }
    Ok(())
  };
  off(ON_ABORTED, &[&n.aborted])?;
  off(ON_FINISH, &[&n.complete, &n.finish])?;
  off(ON_REQUEST, &[&n.request])?;
  off(ON_LEGACY, &[&n.end, &n.close])?;
  off(ON_END, &[&n.end])?;
  off(ON_ERROR, &[&n.error])?;
  off(ON_CLOSE, &[&n.abort, &n.close])?;
  let signal = record.slot(SIGNAL).get(k.engine());
  if !told && signal.by_ref().is_object() {
    let abort = record.slot(ABORT).get(k.engine()).into_value(k.ctx);
    follow_abort(&signal.into_value(k.ctx).get()?, &abort, false)?;
  }
  Ok(())
}

fn read_options<'js>(k: K<'_, 'js>, given: &Value<'js>) -> Result<Options<'js>> {
  let mut options = Options {
    sides: Sides::default(),
    errors: true,
    signal: None,
  };
  if given.is_undefined() || given.is_null() {
    return Ok(options);
  }
  let given = check::object(k.ctx, given, "options")?;
  let side = |name: &str| -> Result<Option<bool>> {
    let value: Value<'js> = given.get(name)?;
    if value.is_undefined() || value.is_null() {
      return Ok(None);
    }
    check::truthy(&value).map(Some)
  };
  options.sides = Sides {
    readable: side("readable")?,
    writable: side("writable")?,
  };
  options.errors = given.read::<Value<'js>>("error")?.as_bool() != Some(false);
  options.signal = check::abort_signal(k.ctx, &given.read("signal")?, "options.signal")?;
  Ok(options)
}

pub(super) fn define<'js>(exports: &Object<'js>, promises: &Object<'js>) -> Result<()> {
  let ctx = exports.ctx();
  let finished = native(ctx, "eos", 3, &[], |call| {
    with!(call, k, {
      let (mut options, mut callback) = (call.arg(1), call.arg(2));
      if call.count() == 2 {
        callback = std::mem::replace(&mut options, call.undefined()?);
      }
      let options = read_options(k, &options)?;
      check::function(k.ctx, &callback, "callback")?;
      Ok(call.give(wait(k, call.arg_ref(0), &options, Ref::of(&callback))?))
    })
  })?;
  let later = native(ctx, "finished", 2, &[], |call| {
    with!(call, k, {
      let given = call.arg(1);
      let mut cleans = false;
      if let Some(options) = given.as_object() {
        let cleanup: Value<'_> = options.read("cleanup")?;
        if check::truthy(&cleanup)? {
          cleans = check::boolean(k.ctx, &cleanup, "cleanup")?;
        }
      }
      let (promise, resolve, reject) = k.engine().promise()?;
      let waits = (|| {
        let options = read_options(k, &given)?;
        // The stop is known only once it waits, so it is held in a record.
        let record = k.record(3)?;
        record.slot(0).put(resolve.by_ref().to_own());
        record.slot(1).put(reject.by_ref().to_own());
        record.mark(1, cleans);
        let done = k.over(&record, 1, |call| {
          with!(call, k, {
            let record = k.recorded(&call)?;
            let stop = record.slot(2).take(k.engine());
            if record.has(1) && stop.by_ref().is_function() {
              k.call(stop.by_ref(), &[])?;
            }
            let error = call.arg_ref(0);
            if error.is_true() {
              k.call(record.slot(1).get(k.engine()).by_ref(), &[error])?;
            } else {
              k.call(record.slot(0).get(k.engine()).by_ref(), &[])?;
            }
          });
          call.undefined()
        })?;
        let stop = wait(k, call.arg_ref(0), &options, done.by_ref())?;
        record.slot(2).put(stop);
        Ok(())
      })();
      if let Err(error) = waits {
        let error = k.caught(error)?;
        k.call(reject.by_ref(), &[error.by_ref()])?;
      }
      Ok(call.give(promise))
    })
  })?;
  let symbol: rquickjs::Function<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get("for")?;
  finished.set(
    symbol.call::<_, Value<'js>>(("nodejs.util.promisify.custom",))?,
    later.clone(),
  )?;
  promises.set("finished", later)?;
  exports.write("finished", finished)?;
  Ok(())
}
