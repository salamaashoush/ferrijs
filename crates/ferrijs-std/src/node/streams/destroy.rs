//! Node's `internal/streams/destroy`: how a stream is constructed, and how it
//! ends before its time.

use rquickjs::Result;

use super::state::{
  AUTO_DESTROY, CLOSE_EMITTED, CLOSED, CONSTRUCTED, DESTROY_WAITS, DESTROYED, EMIT_CLOSE, ERROR_EMITTED, State,
};
use super::{K, Stated, utils, with, within};
use crate::utils::native::native_raw;
use crate::utils::raw::{Own, Ref};

type Sides<'a> = [Option<Stated<'a>>; 2];

/// Both sides of a stream, the writable one first.
fn sides<'a>(k: K<'a, '_>, stream: Ref<'_, '_>) -> Result<Sides<'a>> {
  Ok([k.w(stream)?, k.r(stream)?])
}

fn each<'x>(sides: &'x Sides<'_>) -> impl Iterator<Item = &'x State> {
  sides.iter().flatten().map(|side| &**side)
}

fn has(sides: &Sides<'_>, bits: u32) -> bool {
  each(sides).any(|side| side.has(bits))
}

fn keep_error(sides: &Sides<'_>, error: Ref<'_, '_>) {
  if error.is_true() {
    for side in each(sides) {
      if !side.has(super::state::ERRORED) {
        side.set_error(error);
      }
    }
  }
}

/// `stream.destroy(error, callback)` as ours is.
pub(super) fn destroy(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>, callback: Ref<'_, '_>) -> Result<()> {
  let sides = sides(k, stream)?;
  if has(&sides, DESTROYED) {
    if callback.is_function() {
      k.call(callback, &[])?;
    }
    return Ok(());
  }
  // Before anything else sees it: a second one is then a no-op.
  keep_error(&sides, error);
  each(&sides).for_each(|side| side.set(DESTROYED));
  let Some(first) = each(&sides).next() else {
    return Err(rquickjs::Exception::throw_type(k.ctx, "not a stream of node:stream's"));
  };
  if !first.has(CONSTRUCTED) {
    first.set(DESTROY_WAITS);
    first.destroy_error.put(error.to_own());
    first.destroy_callback.put(callback.to_own());
    return Ok(());
  }
  run_destroy(k, stream, error, callback)
}

/// Call `_destroy`, and close once it is done.
fn run_destroy(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>, callback: Ref<'_, '_>) -> Result<()> {
  let null = k.engine().null();
  let given = if error.is_true() { k.here(error) } else { null.by_ref() };
  let destroy = k.here(stream).get(k.s.n.destroy_.id())?;
  if destroy.by_ref().is_same(Ref::of(&k.s.ours.destroyed)) {
    return destroyed(k, stream, given, callback);
  }
  let record = k.record(2)?;
  record.slot(0).put(stream.to_own());
  record.slot(1).put(callback.to_own());
  let done = k.over(&record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      if !record.mark_once(1) {
        let (stream, callback) = (record.slot(0).take(k.engine()), record.slot(1).take(k.engine()));
        destroyed(k, stream.by_ref(), call.arg_ref(0), callback.by_ref())?;
      }
    });
    call.undefined()
  })?;
  if let Err(error) = destroy.by_ref().call(stream, &[given, done.by_ref()]) {
    let error = k.caught(error)?;
    k.call(done.by_ref(), &[error.by_ref()])?;
  }
  Ok(())
}

fn destroyed(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>, callback: Ref<'_, '_>) -> Result<()> {
  let sides = sides(k, stream)?;
  keep_error(&sides, error);
  each(&sides).for_each(|side| side.set(CLOSED));
  if callback.is_function() {
    k.call(callback, &[error])?;
  }
  if error.is_true() {
    k.tick(
      |ctx, args| {
        within!(ctx, k, {
          emit_error(k, args[0], args[1])?;
          emit_close(k, args[0])
        })
      },
      &[stream, error],
    )
  } else {
    k.tick(|ctx, args| within!(ctx, k, emit_close(k, args[0])), &[stream])
  }
}

fn emit_close(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<()> {
  let sides = sides(k, stream)?;
  each(&sides).for_each(|side| side.set(CLOSE_EMITTED));
  if has(&sides, EMIT_CLOSE) {
    k.emit(stream, &k.s.n.close, &[])?;
  }
  Ok(())
}

fn emit_error(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>) -> Result<()> {
  let sides = sides(k, stream)?;
  if has(&sides, ERROR_EMITTED) {
    return Ok(());
  }
  each(&sides).for_each(|side| side.set(ERROR_EMITTED));
  k.emit(stream, &k.s.n.error, &[error])?;
  Ok(())
}

/// End a stream over an error: destroyed where it ends itself, and told of it
/// where it does not.
pub(super) fn error_or_destroy(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>, sync: bool) -> Result<()> {
  let sides = sides(k, stream)?;
  if has(&sides, DESTROYED) {
    return Ok(());
  }
  if has(&sides, AUTO_DESTROY) || each(&sides).next().is_none() {
    k.here(stream).invoke(k.s.n.destroy.id(), &[error])?;
    return Ok(());
  }
  if error.is_true() {
    keep_error(&sides, error);
    if sync {
      return k.tick(
        |ctx, args| within!(ctx, k, emit_error(k, args[0], args[1])),
        &[stream, error],
      );
    }
    return emit_error(k, stream, error);
  }
  Ok(())
}

/// Undo what `destroy` did, for a socket that is used again.
pub(super) fn undestroy(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<()> {
  use super::state::{reading, writing};
  let [w, r] = sides(k, stream)?;
  let common = CLOSED | CLOSE_EMITTED | DESTROYED | ERROR_EMITTED | super::state::ERRORED;
  if let Some(r) = r {
    r.set(CONSTRUCTED);
    r.unset(common | reading::READING);
    r.put(reading::ENDED | reading::END_EMITTED, r.able.get() == Some(false));
  }
  if let Some(w) = w {
    w.set(CONSTRUCTED);
    w.unset(common | writing::FINAL_CALLED | writing::PREFINISHED);
    let off = w.able.get() == Some(false);
    w.put(writing::ENDED | writing::ENDING | writing::FINISHED, off);
  }
  Ok(())
}

/// Hold the stream back until its `_construct` is done, if it has one.
pub(super) fn construct(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<()> {
  let construct = k.here(stream).get(k.s.n.construct_.id())?;
  if !construct.by_ref().is_function() {
    return Ok(());
  }
  each(&sides(k, stream)?).for_each(|side| side.unset(CONSTRUCTED));
  k.tick(
    |ctx, args| {
      within!(ctx, k, {
        let [stream, construct, ..] = args else {
          return Ok(());
        };
        let record = k.record(1)?;
        record.slot(0).put(stream.to_own());
        let done = k.over(&record, 1, |call| {
          with!(call, k, k.tick(constructed, &[call.held_ref(0), call.arg_ref(0)])?);
          call.undefined()
        })?;
        if let Err(error) = construct.call(*stream, &[done.by_ref()]) {
          let error = k.caught(error)?;
          k.tick(constructed, &[record.object(), error.by_ref()])?;
        }
        Ok(())
      })
    },
    &[stream, construct.by_ref()],
  )
}

fn constructed(ctx: &rquickjs::Ctx<'_>, args: &[Ref<'_, '_>]) -> Result<()> {
  within!(ctx, k, {
    let [record, error, ..] = args else {
      return Ok(());
    };
    let Some(record) = k.s.records.of(k.here(*record).to_own()) else {
      return Ok(());
    };
    let stream = record.slot(0).get(k.engine());
    let stream = stream.by_ref();
    if record.mark_once(1) {
      let twice;
      let error = if error.is_nullish() {
        twice = multiple_callback(k)?;
        twice.by_ref()
      } else {
        k.here(*error)
      };
      return error_or_destroy(k, stream, error, false);
    }
    let sides = sides(k, stream)?;
    each(&sides).for_each(|side| side.set(CONSTRUCTED));
    if let Some(first) = each(&sides).next()
      && first.has(DESTROYED)
    {
      if first.has(DESTROY_WAITS) {
        first.unset(DESTROY_WAITS);
        let (waited, callback) = (
          first.destroy_error.take(k.engine()),
          first.destroy_callback.take(k.engine()),
        );
        let both = k.both_errors(*error, waited.by_ref())?;
        run_destroy(k, stream, both.by_ref(), callback.by_ref())?;
      }
      return Ok(());
    }
    if error.is_true() {
      return error_or_destroy(k, stream, *error, true);
    }
    let [w, r] = &sides;
    if let Some(r) = r {
      super::readable::constructed(k, stream, r)?;
    }
    if let Some(w) = w {
      super::writable::constructed(k, stream, w)?;
    }
    Ok(())
  })
}

pub(super) fn multiple_callback<'a>(k: K<'a, '_>) -> Result<Own<'a>> {
  k.error("Error", "ERR_MULTIPLE_CALLBACK", "Callback called multiple times")
}

pub(super) fn stream_destroyed<'a>(k: K<'a, '_>, what: &str) -> Result<Own<'a>> {
  let message = format!("Cannot call {what} after a stream was destroyed");
  k.error("Error", "ERR_STREAM_DESTROYED", &message)
}

/// `destroyer(stream, error)`: end whatever passes for a stream.
pub(super) fn destroyer(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>) -> Result<()> {
  if !stream.is_true() || utils::is_destroyed(k, stream)? == Some(true) {
    return Ok(());
  }
  let n = &k.s.n;
  let target = k.here(stream);
  let made;
  let mut error = k.here(error);
  if !error.is_true() && utils::is_finished(k, stream, true, true)? != Some(true) {
    made = k.abort_error(None)?;
    error = made.by_ref();
  }
  let given = if error.is_true() {
    error.to_own()
  } else {
    k.engine().undefined()
  };
  let given = given.by_ref();
  let request = |of: Ref<'_, '_>| -> Result<bool> {
    let of = k.here(of);
    Ok(of.is_object() && of.get(n.set_header.id())?.by_ref().is_true() && of.get(n.abort.id())?.by_ref().is_function())
  };
  let req = target.get(n.req.id())?;
  if utils::is_server_request(k, stream)? {
    target.set(n.socket.id(), k.engine().null())?;
    target.invoke(n.destroy.id(), &[given])?;
  } else if request(stream)? {
    target.invoke(n.abort.id(), &[])?;
  } else if request(req.by_ref())? {
    req.by_ref().invoke(n.abort.id(), &[])?;
  } else if target.get(n.destroy.id())?.by_ref().is_function() {
    target.invoke(n.destroy.id(), &[given])?;
  } else if target.get(n.close.id())?.by_ref().is_function() {
    target.invoke(n.close.id(), &[])?;
  } else if error.is_true() {
    k.tick(
      |ctx, args| {
        within!(ctx, k, {
          k.emit(args[0], &k.s.n.error, &[args[1]])?;
          k.tick(
            |ctx, args| within!(ctx, k, k.emit(args[0], &k.s.n.close, &[]).map(|_| ())),
            &[args[0]],
          )
        })
      },
      &[stream, error],
    )?;
  } else {
    k.tick(
      |ctx, args| within!(ctx, k, k.emit(args[0], &k.s.n.close, &[]).map(|_| ())),
      &[stream],
    )?;
  }
  if !target.get(n.destroyed.id())?.by_ref().is_true() {
    target.set(k.s.symbols.destroyed.id(), k.engine().bool(true))?;
  }
  Ok(())
}

/// `cb(error)`, the `_destroy` a stream has until it is given one.
pub(super) const DEFAULT: crate::utils::native::Native = |call| {
  call
    .arg_ref(1)
    .call(call.engine().undefined().by_ref(), &[call.arg_ref(0)])?;
  call.undefined()
};

/// `stream[Symbol.asyncDispose]()`: destroy it, and wait for that. Held:
/// whether it is the readable side that says if it had ended by itself.
pub(super) const DISPOSE: crate::utils::native::Native = |call| {
  with!(call, k, {
    let stream = k.here(call.this_ref());
    let readable = call.held_ref(0).is_true();
    let n = &k.s.n;
    let mut error = k.engine().null();
    if !stream.get(n.destroyed.id())?.by_ref().is_true() {
      let ended = if readable {
        &n.readable_ended
      } else {
        &n.writable_finished
      };
      if !stream.get(ended.id())?.by_ref().is_true() {
        error = k.abort_error(None)?;
      }
      stream.invoke(n.destroy.id(), &[error.by_ref()])?;
    }
    let (promise, resolve, reject) = k.engine().promise()?;
    let done = native_raw(
      k.engine(),
      c"",
      1,
      &[resolve.by_ref(), reject.by_ref(), error.by_ref()],
      |call| {
        let (error, null) = (call.arg_ref(0), call.engine().null());
        let nothing = call.engine().undefined();
        if error.is_true() && !error.is_same(call.held_ref(2)) {
          call.held_ref(1).call(nothing.by_ref(), &[error])?;
        } else {
          call.held_ref(0).call(nothing.by_ref(), &[null.by_ref()])?;
        }
        call.undefined()
      },
    )?;
    super::finished::eos(k, stream, None, done.by_ref())?;
    Ok(call.give(promise))
  })
};
