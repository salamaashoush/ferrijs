//! Node's `internal/streams/writable`.

use rquickjs::{Ctx, Function, Object, Result, Value};

use super::destroy::{DEFAULT, DISPOSE, destroy, error_or_destroy, multiple_callback, stream_destroyed, undestroy};
use super::readable::{finish_init, made, take_methods};
use super::state::{
  AUTO_DESTROY, CLOSE_EMITTED, CLOSED, CONSTRUCTED, DESTROYED, ERROR_EMITTED, ERRORED, OBJECT_MODE, State, make,
  reading, set_default_encoding, writes,
  writing::{
    AFTER_WRITE_PENDING, AFTER_WRITE_TICK, ALL_BUFFERS, BUFFER_PROCESSING, CORKED, DECODE_STRINGS, ENDED, ENDING,
    EXPECT_WRITE_CB, FINAL_CALLED, FINISHED, NEED_DRAIN, PREFINISHED, SYNC, WRITING,
  },
};
use super::{K, Stated, state, with, within};
use crate::node::coded;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, accessor, class, methods, native, native_raw};
use crate::utils::raw::{Own, Ref};

pub(super) fn constructed(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>) -> Result<()> {
  if !state.has(WRITING) {
    clear_buffer(k, stream, state)?;
  }
  if state.has(ENDING) {
    finish_maybe(k, stream, state, false)?;
  }
  Ok(())
}

/// `stream.write(chunk)`, without the call where `write` is ours.
pub(super) fn call_write(k: K<'_, '_>, stream: Ref<'_, '_>, chunk: Ref<'_, '_>) -> Result<bool> {
  let write = k.here(stream).get(k.s.n.write.id())?;
  if write.by_ref().is_same(Ref::of(&k.s.ours.write)) {
    let nothing = k.engine().undefined();
    return Ok(matches!(
      self::write(k, stream, chunk, nothing.by_ref(), nothing.by_ref())?,
      Wrote::More(true)
    ));
  }
  let more = write.by_ref().call(stream, &[chunk])?;
  Ok(!more.by_ref().is_bool() || more.by_ref().is_true())
}

pub(super) enum Wrote<'a> {
  /// Whether there is room for more.
  More(bool),
  Failed(Own<'a>),
}

pub(super) fn write<'a>(
  k: K<'a, '_>,
  stream: Ref<'_, '_>,
  chunk: Ref<'_, '_>,
  encoding: Ref<'_, '_>,
  callback: Ref<'_, '_>,
) -> Result<Wrote<'a>> {
  let state = &k.writable_of(stream)?;
  if chunk.is_null() {
    return Err(coded(
      k.ctx,
      "TypeError",
      "ERR_STREAM_NULL_VALUES",
      "May not write null values to stream",
    ));
  }
  let nothing = k.engine().undefined();
  let callback = if callback.is_function() {
    k.here(callback)
  } else {
    nothing.by_ref()
  };
  let as_buffer = Ref::of(k.s.n.buffer.value());
  let mut chunk = k.here(chunk).to_own();
  let mut encoding = k.here(encoding).to_own();
  if !state.has(OBJECT_MODE) {
    if !encoding.by_ref().is_true() {
      encoding = state::default_encoding(k, state);
    } else if !encoding.by_ref().is(as_buffer) && !k.is_encoding(encoding.by_ref())? {
      return Err(k.unknown_encoding(encoding.by_ref()));
    }
    if chunk.by_ref().is_string() {
      if encoding.by_ref().is(as_buffer) {
        return Err(k.unknown_encoding(encoding.by_ref()));
      }
      if state.has(DECODE_STRINGS) {
        chunk = k.buffer_from(chunk.by_ref(), encoding.by_ref())?;
        encoding = k.here(as_buffer).to_own();
      }
    } else {
      if !k.is_buffer(chunk.by_ref())? {
        let Some(view) = k.view(chunk.by_ref())? else {
          return Err(k.throw(k.invalid_chunk(chunk.by_ref())?));
        };
        chunk = view;
      }
      encoding = k.here(as_buffer).to_own();
    }
  }
  if state.has(ENDING | DESTROYED) {
    let error = if state.has(ENDING) {
      k.error("Error", "ERR_STREAM_WRITE_AFTER_END", "write after end")?
    } else {
      stream_destroyed(k, "write")?
    };
    if callback.is_function() {
      k.tick_call(callback, &[error.by_ref()])?;
    }
    error_or_destroy(k, stream, error.by_ref(), true)?;
    return Ok(Wrote::Failed(error));
  }
  state.callbacks.set(state.callbacks.get() + 1);
  let length = if state.has(OBJECT_MODE) {
    1
  } else {
    k.size(chunk.by_ref())?
  };
  state.add_length(length);
  if state.is(WRITING | ERRORED | CORKED | CONSTRUCTED, CONSTRUCTED) {
    do_write(k, stream, state, length, chunk.by_ref(), encoding.by_ref(), callback)?;
  } else {
    state.buffer(chunk.by_ref(), encoding.by_ref(), callback);
    if !encoding.by_ref().is(as_buffer) {
      state.unset(ALL_BUFFERS);
    }
  }
  let more = state.is_below() || state.length.get() == 0;
  if !more {
    state.set(NEED_DRAIN);
  }
  Ok(Wrote::More(more && !state.has(DESTROYED | ERRORED)))
}

/// What a `_write` calls as it is done.
pub(super) fn on_write<'a>(k: K<'a, '_>, stream: Ref<'_, '_>, state: &State) -> Result<Own<'a>> {
  if state.on_write.is_empty() {
    let made = native_raw(k.engine(), c"", 1, &[stream], |call| {
      with!(call, k, wrote(k, call.held_ref(0), call.arg_ref(0))?);
      call.undefined()
    })?;
    state.on_write.put(made);
  }
  Ok(state.on_write.get(k.engine()))
}

fn do_write(
  k: K<'_, '_>,
  stream: Ref<'_, '_>,
  state: &Stated<'_>,
  length: i64,
  chunk: Ref<'_, '_>,
  encoding: Ref<'_, '_>,
  callback: Ref<'_, '_>,
) -> Result<()> {
  state.write_length.set(length);
  state.callback.put(callback.to_own());
  state.set(WRITING | SYNC | EXPECT_WRITE_CB);
  let write = k.here(stream).get(k.s.n.write_.id())?;
  let done = if write.by_ref().is_same(Ref::of(&k.s.ours.transform_write)) {
    super::duplex::transform(k, stream, chunk, encoding, None)
  } else {
    let on_write = on_write(k, stream, state)?;
    write
      .by_ref()
      .call(stream, &[chunk, encoding, on_write.by_ref()])
      .map(|_| ())
  };
  done?;
  state.unset(SYNC);
  Ok(())
}

/// A write is done.
pub(super) fn wrote(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>) -> Result<()> {
  let state = &k.writable_of(stream)?;
  if !state.has(EXPECT_WRITE_CB) {
    let error = multiple_callback(k)?;
    return error_or_destroy(k, stream, error.by_ref(), false);
  }
  let sync = state.has(SYNC);
  let callback = state.callback.take(k.engine());
  let callback = callback.by_ref();
  state.unset(WRITING | EXPECT_WRITE_CB);
  state.add_length(-state.write_length.replace(0));
  if error.is_true() {
    if !state.has(ERRORED) {
      state.set_error(error);
    }
    if let Some(readable) = k.r(stream)?
      && !readable.has(ERRORED)
    {
      readable.set_error(error);
    }
    if sync {
      return k.tick(
        |ctx, args| within!(ctx, k, write_failed(k, args[0], args[1], args[2])),
        &[stream, error, callback],
      );
    }
    return write_failed(k, stream, error, callback);
  }
  if state.buffered() > 0 {
    clear_buffer(k, stream, state)?;
  }
  if !sync {
    return after_write(k, stream, state, 1, callback);
  }
  let silent = !callback.is_function();
  let needs = (state.has(NEED_DRAIN) && state.length.get() == 0) || state.has(DESTROYED) || !silent;
  if state.has(AFTER_WRITE_TICK) && !silent && state.after_callback.get(k.engine()).by_ref().is_same(callback) {
    state.after_count.set(state.after_count.get() + 1);
    return Ok(());
  }
  if needs && (!silent || !state.has(AFTER_WRITE_PENDING)) {
    state.set(AFTER_WRITE_PENDING);
    if !silent && !state.has(AFTER_WRITE_TICK) {
      // Those that end in the same go and call the same are told together.
      state.set(AFTER_WRITE_TICK);
      state.after_callback.put(callback.to_own());
      state.after_count.set(1);
      return k.tick(
        |ctx, args| {
          within!(ctx, k, {
            let state = &k.writable_of(args[0])?;
            state.unset(AFTER_WRITE_TICK);
            let callback = state.after_callback.take(k.engine());
            after_write(k, args[0], state, state.after_count.replace(0), callback.by_ref())
          })
        },
        &[stream],
      );
    }
    return k.tick(
      |ctx, args| {
        within!(ctx, k, {
          let state = &k.writable_of(args[0])?;
          after_write(k, args[0], state, 1, args[1])
        })
      },
      &[stream, callback],
    );
  }
  state.callbacks.set(state.callbacks.get() - 1);
  if state.has(ENDING) {
    finish_maybe(k, stream, state, true)?;
  }
  Ok(())
}

fn write_failed(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>, callback: Ref<'_, '_>) -> Result<()> {
  let state = &k.writable_of(stream)?;
  state.callbacks.set(state.callbacks.get() - 1);
  if callback.is_function() {
    k.call(callback, &[error])?;
  }
  // The rest of them, which would only end the stream and have it fail again.
  error_buffer(k, state)?;
  error_or_destroy(k, stream, error, false)
}

fn after_write(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>, count: i32, callback: Ref<'_, '_>) -> Result<()> {
  state.unset(AFTER_WRITE_PENDING);
  if state.is(ENDING | NEED_DRAIN | DESTROYED, NEED_DRAIN) && state.length.get() == 0 {
    state.unset(NEED_DRAIN);
    k.emit(stream, &k.s.n.drain, &[])?;
  }
  for _ in 0..count {
    state.callbacks.set(state.callbacks.get() - 1);
    if callback.is_function() {
      k.call(callback, &[k.engine().null().by_ref()])?;
    }
  }
  if state.has(DESTROYED) {
    error_buffer(k, state)?;
  }
  if state.has(ENDING) {
    finish_maybe(k, stream, state, true)?;
  }
  Ok(())
}

/// Tell every write that waits, and every `end`, that it will not be.
fn error_buffer(k: K<'_, '_>, state: &Stated<'_>) -> Result<()> {
  if state.has(WRITING) {
    return Ok(());
  }
  let why = |what: &str| {
    if state.has(ERRORED) {
      Ok(state.error(k.engine()))
    } else {
      stream_destroyed(k, what)
    }
  };
  while let Some(write) = state.next_write(k.engine()) {
    let length = if state.has(OBJECT_MODE) {
      1
    } else {
      k.size(write.chunk.by_ref())?
    };
    state.add_length(-length);
    if write.callback.by_ref().is_function() {
      k.call(write.callback.by_ref(), &[why("write")?.by_ref()])?;
    }
  }
  if state.is_finishing() {
    call_finishing(k, state, why("end")?.by_ref())?;
  }
  state.set(ALL_BUFFERS);
  Ok(())
}

fn call_finishing(k: K<'_, '_>, state: &State, error: Ref<'_, '_>) -> Result<()> {
  for callback in state.finishing(k.engine()) {
    k.call(callback.by_ref(), &[error])?;
  }
  Ok(())
}

/// Write what waited.
fn clear_buffer(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>) -> Result<()> {
  if state.has(DESTROYED | BUFFER_PROCESSING | CORKED) || !state.has(CONSTRUCTED) || state.buffered() == 0 {
    return Ok(());
  }
  state.set(BUFFER_PROCESSING);
  let together = if state.buffered() > 1 {
    let writev = k.here(stream).get(k.s.n.writev_.id())?;
    writev.by_ref().is_true().then_some(writev)
  } else {
    None
  };
  if let Some(writev) = together {
    write_together(k, stream, state, writev.by_ref())?;
  } else {
    while !state.has(WRITING) {
      let Some(write) = state.next_write(k.engine()) else {
        break;
      };
      let length = if state.has(OBJECT_MODE) {
        1
      } else {
        k.size(write.chunk.by_ref())?
      };
      if state.has(DESTROYED) {
        state.write_length.set(length);
        state.callback.put(write.callback);
        state.set(WRITING | SYNC | EXPECT_WRITE_CB);
        let error = stream_destroyed(k, "write")?;
        wrote(k, stream, error.by_ref())?;
        state.unset(SYNC);
      } else {
        do_write(
          k,
          stream,
          state,
          length,
          write.chunk.by_ref(),
          write.encoding.by_ref(),
          write.callback.by_ref(),
        )?;
      }
    }
    if state.buffered() == 0 {
      state.set(ALL_BUFFERS);
    }
  }
  state.unset(BUFFER_PROCESSING);
  Ok(())
}

fn write_together(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>, writev: Ref<'_, '_>) -> Result<()> {
  let chunks = Own::from_value(writes(k, state)?, k.engine());
  chunks
    .by_ref()
    .set(k.s.n.all_buffers.id(), k.engine().bool(state.has(ALL_BUFFERS)))?;
  let mut callbacks = Vec::new();
  while let Some(write) = state.next_write(k.engine()) {
    state.callbacks.set(state.callbacks.get() - 1);
    if write.callback.by_ref().is_function() {
      callbacks.push(write.callback);
    }
  }
  state.callbacks.set(state.callbacks.get() + 1);
  let callback = match callbacks.len() {
    0 => k.engine().undefined(),
    1 => callbacks.remove(0),
    _ => {
      let all = k
        .engine()
        .list(&callbacks.iter().map(Own::by_ref).collect::<Vec<_>>())?;
      native_raw(k.engine(), c"", 1, &[all.by_ref()], |call| {
        let all = call.held_ref(0);
        for at in 0..all.len()? {
          all
            .at(at)?
            .by_ref()
            .call(call.engine().undefined().by_ref(), &[call.arg_ref(0)])?;
        }
        call.undefined()
      })?
    },
  };
  state.write_length.set(state.length.get());
  state.callback.put(callback);
  state.set(WRITING | SYNC | EXPECT_WRITE_CB);
  if state.has(DESTROYED) {
    let error = stream_destroyed(k, "write")?;
    wrote(k, stream, error.by_ref())?;
  } else {
    let on_write = on_write(k, stream, state)?;
    writev.call(stream, &[chunks.by_ref(), on_write.by_ref()])?;
  }
  state.unset(SYNC);
  state.set(ALL_BUFFERS);
  Ok(())
}

pub(super) fn end<'js>(call: &Call<'_, 'js>) -> Result<Value<'js>> {
  with!(call, k, {
    let stream = k.here(call.this_ref());
    let state = &k.writable_of(stream)?;
    let nothing = k.engine().undefined();
    let nothing = nothing.by_ref();
    let (mut chunk, mut encoding, mut callback) = (call.arg_ref(0), call.arg_ref(1), call.arg_ref(2));
    if chunk.is_function() {
      (chunk, encoding, callback) = (nothing, nothing, chunk);
    } else if encoding.is_function() {
      (encoding, callback) = (nothing, encoding);
    }
    let mut failed = None;
    if !chunk.is_nullish()
      && let Wrote::Failed(error) = write(k, stream, chunk, encoding, nothing)?
    {
      failed = Some(error);
    }
    // `end` uncorks, however often it was corked.
    if state.has(CORKED) {
      state.corked.set(1);
      uncork(k, stream, state)?;
    }
    if failed.is_some() {
      // It is over already, for that reason.
    } else if !state.has(ENDING | ERRORED) {
      state.set(ENDING);
      finish_maybe(k, stream, state, true)?;
      state.set(ENDED);
    } else if state.has(FINISHED) {
      failed = Some(k.error(
        "Error",
        "ERR_STREAM_ALREADY_FINISHED",
        "Cannot call end after a stream was finished",
      )?);
    } else if state.has(DESTROYED) {
      failed = Some(stream_destroyed(k, "end")?);
    }
    if callback.is_function() {
      if let Some(error) = failed {
        k.tick_call(callback, &[error.by_ref()])?;
      } else if state.has(ERRORED) {
        k.tick_call(callback, &[state.error(k.engine()).by_ref()])?;
      } else if state.has(FINISHED) {
        k.tick_call(callback, &[k.engine().null().by_ref()])?;
      } else {
        state.finish_with(callback);
      }
    }
    Ok(call.this())
  })
}

fn uncork(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>) -> Result<()> {
  if state.corked.get() > 0 {
    state.corked.set(state.corked.get() - 1);
    if state.corked.get() == 0 {
      state.unset(CORKED);
    }
    if !state.has(WRITING) {
      clear_buffer(k, stream, state)?;
    }
  }
  Ok(())
}

fn needs_finish(state: &State) -> bool {
  const OVER: u32 = ENDING | DESTROYED | CONSTRUCTED | FINISHED | WRITING | ERROR_EMITTED | CLOSE_EMITTED | ERRORED;
  state.is(OVER, ENDING | CONSTRUCTED) && state.buffered() == 0 && state.length.get() == 0
}

fn finish_maybe(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>, sync: bool) -> Result<()> {
  if !needs_finish(state) {
    return Ok(());
  }
  prefinish(k, stream, state)?;
  if state.callbacks.get() != 0 {
    return Ok(());
  }
  if sync {
    state.callbacks.set(1);
    return k.tick(
      |ctx, args| {
        within!(ctx, k, {
          let state = &k.writable_of(args[0])?;
          if needs_finish(state) {
            finish(k, args[0], state)
          } else {
            state.callbacks.set(state.callbacks.get() - 1);
            Ok(())
          }
        })
      },
      &[stream],
    );
  }
  if needs_finish(state) {
    state.callbacks.set(1);
    finish(k, stream, state)?;
  }
  Ok(())
}

fn prefinish(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>) -> Result<()> {
  if state.has(PREFINISHED | FINAL_CALLED) {
    return Ok(());
  }
  let last = k.here(stream).get(k.s.n.final_.id())?;
  if !last.by_ref().is_function() || state.has(DESTROYED) {
    state.set(FINAL_CALLED | PREFINISHED);
    k.emit(stream, &k.s.n.prefinish, &[])?;
    return Ok(());
  }
  state.set(FINAL_CALLED | SYNC);
  state.callbacks.set(state.callbacks.get() + 1);
  let done = native_raw(k.engine(), c"", 1, &[stream], |call| {
    with!(call, k, finalized(k, call.held_ref(0), call.arg_ref(0))?);
    call.undefined()
  })?;
  if let Err(error) = last.by_ref().call(stream, &[done.by_ref()]) {
    let error = k.caught(error)?;
    finalized(k, stream, error.by_ref())?;
  }
  state.unset(SYNC);
  Ok(())
}

/// `_final` is done.
fn finalized(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>) -> Result<()> {
  let state = &k.writable_of(stream)?;
  if state.has(PREFINISHED) {
    if error.is_nullish() {
      let twice = multiple_callback(k)?;
      return error_or_destroy(k, stream, twice.by_ref(), false);
    }
    return error_or_destroy(k, stream, error, false);
  }
  state.callbacks.set(state.callbacks.get() - 1);
  if error.is_true() {
    call_finishing(k, state, error)?;
    return error_or_destroy(k, stream, error, state.has(SYNC));
  }
  if needs_finish(state) {
    state.set(PREFINISHED);
    k.emit(stream, &k.s.n.prefinish, &[])?;
    // Told of on a later tick, however long `_final` took.
    state.callbacks.set(state.callbacks.get() + 1);
    k.tick(
      |ctx, args| {
        within!(ctx, k, {
          let state = &k.writable_of(args[0])?;
          finish(k, args[0], state)
        })
      },
      &[stream],
    )?;
  }
  Ok(())
}

fn finish(k: K<'_, '_>, stream: Ref<'_, '_>, state: &Stated<'_>) -> Result<()> {
  state.callbacks.set(state.callbacks.get() - 1);
  state.set(FINISHED);
  call_finishing(k, state, k.engine().null().by_ref())?;
  k.emit(stream, &k.s.n.finish, &[])?;
  if state.has(AUTO_DESTROY) {
    let ends = k.r(stream)?.is_none_or(|readable| {
      readable.has(AUTO_DESTROY) && (readable.has(reading::END_EMITTED) || readable.able.get() == Some(false))
    });
    if ends {
      k.here(stream).invoke(k.s.n.destroy.id(), &[])?;
    }
  }
  Ok(())
}

pub(super) fn init<'js>(k: K<'_, 'js>, made: &Object<'js>, options: Option<&Object<'js>>) -> Result<()> {
  let state = make(k, options, false, false)?;
  Ref::of(made.as_value()).define(k.s.n.w.id(), state.into_object())?;
  if let Some(options) = options {
    take_methods(k, made, options, WRITE_METHODS)?;
  }
  finish_init(k, made, options)
}

const WRITE_METHODS: &[(&str, &str)] = &[
  ("write", "_write"),
  ("writev", "_writev"),
  ("destroy", "_destroy"),
  ("final", "_final"),
  ("construct", "_construct"),
];

pub(super) fn define<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>, state: &Object<'js>) -> Result<Function<'js>> {
  let states = state::define_writable(ctx, state)?;
  let class = class(ctx, "Writable", 1, prototype, &[], |call| {
    let made = made(&call)?;
    with!(call, k, init(k, &made, call.arg(0).as_object())?);
    call.answer(made)
  })?;
  class.set("WritableState", states)?;
  // A duplex is one too, though it does not inherit from it.
  let is_one = native(ctx, "[Symbol.hasInstance]", 1, &[], |call| {
    with!(call, k, {
      let (class, one) = (k.here(call.this_ref()), k.here(call.arg_ref(0)));
      let prototype = class.get(k.s.n.prototype.id())?;
      if one.inherits(prototype.by_ref())? {
        return call.answer(true);
      }
      let writable = prototype.by_ref().is_same(Ref::of(k.s.writable.as_value()));
      call.answer(writable && one.is_object() && k.w(one)?.is_some())
    })
  })?;
  class.prop(
    rquickjs::atom::PredefinedAtom::SymbolHasInstance,
    rquickjs::object::Property::from(is_one),
  )?;
  methods(prototype, true, METHODS)?;
  prototype.set("_writev", rquickjs::Null)?;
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
  let readable = Value::new_bool(ctx.clone(), false);
  prototype.set(
    symbol.get::<_, Value<'js>>("asyncDispose")?,
    native(ctx, "", 0, &[readable], DISPOSE)?,
  )?;
  accessors(prototype)?;
  Ok(class)
}

fn accessors(prototype: &Object<'_>) -> Result<()> {
  for (name, read, write) in ACCESSORS {
    accessor(prototype, false, name, &[], *read, *write)?;
  }
  Ok(())
}

/// Those a duplex takes: the rest it has from its readable side.
pub(super) fn accessors_but_shared(prototype: &Object<'_>) -> Result<()> {
  for (name, read, write) in ACCESSORS {
    if name.starts_with("writable") {
      accessor(prototype, false, name, &[], *read, *write)?;
    }
  }
  Ok(())
}

const METHODS: &[(&str, i32, Native)] = &[
  ("pipe", 0, |call| {
    with!(call, k, {
      let error = k.error("Error", "ERR_STREAM_CANNOT_PIPE", "Cannot pipe, not readable")?;
      error_or_destroy(k, call.this_ref(), error.by_ref(), false)?;
    });
    call.undefined()
  }),
  ("write", 3, |call| {
    let (mut encoding, mut callback) = (call.arg_ref(1), call.arg_ref(2));
    let nothing = call.engine().undefined();
    if encoding.is_function() {
      (encoding, callback) = (nothing.by_ref(), encoding);
    }
    let more = with!(
      call,
      k,
      matches!(
        write(k, call.this_ref(), call.arg_ref(0), encoding, callback)?,
        Wrote::More(true)
      )
    );
    call.answer(more)
  }),
  ("cork", 0, |call| {
    with!(call, k, {
      let state = k.writable_of(call.this_ref())?;
      state.set(CORKED);
      state.corked.set(state.corked.get() + 1);
    });
    call.undefined()
  }),
  ("uncork", 0, |call| {
    with!(call, k, uncork(k, call.this_ref(), &k.writable_of(call.this_ref())?)?);
    call.undefined()
  }),
  ("setDefaultEncoding", 1, |call| {
    with!(call, k, {
      let mut encoding = call.arg(0);
      if encoding.is_string() {
        let lower = crate::node::render::text_of(&encoding)?.to_lowercase();
        encoding = rquickjs::String::from_str(k.ctx.clone(), &lower)?.into_value();
      }
      if !k.is_encoding(Ref::of(&encoding))? {
        return Err(k.unknown_encoding(Ref::of(&encoding)));
      }
      set_default_encoding(k, &*k.writable_of(call.this_ref())?, Ref::of(&encoding))?;
    });
    Ok(call.this())
  }),
  ("_write", 3, |call| {
    with!(call, k, {
      let stream = k.here(call.this_ref());
      let writev = stream.get(k.s.n.writev_.id())?;
      if !writev.by_ref().is_true() {
        return Err(coded(
          k.ctx,
          "Error",
          "ERR_METHOD_NOT_IMPLEMENTED",
          "The _write() method is not implemented",
        ));
      }
      let one = Object::new(k.ctx.clone())?;
      one.write("chunk", call.arg(0))?;
      one.write("encoding", call.arg(1))?;
      let list = k.engine().list(&[Ref::of(one.as_value())])?;
      writev.by_ref().call(stream, &[list.by_ref(), call.arg_ref(2)])?;
    });
    call.undefined()
  }),
  ("end", 3, |call| end(&call)),
  ("destroy", 2, |call| {
    with!(
      call,
      k,
      destroy_writable(k, call.this_ref(), call.arg_ref(0), call.arg_ref(1))?
    );
    Ok(call.this())
  }),
  ("_undestroy", 0, |call| {
    with!(call, k, undestroy(k, call.this_ref())?);
    call.undefined()
  }),
  ("_destroy", 2, DEFAULT),
];

pub(super) fn destroy_writable(
  k: K<'_, '_>,
  stream: Ref<'_, '_>,
  error: Ref<'_, '_>,
  callback: Ref<'_, '_>,
) -> Result<()> {
  if let Some(state) = k.w(stream)?
    && !state.has(DESTROYED)
    && (state.buffered() > 0 || state.is_finishing())
  {
    k.tick(
      |ctx, args| within!(ctx, k, error_buffer(k, &k.writable_of(args[0])?)),
      &[stream],
    )?;
  }
  destroy(k, stream, error, callback)
}

fn of_state<'js>(call: &Call<'_, 'js>, read: fn(&State) -> bool) -> Result<Value<'js>> {
  with!(call, k, {
    let state = k.w(call.this_ref())?;
    call.answer(state.is_some_and(|state| read(&state)))
  })
}

const ACCESSORS: &[(&str, Native, Option<Native>)] = &[
  ("closed", |call| of_state(&call, |state| state.has(CLOSED)), None),
  (
    "destroyed",
    |call| of_state(&call, |state| state.has(DESTROYED)),
    Some(|call| {
      with!(call, k, {
        if let Some(state) = k.w(call.this_ref())? {
          state.put(DESTROYED, call.arg_ref(0).is_true());
        }
      });
      call.undefined()
    }),
  ),
  (
    "writable",
    |call| {
      of_state(&call, |state| {
        state.able.get() != Some(false) && !state.has(ENDING | ENDED | DESTROYED | ERRORED)
      })
    },
    Some(|call| {
      with!(call, k, {
        if let Some(state) = k.w(call.this_ref())? {
          state.able.set(Some(call.arg_ref(0).is_true()));
        }
      });
      call.undefined()
    }),
  ),
  (
    "writableFinished",
    |call| of_state(&call, |state| state.has(FINISHED)),
    None,
  ),
  (
    "writableObjectMode",
    |call| of_state(&call, |state| state.has(OBJECT_MODE)),
    None,
  ),
  (
    "writableBuffer",
    |call| {
      with!(
        call,
        k,
        match k.w(call.this_ref())? {
          Some(state) => writes(k, &state),
          None => call.undefined(),
        }
      )
    },
    None,
  ),
  ("writableEnded", |call| of_state(&call, |state| state.has(ENDING)), None),
  (
    "writableNeedDrain",
    |call| of_state(&call, |state| state.is(DESTROYED | ENDING | NEED_DRAIN, NEED_DRAIN)),
    None,
  ),
  (
    "writableHighWaterMark",
    |call| {
      with!(
        call,
        k,
        call.answer(k.w(call.this_ref())?.map(|state| state.mark.get()))
      )
    },
    None,
  ),
  (
    "writableCorked",
    |call| {
      with!(
        call,
        k,
        call.answer(k.w(call.this_ref())?.map_or(0, |state| state.corked.get()))
      )
    },
    None,
  ),
  (
    "writableLength",
    |call| {
      with!(
        call,
        k,
        call.answer(k.w(call.this_ref())?.map(|state| state.length.get() as f64))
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
        match k.w(call.this_ref())? {
          Some(state) => Ok(call.give(state.error(k.engine()))),
          None => call.answer(rquickjs::Null),
        }
      )
    },
    None,
  ),
  (
    "writableAborted",
    |call| {
      of_state(&call, |state| {
        state.able.get() != Some(false) && state.has(DESTROYED | ERRORED) && !state.has(FINISHED)
      })
    },
    None,
  ),
];
