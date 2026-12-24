//! `ReadableStream.from`: a stream over anything that can be iterated.

use rquickjs::Result;

use super::react::{Answer, Settled, Step, later, react};
use super::readable::{self, Algorithm, STARTED};
use super::{P, Stream, W, method};
use crate::node::coded;
use crate::utils::native::{Native, native_raw};
use crate::utils::raw::{Own, Ref};

// The stream's origin is the iterator, its `pull` the iterator's `next`, and its
// `cancel` is `true` for an iterator that is not an asynchronous one.

pub(super) const FROM: Native = method!(|call, w| {
  let given = call.arg_ref(0);
  let not_iterable = || {
    coded(
      w.ctx,
      "TypeError",
      "ERR_ARG_NOT_ITERABLE",
      &format!("{} is not iterable", crate::node::path::received(w.ctx, &call.arg(0))),
    )
  };
  if !given.is_object() {
    return Err(not_iterable());
  }
  let mut make = w.get(given, &w.s.async_iterator)?;
  let sync = make.by_ref().is_nullish();
  if sync {
    make = w.get(given, &w.s.sync_iterator)?;
  }
  if !make.by_ref().is_function() {
    return Err(not_iterable());
  }
  let iterator = make.by_ref().call(given, &[])?;
  if !iterator.by_ref().is_object() {
    return Err(w.invalid_state("The iterator method must return an object"));
  }
  let stream = readable::create(w, w.prototype(P::Readable), Algorithm::From, 0.0)?;
  stream.pull.put(w.get(iterator.by_ref(), &w.s.n.next)?);
  stream.cancel.put(w.engine().bool(sync));
  stream.origin.put(iterator);
  stream.flags.set(STARTED);
  Ok(stream.into_object())
});

fn is_sync(w: W<'_, '_>, stream: &Stream<'_>) -> bool {
  stream.cancel.get(w.engine()).by_ref().is_true()
}

pub(super) fn pull<'a>(w: W<'a, '_>, stream: &Stream<'_>) -> Result<Answer<'a>> {
  let iterator = stream.origin.get(w.engine());
  let next = stream.pull.get(w.engine());
  let answer = next.by_ref().call(iterator.by_ref(), &[])?;
  if !is_sync(w, stream) {
    react(w, Ok(Answer::Value(answer)), stream.object(), Step::FromNext)?;
    return Ok(Answer::Later);
  }
  check(w, &answer)?;
  if w.get(answer.by_ref(), &w.s.n.done)?.by_ref().is_true() {
    later(w, stream.object(), Step::FromNext, Ok(answer))?;
  } else {
    let value = w.get(answer.by_ref(), &w.s.n.value)?;
    react(w, Ok(Answer::Value(value)), stream.object(), Step::FromValue)?;
  }
  Ok(Answer::Later)
}

fn check(w: W<'_, '_>, answer: &Own<'_>) -> Result<()> {
  if answer.by_ref().is_object() {
    return Ok(());
  }
  Err(w.invalid_state("The promise returned by the iterator.next() method must fulfill with an object"))
}

/// The iterator's answer is there.
pub(super) fn stepped(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let Some(stream) = w.readable(on) else {
    return Ok(());
  };
  let answer = match settled {
    Ok(answer) => answer,
    Err(reason) => return readable::pulled(w, on, Err(reason)),
  };
  let done = check(w, &answer).and_then(|()| {
    if w.get(answer.by_ref(), &w.s.n.done)?.by_ref().is_true() {
      if stream.is_open() {
        readable::request_close(w, &stream)?;
      }
      return Ok(());
    }
    let value = w.get(answer.by_ref(), &w.s.n.value)?;
    give(w, &stream, value)
  });
  finish(w, on, done)
}

/// The value of an ordinary iterator is there.
pub(super) fn valued(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let Some(stream) = w.readable(on) else {
    return Ok(());
  };
  match settled {
    Ok(value) => finish(w, on, give(w, &stream, value)),
    Err(reason) => {
      // An iterator whose value was no good is told that it is not used on.
      let iterator = stream.origin.get(w.engine());
      if iterator.by_ref().is_object() {
        let told = w
          .callback(iterator.by_ref(), &w.s.n.returns, "return")
          .and_then(|told| {
            if told.by_ref().is_function() {
              told.by_ref().call(iterator.by_ref(), &[])?;
            }
            Ok(())
          });
        if let Err(error) = told {
          drop(w.caught(error)?);
        }
      }
      readable::pulled(w, on, Err(reason))
    },
  }
}

fn give(w: W<'_, '_>, stream: &Stream<'_>, value: Own<'_>) -> Result<()> {
  if stream.is_open() {
    readable::enqueue(w, stream, value)?;
  }
  Ok(())
}

fn finish(w: W<'_, '_>, on: Ref<'_, '_>, done: Result<()>) -> Result<()> {
  match done {
    Ok(()) => readable::pulled(w, on, Ok(w.undefined())),
    Err(error) => readable::pulled(w, on, Err(w.caught(error)?)),
  }
}

pub(super) fn cancel<'a>(w: W<'a, '_>, stream: &Stream<'_>, reason: Ref<'_, '_>) -> Result<Own<'a>> {
  let iterator = stream.origin.get(w.engine());
  let end = w.get(iterator.by_ref(), &w.s.n.returns)?;
  if end.by_ref().is_nullish() {
    return Ok(w.undefined());
  }
  let answer = end.by_ref().call(iterator.by_ref(), &[w.here(reason)])?;
  if is_sync(w, stream) {
    check(w, &answer)?;
    return Ok(w.undefined());
  }
  let checked = native_raw(
    w.engine(),
    c"",
    1,
    &[],
    method!(|call, w| {
      check(w, &w.own(call.arg_ref(0)))?;
      Ok(w.undefined())
    }),
  )?;
  let answer = w.engine().settled(answer.by_ref(), true)?;
  answer.by_ref().then(checked.by_ref(), w.undefined().by_ref())
}
