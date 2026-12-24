//! `tee()`: one stream read by two.

use rquickjs::{Result, qjs};

use super::promised::Deferred;
use super::react::{Answer, Settled, Step, later, react};
use super::readable::{self, Algorithm, BYTES};
use super::reader::{self, Request};
use super::{Flags, P, Stream, W, bytes};
use crate::utils::kept::{Held, Kept, Slot};
use crate::utils::raw::{Own, Ref};

pub(super) const READING: u32 = 1;
const AGAIN_FIRST: u32 = 1 << 1;
const AGAIN_SECOND: u32 = 1 << 2;
const CANCELED_FIRST: u32 = 1 << 3;
const CANCELED_SECOND: u32 = 1 << 4;

/// The flag that a branch asked while a read was under way.
pub(super) fn again(second: bool) -> u32 {
  if second { AGAIN_SECOND } else { AGAIN_FIRST }
}

#[derive(Default)]
pub(super) struct Tee {
  pub stream: Slot,
  pub reader: Slot,
  branches: [Slot; 2],
  reasons: [Slot; 2],
  /// What canceling either branch answers with.
  pub canceled: Deferred,
  pub flags: Flags,
}

impl Held for Tee {
  const NAME: &'static std::ffi::CStr = c"ReadableStreamTee";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    visit(self.stream.raw());
    visit(self.reader.raw());
    self
      .branches
      .iter()
      .chain(&self.reasons)
      .for_each(|slot| visit(slot.raw()));
    self.canceled.each(visit);
  }
}

pub(super) type Teed<'a> = Kept<'a, Tee>;

impl Tee {
  pub fn branch<'a>(&self, w: W<'a, '_>, second: bool) -> Option<Stream<'a>> {
    w.readable(self.branches[usize::from(second)].get(w.engine()).by_ref())
  }

  pub fn is_canceled(&self, second: bool) -> bool {
    self.flags.has(if second { CANCELED_SECOND } else { CANCELED_FIRST })
  }

  /// The stream is at its end, which settles what canceling a branch is worth.
  pub fn over(&self, w: W<'_, '_>) -> Result<()> {
    if self.is_canceled(false) && self.is_canceled(true) {
      return Ok(());
    }
    self.canceled.keep(w, w.undefined().by_ref())
  }

  pub fn fail_both(&self, w: W<'_, '_>, reason: Ref<'_, '_>) -> Result<()> {
    for second in [false, true] {
      if let Some(branch) = self.branch(w, second) {
        readable::fail(w, &branch, reason)?;
      }
    }
    self.over(w)
  }
}

pub(super) fn tee<'a>(w: W<'a, '_>, stream: &Stream<'_>) -> Result<(Stream<'a>, Stream<'a>)> {
  let reader = reader::acquire(w, stream, false, w.prototype(P::DefaultReader))?;
  let teed = w.s.tees.make(w.engine(), Ref::of(&w.s.null), Tee::default())?;
  teed.stream.put(w.own(stream.object()));
  teed.reader.put(w.own(reader.object()));
  teed.canceled.make(w)?;
  let branch = |second: bool| {
    let mark = if stream.is_bytes() { 0.0 } else { 1.0 };
    let branch = readable::create(w, w.prototype(P::Readable), Algorithm::Tee(second), mark)?;
    if stream.is_bytes() {
      branch.flags.set(BYTES);
    }
    branch.origin.put(w.own(teed.object()));
    teed.branches[usize::from(second)].put(w.own(branch.object()));
    Ok::<_, rquickjs::Error>(branch)
  };
  let (first, second) = (branch(false)?, branch(true)?);
  for branch in [&first, &second] {
    later(w, branch.object(), Step::Started, Ok(w.undefined()))?;
  }
  if stream.is_bytes() {
    bytes::follow(w, &teed, &reader)?;
  } else {
    let closed = Answer::Value(reader.closed.get(w)?);
    react(w, Ok(closed), teed.object(), Step::TeeFailed)?;
  }
  Ok((first, second))
}

pub(super) fn failed(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  match (w.s.tees.of(w.own(on)), settled) {
    (Some(teed), Err(reason)) => teed.fail_both(w, reason.by_ref()),
    _ => Ok(()),
  }
}

/// A branch wants a chunk.
pub(super) fn pull(w: W<'_, '_>, on: Ref<'_, '_>, second: bool) -> Result<()> {
  let Some(teed) = w.s.tees.of(w.own(on)) else {
    return Ok(());
  };
  let Some(stream) = w.readable(teed.stream.get(w.engine()).by_ref()) else {
    return Ok(());
  };
  if stream.is_bytes() {
    return bytes::tee_pull(w, &teed, second);
  }
  if teed.flags.has(READING) {
    teed.flags.set(AGAIN_FIRST);
    return Ok(());
  }
  teed.flags.set(READING);
  match w.s.readers.of(teed.reader.get(w.engine())) {
    Some(reader) => reader::read(w, &reader, &stream, Request::Tee(w.own(on).into_raw())),
    None => Ok(()),
  }
}

/// A chunk was read. The branches get it in a microtask of its own, for a
/// failure of the stream to be seen first.
pub(super) fn read(w: W<'_, '_>, on: Ref<'_, '_>, chunk: Own<'_>) -> Result<()> {
  later(w, on, Step::TeeChunk, Ok(chunk))
}

pub(super) fn chunk(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let (Some(teed), Ok(chunk)) = (w.s.tees.of(w.own(on)), settled) else {
    return Ok(());
  };
  teed.flags.unset(AGAIN_FIRST);
  for second in [false, true] {
    if !teed.is_canceled(second)
      && let Some(branch) = teed.branch(w, second)
      && branch.is_open()
    {
      readable::enqueue(w, &branch, w.own(chunk.by_ref()))?;
    }
  }
  teed.flags.unset(READING);
  if teed.flags.has(AGAIN_FIRST) {
    pull(w, on, false)?;
  }
  Ok(())
}

pub(super) fn over(w: W<'_, '_>, on: Ref<'_, '_>) -> Result<()> {
  let Some(teed) = w.s.tees.of(w.own(on)) else {
    return Ok(());
  };
  teed.flags.unset(READING);
  for second in [false, true] {
    if !teed.is_canceled(second)
      && let Some(branch) = teed.branch(w, second)
      && branch.is_open()
    {
      readable::request_close(w, &branch)?;
    }
  }
  teed.over(w)
}

pub(super) fn not_reading(w: W<'_, '_>, on: Ref<'_, '_>) {
  if let Some(teed) = w.s.tees.of(w.own(on)) {
    teed.flags.unset(READING);
  }
}

pub(super) fn cancel<'a>(w: W<'a, '_>, on: Ref<'_, '_>, second: bool, reason: Ref<'_, '_>) -> Result<Own<'a>> {
  let Some(teed) = w.s.tees.of(w.own(on)) else {
    return Ok(w.undefined());
  };
  teed.flags.set(if second { CANCELED_SECOND } else { CANCELED_FIRST });
  teed.reasons[usize::from(second)].put(w.own(reason));
  if teed.is_canceled(!second)
    && let Some(stream) = w.readable(teed.stream.get(w.engine()).by_ref())
  {
    let [first, other] = [0, 1].map(|at: usize| teed.reasons[at].get(w.engine()));
    let both = w.engine().list(&[first.by_ref(), other.by_ref()])?;
    let canceled = readable::cancel(w, &stream, both.by_ref())?;
    teed.canceled.keep(w, canceled.by_ref())?;
  }
  teed.canceled.make(w)
}
