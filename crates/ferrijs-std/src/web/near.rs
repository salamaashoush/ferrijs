//! The fast way to write plain data for another realm of this process.
//!
//! It takes objects, arrays, and what is in them by itself, and gives up at the first
//! thing that may run a script: a getter, a class, a proxy. Nothing was observed by then,
//! so the whole of it is written again with care. Until then nothing changes, and that is
//! what it lives by: objects of one layout have the same names, and one that has a single
//! holder is not met twice.

use rquickjs::{Ctx, Error, Result, Value, qjs};
use rustc_hash::FxHashMap;

use super::common;
use super::wire::{LAYOUT_NAMES, LAYOUTS, Written, run, tag};
use crate::node::util::types::{Class as Kind, class_of};
use crate::utils::chars::Text;
use crate::utils::inside::Inside;
use crate::utils::raw::{Engine, Id, Ref, Stack};

/// No count of references is as low.
const NOBODY_KNOWS: i32 = i32::MIN;

/// How many strings are remembered, each at its address's place.
const TEXTS: usize = 32;

/// For a string that was there once. The next time it is written to be kept, and is a
/// number after that.
const ONCE: u32 = u32::MAX;

struct Near<'a, 'c, 'js> {
  ctx: &'c Ctx<'js>,
  engine: Engine<'c>,
  inside: Inside,
  to: &'a mut Written,
  stack: Stack<'c>,
  /// How many names each has.
  layouts: Vec<usize>,
  by_place: FxHashMap<usize, usize>,
  /// The layout of the last object, and its number.
  last: (usize, usize),
  texts: [(usize, u32); TEXTS],
  kept_texts: u32,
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
    texts: [(0, ONCE); TEXTS],
    kept_texts: 0,
  };
  // SAFETY: the value outlives the call.
  #[allow(unsafe_code)]
  let value = unsafe { Ref::from_raw(engine, value.as_raw()) };
  match near.value(value, NOBODY_KNOWS) {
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

  /// A value where the engine has it, of which no reference is taken.
  fn stored(&mut self, value: qjs::JSValue) -> Result<()> {
    // SAFETY: it is held by what it is in, which nothing changes meanwhile.
    #[allow(unsafe_code)]
    let value = unsafe { Ref::from_raw(self.engine, value) };
    self.value(value, 0)
  }

  /// `own` is how many of the references to it were taken here. `NOBODY_KNOWS` is for what
  /// is in nothing else of the message.
  fn value(&mut self, value: Ref<'_, 'c>, own: i32) -> Result<()> {
    if let Some(number) = value.as_number() {
      return self.to.plain_number(self.ctx, number);
    }
    if let Some(address) = value.text_address() {
      return self.text(value, address);
    }
    let tag = if value.is_object() {
      return self.object(value, own);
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
    if place.0 != address {
      *place = (address, ONCE);
    } else if place.1 == ONCE {
      place.1 = self.kept_texts;
      self.kept_texts += 1;
      self.to.tag(self.ctx, tag::KEPT_TEXT)?;
    } else {
      let number = place.1 as usize;
      return self.tagged(tag::TEXT_AGAIN, number);
    }
    let text = Text::of(value)?;
    self.to.text(self.ctx, text.bytes())
  }

  fn object(&mut self, value: Ref<'_, 'c>, own: i32) -> Result<()> {
    // SAFETY: a live object. All references but one are ours, which is its only holder's.
    #[allow(unsafe_code)]
    let (layout, is_single) = unsafe {
      let raw = value.raw();
      (
        self.inside.layout(raw),
        self.inside.holders(raw) == own.saturating_add(1),
      )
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
    // SAFETY: a layout that was found to be plain. Nothing runs that could change it.
    #[allow(unsafe_code)]
    let slots = unsafe { self.inside.slots(value.raw(), self.layouts[number]) };
    for slot in slots {
      self.stored(*slot)?;
    }
    Ok(())
  }

  /// Write what a layout is, if it is one to remember.
  fn learn(&mut self, value: Ref<'_, 'c>, layout: usize) -> Result<Option<usize>> {
    let number = self.layouts.len();
    if number < LAYOUTS
      && let Some(known) = common::posted(self.ctx, layout)
    {
      self.tagged(tag::COMMON_LAYOUT, known.number as usize)?;
      self.to.number(self.ctx, known.names.len() as u64)?;
      self.to.raw(self.ctx, &known.names)?;
      self.layouts.push(known.count);
      self.by_place.insert(layout, number);
      return Ok(Some(number));
    }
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
    // SAFETY: a live object.
    #[allow(unsafe_code)]
    if !unsafe { self.inside.is_plain(value.raw(), &keys) } {
      return Ok(None);
    }
    self.to.tag(self.ctx, tag::LAYOUT)?;
    let start = self.to.bytes.len();
    self.to.number(self.ctx, keys.len() as u64)?;
    for id in keys.iter() {
      self.name(id)?;
    }
    common::learn(self.ctx, self.inside, layout, &keys, &self.to.bytes[start..])?;
    self.layouts.push(keys.len());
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
      self.value(item.by_ref(), 1)?;
    }
    self.tagged(tag::OBJECT_END, keys.len())
  }

  /// An array with its items in a row, in runs of a kind.
  fn row(&mut self, value: Ref<'_, 'c>) -> Result<()> {
    // SAFETY: an array of that layout. Nothing runs that could change it.
    #[allow(unsafe_code)]
    let (items, length) = unsafe { (self.inside.items(value.raw()), self.inside.slots(value.raw(), 1)[0]) };
    // SAFETY: a value, of which the tag is looked at first.
    #[allow(unsafe_code)]
    let length =
      unsafe { (qjs::JS_VALUE_GET_NORM_TAG(length) == qjs::JS_TAG_INT).then(|| qjs::JS_VALUE_GET_INT(length)) };
    // Its length may be past them, and what is there comes from elsewhere.
    if length.map(usize::try_from) != Some(Ok(items.len())) {
      return give_up();
    }
    self.tagged(tag::RUNS, items.len())?;
    let mut left = items;
    while !left.is_empty() {
      let (count, is_whole) = numbers(left);
      let run = if count > 0 {
        self.numbers(&left[..count], is_whole)?;
        count
      } else {
        let place = self.to.begin_run(self.ctx, run::VALUES)?;
        let mut count = 0;
        while let Some(item) = left.get(count as usize)
          && !is_number(*item)
        {
          self.stored(*item)?;
          count += 1;
        }
        self.to.end_run(place, count);
        count as usize
      };
      left = &left[run..];
    }
    self.tagged(tag::DENSE_END, 0)
  }

  /// A run of numbers, as they are in memory.
  fn numbers(&mut self, items: &[qjs::JSValue], is_whole: bool) -> Result<()> {
    let place = self
      .to
      .begin_run(self.ctx, if is_whole { run::INTS } else { run::DOUBLES })?;
    self.to.room(self.ctx, items.len() * if is_whole { 4 } else { 8 })?;
    // SAFETY: each has a tag that says so.
    #[allow(unsafe_code)]
    if is_whole {
      let numbers = items.iter().map(|item| unsafe { qjs::JS_VALUE_GET_INT(*item) });
      self.to.bytes.extend(numbers.flat_map(i32::to_ne_bytes));
    } else {
      let numbers = items.iter().map(|item| unsafe {
        if qjs::JS_VALUE_GET_NORM_TAG(*item) == qjs::JS_TAG_INT {
          f64::from(qjs::JS_VALUE_GET_INT(*item))
        } else {
          qjs::JS_VALUE_GET_FLOAT64(*item)
        }
      });
      self.to.bytes.extend(numbers.flat_map(f64::to_ne_bytes));
    }
    self
      .to
      .end_run(place, u32::try_from(items.len()).map_err(|_| Error::Unknown)?);
    Ok(())
  }
}

fn is_number(value: qjs::JSValue) -> bool {
  // SAFETY: only the tag is read.
  #[allow(unsafe_code)]
  let tag = unsafe { qjs::JS_VALUE_GET_NORM_TAG(value) };
  tag == qjs::JS_TAG_INT || tag == qjs::JS_TAG_FLOAT64
}

/// How many numbers there are at the start, and whether the engine has each as a whole one.
fn numbers(items: &[qjs::JSValue]) -> (usize, bool) {
  let mut is_whole = true;
  let count = items.iter().take_while(|item| {
    // SAFETY: only the tag is read.
    #[allow(unsafe_code)]
    let tag = unsafe { qjs::JS_VALUE_GET_NORM_TAG(**item) };
    is_whole &= tag != qjs::JS_TAG_FLOAT64;
    tag == qjs::JS_TAG_INT || tag == qjs::JS_TAG_FLOAT64
  });
  let count = count.count();
  (count, is_whole)
}
