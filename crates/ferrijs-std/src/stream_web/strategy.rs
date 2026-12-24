//! `ByteLengthQueuingStrategy`, `CountQueuingStrategy`, and what is read from
//! any strategy.

use std::cell::Cell;

use rquickjs::{Result, qjs};

use super::queue::{Queue, Size};
use super::{Defined, P, W, method};
use crate::node::coded;
use crate::utils::kept::Held;
use crate::utils::native::{Call, Native};
use crate::utils::raw::{Own, Ref};

/// The mark of a strategy, and which of the two it is.
pub(super) struct Mark {
  mark: Cell<f64>,
  bytes: bool,
}

impl Held for Mark {
  const NAME: &'static std::ffi::CStr = c"QueuingStrategy";

  fn each(&self, _: &mut dyn FnMut(qjs::JSValue)) {}
}

pub(super) const SIZE_ONE: Native = |call| call.answer(1);

pub(super) const SIZE_BYTES: Native = method!(|call, w| w.get(call.arg_ref(0), &w.s.n.byte_length));

fn make<'a, 'js>(w: W<'a, 'js>, call: &Call<'_, 'js>, of: P, class: &str) -> Result<Own<'a>> {
  let prototype = w.asked(call, of, class)?;
  let init = call.arg_ref(0);
  if !init.is_object() {
    return Err(crate::node::check::invalid_type(
      w.ctx,
      "init",
      "of type object",
      &call.arg(0),
    ));
  }
  let mark = w.get(init, &w.s.n.high_water_mark)?;
  if mark.by_ref().is_undefined() {
    return Err(coded(
      w.ctx,
      "TypeError",
      "ERR_MISSING_OPTION",
      "init.highWaterMark is required",
    ));
  }
  let mark = Mark {
    mark: Cell::new(mark.by_ref().to_number()?),
    bytes: matches!(of, P::ByteLength),
  };
  Ok(w.s.marks.make(w.engine(), prototype.by_ref(), mark)?.into_object())
}

fn read<'a>(w: W<'a, '_>, this: Ref<'_, '_>, bytes: bool, size: bool) -> Result<Own<'a>> {
  let class = if bytes { BYTE_LENGTH.name } else { COUNT.name };
  let mark = w.s.marks.of(w.own(this)).filter(|mark| mark.bytes == bytes);
  let mark = mark.ok_or_else(|| w.invalid_this(class))?;
  if size {
    let size = if bytes { &w.s.size_bytes } else { &w.s.size_one };
    return Ok(Ref::of(size).to_own());
  }
  Ok(w.engine().number(mark.mark.get()))
}

pub(super) const BYTE_LENGTH: Defined = Defined {
  name: "ByteLengthQueuingStrategy",
  length: 1,
  make: method!(|call, w| make(w, call, P::ByteLength, "ByteLengthQueuingStrategy")),
  methods: &[],
  getters: &[
    (
      "highWaterMark",
      method!(|call, w| read(w, call.this_ref(), true, false)),
    ),
    ("size", method!(|call, w| read(w, call.this_ref(), true, true))),
  ],
};

pub(super) const COUNT: Defined = Defined {
  name: "CountQueuingStrategy",
  length: 1,
  make: method!(|call, w| make(w, call, P::Count, "CountQueuingStrategy")),
  methods: &[],
  getters: &[
    (
      "highWaterMark",
      method!(|call, w| read(w, call.this_ref(), false, false)),
    ),
    ("size", method!(|call, w| read(w, call.this_ref(), false, true))),
  ],
};

/// What a strategy says, read in the order the standard reads it.
pub(super) struct Strategy<'a> {
  pub size: Own<'a>,
  mark: Option<f64>,
}

impl<'a> Strategy<'a> {
  pub fn read(w: W<'a, '_>, value: Ref<'_, '_>, name: &str) -> Result<Self> {
    let Some(strategy) = w.dictionary(value, name)? else {
      return Ok(Self {
        size: w.undefined(),
        mark: None,
      });
    };
    let mark = w.get(strategy.by_ref(), &w.s.n.high_water_mark)?;
    let mark = if mark.by_ref().is_undefined() {
      None
    } else {
      Some(mark.by_ref().to_number()?)
    };
    let size = w.callback(strategy.by_ref(), &w.s.n.size, "strategy.size")?;
    Ok(Self { size, mark })
  }

  pub fn mark(&self, w: W<'_, '_>, default: f64) -> Result<f64> {
    match self.mark {
      None => Ok(default),
      Some(mark) if mark.is_nan() || mark < 0.0 => {
        Err(w.invalid_value("RangeError", "strategy.highWaterMark", w.engine().number(mark).by_ref()))
      },
      Some(mark) => Ok(mark),
    }
  }

  /// Set a queue up as it says.
  pub fn apply(self, w: W<'_, '_>, queue: &Queue, default: f64) -> Result<()> {
    queue.mark.set(self.mark(w, default)?);
    let size = self.size.by_ref();
    if size.is_undefined() || size.is_same(Ref::of(&w.s.size_one)) {
      return Ok(());
    }
    if size.is_same(Ref::of(&w.s.size_bytes)) {
      queue.size.set(Size::Bytes);
    } else {
      queue.size.set(Size::Script);
      queue.size_of.put(self.size);
    }
    Ok(())
  }
}
