//! `for await` over a stream: Node's `createAsyncIterator`.
//!
//! The iterator is a record of ours with a prototype of its own, so a chunk
//! that is there already costs a promise and a result, and nothing more.

use rquickjs::{Ctx, Object, Result, Value};

use super::readable::call_read;
use super::state::AUTO_DESTROY;
use super::utils::look;
use super::{K, Rec, finished, readable, with, within};
use crate::utils::kept::Record;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, methods, native};
use crate::utils::raw::{Own, Ref};

const STREAM: usize = 0;
/// `undefined` while it goes on, `null` once it ended, and else why it failed.
const ERROR: usize = 1;
const STOP: usize = 2;
const ON_READABLE: usize = 3;
const RESOLVE: usize = 4;
const REJECT: usize = 5;
/// Requests made while one is under way.
const QUEUE: usize = 6;

const STARTED: u32 = 1;
const COMPLETED: u32 = 1 << 1;
const IN_FLIGHT: u32 = 1 << 2;
/// Nothing was there, and `readable` or the end will tell.
const WAITING: u32 = 1 << 3;
const KEEP: u32 = 1 << 4;
const DRAINING: u32 = 1 << 5;
/// Whether it has let the ticks of the end go first.
const ENDED: u32 = 1 << 6;

pub(super) fn iterator<'a, 'js>(k: K<'a, 'js>, stream: Ref<'_, '_>, options: Option<&Object<'js>>) -> Result<Own<'a>> {
  let mut stream = k.here(stream).to_own();
  if !look(k, stream.by_ref()).can(k.s.n.read.id())? {
    let mode = Object::new(k.ctx.clone())?;
    mode.write("objectMode", true)?;
    stream = readable::wrapped(k, stream.by_ref(), Some(&mode))?;
  }
  let record = k
    .s
    .records
    .make(k.engine(), Ref::of(k.s.iterator.as_value()), Record::new(7))?;
  if let Some(options) = options {
    let destroys: Value<'js> = options.read("destroyOnReturn")?;
    record.mark(KEEP, destroys.as_bool() == Some(false));
  }
  record.slot(STREAM).put(stream.by_ref().to_own());
  record.object().define(k.s.n.stream.id(), stream)?;
  Ok(record.into_object())
}

/// `{ value, done }`
pub(super) fn result<'a>(k: K<'a, '_>, value: Ref<'_, '_>, done: bool) -> Result<Own<'a>> {
  let result = k.engine().object(Ref::of(&k.s.plain))?;
  result.by_ref().define(k.s.n.value.id(), value.to_own())?;
  result.by_ref().define(k.s.n.done.id(), k.engine().bool(done))?;
  Ok(result)
}

fn this<'a, 'js>(k: K<'a, 'js>, call: &Call<'_, 'js>) -> Result<Rec<'a>> {
  k.s
    .records
    .of(k.here(call.this_ref()).to_own())
    .ok_or_else(|| rquickjs::Exception::throw_type(k.ctx, "not a stream's iterator"))
}

fn start(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  record.mark(STARTED, true);
  let stream = record.slot(STREAM).get(k.engine());
  let on_readable = k.over(record, 0, |call| {
    with!(call, k, wake(k, &k.recorded(&call)?)?);
    call.undefined()
  })?;
  record.slot(ON_READABLE).put(on_readable.by_ref().to_own());
  k.on(stream.by_ref(), &k.s.n.readable, on_readable.by_ref())?;
  let done = k.over(record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let error = call.arg_ref(0);
      if error.is_true() {
        let known = record.slot(ERROR).get(k.engine());
        record.slot(ERROR).put(k.both_errors(known.by_ref(), error)?);
      } else {
        record.slot(ERROR).put(k.engine().null());
      }
      wake(k, &record)?;
    });
    call.undefined()
  })?;
  let sides = finished::Sides {
    readable: None,
    writable: Some(false),
  };
  let stop = finished::eos(k, stream.by_ref(), Some(sides), done.by_ref())?;
  record.slot(STOP).put(stop);
  Ok(())
}

/// Go on, a tick later, with the request that waits.
fn wake(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  if record.has(WAITING) {
    record.mark(WAITING, false);
    k.tick(
      |ctx, args| {
        within!(ctx, k, {
          let Some(record) = k.s.records.of(args[0].to_own()) else {
            return Ok(());
          };
          // The stream ends its other half in a tick of its own, which in Node
          // is before any promise is heard of, and is queued after this one.
          if record.slot(ERROR).get(k.engine()).by_ref().is_null() && !record.mark_once(ENDED) {
            record.mark(WAITING, true);
            return wake(k, &record);
          }
          pump(k, &record)
        })
      },
      &[record.object()],
    )?;
  }
  Ok(())
}

fn finalize(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  record.mark(COMPLETED, true);
  let stream = record.slot(STREAM).get(k.engine());
  let stream = stream.by_ref();
  let error = record.slot(ERROR).get(k.engine());
  let error = error.by_ref();
  let ends_itself = if let Some(state) = k.r(stream)? {
    state.has(AUTO_DESTROY)
  } else {
    let state = stream.get(k.s.n.r.id())?;
    look(k, state.by_ref()).is(k.s.n.auto_destroy.id())?
  };
  if (error.is_true() || !record.has(KEEP)) && (error.is_undefined() || ends_itself) {
    return super::destroy::destroyer(k, stream, k.engine().null().by_ref());
  }
  let on_readable = record.slot(ON_READABLE).take(k.engine());
  k.off(stream, &k.s.n.readable, on_readable.by_ref())?;
  let stop = record.slot(STOP).take(k.engine());
  k.call(stop.by_ref(), &[])?;
  Ok(())
}

/// The next chunk, unless the stream is gone.
fn chunk<'a>(k: K<'a, '_>, record: &Rec<'_>) -> Result<Option<Own<'a>>> {
  let stream = record.slot(STREAM).get(k.engine());
  if look(k, stream.by_ref()).is(k.s.n.destroyed.id())? {
    return Ok(None);
  }
  call_read(k, stream.by_ref(), None)
}

fn is_thenable(k: K<'_, '_>, value: Ref<'_, '_>) -> Result<bool> {
  Ok(value.is_object() && look(k, value).can(k.s.n.then.id())?)
}

/// Settle the request under way, and take up those that came meanwhile.
fn settle(k: K<'_, '_>, record: &Rec<'_>, answer: Ref<'_, '_>, kept: bool) -> Result<()> {
  record.mark(IN_FLIGHT, false);
  let (resolve, reject) = (
    record.slot(RESOLVE).take(k.engine()),
    record.slot(REJECT).take(k.engine()),
  );
  k.call(if kept { resolve.by_ref() } else { reject.by_ref() }, &[answer])?;
  drain(k, record)
}

fn drain(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  let queue = record.slot(QUEUE).get(k.engine());
  let queue = queue.by_ref();
  if !queue.is_array() || record.mark_once(DRAINING) {
    return Ok(());
  }
  let drained = (|| {
    while !record.has(IN_FLIGHT) && queue.len()? > 0 {
      // Four to a request: what it asks, with what, and its promise.
      let (asked, value) = (queue.at(0)?.by_ref().int(), queue.at(1)?);
      let (resolve, reject) = (queue.at(2)?, queue.at(3)?);
      let count = queue.len()?;
      for at in 4..count {
        queue.put(at - 4, queue.at(at)?)?;
      }
      queue.cut(count - 4)?;
      request(k, record, asked, value.by_ref(), resolve, reject)?;
    }
    Ok(())
  })();
  record.mark(DRAINING, false);
  drained
}

const NEXT: i32 = 0;
const RETURN: i32 = 1;
const THROW: i32 = 2;

fn request(
  k: K<'_, '_>,
  record: &Rec<'_>,
  asked: i32,
  value: Ref<'_, '_>,
  resolve: Own<'_>,
  reject: Own<'_>,
) -> Result<()> {
  let nothing = k.engine().undefined();
  match asked {
    NEXT => {
      if record.has(COMPLETED) {
        k.call(resolve.by_ref(), &[result(k, nothing.by_ref(), true)?.by_ref()])?;
        return Ok(());
      }
      if !record.has(STARTED) {
        start(k, record)?;
      }
      record.mark(IN_FLIGHT, true);
      record.slot(RESOLVE).put(resolve);
      record.slot(REJECT).put(reject);
      pump(k, record)
    },
    RETURN => {
      if !record.has(COMPLETED) {
        if record.has(STARTED) {
          finalize(k, record)?;
        } else {
          record.mark(COMPLETED, true);
        }
      }
      k.call(resolve.by_ref(), &[result(k, value, true)?.by_ref()])?;
      Ok(())
    },
    _ => {
      if record.has(COMPLETED) || !record.has(STARTED) {
        record.mark(COMPLETED, true);
        k.call(reject.by_ref(), &[value])?;
        return Ok(());
      }
      let error = fail(k, record, value)?;
      k.call(reject.by_ref(), &[error.by_ref()])?;
      Ok(())
    },
  }
}

fn fail<'a>(k: K<'a, '_>, record: &Rec<'_>, error: Ref<'_, '_>) -> Result<Own<'a>> {
  let known = record.slot(ERROR).get(k.engine());
  let error = k.both_errors(known.by_ref(), error)?;
  record.slot(ERROR).put(error.by_ref().to_own());
  finalize(k, record)?;
  Ok(error)
}

fn pump(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  if !record.has(IN_FLIGHT) {
    return Ok(());
  }
  let read = match chunk(k, record) {
    Ok(read) => read,
    Err(error) => {
      let error = k.caught(error)?;
      return settle(k, record, error.by_ref(), false);
    },
  };
  if let Some(chunk) = read {
    if is_thenable(k, chunk.by_ref())? {
      return wait_for(k, record, chunk.by_ref());
    }
    let answer = result(k, chunk.by_ref(), false)?;
    return settle(k, record, answer.by_ref(), true);
  }
  let error = record.slot(ERROR).get(k.engine());
  let error = error.by_ref();
  if error.is_true() {
    let error = fail(k, record, error)?;
    return settle(k, record, error.by_ref(), false);
  }
  if error.is_null() {
    record.mark(IN_FLIGHT, false);
    finalize(k, record)?;
    let answer = result(k, k.engine().undefined().by_ref(), true)?;
    return settle(k, record, answer.by_ref(), true);
  }
  record.mark(WAITING, true);
  Ok(())
}

/// A chunk that is a promise is given once it is kept.
fn wait_for(k: K<'_, '_>, record: &Rec<'_>, promise: Ref<'_, '_>) -> Result<()> {
  let kept = k.over(record, 1, |call| {
    with!(call, k, {
      let answer = result(k, call.arg_ref(0), false)?;
      settle(k, &k.recorded(&call)?, answer.by_ref(), true)?;
    });
    call.undefined()
  })?;
  let broken = k.over(record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let error = fail(k, &record, call.arg_ref(0))?;
      settle(k, &record, error.by_ref(), false)?;
    });
    call.undefined()
  })?;
  k.here(promise)
    .invoke(k.s.n.then.id(), &[kept.by_ref(), broken.by_ref()])?;
  Ok(())
}

/// Ask for something: at once where nothing is under way, and else in line.
fn ask<'js>(call: &Call<'_, 'js>, asked: i32) -> Result<Value<'js>> {
  with!(call, k, {
    let record = this(k, call)?;
    if asked == NEXT && !record.has(IN_FLIGHT | COMPLETED) {
      if !record.has(STARTED) {
        start(k, &record)?;
      }
      // What most calls come to: a chunk that is there.
      if let Some(chunk) = chunk(k, &record)? {
        if !is_thenable(k, chunk.by_ref())? {
          let answer = result(k, chunk.by_ref(), false)?;
          return Ok(call.give(k.engine().settled(answer.by_ref(), true)?));
        }
        let (promise, resolve, reject) = k.engine().promise()?;
        record.mark(IN_FLIGHT, true);
        record.slot(RESOLVE).put(resolve);
        record.slot(REJECT).put(reject);
        wait_for(k, &record, chunk.by_ref())?;
        return Ok(call.give(promise));
      }
      let error = record.slot(ERROR).get(k.engine());
      if error.by_ref().is_true() {
        finalize(k, &record)?;
        return Ok(call.give(k.engine().settled(error.by_ref(), false)?));
      }
      if error.by_ref().is_null() {
        finalize(k, &record)?;
        let answer = result(k, k.engine().undefined().by_ref(), true)?;
        return Ok(call.give(k.engine().settled(answer.by_ref(), true)?));
      }
      let (promise, resolve, reject) = k.engine().promise()?;
      record.mark(IN_FLIGHT | WAITING, true);
      record.slot(RESOLVE).put(resolve);
      record.slot(REJECT).put(reject);
      return Ok(call.give(promise));
    }
    let (promise, resolve, reject) = k.engine().promise()?;
    if record.has(IN_FLIGHT) {
      if record.slot(QUEUE).is_empty() {
        record.slot(QUEUE).put(k.engine().list(&[])?);
      }
      let queue = record.slot(QUEUE).get(k.engine());
      let (queue, end) = (queue.by_ref(), queue.by_ref().len()?);
      queue.put(end, k.engine().int(asked))?;
      queue.put(end + 1, call.arg_ref(0).to_own())?;
      queue.put(end + 2, resolve)?;
      queue.put(end + 3, reject)?;
    } else {
      request(k, &record, asked, call.arg_ref(0), resolve, reject)?;
    }
    Ok(call.give(promise))
  })
}

/// What every such iterator inherits.
pub(super) fn prototype<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let prototype = Object::new(ctx.clone())?;
  methods(
    &prototype,
    true,
    &[
      ("next", 0, |call| ask(&call, NEXT)),
      ("return", 1, |call| ask(&call, RETURN)),
      ("throw", 1, |call| ask(&call, THROW)),
    ],
  )?;
  let itself = native(ctx, "[Symbol.asyncIterator]", 0, &[], |call| Ok(call.this()))?;
  prototype.prop(
    rquickjs::atom::PredefinedAtom::SymbolAsyncIterator,
    rquickjs::object::Property::from(itself).configurable().writable(),
  )?;
  let dispose = native(ctx, "[Symbol.asyncDispose]", 0, &[], |call| ask(&call, RETURN))?;
  let symbol: Value<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get("asyncDispose")?;
  if symbol.is_symbol() {
    prototype.prop(
      symbol,
      rquickjs::object::Property::from(dispose).configurable().writable(),
    )?;
  }
  Ok(prototype)
}
