//! `for await` over a `ReadableStream`.

use std::cell::Cell;

use rquickjs::{Object, Result, Value, qjs};

use super::promised::Deferred;
use super::readable;
use super::reader::{self, Request};
use super::{P, W, promising};
use crate::utils::kept::{Held, Kept, Slot};
use crate::utils::native::{methods, native_raw};
use crate::utils::raw::{Own, Ref};

#[derive(Default)]
pub(super) struct Iterating {
  reader: Slot,
  /// What the last call answered with, while it is open.
  ongoing: Slot,
  asked: Deferred,
  begun: Cell<bool>,
  keeps: Cell<bool>,
  done: Cell<bool>,
}

impl Held for Iterating {
  const NAME: &'static std::ffi::CStr = c"ReadableStream AsyncIterator";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    visit(self.reader.raw());
    visit(self.ongoing.raw());
    self.asked.each(visit);
  }
}

type Iterates<'a> = Kept<'a, Iterating>;

impl<'js> W<'_, 'js> {
  /// The prototype of the iterators. What it inherits has no name in the
  /// language: only an async generator, which only syntax makes, leads to it.
  fn iterator_prototype(self) -> Result<Value<'js>> {
    if let Some(made) = self.s.iterator.get() {
      return Ok(made.clone());
    }
    let mut line: Option<Object<'js>> = Some(self.ctx.eval("(async function* () {})()")?);
    for _ in 0..3 {
      line = line.and_then(|object| object.get_prototype());
    }
    let prototype = Object::new_proto(self.ctx.clone(), line.as_ref())?;
    methods(
      &prototype,
      true,
      &[
        ("next", 0, promising!(|call, w| next(w, &w.iterates(call.this_ref())?))),
        (
          "return",
          1,
          promising!(|call, w| finish(w, &w.iterates(call.this_ref())?, call.arg_ref(0))),
        ),
      ],
    )?;
    prototype.prop(
      rquickjs::atom::PredefinedAtom::SymbolToStringTag,
      rquickjs::object::Property::from("ReadableStream AsyncIterator").configurable(),
    )?;
    Ok(self.s.iterator.get_or_init(|| prototype.into_value()).clone())
  }
}

impl<'a> W<'a, '_> {
  fn iterates(self, this: Ref<'_, '_>) -> Result<Iterates<'a>> {
    self
      .s
      .iterators
      .of(self.own(this))
      .ok_or_else(|| self.invalid_this("ReadableStreamAsyncIterator"))
  }
}

pub(super) fn values<'a>(w: W<'a, '_>, this: Ref<'_, '_>, options: Ref<'_, '_>) -> Result<Own<'a>> {
  let stream = w.this_readable(this)?;
  let keeps = match w.dictionary(options, "options")? {
    Some(options) => w.get(options.by_ref(), &w.s.n.prevent_cancel)?.by_ref().is_true(),
    None => false,
  };
  let reader = reader::acquire(w, &stream, false, w.prototype(P::DefaultReader))?;
  let iterating = Iterating::default();
  iterating.reader.put(reader.into_object());
  iterating.ongoing.put(w.kept()?);
  iterating.keeps.set(keeps);
  let prototype = w.iterator_prototype()?;
  let made = w.s.iterators.make(w.engine(), Ref::of(&prototype), iterating)?;
  Ok(made.into_object())
}

/// `function`, once what was asked before has been answered either way.
fn after<'a>(w: W<'a, '_>, on: &Iterates<'_>, value: Ref<'_, '_>, ending: bool) -> Result<Option<Own<'a>>> {
  let ongoing = on.ongoing.get(w.engine());
  // The first call waits for a promise that is kept, as the standard's do for
  // their own: a source that is only starting has its first chunk by then.
  let begun = on.begun.replace(true) || ending;
  if begun && ongoing.by_ref().outcome().is_some() {
    return Ok(None);
  }
  let ending = w.engine().bool(ending);
  let held = [w.here(on.object()), w.here(value), ending.by_ref()];
  let steps = native_raw(
    w.engine(),
    c"",
    0,
    &held,
    promising!(|call, w| {
      let on = w.iterates(call.held_ref(0))?;
      if call.held_ref(2).is_true() {
        finish_now(w, &on, call.held_ref(1))
      } else {
        read(w, &on)
      }
    }),
  )?;
  let answer = ongoing.by_ref().then(steps.by_ref(), steps.by_ref())?;
  on.ongoing.put(w.own(answer.by_ref()));
  Ok(Some(answer))
}

fn next<'a>(w: W<'a, '_>, on: &Iterates<'_>) -> Result<Own<'a>> {
  if let Some(answer) = after(w, on, w.undefined().by_ref(), false)? {
    return Ok(answer);
  }
  let answer = read(w, on)?;
  on.ongoing.put(w.own(answer.by_ref()));
  Ok(answer)
}

fn read<'a>(w: W<'a, '_>, on: &Iterates<'_>) -> Result<Own<'a>> {
  let ended = || w.engine().settled(w.result(w.undefined(), true)?.by_ref(), true);
  if on.done.get() {
    return ended();
  }
  let Some(reader) = w.s.readers.of(on.reader.get(w.engine())) else {
    return ended();
  };
  let stream = w.read_by(&reader)?;
  if stream.is_readable() && stream.has_chunks() {
    return reader::read_promise(w, &reader, &stream);
  }
  let promise = on.asked.make(w)?;
  reader::read(w, &reader, &stream, Request::Iterate(w.own(on.object()).into_raw()))?;
  Ok(promise)
}

pub(super) fn chunk(w: W<'_, '_>, on: Ref<'_, '_>, chunk: Own<'_>) -> Result<()> {
  let on = w.iterates(on)?;
  let result = w.result(chunk, false)?;
  on.asked.keep(w, result.by_ref())?;
  on.asked.clear(w);
  Ok(())
}

fn end(w: W<'_, '_>, on: &Iterates<'_>) -> Result<()> {
  on.done.set(true);
  match w.s.readers.of(on.reader.take(w.engine())) {
    Some(reader) => reader::release(w, &reader),
    None => Ok(()),
  }
}

pub(super) fn over(w: W<'_, '_>, on: Ref<'_, '_>) -> Result<()> {
  let on = w.iterates(on)?;
  end(w, &on)?;
  let result = w.result(w.undefined(), true)?;
  on.asked.keep(w, result.by_ref())?;
  on.asked.clear(w);
  Ok(())
}

pub(super) fn failed(w: W<'_, '_>, on: Ref<'_, '_>, reason: Ref<'_, '_>) -> Result<()> {
  let on = w.iterates(on)?;
  end(w, &on)?;
  on.asked.fail(w, reason)?;
  on.asked.clear(w);
  Ok(())
}

/// `return()`
fn finish<'a>(w: W<'a, '_>, on: &Iterates<'_>, value: Ref<'_, '_>) -> Result<Own<'a>> {
  if let Some(answer) = after(w, on, value, true)? {
    return Ok(answer);
  }
  let answer = finish_now(w, on, value)?;
  on.ongoing.put(w.own(answer.by_ref()));
  Ok(answer)
}

fn finish_now<'a>(w: W<'a, '_>, on: &Iterates<'_>, value: Ref<'_, '_>) -> Result<Own<'a>> {
  let result = w.result(w.own(value), true)?;
  if on.done.get() {
    return w.engine().settled(result.by_ref(), true);
  }
  let reader = w.s.readers.of(on.reader.get(w.engine()));
  let canceled = match reader {
    Some(reader) if !on.keeps.get() => {
      let stream = w.read_by(&reader)?;
      Some(readable::cancel(w, &stream, value)?)
    },
    _ => None,
  };
  end(w, on)?;
  let Some(canceled) = canceled else {
    return w.engine().settled(result.by_ref(), true);
  };
  let answer = native_raw(w.engine(), c"", 0, &[result.by_ref()], |call| Ok(call.held(0)))?;
  canceled.by_ref().then(answer.by_ref(), w.undefined().by_ref())
}
