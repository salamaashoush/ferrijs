//! Chunks that wait, with their sizes.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use rquickjs::{Result, qjs};

use super::W;
use crate::utils::kept::Slot;
use crate::utils::raw::{Own, Ref};

/// What a chunk's size is.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Size {
  #[default]
  One,
  /// `chunk.byteLength`
  Bytes,
  /// What the script's function says.
  Script,
}

#[derive(Default)]
pub(super) struct Queue {
  chunks: RefCell<VecDeque<(qjs::JSValue, f64)>>,
  total: Cell<f64>,
  pub mark: Cell<f64>,
  pub size: Cell<Size>,
  pub size_of: Slot,
}

impl Queue {
  pub fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    self.chunks.borrow().iter().for_each(|(chunk, _)| visit(*chunk));
    visit(self.size_of.raw());
  }

  pub fn is_empty(&self) -> bool {
    self.chunks.borrow().is_empty()
  }

  /// How much more there is room for.
  pub fn room(&self) -> f64 {
    self.mark.get() - self.total.get()
  }

  pub fn measure(&self, w: W<'_, '_>, chunk: Ref<'_, '_>) -> Result<f64> {
    match self.size.get() {
      Size::One => Ok(1.0),
      #[allow(clippy::cast_precision_loss)] // No memory is that large.
      Size::Bytes => match chunk.bytes() {
        Some(bytes) => Ok(bytes.len() as f64),
        None => w.get(chunk, &w.s.n.byte_length)?.by_ref().to_number(),
      },
      Size::Script => {
        let size_of = self.size_of.get(w.engine());
        let size = size_of.by_ref().call(w.undefined().by_ref(), &[w.here(chunk)])?;
        size.by_ref().to_number()
      },
    }
  }

  /// `EnqueueValueWithSize`
  pub fn push(&self, w: W<'_, '_>, chunk: Own<'_>, size: f64) -> Result<()> {
    if size.is_nan() || size < 0.0 || size.is_infinite() {
      return Err(w.invalid_value("RangeError", "size", w.engine().number(size).by_ref()));
    }
    self.chunks.borrow_mut().push_back((chunk.into_raw(), size));
    self.total.set(self.total.get() + size);
    Ok(())
  }

  pub fn first<'a>(&self, w: W<'a, '_>) -> Option<Own<'a>> {
    let raw = self.chunks.borrow().front().map(|(chunk, _)| *chunk)?;
    Some(borrowed(w, raw).to_own())
  }

  pub fn pop<'a>(&self, w: W<'a, '_>) -> Option<Own<'a>> {
    let (chunk, size) = self.chunks.borrow_mut().pop_front()?;
    // Sizes that are not whole may not add up to nothing.
    self.total.set((self.total.get() - size).max(0.0));
    Some(w.engine().plain(chunk))
  }

  pub fn clear(&self, w: W<'_, '_>) {
    let gone = std::mem::take(&mut *self.chunks.borrow_mut());
    self.total.set(0.0);
    for (chunk, _) in gone {
      drop(w.engine().plain(chunk));
    }
  }
}

/// A value whose holder is alive.
#[allow(unsafe_code)]
pub(super) fn borrowed<'a>(w: W<'a, '_>, value: qjs::JSValue) -> Ref<'a, 'a> {
  // SAFETY: the callers take a reference of their own before anything runs.
  unsafe { Ref::from_raw(w.engine(), value) }
}
