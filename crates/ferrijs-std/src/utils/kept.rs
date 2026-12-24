//! Rust state in an object of the engine's, with values the collector follows.
//!
//! An `rquickjs` class does this too, behind a borrow check and a reference to
//! the context for each use. This is for the state of a stream, which is used
//! many times for every chunk.

#![allow(unsafe_code)]

use std::cell::Cell;
use std::ffi::CStr;
use std::marker::PhantomData;
use std::ops::Deref;

use rquickjs::{Ctx, JsLifetime, Result, qjs};

use super::raw::{Engine, Own, Ref};

/// A value the state holds, `undefined` until something is put there.
pub struct Slot(Cell<qjs::JSValue>);

impl Default for Slot {
  fn default() -> Self {
    Self(Cell::new(qjs::JS_UNDEFINED))
  }
}

impl Slot {
  pub fn get<'c>(&self, engine: Engine<'c>) -> Own<'c> {
    // SAFETY: alive while the state holds it, and copied out with a reference.
    unsafe { Ref::from_raw(engine, self.0.get()) }.to_own()
  }

  pub fn put(&self, value: Own<'_>) {
    let engine = value.by_ref().engine();
    drop(engine.plain(self.0.replace(value.into_raw())));
  }

  pub fn take<'c>(&self, engine: Engine<'c>) -> Own<'c> {
    engine.plain(self.0.replace(qjs::JS_UNDEFINED))
  }

  pub fn clear(&self, engine: Engine<'_>) {
    drop(self.take(engine));
  }

  pub fn is_empty(&self) -> bool {
    // SAFETY: only its tag is looked at.
    unsafe { qjs::JS_IsUndefined(self.0.get()) }
  }

  pub fn raw(&self) -> qjs::JSValue {
    self.0.get()
  }
}

/// State that can be kept. Whatever is behind a `RefCell` must not be borrowed
/// while the engine runs: it may collect at any allocation.
pub trait Held: 'static {
  const NAME: &'static CStr;

  /// Every value it holds.
  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue));
}

/// The class of one kind of state, in one runtime.
pub struct Kind<T> {
  id: qjs::JSClassID,
  of: PhantomData<T>,
}

// SAFETY: a number.
unsafe impl<T: 'static> JsLifetime<'_> for Kind<T> {
  type Changed<'to> = Kind<T>;
}

unsafe extern "C" fn finalize<T: Held>(runtime: *mut qjs::JSRuntime, value: qjs::JSValue) {
  let mut id = 0;
  // SAFETY: called once for an object of this class, whose opaque is the box
  // `Kind::make` put there.
  unsafe {
    let state = qjs::JS_GetAnyOpaque(value, &raw mut id).cast::<T>();
    if state.is_null() {
      return;
    }
    let state = Box::from_raw(state);
    state.each(&mut |held| qjs::JS_FreeValueRT(runtime, held));
  }
}

unsafe extern "C" fn mark<T: Held>(runtime: *mut qjs::JSRuntime, value: qjs::JSValue, func: qjs::JS_MarkFunc) {
  let mut id = 0;
  // SAFETY: as above, on an object that is still alive.
  unsafe {
    let state = qjs::JS_GetAnyOpaque(value, &raw mut id).cast::<T>();
    if let Some(state) = state.as_ref() {
      state.each(&mut |held| qjs::JS_MarkValue(runtime, held, func));
    }
  }
}

impl<T: Held> Kind<T> {
  pub fn define(ctx: &Ctx<'_>) -> Result<Self> {
    let mut id = 0;
    let class = qjs::JSClassDef {
      class_name: T::NAME.as_ptr(),
      finalizer: Some(finalize::<T>),
      gc_mark: Some(mark::<T>),
      call: None,
      exotic: std::ptr::null_mut(),
    };
    // SAFETY: a live runtime, which copies the definition.
    let defined = unsafe {
      let runtime = qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
      qjs::JS_NewClassID(runtime, &raw mut id);
      qjs::JS_NewClass(runtime, id, &raw const class)
    };
    if defined < 0 {
      return Err(rquickjs::Error::Exception);
    }
    Ok(Self { id, of: PhantomData })
  }

  pub fn make<'c>(&self, engine: Engine<'c>, prototype: Ref<'_, '_>, state: T) -> Result<Kept<'c, T>> {
    // SAFETY: a live context and a prototype of it; the object takes the box,
    // which `finalize` takes back.
    unsafe {
      let object = engine.plain(qjs::JS_NewObjectProtoClass(engine.raw(), prototype.raw(), self.id));
      if !object.by_ref().is_object() {
        return Err(rquickjs::Error::Exception);
      }
      let state = Box::into_raw(Box::new(state));
      qjs::JS_SetOpaque(object.by_ref().raw(), state.cast());
      Ok(Kept { object, state })
    }
  }

  /// The state in an object, if it is of this kind.
  pub fn of<'c>(&self, object: Own<'c>) -> Option<Kept<'c, T>> {
    // SAFETY: the engine checks the class, so what it answers is our box.
    let state = unsafe { qjs::JS_GetOpaque(object.by_ref().raw(), self.id) }.cast::<T>();
    if state.is_null() {
      return None;
    }
    Some(Kept { object, state })
  }
}

/// A state and the object that keeps it alive.
pub struct Kept<'c, T> {
  object: Own<'c>,
  state: *const T,
}

impl<T> Deref for Kept<'_, T> {
  type Target = T;

  fn deref(&self) -> &T {
    // SAFETY: the box lives as long as the object, which this holds.
    unsafe { &*self.state }
  }
}

impl<'c, T> Kept<'c, T> {
  pub fn object(&self) -> Ref<'_, 'c> {
    self.object.by_ref()
  }

  pub fn into_object(self) -> Own<'c> {
    self.object
  }
}

/// A few values and flags that several functions share: what closures over the
/// same variables would be.
pub struct Record {
  slots: Box<[Slot]>,
  flags: Cell<u32>,
  count: Cell<i32>,
}

impl Held for Record {
  const NAME: &'static CStr = c"Record";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    for slot in &self.slots {
      visit(slot.raw());
    }
  }
}

impl Record {
  pub fn new(size: usize) -> Self {
    Self {
      slots: (0..size).map(|_| Slot::default()).collect(),
      flags: Cell::new(0),
      count: Cell::new(0),
    }
  }

  pub fn slot(&self, at: usize) -> &Slot {
    &self.slots[at]
  }

  pub fn has(&self, flag: u32) -> bool {
    self.flags.get() & flag != 0
  }

  pub fn mark(&self, flag: u32, on: bool) {
    let flags = self.flags.get();
    self.flags.set(if on { flags | flag } else { flags & !flag });
  }

  /// Mark it, and answer whether it was marked before.
  pub fn mark_once(&self, flag: u32) -> bool {
    let before = self.has(flag);
    self.mark(flag, true);
    before
  }

  pub fn add(&self, more: i32) -> i32 {
    let count = self.count.get() + more;
    self.count.set(count);
    count
  }
}
