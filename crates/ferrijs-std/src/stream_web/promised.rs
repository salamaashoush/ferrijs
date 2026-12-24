//! `closed` and `ready`: promises a stream keeps for whoever looks.
//!
//! Hardly anything does, so what is kept is where such a promise would stand, and
//! it is made when it is first asked for.

use std::cell::Cell;

use rquickjs::{Result, qjs};

use super::W;
use crate::utils::kept::Slot;
use crate::utils::raw::{Own, Ref};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Phase {
  #[default]
  Open,
  Kept,
  Broken,
}

#[derive(Default)]
pub(super) struct Promised {
  phase: Cell<Phase>,
  promise: Slot,
  keep: Slot,
  fail: Slot,
  reason: Slot,
}

impl Promised {
  pub fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    for slot in [&self.promise, &self.keep, &self.fail, &self.reason] {
      visit(slot.raw());
    }
  }

  pub fn is_open(&self) -> bool {
    self.phase.get() == Phase::Open
  }

  pub fn get<'a>(&self, w: W<'a, '_>) -> Result<Own<'a>> {
    let engine = w.engine();
    if self.promise.is_empty() {
      let promise = match self.phase.get() {
        Phase::Open => {
          let (promise, keep, fail) = engine.promise()?;
          self.keep.put(keep);
          self.fail.put(fail);
          promise
        },
        Phase::Kept => w.kept()?,
        Phase::Broken => w.broken(self.reason.get(engine).by_ref())?,
      };
      // The standard sets its [[PromiseIsHandled]]: nobody need listen.
      promise.by_ref().mark_handled();
      self.promise.put(promise);
    }
    Ok(self.promise.get(engine))
  }

  pub fn keep(&self, w: W<'_, '_>) -> Result<()> {
    if self.is_open() {
      self.phase.set(Phase::Kept);
      self.fail.clear(w.engine());
      let keep = self.keep.take(w.engine());
      w.settle(keep.by_ref(), w.undefined().by_ref())?;
    }
    Ok(())
  }

  pub fn fail(&self, w: W<'_, '_>, reason: Ref<'_, '_>) -> Result<()> {
    if self.is_open() {
      self.phase.set(Phase::Broken);
      self.keep.clear(w.engine());
      self.reason.put(w.own(reason));
      let fail = self.fail.take(w.engine());
      w.settle(fail.by_ref(), reason)?;
    }
    Ok(())
  }

  /// Put another promise in its place.
  pub fn renew(&self, w: W<'_, '_>, phase: Phase) {
    self.phase.set(phase);
    for slot in [&self.promise, &self.keep, &self.fail, &self.reason] {
      slot.clear(w.engine());
    }
  }

  /// See to it that it is broken: this one if it is open, or another.
  pub fn ensure_broken(&self, w: W<'_, '_>, reason: Ref<'_, '_>) -> Result<()> {
    if !self.is_open() {
      self.renew(w, Phase::Open);
    }
    self.fail(w, reason)
  }
}

/// A promise a script was given, by the functions that settle it.
#[derive(Default)]
pub(super) struct Deferred {
  promise: Slot,
  keep: Slot,
  fail: Slot,
}

impl Deferred {
  pub fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    for slot in [&self.promise, &self.keep, &self.fail] {
      visit(slot.raw());
    }
  }

  pub fn is_there(&self) -> bool {
    !self.promise.is_empty()
  }

  /// Make the promise, or answer with the one that was made.
  pub fn make<'a>(&self, w: W<'a, '_>) -> Result<Own<'a>> {
    if self.promise.is_empty() {
      let (promise, keep, fail) = w.engine().promise()?;
      self.promise.put(promise);
      self.keep.put(keep);
      self.fail.put(fail);
    }
    Ok(self.promise.get(w.engine()))
  }

  pub fn keep(&self, w: W<'_, '_>, value: Ref<'_, '_>) -> Result<()> {
    self.fail.clear(w.engine());
    w.settle(self.keep.take(w.engine()).by_ref(), value)
  }

  pub fn fail(&self, w: W<'_, '_>, reason: Ref<'_, '_>) -> Result<()> {
    self.keep.clear(w.engine());
    w.settle(self.fail.take(w.engine()).by_ref(), reason)
  }

  pub fn clear(&self, w: W<'_, '_>) {
    for slot in [&self.promise, &self.keep, &self.fail] {
      slot.clear(w.engine());
    }
  }
}
