//! What a stream's side keeps: Node's `ReadableState` and `WritableState`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::CStr;

use rquickjs::{Ctx, Function, Object, Result, Value, qjs};

use super::{K, Stated, streams, with};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::kept::{Held, Slot};
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, accessor, class, methods};
use crate::utils::raw::{Engine, Own, Ref};

/// The bits both sides have.
pub(super) const OBJECT_MODE: u32 = 1;
pub(super) const ERROR_EMITTED: u32 = 1 << 1;
pub(super) const AUTO_DESTROY: u32 = 1 << 2;
pub(super) const EMIT_CLOSE: u32 = 1 << 3;
pub(super) const DESTROYED: u32 = 1 << 4;
pub(super) const CLOSED: u32 = 1 << 5;
pub(super) const CLOSE_EMITTED: u32 = 1 << 6;
pub(super) const ERRORED: u32 = 1 << 7;
pub(super) const CONSTRUCTED: u32 = 1 << 8;
/// `destroy` was called before the stream was constructed.
pub(super) const DESTROY_WAITS: u32 = 1 << 31;

/// The bits of a readable side.
pub(super) mod reading {
  pub const ENDED: u32 = 1 << 9;
  pub const END_EMITTED: u32 = 1 << 10;
  pub const READING: u32 = 1 << 11;
  pub const SYNC: u32 = 1 << 12;
  pub const NEED_READABLE: u32 = 1 << 13;
  pub const EMITTED_READABLE: u32 = 1 << 14;
  pub const READABLE_LISTENING: u32 = 1 << 15;
  pub const RESUME_SCHEDULED: u32 = 1 << 16;
  pub const MULTI_AWAIT_DRAIN: u32 = 1 << 17;
  pub const READING_MORE: u32 = 1 << 18;
  pub const DATA_EMITTED: u32 = 1 << 19;
  pub const DECODER: u32 = 1 << 21;
  pub const HAS_FLOWING: u32 = 1 << 23;
  pub const FLOWING: u32 = 1 << 24;
  pub const HAS_PAUSED: u32 = 1 << 25;
  pub const PAUSED: u32 = 1 << 26;
  pub const DATA_LISTENING: u32 = 1 << 27;
  pub const END_SCHEDULED: u32 = 1 << 28;
  pub const EOF_READABLE_PENDING: u32 = 1 << 29;
  /// `_read` was called by a stream that flows, which takes what it pushes.
  pub const FAST_PUSH: u32 = 1 << 30;
}

/// The bits of a writable side.
pub(super) mod writing {
  pub const SYNC: u32 = 1 << 9;
  pub const FINAL_CALLED: u32 = 1 << 10;
  pub const NEED_DRAIN: u32 = 1 << 11;
  pub const ENDING: u32 = 1 << 12;
  pub const FINISHED: u32 = 1 << 13;
  pub const DECODE_STRINGS: u32 = 1 << 14;
  pub const WRITING: u32 = 1 << 15;
  pub const BUFFER_PROCESSING: u32 = 1 << 16;
  pub const PREFINISHED: u32 = 1 << 17;
  pub const ALL_BUFFERS: u32 = 1 << 18;
  pub const CORKED: u32 = 1 << 23;
  pub const EXPECT_WRITE_CB: u32 = 1 << 26;
  pub const AFTER_WRITE_TICK: u32 = 1 << 27;
  pub const AFTER_WRITE_PENDING: u32 = 1 << 28;
  pub const ENDED: u32 = 1 << 30;
}

/// A write that waits for the one before it.
pub(super) struct Pending {
  chunk: qjs::JSValue,
  encoding: qjs::JSValue,
  /// `undefined` where none was given.
  callback: qjs::JSValue,
}

/// One, taken out.
pub(crate) struct Taken<'c> {
  pub chunk: Own<'c>,
  pub encoding: Own<'c>,
  pub callback: Own<'c>,
}

#[derive(Default)]
pub(crate) struct State {
  pub(super) bits: Cell<u32>,
  pub(super) mark: Cell<f64>,
  pub(super) length: Cell<i64>,
  /// `readable` or `writable` as it was set: not at all, yes or no.
  pub(super) able: Cell<Option<bool>>,
  pub(super) errored: Slot,
  pub(super) default_encoding: Slot,
  /// For a `destroy` that waits: its error, and its callback.
  pub(super) destroy_error: Slot,
  pub(super) destroy_callback: Slot,

  // A readable side.
  queue: RefCell<VecDeque<qjs::JSValue>>,
  pub(super) encoding: Slot,
  pub(super) decoder: Slot,
  pub(super) pipes: Slot,
  /// The destinations that have yet to drain.
  waiting: RefCell<Vec<qjs::JSValue>>,

  // A writable side.
  pending: RefCell<VecDeque<Pending>>,
  /// What to call as the write that is under way ends.
  pub(super) callback: Slot,
  pub(super) write_length: Cell<i64>,
  pub(super) corked: Cell<i32>,
  pub(super) callbacks: Cell<i32>,
  pub(super) after_callback: Slot,
  pub(super) after_count: Cell<i32>,
  finishing: RefCell<Vec<qjs::JSValue>>,
  pub(super) on_write: Slot,

  // A transform.
  pub(super) transform_callback: Slot,
  pub(super) transform_length: Cell<i64>,
  pub(super) transform_waits: Slot,
  pub(super) on_transform: Slot,
}

impl Held for State {
  const NAME: &'static CStr = c"StreamState";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    for slot in [
      &self.errored,
      &self.default_encoding,
      &self.destroy_error,
      &self.destroy_callback,
      &self.encoding,
      &self.decoder,
      &self.pipes,
      &self.callback,
      &self.after_callback,
      &self.on_write,
      &self.transform_callback,
      &self.transform_waits,
      &self.on_transform,
    ] {
      visit(slot.raw());
    }
    self.queue.borrow().iter().for_each(|value| visit(*value));
    self.waiting.borrow().iter().for_each(|value| visit(*value));
    self.finishing.borrow().iter().for_each(|value| visit(*value));
    for write in self.pending.borrow().iter() {
      visit(write.chunk);
      visit(write.encoding);
      visit(write.callback);
    }
  }
}

impl State {
  /// Whether nothing is being written, waits to be, or keeps the next from it.
  #[cfg(feature = "net")]
  pub(super) fn is_at_rest(&self) -> bool {
    const BUSY: u32 = writing::ENDING | writing::ENDED | writing::WRITING | writing::CORKED | writing::NEED_DRAIN;
    self.length.get() == 0 && self.corked.get() == 0 && !self.has(BUSY) && !self.has(DESTROYED)
  }

  pub fn has(&self, bits: u32) -> bool {
    self.bits.get() & bits != 0
  }

  /// Whether, of `mask`, exactly `bits` are set.
  pub fn is(&self, mask: u32, bits: u32) -> bool {
    self.bits.get() & mask == bits
  }

  pub fn set(&self, bits: u32) {
    self.bits.set(self.bits.get() | bits);
  }

  pub fn unset(&self, bits: u32) {
    self.bits.set(self.bits.get() & !bits);
  }

  pub fn put(&self, bits: u32, on: bool) {
    if on { self.set(bits) } else { self.unset(bits) }
  }

  /// Whether there is less than it would hold.
  #[allow(clippy::cast_precision_loss)] // No stream holds 2^53 of anything.
  pub fn is_below(&self) -> bool {
    (self.length.get() as f64) < self.mark.get()
  }

  pub fn add_length(&self, more: i64) {
    self.length.set(self.length.get() + more);
  }

  pub fn error<'c>(&self, engine: Engine<'c>) -> Own<'c> {
    if self.has(ERRORED) {
      self.errored.get(engine)
    } else {
      engine.null()
    }
  }

  pub fn set_error(&self, error: Ref<'_, '_>) {
    if error.is_true() {
      self.errored.put(error.to_own());
      self.set(ERRORED);
    } else {
      self.unset(ERRORED);
    }
  }

  // The chunks of a readable side.

  pub fn count(&self) -> usize {
    self.queue.borrow().len()
  }

  pub fn push(&self, chunk: Own<'_>, front: bool) {
    let chunk = chunk.into_raw();
    let mut queue = self.queue.borrow_mut();
    if front {
      queue.push_front(chunk);
    } else {
      queue.push_back(chunk);
    }
  }

  pub fn shift<'c>(&self, engine: Engine<'c>) -> Option<Own<'c>> {
    let chunk = self.queue.borrow_mut().pop_front();
    chunk.map(|chunk| engine.plain(chunk))
  }

  #[allow(unsafe_code)]
  pub fn chunk<'c>(&self, engine: Engine<'c>, at: usize) -> Option<Own<'c>> {
    let chunk = self.queue.borrow().get(at).copied();
    // SAFETY: alive while the queue holds it, and copied with a reference.
    chunk.map(|chunk| unsafe { Ref::from_raw(engine, chunk) }.to_own())
  }

  // The destinations a readable side waits for.

  #[allow(unsafe_code)]
  pub fn wait_for(&self, dest: Ref<'_, '_>) {
    let known = {
      let waiting = self.waiting.borrow();
      // SAFETY: alive while the list holds them, and only compared.
      waiting
        .iter()
        .any(|one| unsafe { Ref::from_raw(dest.engine(), *one) }.is_same(dest))
    };
    if !known {
      let dest = dest.to_own().into_raw();
      self.waiting.borrow_mut().push(dest);
    }
  }

  #[allow(unsafe_code)]
  pub fn drained(&self, dest: Ref<'_, '_>) {
    let engine = dest.engine();
    let place = {
      let waiting = self.waiting.borrow();
      // SAFETY: as above.
      waiting
        .iter()
        .position(|one| unsafe { Ref::from_raw(engine, *one) }.is_same(dest))
    };
    if let Some(place) = place {
      let gone = self.waiting.borrow_mut().remove(place);
      drop(engine.plain(gone));
    }
  }

  pub fn waits(&self) -> usize {
    self.waiting.borrow().len()
  }

  pub fn wait_for_none(&self, engine: Engine<'_>) {
    if self.waits() > 0 {
      let gone = std::mem::take(&mut *self.waiting.borrow_mut());
      for one in gone {
        drop(engine.plain(one));
      }
    }
  }

  // The writes of a writable side.

  pub fn buffered(&self) -> usize {
    self.pending.borrow().len()
  }

  pub fn buffer(&self, chunk: Ref<'_, '_>, encoding: Ref<'_, '_>, callback: Ref<'_, '_>) {
    let write = Pending {
      chunk: chunk.to_own().into_raw(),
      encoding: encoding.to_own().into_raw(),
      callback: callback.to_own().into_raw(),
    };
    self.pending.borrow_mut().push_back(write);
  }

  pub fn next_write<'c>(&self, engine: Engine<'c>) -> Option<Taken<'c>> {
    let write = self.pending.borrow_mut().pop_front()?;
    Some(Taken {
      chunk: engine.plain(write.chunk),
      encoding: engine.plain(write.encoding),
      callback: engine.plain(write.callback),
    })
  }

  pub fn finish_with(&self, callback: Ref<'_, '_>) {
    let callback = callback.to_own().into_raw();
    self.finishing.borrow_mut().push(callback);
  }

  pub fn is_finishing(&self) -> bool {
    !self.finishing.borrow().is_empty()
  }

  pub fn finishing<'c>(&self, engine: Engine<'c>) -> Vec<Own<'c>> {
    let finishing = std::mem::take(&mut *self.finishing.borrow_mut());
    finishing.into_iter().map(|one| engine.plain(one)).collect()
  }
}

/// The options of a side: `highWaterMark`, or for a duplex `key`.
fn mark<'js>(
  k: K<'_, 'js>,
  options: Option<&Object<'js>>,
  key: &'static str,
  duplex: bool,
  objects: bool,
) -> Result<f64> {
  let default = if objects {
    k.s.mark_objects.get()
  } else {
    k.s.mark_bytes.get()
  };
  let Some(options) = options else {
    return Ok(default);
  };
  let mut given: Value<'js> = options.get(k.s.n.high_water_mark.atom())?;
  if (given.is_undefined() || given.is_null()) && duplex {
    given = options.read(key)?;
  }
  if given.is_undefined() || given.is_null() {
    return Ok(default);
  }
  match given.as_number() {
    Some(mark) if mark >= 0.0 && mark.fract() == 0.0 && mark.is_finite() => Ok(mark),
    _ => {
      let name = if duplex {
        format!("options.{key}")
      } else {
        "options.highWaterMark".into()
      };
      let shown: String = crate::node::util::inspect_function(k.ctx)?.call((given,))?;
      let message = format!("The property '{name}' is invalid. Received {shown}");
      Err(coded(k.ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message))
    },
  }
}

/// The mark of a transform's readable side, if it was given one.
pub(super) fn readable_mark<'js>(k: K<'_, 'js>, options: &Object<'js>) -> Result<f64> {
  mark(k, Some(options), "readableHighWaterMark", true, false)
}

/// Make the state of one side.
pub(super) fn make<'a, 'js>(
  k: K<'a, 'js>,
  options: Option<&Object<'js>>,
  duplex: bool,
  readable: bool,
) -> Result<Stated<'a>> {
  let state = State::default();
  state
    .bits
    .set(EMIT_CLOSE | AUTO_DESTROY | CONSTRUCTED | if readable { reading::SYNC } else { writing::SYNC });
  if !readable {
    state.set(writing::DECODE_STRINGS | writing::ALL_BUFFERS);
  }
  let (key, mode) = if readable {
    ("readableHighWaterMark", &k.s.n.readable_object_mode)
  } else {
    ("writableHighWaterMark", &k.s.n.writable_object_mode)
  };
  if let Some(options) = options {
    let is = |name: &'static str, value: bool| {
      Ok::<_, rquickjs::Error>(options.read::<Value<'js>>(name)?.as_bool() == Some(value))
    };
    let objects =
      check::truthy(&options.get(k.s.n.object_mode.atom())?)? || (duplex && check::truthy(&options.get(mode.atom())?)?);
    state.put(OBJECT_MODE, objects);
    if is("emitClose", false)? {
      state.unset(EMIT_CLOSE);
    }
    if is("autoDestroy", false)? {
      state.unset(AUTO_DESTROY);
    }
    if !readable && is("decodeStrings", false)? {
      state.unset(writing::DECODE_STRINGS);
    }
  }
  state.mark.set(mark(k, options, key, duplex, state.has(OBJECT_MODE))?);
  let made = k.s.states.make(
    k.engine(),
    Ref::of(if readable {
      k.s.readable_state.as_value()
    } else {
      k.s.writable_state.as_value()
    }),
    state,
  )?;
  if let Some(options) = options {
    let encoding: Value<'js> = options.read("defaultEncoding")?;
    if !encoding.is_undefined() && !encoding.is_null() {
      if !k.is_encoding(Ref::of(&encoding))? {
        return Err(k.unknown_encoding(Ref::of(&encoding)));
      }
      set_default_encoding(k, &made, Ref::of(&encoding))?;
    }
    if readable {
      let encoding: Value<'js> = options.get(k.s.n.encoding.atom())?;
      if check::truthy(&encoding)? {
        set_decoder(k, &made, Ref::of(&encoding))?;
        made.encoding.put(Ref::of(&encoding).to_own());
      }
    }
  }
  Ok(made)
}

/// `utf8` is what there is when nothing else is said.
pub(super) fn set_default_encoding(k: K<'_, '_>, state: &State, encoding: Ref<'_, '_>) -> Result<()> {
  let text = if encoding.is_string() {
    text_of(&encoding.to_value(k.ctx))?
  } else {
    String::new()
  };
  if text == "utf8" || text == "utf-8" {
    state.default_encoding.clear(k.engine());
  } else {
    state.default_encoding.put(encoding.to_own());
  }
  Ok(())
}

pub(super) fn default_encoding<'a>(k: K<'a, '_>, state: &State) -> Own<'a> {
  if state.default_encoding.is_empty() {
    k.here(Ref::of(k.s.n.utf8.value())).to_own()
  } else {
    state.default_encoding.get(k.engine())
  }
}

/// `new StringDecoder(encoding)`
pub(super) fn set_decoder(k: K<'_, '_>, state: &State, encoding: Ref<'_, '_>) -> Result<()> {
  let text = if encoding.is_undefined() || encoding.is_null() {
    "utf8".to_owned()
  } else {
    text_of(&encoding.to_value(k.ctx))?
  };
  let decoder = crate::string_decoder::make(k.ctx, &text)?;
  state.decoder.put(Own::from_value(decoder, k.engine()));
  state.set(reading::DECODER);
  Ok(())
}

// What a script sees of it.

fn state_of<'a, 'js>(k: K<'a, 'js>, call: &Call<'_, 'js>) -> Result<Stated<'a>> {
  let this = k.here(call.this_ref()).to_own();
  k.s
    .states
    .of(this)
    .ok_or_else(|| rquickjs::Exception::throw_type(k.ctx, "Illegal invocation"))
}

const BIT: (Native, Native) = (
  |call| {
    let bit: u32 = call.held_as(0)?;
    with!(call, k, call.answer(state_of(k, &call)?.has(bit)))
  },
  |call| {
    let bit: u32 = call.held_as(0)?;
    with!(call, k, state_of(k, &call)?.put(bit, call.arg_ref(0).is_true()));
    call.undefined()
  },
);

fn bits(prototype: &Object<'_>, list: &[(&str, u32)]) -> Result<()> {
  for (name, bit) in list {
    let held = [Value::new_number(prototype.ctx().clone(), f64::from(*bit))];
    accessor(prototype, false, name, &held, BIT.0, Some(BIT.1))?;
  }
  Ok(())
}

type Field = (&'static str, Native, Option<Native>);

fn number_of(call: &Call<'_, '_>) -> f64 {
  call.arg_ref(0).as_number().unwrap_or(0.0)
}

/// What both sides have beside the bits.
const COMMON: &[Field] = &[
  (
    "highWaterMark",
    |call| with!(call, k, call.answer(state_of(k, &call)?.mark.get())),
    Some(|call| {
      with!(call, k, state_of(k, &call)?.mark.set(number_of(&call)));
      call.undefined()
    }),
  ),
  (
    "length",
    |call| with!(call, k, call.answer(state_of(k, &call)?.length.get() as f64)),
    Some(|call| {
      with!(call, k, state_of(k, &call)?.length.set(number_of(&call) as i64));
      call.undefined()
    }),
  ),
  (
    "errored",
    |call| with!(call, k, Ok(call.give(state_of(k, &call)?.error(k.engine())))),
    Some(|call| {
      with!(call, k, state_of(k, &call)?.set_error(call.arg_ref(0)));
      call.undefined()
    }),
  ),
  (
    "defaultEncoding",
    |call| with!(call, k, Ok(call.give(default_encoding(k, &*state_of(k, &call)?)))),
    Some(|call| {
      with!(
        call,
        k,
        set_default_encoding(k, &*state_of(k, &call)?, call.arg_ref(0))?
      );
      call.undefined()
    }),
  ),
];

fn able(call: &Call<'_, '_>) -> Option<bool> {
  let given = call.arg_ref(0);
  (!given.is_nullish()).then(|| given.is_true())
}

const ABLE: (Native, Native) = (
  |call| with!(call, k, call.answer(state_of(k, &call)?.able.get())),
  |call| {
    with!(call, k, state_of(k, &call)?.able.set(able(&call)));
    call.undefined()
  },
);

const READABLE: &[Field] = &[
  ("readable", ABLE.0, Some(ABLE.1)),
  (
    "flowing",
    |call| {
      with!(call, k, {
        let state = state_of(k, &call)?;
        if state.has(reading::HAS_FLOWING) {
          call.answer(state.has(reading::FLOWING))
        } else {
          call.answer(rquickjs::Null)
        }
      })
    },
    Some(|call| {
      with!(call, k, {
        let state = state_of(k, &call)?;
        let flowing = able(&call);
        state.put(reading::HAS_FLOWING, flowing.is_some());
        state.put(reading::FLOWING, flowing == Some(true));
      });
      call.undefined()
    }),
  ),
  (
    "paused",
    |call| with!(call, k, call.answer(state_of(k, &call)?.has(reading::PAUSED))),
    Some(|call| {
      with!(call, k, {
        let state = state_of(k, &call)?;
        state.set(reading::HAS_PAUSED);
        state.put(reading::PAUSED, call.arg_ref(0).is_true());
      });
      call.undefined()
    }),
  ),
  (
    "encoding",
    |call| {
      with!(call, k, {
        let state = state_of(k, &call)?;
        if state.encoding.is_empty() {
          return call.answer(rquickjs::Null);
        }
        Ok(call.give(state.encoding.get(k.engine())))
      })
    },
    Some(|call| {
      with!(call, k, state_of(k, &call)?.encoding.put(call.arg_ref(0).to_own()));
      call.undefined()
    }),
  ),
  (
    "decoder",
    |call| {
      with!(call, k, {
        let state = state_of(k, &call)?;
        if !state.has(reading::DECODER) {
          return call.answer(rquickjs::Null);
        }
        Ok(call.give(state.decoder.get(k.engine())))
      })
    },
    Some(|call| {
      with!(call, k, {
        let state = state_of(k, &call)?;
        state.put(reading::DECODER, call.arg_ref(0).is_true());
        state.decoder.put(call.arg_ref(0).to_own());
      });
      call.undefined()
    }),
  ),
  (
    "buffer",
    |call| with!(call, k, Ok(call.give(chunks(k, &*state_of(k, &call)?)?))),
    None,
  ),
  ("bufferIndex", |call| call.answer(0), None),
  (
    "pipes",
    |call| with!(call, k, Ok(call.give(pipes(k, &*state_of(k, &call)?)?))),
    None,
  ),
  (
    "pipesCount",
    |call| with!(call, k, call.answer(pipes(k, &*state_of(k, &call)?)?.by_ref().len()?)),
    None,
  ),
  (
    "awaitDrainWriters",
    |call| with!(call, k, awaited(k, &*state_of(k, &call)?, &call)),
    None,
  ),
];

/// The buffered chunks, as an array of its own.
pub(super) fn chunks<'a>(k: K<'a, '_>, state: &State) -> Result<Own<'a>> {
  let all: Vec<Own<'a>> = (0..state.count())
    .filter_map(|at| state.chunk(k.engine(), at))
    .collect();
  k.engine().list(&all.iter().map(Own::by_ref).collect::<Vec<_>>())
}

pub(super) fn pipes<'a>(k: K<'a, '_>, state: &State) -> Result<Own<'a>> {
  if state.pipes.is_empty() {
    state.pipes.put(k.engine().list(&[])?);
  }
  Ok(state.pipes.get(k.engine()))
}

/// Nothing, the one destination that has to drain, or a set of several.
#[allow(unsafe_code)]
fn awaited<'js>(k: K<'_, 'js>, state: &State, call: &Call<'_, 'js>) -> Result<Value<'js>> {
  let waiting: Vec<Value<'js>> = {
    let waiting = state.waiting.borrow().clone();
    // SAFETY: alive while the list holds them, and copied with a reference.
    waiting
      .into_iter()
      .map(|one| unsafe { Ref::from_raw(k.engine(), one) }.to_value(k.ctx))
      .collect()
  };
  if state.has(reading::MULTI_AWAIT_DRAIN) {
    let class: rquickjs::function::Constructor<'js> = k.ctx.globals().get("Set")?;
    return class.construct((waiting,));
  }
  match waiting.into_iter().next() {
    Some(one) => Ok(one),
    None => call.answer(rquickjs::Null),
  }
}

/// The writes that wait, as `writableBuffer` and `getBuffer` show them.
#[allow(unsafe_code)]
pub(super) fn writes<'js>(k: K<'_, 'js>, state: &State) -> Result<Value<'js>> {
  let raw: Vec<[qjs::JSValue; 3]> = {
    let pending = state.pending.borrow();
    pending
      .iter()
      .map(|one| [one.chunk, one.encoding, one.callback])
      .collect()
  };
  // SAFETY: alive while the queue holds them, and copied with references.
  let own = |value: qjs::JSValue| unsafe { Ref::from_raw(k.engine(), value) }.to_value(k.ctx);
  let all: Vec<[Value<'js>; 3]> = raw.into_iter().map(|one| one.map(own)).collect();
  let list = rquickjs::Array::new(k.ctx.clone())?;
  for (at, [chunk, encoding, callback]) in all.into_iter().enumerate() {
    let one = Object::new(k.ctx.clone())?;
    one.write("chunk", chunk)?;
    one.write("encoding", encoding)?;
    if callback.is_undefined() {
      one.write("callback", nop(k.ctx)?)?;
    } else {
      one.write("callback", callback)?;
    }
    list.set(at, one)?;
  }
  Ok(list.into_value())
}

pub(super) fn nop<'js>(ctx: &Ctx<'js>) -> Result<Function<'js>> {
  crate::utils::native::native(ctx, "nop", 0, &[], |call| call.undefined())
}

const WRITABLE: &[Field] = &[
  ("writable", ABLE.0, Some(ABLE.1)),
  (
    "corked",
    |call| with!(call, k, call.answer(state_of(k, &call)?.corked.get())),
    Some(|call| {
      with!(call, k, {
        let state = state_of(k, &call)?;
        state.corked.set(call.arg_ref(0).int());
        state.put(writing::CORKED, state.corked.get() > 0);
      });
      call.undefined()
    }),
  ),
  (
    "pendingcb",
    |call| with!(call, k, call.answer(state_of(k, &call)?.callbacks.get())),
    Some(|call| {
      with!(call, k, state_of(k, &call)?.callbacks.set(call.arg_ref(0).int()));
      call.undefined()
    }),
  ),
  (
    "writelen",
    |call| with!(call, k, call.answer(state_of(k, &call)?.write_length.get() as f64)),
    None,
  ),
  (
    "writecb",
    |call| {
      with!(call, k, {
        let state = state_of(k, &call)?;
        if state.callback.is_empty() {
          return call.answer(nop(k.ctx)?);
        }
        Ok(call.give(state.callback.get(k.engine())))
      })
    },
    None,
  ),
  (
    "buffered",
    |call| with!(call, k, writes(k, &*state_of(k, &call)?)),
    None,
  ),
  ("bufferedIndex", |call| call.answer(0), None),
  (
    "bufferedRequestCount",
    |call| with!(call, k, call.answer(state_of(k, &call)?.buffered())),
    None,
  ),
];

/// `new Readable.ReadableState(options, stream, isDuplex)` and its counterpart.
/// Held after the prototype: which of the two it is.
const MAKE: Native = |call| {
  with!(call, k, {
    let options = call.arg(0).into_object();
    let duplex = call.arg_ref(2).is_true();
    let made = make(k, options.as_ref(), duplex, call.held(1).as_bool() == Some(true))?;
    Ok(call.give(made.into_object()))
  })
};

pub(super) fn define_readable<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>) -> Result<Function<'js>> {
  let class = class(
    ctx,
    "ReadableState",
    3,
    prototype,
    &[Value::new_bool(ctx.clone(), true)],
    MAKE,
  )?;
  bits(
    prototype,
    &[
      ("objectMode", OBJECT_MODE),
      ("ended", reading::ENDED),
      ("endEmitted", reading::END_EMITTED),
      ("reading", reading::READING),
      ("constructed", CONSTRUCTED),
      ("sync", reading::SYNC),
      ("needReadable", reading::NEED_READABLE),
      ("emittedReadable", reading::EMITTED_READABLE),
      ("readableListening", reading::READABLE_LISTENING),
      ("resumeScheduled", reading::RESUME_SCHEDULED),
      ("errorEmitted", ERROR_EMITTED),
      ("emitClose", EMIT_CLOSE),
      ("autoDestroy", AUTO_DESTROY),
      ("destroyed", DESTROYED),
      ("closed", CLOSED),
      ("closeEmitted", CLOSE_EMITTED),
      ("multiAwaitDrain", reading::MULTI_AWAIT_DRAIN),
      ("readingMore", reading::READING_MORE),
      ("dataEmitted", reading::DATA_EMITTED),
    ],
  )?;
  fields(prototype, COMMON)?;
  fields(prototype, READABLE)?;
  Ok(class)
}

pub(super) fn define_writable<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>) -> Result<Function<'js>> {
  let class = class(
    ctx,
    "WritableState",
    3,
    prototype,
    &[Value::new_bool(ctx.clone(), false)],
    MAKE,
  )?;
  bits(
    prototype,
    &[
      ("objectMode", OBJECT_MODE),
      ("finalCalled", writing::FINAL_CALLED),
      ("needDrain", writing::NEED_DRAIN),
      ("ending", writing::ENDING),
      ("ended", writing::ENDED),
      ("finished", writing::FINISHED),
      ("destroyed", DESTROYED),
      ("decodeStrings", writing::DECODE_STRINGS),
      ("writing", writing::WRITING),
      ("sync", writing::SYNC),
      ("bufferProcessing", writing::BUFFER_PROCESSING),
      ("constructed", CONSTRUCTED),
      ("prefinished", writing::PREFINISHED),
      ("errorEmitted", ERROR_EMITTED),
      ("emitClose", EMIT_CLOSE),
      ("autoDestroy", AUTO_DESTROY),
      ("closed", CLOSED),
      ("closeEmitted", CLOSE_EMITTED),
      ("allBuffers", writing::ALL_BUFFERS),
    ],
  )?;
  fields(prototype, COMMON)?;
  fields(prototype, WRITABLE)?;
  methods(
    prototype,
    true,
    &[("getBuffer", 0, |call| with!(call, k, writes(k, &*state_of(k, &call)?)))],
  )?;
  Ok(class)
}

fn fields(prototype: &Object<'_>, list: &[Field]) -> Result<()> {
  for (name, read, write) in list {
    accessor(prototype, false, name, &[], *read, *write)?;
  }
  Ok(())
}

/// `setDefaultHighWaterMark(objectMode, value)` and its counterpart.
pub(super) const MARKS: &[(&str, i32, Native)] = &[
  ("setDefaultHighWaterMark", 2, |call| {
    let mark = check::integer(call.ctx(), &call.arg(1), "value", 0.0)?;
    let streams = streams(call.ctx())?;
    if call.arg_ref(0).is_true() {
      streams.mark_objects.set(mark);
    } else {
      streams.mark_bytes.set(mark);
      streams.told_bytes.set(true);
    }
    call.undefined()
  }),
  ("getDefaultHighWaterMark", 1, |call| {
    let streams = streams(call.ctx())?;
    call.answer(if call.arg_ref(0).is_true() {
      streams.mark_objects.get()
    } else {
      streams.mark_bytes.get()
    })
  }),
];
