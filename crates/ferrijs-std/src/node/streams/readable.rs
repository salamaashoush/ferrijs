//! Node's `internal/streams/readable`.

use rquickjs::{Ctx, Function, Object, Result, Value};

use super::destroy::{DEFAULT, DISPOSE, construct, destroy, error_or_destroy, undestroy};
use super::state::{
  AUTO_DESTROY, CLOSE_EMITTED, CLOSED, CONSTRUCTED, DESTROYED, ERROR_EMITTED, ERRORED, OBJECT_MODE, State, make, pipes,
  reading::{
    DATA_EMITTED, DATA_LISTENING, DECODER, EMITTED_READABLE, END_EMITTED, END_SCHEDULED, ENDED, EOF_READABLE_PENDING,
    FAST_PUSH, FLOWING, HAS_FLOWING, HAS_PAUSED, MULTI_AWAIT_DRAIN, NEED_READABLE, PAUSED, READABLE_LISTENING, READING,
    READING_MORE, RESUME_SCHEDULED, SYNC,
  },
  set_decoder,
};
use super::{K, Rec, Stated, from, iterate, state, utils, with, within, writable};
use crate::node::{check, coded};
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, accessor, class, methods, native};
use crate::utils::raw::{Own, Ref};

pub(super) fn constructed(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>) -> Result<()> {
  if state.has(NEED_READABLE) {
    if state.mark.get() == 0.0 {
      return k.tick(read_nothing, &[stream]);
    }
    return maybe_read_more(k, stream, state);
  }
  Ok(())
}

fn read_nothing(ctx: &Ctx<'_>, args: &[Ref<'_, '_>]) -> Result<()> {
  within!(ctx, k, read_zero(k, args[0]))
}

/// `stream.read(0)`
fn read_zero(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<()> {
  call_read(k, stream, Some(0.0)).map(|_| ())
}

/// `stream.read(count)`, without the call where `read` is ours.
pub(super) fn call_read<'a>(k: K<'a, '_>, stream: Ref<'_, '_>, count: Option<f64>) -> Result<Option<Own<'a>>> {
  let read = k.here(stream).get(k.s.n.read.id())?;
  if read.by_ref().is_same(Ref::of(&k.s.ours.read)) {
    return self::read(k, stream, count);
  }
  let count = count.map(|count| k.engine().number(count));
  let args: Vec<_> = count.iter().map(Own::by_ref).collect();
  let chunk = read.by_ref().call(stream, &args)?;
  Ok((!chunk.by_ref().is_null()).then_some(chunk))
}

/// `stream.push(chunk)`, without the call where `push` is ours.
pub(super) fn call_push(k: K<'_, '_>, stream: Ref<'_, '_>, chunk: Ref<'_, '_>) -> Result<bool> {
  let push = k.here(stream).get(k.s.n.push.id())?;
  if push.by_ref().is_same(Ref::of(&k.s.ours.push)) {
    return self::push(k, stream, chunk, k.engine().undefined().by_ref(), false);
  }
  Ok(push.by_ref().call(stream, &[chunk])?.by_ref().is_true())
}

pub(super) fn push(
  k: K<'_, '_>,
  stream: Ref<'_, '_>,
  chunk: Ref<'_, '_>,
  encoding: Ref<'_, '_>,
  front: bool,
) -> Result<bool> {
  let state = &k.readable_of(stream)?;
  if state.has(FAST_PUSH) && !front {
    // Asked for while flowing, with nothing buffered: it is the next to go.
    if encoding.is_nullish()
      && state.count() == 0
      && !chunk.bytes().unwrap_or_default().is_empty()
      && k.is_buffer(chunk)?
    {
      state.push(chunk.to_own(), false);
      state.length.set(k.size(chunk)?);
      state.unset(READING);
      return Ok(state.is_below());
    }
    state.unset(FAST_PUSH);
  }
  if chunk.is_null() {
    state.unset(READING);
    end_of_chunks(k, stream, state)?;
    return Ok(false);
  }
  let objects = state.has(OBJECT_MODE);
  let mut own = k.here(chunk).to_own();
  // Whether it is text in the encoding the stream answers with.
  let mut decoded = objects && encoding.is_true();
  if !objects {
    if chunk.is_string() {
      let default = state::default_encoding(k, state);
      let encoding = if encoding.is_true() {
        k.here(encoding)
      } else {
        default.by_ref()
      };
      let wanted = state.encoding.get(k.engine());
      decoded = wanted.by_ref().is(encoding);
      if !decoded {
        own = k.buffer_from(chunk, encoding)?;
        if front && wanted.by_ref().is_true() {
          own = own.by_ref().invoke(k.s.n.to_string.id(), &[wanted.by_ref()])?;
        }
      }
    } else if chunk.is_undefined() {
      // Nothing at all counts as an empty one.
    } else if !k.is_buffer(chunk)? {
      let Some(view) = k.view(chunk)? else {
        let error = k.invalid_chunk(chunk)?;
        error_or_destroy(k, stream, error.by_ref(), false)?;
        return Ok(false);
      };
      own = view;
    }
    if chunk.is_undefined() || k.size(own.by_ref())? <= 0 {
      if !front {
        state.unset(READING);
        maybe_read_more(k, stream, state)?;
      }
      return Ok(can_push_more(state));
    }
  }
  if front {
    if state.has(END_EMITTED) {
      let error = k.error(
        "Error",
        "ERR_STREAM_UNSHIFT_AFTER_END_EVENT",
        "stream.unshift() after end event",
      )?;
      error_or_destroy(k, stream, error.by_ref(), false)?;
    } else if state.has(DESTROYED | ERRORED) {
      return Ok(false);
    } else {
      add_chunk(k, stream, state, own, true)?;
    }
    return Ok(can_push_more(state));
  }
  if state.has(ENDED) {
    let error = k.error("Error", "ERR_STREAM_PUSH_AFTER_EOF", "stream.push() after EOF")?;
    error_or_destroy(k, stream, error.by_ref(), false)?;
    return Ok(false);
  }
  if state.has(DESTROYED | ERRORED) {
    return Ok(false);
  }
  state.unset(READING);
  if state.has(DECODER) && !decoded {
    own = decode(k, state, own.by_ref())?;
    if !objects && k.size(own.by_ref())? == 0 {
      maybe_read_more(k, stream, state)?;
      return Ok(can_push_more(state));
    }
  }
  add_chunk(k, stream, state, own, false)?;
  Ok(can_push_more(state))
}

fn decode<'a>(k: K<'a, '_>, state: &State, chunk: Ref<'_, '_>) -> Result<Own<'a>> {
  let decoder = state.decoder.get(k.engine());
  decoder.by_ref().invoke(k.s.n.write.id(), &[chunk])
}

fn can_push_more(state: &State) -> bool {
  !state.has(ENDED) && (state.is_below() || state.length.get() == 0)
}

fn add_chunk(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>, chunk: Own<'_>, front: bool) -> Result<()> {
  if state.is(FLOWING | SYNC | DATA_LISTENING, FLOWING | DATA_LISTENING) && state.length.get() == 0 {
    state.wait_for_none(k.engine());
    state.set(DATA_EMITTED);
    k.emit(stream, &k.s.n.data, &[chunk.by_ref()])?;
  } else {
    state.add_length(if state.has(OBJECT_MODE) {
      1
    } else {
      k.size(chunk.by_ref())?
    });
    state.push(chunk, front);
    if state.has(NEED_READABLE) {
      emit_readable(k, stream, state)?;
    }
  }
  maybe_read_more(k, stream, state)
}

fn end_of_chunks(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>) -> Result<()> {
  if state.has(ENDED) {
    return Ok(());
  }
  if state.has(DECODER) {
    let decoder = state.decoder.get(k.engine());
    let rest = decoder.by_ref().invoke(k.s.n.end.id(), &[])?;
    let length = k.size(rest.by_ref())?;
    if rest.by_ref().is_true() && length > 0 {
      state.add_length(if state.has(OBJECT_MODE) { 1 } else { length });
      state.push(rest, false);
    }
  }
  state.set(ENDED);
  if state.has(SYNC) {
    if state.has(FLOWING | NEED_READABLE) || k.listener_count(stream, &k.s.n.readable)? > 0 {
      emit_readable(k, stream, state)?;
    } else {
      state.set(EOF_READABLE_PENDING);
    }
    return Ok(());
  }
  state.unset(NEED_READABLE);
  state.set(EMITTED_READABLE);
  emit_readable_now(k, stream)
}

fn emit_readable(k: K<'_, '_>, stream: Ref<'_, '_>, state: &State) -> Result<()> {
  state.unset(NEED_READABLE);
  if !state.has(EMITTED_READABLE) {
    state.set(EMITTED_READABLE);
    return k.tick(|ctx, args| within!(ctx, k, emit_readable_now(k, args[0])), &[stream]);
  }
  Ok(())
}

fn emit_readable_now(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<()> {
  let state = &k.readable_of(stream)?;
  if !state.has(DESTROYED | ERRORED) && (state.length.get() != 0 || state.has(ENDED)) {
    k.emit(stream, &k.s.n.readable, &[])?;
    state.unset(EMITTED_READABLE);
  }
  #[allow(clippy::cast_precision_loss)] // No stream holds 2^53 of anything.
  if !state.has(FLOWING | ENDED) && state.length.get() as f64 <= state.mark.get() {
    state.set(NEED_READABLE);
  }
  flow(k, stream, state)
}

fn maybe_read_more(k: K<'_, '_>, stream: Ref<'_, '_>, state: &State) -> Result<()> {
  if state.is(READING_MORE | READING | CONSTRUCTED, CONSTRUCTED) {
    state.set(READING_MORE);
    return k.tick(
      |ctx, args| {
        within!(ctx, k, {
          let state = &k.readable_of(args[0])?;
          while !state.has(READING | ENDED) && (state.is_below() || (state.has(FLOWING) && state.length.get() == 0)) {
            let before = state.length.get();
            read_zero(k, args[0])?;
            if state.length.get() == before {
              // It gave nothing, so it is not asked again.
              break;
            }
          }
          state.unset(READING_MORE);
          Ok(())
        })
      },
      &[stream],
    );
  }
  Ok(())
}

/// How much of `count` there is to give. `None` is whatever there is.
fn how_much(k: K<'_, '_>, count: Option<f64>, state: &State) -> Result<i64> {
  let length = state.length.get();
  if count.is_some_and(|count| count <= 0.0) || (length == 0 && state.has(ENDED)) {
    return Ok(0);
  }
  if state.has(OBJECT_MODE) {
    return Ok(1);
  }
  let Some(count) = count else {
    // One chunk while flowing, or while there is no text to put together.
    if length != 0
      && (!state.has(DECODER) || state.has(FLOWING))
      && let Some(first) = state.chunk(k.engine(), 0)
    {
      return k.size(first.by_ref());
    }
    return Ok(length);
  };
  #[allow(clippy::cast_possible_truncation)] // A length.
  let count = count as i64;
  if count <= length {
    return Ok(count);
  }
  Ok(if state.has(ENDED) { length } else { 0 })
}

pub(super) fn read<'a>(k: K<'a, '_>, stream: Ref<'_, '_>, asked: Option<f64>) -> Result<Option<Own<'a>>> {
  const MOST: f64 = 1_073_741_824.0;
  let state = &k.readable_of(stream)?;
  if let Some(count) = asked
    && count > state.mark.get()
  {
    if count > MOST {
      let shown = k.engine().number(count).into_value(k.ctx);
      return Err(check::out_of_range(k.ctx, "size", "<= 1GiB", &shown));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // At most a gigabyte.
    state.mark.set(f64::from((count as u32).next_power_of_two()));
  }
  if asked != Some(0.0) {
    state.unset(EMITTED_READABLE | EOF_READABLE_PENDING);
  }
  let length = state.length.get();
  if asked == Some(0.0)
    && state.has(NEED_READABLE)
    && (state.has(ENDED)
      || if state.mark.get() == 0.0 {
        length > 0
      } else {
        !state.is_below()
      })
  {
    if length == 0 && state.has(ENDED) {
      end_readable(k, stream, state)?;
    } else {
      emit_readable(k, stream, state)?;
    }
    return Ok(None);
  }
  let mut count = how_much(k, asked, state)?;
  if count == 0 && state.has(ENDED) {
    if length == 0 {
      end_readable(k, stream, state)?;
    }
    return Ok(None);
  }
  #[allow(clippy::cast_precision_loss)] // No stream holds 2^53 of anything.
  let short = length == 0 || ((length - count) as f64) < state.mark.get();
  if state.is(READING | ENDED | DESTROYED | ERRORED | CONSTRUCTED, CONSTRUCTED) && (short || state.has(NEED_READABLE)) {
    state.set(READING | SYNC);
    if length == 0 {
      state.set(NEED_READABLE);
    }
    let mark = k.engine().number(state.mark.get());
    if let Err(error) = k.here(stream).invoke(k.s.n.read_.id(), &[mark.by_ref()]) {
      let error = k.caught(error)?;
      error_or_destroy(k, stream, error.by_ref(), false)?;
    }
    state.unset(SYNC);
    // If it pushed at once there may be more to give than there was.
    if !state.has(READING) {
      count = how_much(k, asked, state)?;
    }
  }
  let chunk = if count > 0 { take(k, state, count)? } else { None };
  if chunk.is_none() {
    #[allow(clippy::cast_precision_loss)] // No stream holds 2^53 of anything.
    if state.length.get() as f64 <= state.mark.get() {
      state.set(NEED_READABLE);
    }
    count = 0;
  } else {
    state.add_length(-count);
    state.wait_for_none(k.engine());
  }
  if state.length.get() == 0 {
    if !state.has(ENDED) {
      state.set(NEED_READABLE);
    }
    #[allow(clippy::cast_precision_loss)] // No stream holds 2^53 of anything.
    if asked != Some(count as f64) && state.has(ENDED) {
      end_readable(k, stream, state)?;
    }
  }
  if let Some(chunk) = &chunk
    && !state.has(ERROR_EMITTED | CLOSE_EMITTED)
  {
    state.set(DATA_EMITTED);
    k.emit(stream, &k.s.n.data, &[chunk.by_ref()])?;
  }
  Ok(chunk)
}

/// Take `count` out of what is buffered: one object, or that much of it.
fn take<'a>(k: K<'a, '_>, state: &State, count: i64) -> Result<Option<Own<'a>>> {
  let engine = k.engine();
  if state.length.get() == 0 {
    return Ok(None);
  }
  if state.has(OBJECT_MODE) {
    return Ok(state.shift(engine));
  }
  let first = match state.chunk(engine, 0) {
    Some(first) => k.size(first.by_ref())?,
    None => return Ok(None),
  };
  if count == first && (state.count() == 1 || count < state.length.get()) {
    return Ok(state.shift(engine));
  }
  let mut left = count;
  let mut parts = Vec::new();
  while left > 0 {
    let Some(chunk) = state.shift(engine) else {
      break;
    };
    let size = k.size(chunk.by_ref())?;
    if size <= left {
      parts.push(chunk);
      left -= size;
      continue;
    }
    #[allow(clippy::cast_precision_loss)] // A length.
    let (zero, at) = (engine.int(0), engine.number(left as f64));
    let cut = if chunk.by_ref().is_string() {
      &k.s.n.slice
    } else {
      &k.s.n.subarray
    };
    parts.push(chunk.by_ref().invoke(cut.id(), &[zero.by_ref(), at.by_ref()])?);
    state.push(chunk.by_ref().invoke(cut.id(), &[at.by_ref()])?, true);
    left = 0;
  }
  if parts.len() == 1 {
    return Ok(parts.pop());
  }
  if state.has(DECODER) {
    let empty = Ref::of(k.s.n.empty.value());
    let parts: Vec<_> = parts.iter().map(Own::by_ref).collect();
    return k.here(empty).invoke(k.s.n.concat.id(), &parts).map(Some);
  }
  let mut whole = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
  for part in &parts {
    whole.extend_from_slice(part.by_ref().bytes().unwrap_or_default());
  }
  k.buffer_of(whole).map(Some)
}

fn flow(k: K<'_, '_>, stream: Ref<'_, '_>, state: &State) -> Result<()> {
  const NEED: u32 = CONSTRUCTED | FLOWING | DATA_LISTENING;
  const BLOCK: u32 = OBJECT_MODE | DECODER | ENDED | DESTROYED | ERRORED | PAUSED | READING | SYNC;
  // A flowing stream of bytes with one chunk, or none: what `_read` gives is
  // passed on without going through what `read` has to allow for.
  while state.is(NEED | BLOCK, NEED) && state.mark.get() > 0.0 && state.count() == 1 {
    let read = k.here(stream).get(k.s.n.read.id())?;
    if !read.by_ref().is_same(Ref::of(&k.s.ours.read)) {
      break;
    }
    let Some(chunk) = state.shift(k.engine()) else {
      break;
    };
    state.length.set(0);
    state.wait_for_none(k.engine());
    state.unset(EMITTED_READABLE | EOF_READABLE_PENDING);
    state.set(READING | SYNC | FAST_PUSH);
    let mark = k.engine().number(state.mark.get());
    let asked = k.here(stream).invoke(k.s.n.read_.id(), &[mark.by_ref()]);
    state.unset(SYNC | FAST_PUSH);
    if let Err(error) = asked {
      let error = k.caught(error)?;
      error_or_destroy(k, stream, error.by_ref(), false)?;
      break;
    }
    if !state.has(ERROR_EMITTED | CLOSE_EMITTED) {
      state.set(DATA_EMITTED);
      k.emit(stream, &k.s.n.data, &[chunk.by_ref()])?;
    }
  }
  while state.has(FLOWING) && call_read(k, stream, None)?.is_some() {}
  Ok(())
}

fn end_readable(k: K<'_, '_>, stream: Ref<'_, '_>, state: &State) -> Result<()> {
  if state.has(END_EMITTED | END_SCHEDULED) {
    return Ok(());
  }
  state.set(ENDED | END_SCHEDULED);
  k.tick(
    |ctx, args| {
      within!(ctx, k, {
        let stream = args[0];
        let state = &k.readable_of(stream)?;
        state.unset(END_SCHEDULED);
        if state.has(ERRORED | CLOSE_EMITTED | END_EMITTED) || state.length.get() != 0 {
          return Ok(());
        }
        state.set(END_EMITTED);
        k.emit(stream, &k.s.n.end, &[])?;
        let n = &k.s.n;
        let half = stream.get(n.allow_half_open.id())?;
        if half.by_ref().is_bool() && !half.by_ref().is_true() && stream.get(n.writable.id())?.by_ref().is_true() {
          return k.tick(
            |ctx, args| {
              within!(ctx, k, {
                let n = &k.s.n;
                let is = |name: crate::utils::raw::Id| Ok::<_, rquickjs::Error>(args[0].get(name)?.by_ref().is_true());
                if is(n.writable.id())? && !is(n.writable_ended.id())? && !is(n.destroyed.id())? {
                  args[0].invoke(n.end.id(), &[])?;
                }
                Ok(())
              })
            },
            &[stream],
          );
        }
        if state.has(AUTO_DESTROY) {
          let ends = k
            .w(stream)?
            .is_none_or(|w| w.has(AUTO_DESTROY) && (w.has(state::writing::FINISHED) || w.able.get() == Some(false)));
          if ends {
            stream.invoke(n.destroy.id(), &[])?;
          }
        }
        Ok(())
      })
    },
    &[stream],
  )
}

pub(super) fn resume(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<()> {
  let state = &k.readable_of(stream)?;
  if state.has(DESTROYED) {
    return Ok(());
  }
  if !state.has(FLOWING) {
    state.set(HAS_FLOWING);
    state.put(FLOWING, !state.has(READABLE_LISTENING));
    if !state.has(RESUME_SCHEDULED) {
      state.set(RESUME_SCHEDULED);
      k.tick(
        |ctx, args| {
          within!(ctx, k, {
            let state = &k.readable_of(args[0])?;
            if !state.has(READING) {
              read_zero(k, args[0])?;
            }
            state.unset(RESUME_SCHEDULED);
            k.emit(args[0], &k.s.n.resume, &[])?;
            flow(k, args[0], state)?;
            if state.is(FLOWING | READING, FLOWING) {
              read_zero(k, args[0])?;
            }
            Ok(())
          })
        },
        &[stream],
      )?;
    }
  }
  state.set(HAS_PAUSED);
  state.unset(PAUSED);
  Ok(())
}

fn pause(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<()> {
  let state = &k.readable_of(stream)?;
  if state.has(DESTROYED) {
    return Ok(());
  }
  if !state.is(HAS_FLOWING | FLOWING, HAS_FLOWING) {
    state.set(HAS_FLOWING);
    state.unset(FLOWING);
    k.emit(stream, &k.s.n.pause, &[])?;
  }
  state.set(HAS_PAUSED | PAUSED);
  Ok(())
}

// `pipe`. What its listeners share: the two streams, the listeners themselves,
// and once a write asked to wait, the one for `drain`.
const SOURCE: usize = 0;
const DEST: usize = 1;
const ON_DATA: usize = 2;
const ON_END: usize = 3;
const ON_UNPIPE: usize = 4;
const ON_ERROR: usize = 5;
const ON_CLOSE: usize = 6;
const ON_FINISH: usize = 7;
const ON_DRAIN: usize = 8;
const CLEANED: u32 = 1;

fn pipe<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  with!(call, k, {
    let (source, dest) = (k.here(call.this_ref()), k.here(call.arg_ref(0)));
    let state = &k.readable_of(source)?;
    let n = &k.s.n;
    let list = pipes(k, state)?;
    let list = list.by_ref();
    if list.len()? == 1 {
      state.set(MULTI_AWAIT_DRAIN);
    }
    list.put(list.len()?, dest.to_own())?;
    let record = k.record(9)?;
    record.slot(SOURCE).put(source.to_own());
    record.slot(DEST).put(dest.to_own());
    let make = |at: usize, body: Native| -> Result<Own<'_>> {
      // As long as Node's are: what a script reads of a lone listener.
      let length = i32::from(matches!(at, ON_DATA | ON_ERROR)) + 2 * i32::from(at == ON_UNPIPE);
      let made = k.over(&record, length, body)?;
      record.slot(at).put(made.by_ref().to_own());
      Ok(made)
    };
    let ends = call.arg(1).as_object().map_or(Ok(true), |options| {
      Ok::<_, rquickjs::Error>(options.get::<_, Value<'js>>(n.end.atom())?.as_bool() != Some(false))
    })?
      && !dest.get(n.is_stdio.id())?.by_ref().is_true();
    let on_end = make(
      ON_END,
      if ends {
        |call| {
          with!(call, k, {
            let dest = k.recorded(&call)?.slot(DEST).get(k.engine());
            dest.by_ref().invoke(k.s.n.end.id(), &[])?;
          });
          call.undefined()
        }
      } else {
        |call| {
          with!(call, k, unpipe_dest(k, &k.recorded(&call)?)?);
          call.undefined()
        }
      },
    )?;
    if state.has(END_EMITTED) {
      k.tick_call(on_end.by_ref(), &[])?;
    } else {
      k.once(source, &n.end, on_end.by_ref())?;
    }
    let on_unpipe = make(ON_UNPIPE, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let source = record.slot(SOURCE).get(k.engine());
        let (readable, info) = (call.arg_ref(0), k.here(call.arg_ref(1)));
        if readable.is_same(source.by_ref()) && info.is_object() {
          let done = info.get(k.s.n.has_unpiped.id())?;
          if done.by_ref().is_bool() && !done.by_ref().is_true() {
            info.set(k.s.n.has_unpiped.id(), k.engine().bool(true))?;
            clean_pipe(k, &record)?;
          }
        }
      });
      call.undefined()
    })?;
    k.on(dest, &n.unpipe, on_unpipe.by_ref())?;
    let on_data = make(ON_DATA, |call| {
      with!(call, k, piped(k, &k.recorded(&call)?, call.arg_ref(0))?);
      call.undefined()
    })?;
    k.on(source, &n.data, on_data.by_ref())?;
    let on_error = make(ON_ERROR, |call| {
      with!(call, k, pipe_failed(k, &k.recorded(&call)?, call.arg_ref(0))?);
      call.undefined()
    })?;
    super::legacy::prepend(k, dest, &n.error, on_error.by_ref())?;
    // Whichever comes first, the other says nothing new.
    let on_close = make(ON_CLOSE, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let (dest, other) = (
          record.slot(DEST).get(k.engine()),
          record.slot(ON_FINISH).get(k.engine()),
        );
        k.off(dest.by_ref(), &k.s.n.finish, other.by_ref())?;
        unpipe_dest(k, &record)?;
      });
      call.undefined()
    })?;
    k.once(dest, &n.close, on_close.by_ref())?;
    let on_finish = make(ON_FINISH, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let (dest, other) = (record.slot(DEST).get(k.engine()), record.slot(ON_CLOSE).get(k.engine()));
        k.off(dest.by_ref(), &k.s.n.close, other.by_ref())?;
        unpipe_dest(k, &record)?;
      });
      call.undefined()
    })?;
    k.once(dest, &n.finish, on_finish.by_ref())?;
    k.emit(dest, &n.pipe, &[source])?;
    if dest.get(n.writable_need_drain.id())?.by_ref().is_true() {
      pause_pipe(k, &record)?;
    } else if !state.has(FLOWING) {
      source.invoke(n.resume.id(), &[])?;
    }
    Ok(call.arg(0))
  })
}

/// One chunk on its way.
fn piped(k: K<'_, '_>, record: &Rec<'_>, chunk: Ref<'_, '_>) -> Result<()> {
  let dest = record.slot(DEST).get(k.engine());
  match writable::call_write(k, dest.by_ref(), chunk) {
    Ok(true) => Ok(()),
    Ok(false) => pause_pipe(k, record),
    Err(error) => {
      let error = k.caught(error)?;
      dest.by_ref().invoke(k.s.n.destroy.id(), &[error.by_ref()])?;
      Ok(())
    },
  }
}

fn pause_pipe(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  let (source, dest) = (record.slot(SOURCE).get(k.engine()), record.slot(DEST).get(k.engine()));
  let (source, dest) = (source.by_ref(), dest.by_ref());
  if !record.has(CLEANED) {
    let state = &k.readable_of(source)?;
    let list = pipes(k, state)?;
    let list = list.by_ref();
    let count = list.len()?;
    if count == 1 && list.at(0)?.by_ref().is_same(dest) {
      state.wait_for_none(k.engine());
      state.unset(MULTI_AWAIT_DRAIN);
      state.wait_for(dest);
    } else if count > 1 && place(list, dest)?.is_some() {
      state.wait_for(dest);
    }
    source.invoke(k.s.n.pause.id(), &[])?;
  }
  if record.slot(ON_DRAIN).is_empty() {
    let on_drain = k.over(record, 0, |call| {
      with!(call, k, drain_pipe(k, &k.recorded(&call)?)?);
      call.undefined()
    })?;
    record.slot(ON_DRAIN).put(on_drain.by_ref().to_own());
    k.on(dest, &k.s.n.drain, on_drain.by_ref())?;
  }
  Ok(())
}

fn drain_pipe(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  let (source, dest) = (record.slot(SOURCE).get(k.engine()), record.slot(DEST).get(k.engine()));
  let state = &k.readable_of(source.by_ref())?;
  state.drained(dest.by_ref());
  if state.waits() == 0 && state.has(DATA_LISTENING) {
    source.by_ref().invoke(k.s.n.resume.id(), &[])?;
  }
  Ok(())
}

fn place(list: Ref<'_, '_>, one: Ref<'_, '_>) -> Result<Option<u32>> {
  for at in 0..list.len()? {
    if list.at(at)?.by_ref().is(one) {
      return Ok(Some(at));
    }
  }
  Ok(None)
}

fn unpipe_dest(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  let (source, dest) = (record.slot(SOURCE).get(k.engine()), record.slot(DEST).get(k.engine()));
  source.by_ref().invoke(k.s.n.unpipe.id(), &[dest.by_ref()])?;
  Ok(())
}

fn pipe_failed(k: K<'_, '_>, record: &Rec<'_>, error: Ref<'_, '_>) -> Result<()> {
  unpipe_dest(k, record)?;
  let (dest, own) = (record.slot(DEST).get(k.engine()), record.slot(ON_ERROR).get(k.engine()));
  let dest = dest.by_ref();
  k.off(dest, &k.s.n.error, own.by_ref())?;
  if k.listener_count(dest, &k.s.n.error)? > 0 {
    return Ok(());
  }
  let told = match (k.w(dest)?, k.r(dest)?) {
    (Some(state), _) | (None, Some(state)) => state.has(ERROR_EMITTED),
    _ => true,
  };
  if told {
    k.emit(dest, &k.s.n.error, &[error])?;
    return Ok(());
  }
  error_or_destroy(k, dest, error, false)
}

fn clean_pipe(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  let n = &k.s.n;
  let (source, dest) = (record.slot(SOURCE).get(k.engine()), record.slot(DEST).get(k.engine()));
  let (source, dest) = (source.by_ref(), dest.by_ref());
  let on_drain = record.slot(ON_DRAIN).get(k.engine());
  let waited = on_drain.by_ref().is_function();
  for (stream, name, at) in [
    (dest, &n.close, ON_CLOSE),
    (dest, &n.finish, ON_FINISH),
    (dest, &n.error, ON_ERROR),
    (dest, &n.unpipe, ON_UNPIPE),
    (source, &n.end, ON_END),
    (source, &n.data, ON_DATA),
  ] {
    let listener = record.slot(at).get(k.engine());
    if listener.by_ref().is_function() {
      k.off(stream, name, listener.by_ref())?;
    }
  }
  if waited {
    k.off(dest, &n.drain, on_drain.by_ref())?;
  }
  record.mark(CLEANED, true);
  // Whoever is still piped to must not wait for this one.
  if waited && k.readable_of(source)?.waits() > 0 {
    drain_pipe(k, record)?;
  }
  Ok(())
}

fn unpipe<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  with!(call, k, {
    let (stream, dest) = (k.here(call.this_ref()), k.here(call.arg_ref(0)));
    let state = &k.readable_of(stream)?;
    let n = &k.s.n;
    let list = pipes(k, state)?;
    let list = list.by_ref();
    let count = list.len()?;
    if count == 0 {
      return Ok(call.this());
    }
    let info = || -> Result<Own<'_>> {
      let info = Object::new(k.ctx.clone())?;
      info.set(n.has_unpiped.atom(), false)?;
      Ok(Own::from_value(info.into_value(), k.engine()))
    };
    if !dest.is_true() {
      let all: Vec<_> = (0..count).map(|at| list.at(at)).collect::<Result<_>>()?;
      state.pipes.put(k.engine().list(&[])?);
      stream.invoke(n.pause.id(), &[])?;
      for dest in all {
        k.emit(dest.by_ref(), &n.unpipe, &[stream, info()?.by_ref()])?;
      }
      return Ok(call.this());
    }
    let Some(at) = place(list, dest)? else {
      return Ok(call.this());
    };
    for next in at + 1..count {
      list.put(next - 1, list.at(next)?)?;
    }
    list.cut(count - 1)?;
    if count == 1 {
      stream.invoke(n.pause.id(), &[])?;
    }
    k.emit(dest, &n.unpipe, &[stream, info()?.by_ref()])?;
    Ok(call.this())
  })
}

fn on<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  with!(call, k, {
    let (stream, name) = (k.here(call.this_ref()), call.arg_ref(0));
    k.s.emitters.add(k.ctx, stream, name, call.arg_ref(1), false)?;
    let n = &k.s.n;
    if name.is(Ref::of(n.data.value())) {
      let state = &k.readable_of(stream)?;
      state.set(DATA_LISTENING);
      if k.listener_count(stream, &n.readable)? > 0 {
        state.set(READABLE_LISTENING);
      }
      // Unless it was paused by the script's own hand.
      if !state.is(HAS_FLOWING | FLOWING, HAS_FLOWING) {
        stream.invoke(n.resume.id(), &[])?;
      }
    } else if name.is(Ref::of(n.readable.value())) {
      let state = &k.readable_of(stream)?;
      if !state.has(END_EMITTED | READABLE_LISTENING) {
        state.set(READABLE_LISTENING | NEED_READABLE | HAS_FLOWING);
        state.unset(FLOWING | EMITTED_READABLE);
        if state.length.get() != 0 {
          emit_readable(k, stream, state)?;
        } else {
          if state.has(EOF_READABLE_PENDING) {
            state.unset(EOF_READABLE_PENDING);
            emit_readable(k, stream, state)?;
          }
          if !state.has(READING) {
            k.tick(read_nothing, &[stream])?;
          }
        }
      }
    }
    Ok(call.this())
  })
}

fn remove_listener<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  with!(call, k, {
    let (stream, name) = (k.here(call.this_ref()), call.arg_ref(0));
    k.s.emitters.remove(k.ctx, stream, name, call.arg_ref(1))?;
    let n = &k.s.n;
    if name.is(Ref::of(n.readable.value())) {
      k.tick(update_listening, &[stream])?;
    } else if name.is(Ref::of(n.data.value()))
      && k.listener_count(stream, &n.data)? == 0
      && let Some(state) = k.r(stream)?
    {
      state.unset(DATA_LISTENING);
    }
    Ok(call.this())
  })
}

fn remove_all<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  with!(call, k, {
    let all: Value<'js> = k.s.emitters.prototype.get("removeAllListeners")?;
    Ref::of(&all).call(call.this_ref(), &call.refs(0))?;
    let name = call.arg_ref(0);
    if name.is_undefined() || name.is(Ref::of(k.s.n.readable.value())) {
      k.tick(update_listening, &[call.this_ref()])?;
    }
    Ok(call.this())
  })
}

/// Whether anyone still listens for `readable` changes what flows.
fn update_listening(ctx: &Ctx<'_>, args: &[Ref<'_, '_>]) -> Result<()> {
  within!(ctx, k, {
    let Some(state) = k.r(args[0])? else {
      return Ok(());
    };
    state.put(READABLE_LISTENING, k.listener_count(args[0], &k.s.n.readable)? > 0);
    if state.is(HAS_PAUSED | PAUSED | RESUME_SCHEDULED, HAS_PAUSED | RESUME_SCHEDULED) {
      state.set(HAS_FLOWING | FLOWING);
    } else if state.has(DATA_LISTENING) {
      args[0].invoke(k.s.n.resume.id(), &[])?;
    } else if !state.has(READABLE_LISTENING) {
      state.unset(HAS_FLOWING | FLOWING);
    }
    Ok(())
  })
}

fn set_encoding<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  with!(call, k, {
    let state = &k.readable_of(call.this_ref())?;
    state.unset(FAST_PUSH);
    set_decoder(k, state, call.arg_ref(0))?;
    let decoder = state.decoder.get(k.engine());
    let decoder = decoder.by_ref();
    state.encoding.put(decoder.get(k.s.n.encoding.id())?);
    let mut parts = Vec::new();
    while let Some(chunk) = state.shift(k.engine()) {
      parts.push(decoder.invoke(k.s.n.write.id(), &[chunk.by_ref()])?);
    }
    if state.has(ENDED) {
      parts.push(decoder.invoke(k.s.n.end.id(), &[])?);
    }
    let parts: Vec<_> = parts.iter().map(Own::by_ref).collect();
    let text = k.here(Ref::of(k.s.n.empty.value())).invoke(k.s.n.concat.id(), &parts)?;
    let length = k.size(text.by_ref())?;
    state.length.set(length);
    if length > 0 {
      state.push(text, false);
    }
    Ok(call.this())
  })
}

/// Take what an old stream gives as if it were our own.
fn wrap<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  with!(call, k, {
    let (stream, old) = (k.here(call.this_ref()), k.here(call.arg_ref(0)));
    let n = &k.s.n;
    const PAUSED_OLD: u32 = 1;
    let record = k.record(2)?;
    record.slot(0).put(stream.to_own());
    record.slot(1).put(old.to_own());
    let on_data = k.over(&record, 1, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let (stream, old) = (record.slot(0).get(k.engine()), record.slot(1).get(k.engine()));
        if !call_push(k, stream.by_ref(), call.arg_ref(0))?
          && old.by_ref().get(k.s.n.pause.id())?.by_ref().is_function()
        {
          record.mark(PAUSED_OLD, true);
          old.by_ref().invoke(k.s.n.pause.id(), &[])?;
        }
      });
      call.undefined()
    })?;
    let on_end = k.over(&record, 0, |call| {
      with!(call, k, {
        let stream = k.recorded(&call)?.slot(0).get(k.engine());
        call_push(k, stream.by_ref(), k.engine().null().by_ref())?;
      });
      call.undefined()
    })?;
    let on_error = k.over(&record, 1, |call| {
      with!(call, k, {
        let stream = k.recorded(&call)?.slot(0).get(k.engine());
        error_or_destroy(k, stream.by_ref(), call.arg_ref(0), false)?;
      });
      call.undefined()
    })?;
    let on_close = k.over(&record, 0, |call| {
      with!(call, k, {
        let stream = k.recorded(&call)?.slot(0).get(k.engine());
        stream.by_ref().invoke(k.s.n.destroy.id(), &[])?;
      });
      call.undefined()
    })?;
    for (name, listener) in [
      (&n.data, &on_data),
      (&n.end, &on_end),
      (&n.error, &on_error),
      (&n.close, &on_close),
      (&n.destroy, &on_close),
    ] {
      k.on(old, name, listener.by_ref())?;
    }
    let read = k.over(&record, 0, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let old = record.slot(1).get(k.engine());
        if record.has(PAUSED_OLD) && old.by_ref().get(k.s.n.resume.id())?.by_ref().is_function() {
          record.mark(PAUSED_OLD, false);
          old.by_ref().invoke(k.s.n.resume.id(), &[])?;
        }
      });
      call.undefined()
    })?;
    stream.set(n.read_.id(), read)?;
    // Whatever else it can do, for libraries that look for it.
    let (ours, theirs) = (call.this().into_object(), call.arg(0).into_object());
    if let (Some(ours), Some(theirs)) = (ours, theirs) {
      for name in theirs.keys::<String>() {
        let name = name?;
        let method: Value<'js> = theirs.get(name.as_str())?;
        if let Some(method) = method.as_function()
          && ours.get::<_, Value<'js>>(name.as_str())?.is_undefined()
        {
          let bind: Function<'js> = method.read("bind")?;
          let bound: Value<'js> = bind.call((rquickjs::function::This(method.clone()), theirs.clone()))?;
          ours.set(name, bound)?;
        }
      }
    }
    Ok(call.this())
  })
}

/// Fill in a readable side: what `new Readable(options)` does.
pub(super) fn init<'js>(k: K<'_, 'js>, made: &Object<'js>, options: Option<&Object<'js>>) -> Result<()> {
  let this = Ref::of(made.as_value());
  let state = make(k, options, false, true)?;
  this.define(k.s.n.r.id(), state.into_object())?;
  if let Some(options) = options {
    take_methods(
      k,
      made,
      options,
      &[("read", "_read"), ("destroy", "_destroy"), ("construct", "_construct")],
    )?;
  }
  finish_init(k, made, options)
}

/// Take the methods that options give in place of a subclass.
pub(super) fn take_methods<'js>(
  k: K<'_, 'js>,
  made: &Object<'js>,
  options: &Object<'js>,
  list: &[(&'static str, &'static str)],
) -> Result<()> {
  for (option, method) in list {
    let given: Value<'js> = options.read(option)?;
    if given.is_function() {
      made.write(method, given)?;
    }
  }
  let signal: Value<'js> = options.get(k.s.n.signal.atom())?;
  if check::truthy(&signal)? {
    utils::add_abort_signal(k, Ref::of(&signal), Ref::of(made.as_value()))?;
  }
  Ok(())
}

/// Make it an emitter, and construct it.
pub(super) fn finish_init<'js>(k: K<'_, 'js>, made: &Object<'js>, options: Option<&Object<'js>>) -> Result<()> {
  let this = Ref::of(made.as_value());
  let emitters = &k.s.emitters;
  let says_nothing = match options {
    Some(options) => !check::truthy(&options.read("captureRejections")?)?,
    None => true,
  };
  if says_nothing && emitters.is_fresh(this)? {
    emitters.init_fresh(this)?;
  } else {
    let options = options.map(|options| options.clone().into_value());
    emitters.init(made, &options.unwrap_or_else(|| Value::new_undefined(k.ctx.clone())))?;
  }
  construct(k, this)
}

/// The object a stream's constructor fills in: that of `new`, `this` where a
/// subclass calls it on its own, and else one it makes. `stream.Readable()` has
/// a function for its `this` too, but not one whose instances are streams.
pub(super) fn made<'js>(call: &Call<'_, 'js>) -> Result<Object<'js>> {
  let prototype: Object<'js> = call.held_as(0)?;
  let line = Ref::of(prototype.as_value());
  let this = call.this();
  let ours = match this.as_function() {
    Some(class) => {
      let asked: Value<'js> = class.get(rquickjs::atom::PredefinedAtom::Prototype)?;
      let asked = Ref::of(&asked);
      asked.is_same(line) || asked.inherits(line)?
    },
    None => call.this_ref().inherits(line)?,
  };
  if ours && let Some(made) = call.made(&prototype)? {
    return Ok(made);
  }
  Object::new_proto(call.ctx().clone(), Some(&prototype))
}

pub(super) fn define<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>, state: &Object<'js>) -> Result<Function<'js>> {
  let states = state::define_readable(ctx, state)?;
  let class = class(ctx, "Readable", 1, prototype, &[], |call| {
    let made = made(&call)?;
    with!(call, k, init(k, &made, call.arg(0).as_object())?);
    call.answer(made)
  })?;
  class.set("ReadableState", states)?;
  methods(prototype, true, METHODS)?;
  prototype.set("addListener", prototype.get::<_, Value<'js>>("on")?)?;
  prototype.set("off", prototype.get::<_, Value<'js>>("removeListener")?)?;
  let symbol: Object<'js> = ctx.globals().get("Symbol")?;
  let shared: Function<'js> = symbol.get("for")?;
  let rejection: Value<'js> = shared.call(("nodejs.rejection",))?;
  prototype.set(
    rejection,
    native(ctx, "", 1, &[], |call| {
      with!(call, k, {
        k.here(call.this_ref()).invoke(k.s.n.destroy.id(), &[call.arg_ref(0)])?;
      });
      call.undefined()
    })?,
  )?;
  let iterator = native(ctx, "", 0, &[], |call| {
    with!(
      call,
      k,
      iterate::iterator(k, call.this_ref(), None).map(|made| call.give(made))
    )
  })?;
  prototype.set(symbol.get::<_, Value<'js>>("asyncIterator")?, iterator)?;
  let readable = Value::new_bool(ctx.clone(), true);
  prototype.set(
    symbol.get::<_, Value<'js>>("asyncDispose")?,
    native(ctx, "", 0, &[readable], DISPOSE)?,
  )?;
  for (name, read, write) in ACCESSORS {
    accessor(prototype, false, name, &[], *read, *write)?;
  }
  methods(
    class.as_object().ok_or(rquickjs::Error::Unknown)?,
    true,
    &[
      ("from", 2, |call| {
        with!(call, k, {
          let options = call.arg(1).into_object();
          from::from(k, &k.s.readable, call.arg_ref(0), options.as_ref()).map(|made| call.give(made))
        })
      }),
      ("wrap", 2, |call| {
        with!(
          call,
          k,
          wrapped(k, call.arg_ref(0), call.arg(1).as_object()).map(|made| call.give(made))
        )
      }),
      ("_fromList", 2, |call| {
        with!(call, k, {
          let Some(state) = k.s.states.of(k.here(call.arg_ref(1)).to_own()) else {
            return call.answer(rquickjs::Null);
          };
          let asked = call.arg_ref(0).as_number().filter(|count| *count > 0.0);
          #[allow(clippy::cast_possible_truncation)] // A length.
          let count = asked.map_or(state.length.get(), |count| (count as i64).min(state.length.get()));
          let taken = take(k, &state, count)?;
          Ok(call.give(taken.unwrap_or_else(|| k.engine().null())))
        })
      }),
    ],
  )?;
  Ok(class)
}

/// `Readable.wrap(source, options)`: a stream of ours over an old one.
pub(super) fn wrapped<'a, 'js>(k: K<'a, 'js>, source: Ref<'_, '_>, options: Option<&Object<'js>>) -> Result<Own<'a>> {
  let source = k.here(source);
  let given = Object::new(k.ctx.clone())?;
  let mut mode = source.get(k.s.n.readable_object_mode.id())?;
  if mode.by_ref().is_nullish() {
    mode = source.get(k.s.n.object_mode.id())?;
  }
  given.set(
    k.s.n.object_mode.atom(),
    mode.by_ref().is_nullish() || mode.by_ref().is_true(),
  )?;
  if let Some(options) = options {
    for entry in options.props::<String, Value<'js>>() {
      let (name, value) = entry?;
      given.set(name, value)?;
    }
  }
  let held = [source.to_value(k.ctx)];
  given.set(
    "destroy",
    native(k.ctx, "destroy", 2, &held, |call| {
      with!(
        call,
        k,
        super::destroy::destroyer(k, call.held_ref(0), call.arg_ref(0))?
      );
      call
        .arg_ref(1)
        .call(call.engine().undefined().by_ref(), &[call.arg_ref(0)])?;
      call.undefined()
    })?,
  )?;
  let made = Object::new_proto(k.ctx.clone(), Some(&k.s.readable))?;
  init(k, &made, Some(&given))?;
  let wrap = Ref::of(k.s.readable.as_value()).to_value(k.ctx);
  let wrap: Value<'js> = wrap.get::<Object<'js>>()?.read("wrap")?;
  Ref::of(&wrap).call(Ref::of(made.as_value()), &[source])?;
  Ok(Own::from_value(made.into_value(), k.engine()))
}

const METHODS: &[(&str, i32, Native)] = &[
  ("destroy", 2, |call| {
    with!(call, k, destroy(k, call.this_ref(), call.arg_ref(0), call.arg_ref(1))?);
    Ok(call.this())
  }),
  ("_undestroy", 0, |call| {
    with!(call, k, undestroy(k, call.this_ref())?);
    call.undefined()
  }),
  ("_destroy", 2, DEFAULT),
  ("push", 2, |call| {
    let more = with!(
      call,
      k,
      push(k, call.this_ref(), call.arg_ref(0), call.arg_ref(1), false)?
    );
    call.answer(more)
  }),
  ("unshift", 2, |call| {
    let more = with!(
      call,
      k,
      push(k, call.this_ref(), call.arg_ref(0), call.arg_ref(1), true)?
    );
    call.answer(more)
  }),
  ("isPaused", 0, |call| {
    with!(call, k, {
      let state = k.readable_of(call.this_ref())?;
      call.answer(state.has(PAUSED) || state.is(HAS_FLOWING | FLOWING, HAS_FLOWING))
    })
  }),
  ("setEncoding", 1, set_encoding),
  ("read", 1, |call| {
    let given = call.arg_ref(0);
    let count = match given.as_number() {
      _ if given.is_undefined() => None,
      Some(count) if count.is_nan() => None,
      Some(count) => Some(count.trunc()),
      // As `parseInt` reads it.
      None => {
        let text = crate::node::render::text_of(&call.arg(0)).unwrap_or_default();
        let digits: String = text
          .trim_start()
          .chars()
          .enumerate()
          .take_while(|(at, one)| one.is_ascii_digit() || (*at == 0 && matches!(one, '-' | '+')))
          .map(|(_, one)| one)
          .collect();
        digits.parse().ok()
      },
    };
    with!(call, k, {
      let chunk = read(k, call.this_ref(), count)?;
      Ok(call.give(chunk.unwrap_or_else(|| k.engine().null())))
    })
  }),
  ("_read", 1, |call| {
    Err(coded(
      call.ctx(),
      "Error",
      "ERR_METHOD_NOT_IMPLEMENTED",
      "The _read() method is not implemented",
    ))
  }),
  ("pipe", 2, pipe),
  ("unpipe", 1, unpipe),
  ("on", 2, on),
  ("removeListener", 2, remove_listener),
  ("removeAllListeners", 1, remove_all),
  ("resume", 0, |call| {
    with!(call, k, resume(k, call.this_ref())?);
    Ok(call.this())
  }),
  ("pause", 0, |call| {
    with!(call, k, pause(k, call.this_ref())?);
    Ok(call.this())
  }),
  ("wrap", 1, wrap),
  ("iterator", 1, |call| {
    let options = check::options(call.ctx(), &call.arg(0), "options")?;
    with!(
      call,
      k,
      iterate::iterator(k, call.this_ref(), options.as_ref()).map(|made| call.give(made))
    )
  }),
  ("compose", 2, |call| {
    with!(
      call,
      k,
      super::compose::compose_onto(k, &call).map(|made| call.give(made))
    )
  }),
];

/// Read something of the state, or `none` where there is no state.
fn of_state<'js>(call: &Call<'_, 'js>, read: fn(&State) -> bool) -> Result<Value<'js>> {
  with!(call, k, {
    let state = k.r(call.this_ref())?;
    call.answer(state.is_some_and(|state| read(&state)))
  })
}

type Accessor = (&'static str, Native, Option<Native>);

const ACCESSORS: &[Accessor] = &[
  (
    "readable",
    |call| {
      of_state(&call, |state| {
        state.able.get() != Some(false) && !state.has(DESTROYED | ERROR_EMITTED | END_EMITTED)
      })
    },
    Some(|call| {
      with!(call, k, {
        if let Some(state) = k.r(call.this_ref())? {
          state.able.set(Some(call.arg_ref(0).is_true()));
        }
      });
      call.undefined()
    }),
  ),
  (
    "readableDidRead",
    |call| of_state(&call, |state| state.has(DATA_EMITTED)),
    None,
  ),
  (
    "readableAborted",
    |call| {
      of_state(&call, |state| {
        state.able.get() != Some(false) && state.has(DESTROYED | ERRORED) && !state.has(END_EMITTED)
      })
    },
    None,
  ),
  (
    "readableHighWaterMark",
    |call| {
      with!(
        call,
        k,
        call.answer(k.r(call.this_ref())?.map(|state| state.mark.get()))
      )
    },
    None,
  ),
  (
    "readableBuffer",
    |call| {
      with!(
        call,
        k,
        match k.r(call.this_ref())? {
          Some(state) => Ok(call.give(state::chunks(k, &state)?)),
          None => call.undefined(),
        }
      )
    },
    None,
  ),
  (
    "readableFlowing",
    |call| {
      with!(
        call,
        k,
        match k.r(call.this_ref())? {
          Some(state) if state.has(HAS_FLOWING) => call.answer(state.has(FLOWING)),
          _ => call.answer(rquickjs::Null),
        }
      )
    },
    Some(|call| {
      with!(call, k, {
        if let Some(state) = k.r(call.this_ref())? {
          let flowing = call.arg_ref(0);
          state.put(HAS_FLOWING, !flowing.is_nullish());
          state.put(FLOWING, flowing.is_true());
        }
      });
      call.undefined()
    }),
  ),
  (
    "readableLength",
    |call| {
      with!(
        call,
        k,
        call.answer(k.r(call.this_ref())?.map(|state| state.length.get() as f64))
      )
    },
    None,
  ),
  (
    "readableObjectMode",
    |call| of_state(&call, |state| state.has(OBJECT_MODE)),
    None,
  ),
  (
    "readableEncoding",
    |call| {
      with!(
        call,
        k,
        match k.r(call.this_ref())? {
          Some(state) if !state.encoding.is_empty() => Ok(call.give(state.encoding.get(k.engine()))),
          _ => call.answer(rquickjs::Null),
        }
      )
    },
    None,
  ),
  (
    "errored",
    |call| {
      with!(
        call,
        k,
        match k.r(call.this_ref())? {
          Some(state) => Ok(call.give(state.error(k.engine()))),
          None => call.answer(rquickjs::Null),
        }
      )
    },
    None,
  ),
  ("closed", |call| of_state(&call, |state| state.has(CLOSED)), None),
  (
    "destroyed",
    |call| of_state(&call, |state| state.has(DESTROYED)),
    Some(|call| {
      with!(call, k, {
        if let Some(state) = k.r(call.this_ref())? {
          state.put(DESTROYED, call.arg_ref(0).is_true());
        }
      });
      call.undefined()
    }),
  ),
  (
    "readableEnded",
    |call| of_state(&call, |state| state.has(END_EMITTED)),
    None,
  ),
];
