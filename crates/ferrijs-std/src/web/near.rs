//! The fast way to write plain data for another realm of this process.
//!
//! It takes objects, arrays, and what is in them by itself, and gives up at the first
//! thing that may run a script: a getter, a class, a proxy. Nothing was observed by then,
//! so the whole of it is written again with care. Until then nothing changes, and that is
//! what it lives by: objects of one layout have the same names, and one that has a single
//! holder is not met twice.

use rquickjs::{Ctx, Error, Result, Value, qjs};
use rustc_hash::FxHashMap;

use super::wire::{LAYOUT_NAMES, LAYOUTS, Written, run, small, tag};
use crate::node::util::types::{Class as Kind, class_of};
use crate::utils::chars::Text;
use crate::utils::inside::Inside;
use crate::utils::raw::{Engine, Id, Key, Ref, Stack};

/// How many strings are remembered, each at its address's place.
const TEXTS: usize = 64;

/// A string that was there before is written once more to be kept, and is a number after.
#[derive(Clone, Copy)]
enum Known {
  Seen,
  Kept(usize),
}

struct Near<'a, 'c, 'js> {
  ctx: &'c Ctx<'js>,
  engine: Engine<'c>,
  inside: Inside,
  to: &'a mut Written,
  stack: Stack<'c>,
  /// The names of each.
  layouts: Vec<Box<[Key<'c>]>>,
  by_place: FxHashMap<usize, usize>,
  /// The layout of the last object, and its number.
  last: (usize, usize),
  texts: [(usize, Known); TEXTS],
  kept_texts: usize,
}

/// Write `value`, unless it takes care to. Then `to` is as it was.
pub(super) fn write<'js>(ctx: &Ctx<'js>, to: &mut Written, value: &Value<'js>) -> Result<bool> {
  let Some(inside) = Inside::of(ctx)? else {
    return Ok(false);
  };
  let engine = Engine::new(ctx);
  let mut near = Near {
    ctx,
    engine,
    inside,
    to,
    stack: Stack::new(engine),
    layouts: Vec::new(),
    by_place: FxHashMap::default(),
    last: (0, 0),
    texts: [(0, Known::Seen); TEXTS],
    kept_texts: 0,
  };
  // SAFETY: the value outlives the call.
  #[allow(unsafe_code)]
  let value = unsafe { Ref::from_raw(engine, value.as_raw()) };
  match near.value(value, true) {
    Ok(()) => Ok(true),
    // Nothing here fails with it but `give_up`.
    Err(Error::Unknown) => {
      to.forget();
      Ok(false)
    },
    Err(error) => Err(error),
  }
}

fn give_up<T>() -> Result<T> {
  Err(Error::Unknown)
}

impl<'c> Near<'_, 'c, '_> {
  fn tagged(&mut self, tag: u8, count: usize) -> Result<()> {
    self.to.tag(self.ctx, tag)?;
    self.to.number(self.ctx, count as u64)
  }

  /// `is_root`: nobody knows who else has it.
  fn value(&mut self, value: Ref<'_, 'c>, is_root: bool) -> Result<()> {
    if let Some(number) = value.as_number() {
      return self.to.plain_number(self.ctx, number);
    }
    if let Some(address) = value.text_address() {
      return self.text(value, address);
    }
    let tag = if value.is_object() {
      return self.object(value, is_root);
    } else if value.is_undefined() {
      tag::UNDEFINED
    } else if value.is_null() {
      tag::NULL
    } else if value.is_bool() {
      if value.is_true() { tag::TRUE } else { tag::FALSE }
    } else {
      return give_up();
    };
    self.to.tag(self.ctx, tag)
  }

  fn text(&mut self, value: Ref<'_, 'c>, address: usize) -> Result<()> {
    let place = &mut self.texts[(address >> 4) % TEXTS];
    if place.0 == address {
      if let Known::Kept(number) = place.1 {
        return self.tagged(tag::TEXT_AGAIN, number);
      }
      place.1 = Known::Kept(self.kept_texts);
      self.kept_texts += 1;
      self.to.tag(self.ctx, tag::KEPT_TEXT)?;
    } else {
      *place = (address, Known::Seen);
    }
    let text = Text::of(value)?;
    self.to.text(self.ctx, text.bytes())
  }

  fn object(&mut self, value: Ref<'_, 'c>, is_root: bool) -> Result<()> {
    // SAFETY: a live object. One reference is ours, and one its only holder's.
    #[allow(unsafe_code)]
    let (layout, is_single) = unsafe {
      let raw = value.raw();
      (self.inside.layout(raw), !is_root && self.inside.holders(raw) == 2)
    };
    let is_row = self.inside.is_row(layout);
    if !is_row && class_of(self.ctx, value.raw()) != Kind::Object {
      return give_up();
    }
    if is_single {
      self.to.count += 1;
    } else if let Some(known) = self.to.know(value.address() as usize) {
      return self.tagged(tag::AGAIN, known as usize);
    }
    self.stack.enter()?;
    let written = if is_row {
      self.row(value)
    } else {
      self.laid_out(value, layout)
    };
    self.stack.leave();
    written
  }

  fn laid_out(&mut self, value: Ref<'_, 'c>, layout: usize) -> Result<()> {
    let number = if self.last.0 == layout {
      self.last.1
    } else if let Some(known) = self.by_place.get(&layout) {
      *known
    } else {
      match self.learn(value, layout)? {
        Some(number) => number,
        None => return self.named(value),
      }
    };
    self.last = (layout, number);
    self.tagged(tag::LAID_OUT, number)?;
    for at in 0..self.layouts[number].len() {
      let item = value.get(self.layouts[number][at].id())?;
      self.value(item.by_ref(), false)?;
    }
    Ok(())
  }

  /// Write what a layout is, if it is one to remember.
  fn learn(&mut self, value: Ref<'_, 'c>, layout: usize) -> Result<Option<usize>> {
    let number = self.layouts.len();
    let keys = value.keys(false)?;
    if number == LAYOUTS || keys.len() > LAYOUT_NAMES || keys.iter().any(Id::is_index) {
      return Ok(None);
    }
    for id in keys.iter() {
      if value.data(id)?.is_none() {
        return give_up();
      }
    }
    // SAFETY: as in `object`. One that was only made as it was asked for is another now.
    #[allow(unsafe_code)]
    if unsafe { self.inside.layout(value.raw()) } != layout {
      return give_up();
    }
    self.tagged(tag::LAYOUT, keys.len())?;
    for id in keys.iter() {
      self.name(id)?;
    }
    self.layouts.push(keys.iter().map(|id| id.hold(self.engine)).collect());
    self.by_place.insert(layout, number);
    Ok(Some(number))
  }

  fn name(&mut self, id: Id) -> Result<()> {
    let raw = self.engine.raw();
    // SAFETY: a name in use.
    #[allow(unsafe_code)]
    let name = Text::new(raw, |length| unsafe { qjs::JS_AtomToCStringLen(raw, length, id.raw()) })?;
    self.to.text(self.ctx, name.bytes())
  }

  /// An object with every name beside its value.
  fn named(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    self.to.tag(self.ctx, tag::OBJECT)?;
    let keys = value.keys(false)?;
    for id in keys.iter() {
      let Some(item) = value.data(id)? else {
        return give_up();
      };
      if id.is_index() {
        self.to.plain_number(self.ctx, f64::from(id.index()))?;
      } else {
        self.name(id)?;
      }
      // `data` took a reference as `get` does.
      self.value(item.by_ref(), false)?;
    }
    self.tagged(tag::OBJECT_END, keys.len())
  }

  /// An array with its items in a row, in runs of a kind.
  fn row(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    let length = value.len()?;
    // Its length may be past its items, which then are none. That the last is there says
    // that all are.
    if let Some(last) = length.checked_sub(1) {
      let last = Id::at(last).ok_or(Error::Unknown)?;
      if value.data(last)?.is_none() {
        return give_up();
      }
    }
    self.tagged(tag::RUNS, length as usize)?;
    let mut at = 0;
    let mut next = if length > 0 { Some(value.at(0)?) } else { None };
    while let Some(mut item) = next.take() {
      let kind = match item.by_ref().as_number() {
        Some(number) if small(number).is_some() => run::INTS,
        Some(_) => run::DOUBLES,
        None => run::VALUES,
      };
      let place = self.to.begin_run(self.ctx, kind)?;
      let start = at;
      loop {
        match (kind, item.by_ref().as_number()) {
          (run::VALUES, None) => self.value(item.by_ref(), false)?,
          (run::DOUBLES, Some(number)) => {
            self.to.item(self.ctx, &number.to_ne_bytes(), length - at)?;
          },
          (run::INTS, Some(number)) if let Some(whole) = small(number) => {
            self.to.item(self.ctx, &whole.to_ne_bytes(), length - at)?;
          },
          _ => {
            next = Some(item);
            break;
          },
        }
        at += 1;
        if at == length {
          break;
        }
        item = value.at(at)?;
      }
      self.to.end_run(place, at - start);
    }
    self.tagged(tag::DENSE_END, 0)
  }
}
