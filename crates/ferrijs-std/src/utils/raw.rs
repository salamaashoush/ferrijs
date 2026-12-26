//! Values without their context.
//!
//! An `rquickjs` value keeps its context alive, so taking one and letting it go
//! touches the context as well, which is a good part of what a small function
//! costs. Inside a call the context is alive anyway. What runs for every event
//! and every chunk works with these instead: a [`Ref`] is borrowed, an [`Own`]
//! has a reference of its own, and neither outlives the call.

#![allow(unsafe_code)]

use std::marker::PhantomData;

use rquickjs::{Atom, Ctx, Error, JsLifetime, Result, Value, qjs};

/// The engine's number for a `Uint8Array`, of the type it answers one in. Whether C's
/// enums are signed is up to the compiler, and Microsoft's says they are.
#[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)] // One of a dozen, and signed already there.
pub(crate) const UINT8: i32 = qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8 as i32;

/// The name of a property, made once.
#[derive(JsLifetime)]
pub struct Name<'js> {
  id: Id,
  /// What keeps `id` in use.
  atom: Atom<'js>,
  value: Value<'js>,
}

/// An atom, for as long as something else keeps it in use.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Id(qjs::JSAtom);

// SAFETY: a number.
unsafe impl JsLifetime<'_> for Id {
  type Changed<'to> = Id;
}

impl Id {
  /// One the engine always has.
  #[must_use]
  pub fn known(name: rquickjs::atom::PredefinedAtom) -> Self {
    Self(name as qjs::JSAtom)
  }
}

/// The names of an object's own enumerable properties: indices, texts, then
/// symbols.
pub struct Keys<'c> {
  engine: Engine<'c>,
  table: *mut qjs::JSPropertyEnum,
  count: u32,
}

impl Keys<'_> {
  #[must_use]
  pub fn len(&self) -> usize {
    self.count as usize
  }

  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  #[must_use]
  pub fn at(&self, index: usize) -> Id {
    assert!(index < self.len(), "a name that is not there");
    // SAFETY: within the table, which lives as long as this.
    Id(unsafe { (*self.table.add(index)).atom })
  }

  pub fn iter(&self) -> impl Iterator<Item = Id> {
    (0..self.len()).map(|index| self.at(index))
  }
}

impl Drop for Keys<'_> {
  fn drop(&mut self) {
    if !self.table.is_null() {
      // SAFETY: the table and count the engine gave, freed once.
      unsafe { qjs::JS_FreePropertyEnum(self.engine.ctx, self.table, self.count) };
    }
  }
}

impl Id {
  pub(crate) fn raw(self) -> qjs::JSAtom {
    self.0
  }

  /// Keep it in use. It has to be so still.
  #[must_use]
  pub fn hold(self, engine: Engine<'_>) -> Key<'_> {
    // SAFETY: an atom in use, of which this takes a reference of its own.
    let id = Id(unsafe { qjs::JS_DupAtom(engine.ctx, self.0) });
    Key { id, engine }
  }

  /// Whether it is an array's index, which the engine keeps in the atom itself
  /// with its top bit for a mark.
  #[must_use]
  pub fn is_index(self) -> bool {
    self.0 >> 31 != 0
  }

  /// Which, for one that is.
  #[must_use]
  pub fn index(self) -> u32 {
    self.0 & !(1 << 31)
  }
}

impl<'js> Name<'js> {
  pub fn new(ctx: &Ctx<'js>, text: &str) -> Result<Self> {
    Self::of(&rquickjs::String::from_str(ctx.clone(), text)?.into_value())
  }

  /// The name that `id` is, whatever keeps that in use now.
  pub(crate) fn from_id(ctx: &Ctx<'js>, id: Id) -> Result<Self> {
    // SAFETY: a name in use. The value that is made of it is this one's.
    let value = unsafe {
      let value = qjs::JS_AtomToValue(ctx.as_raw().as_ptr(), id.0);
      if qjs::JS_IsException(value) {
        return Err(Error::Exception);
      }
      Value::from_raw(ctx.clone(), value)
    };
    Self::of(&value)
  }

  pub fn of(value: &Value<'js>) -> Result<Self> {
    let ctx = value.ctx();
    let atom = Atom::from_value(ctx.clone(), value)?;
    // SAFETY: a live value; the reference taken here is given back once the
    // one that is kept is there.
    let id = unsafe {
      let raw = ctx.as_raw().as_ptr();
      let id = qjs::JS_ValueToAtom(raw, value.as_raw());
      qjs::JS_FreeAtom(raw, id);
      Id(id)
    };
    Ok(Self {
      id,
      atom,
      value: value.clone(),
    })
  }

  #[must_use]
  pub fn id(&self) -> Id {
    self.id
  }

  #[must_use]
  pub fn atom(&self) -> Atom<'js> {
    self.atom.clone()
  }

  /// The name as a value.
  #[must_use]
  pub fn value(&self) -> &Value<'js> {
    &self.value
  }
}

/// A name made from a value for the length of a call.
pub struct Key<'c> {
  id: Id,
  engine: Engine<'c>,
}

impl Key<'_> {
  #[must_use]
  pub fn id(&self) -> Id {
    self.id
  }

  /// The name as text, if it is any.
  pub fn text(&self) -> Result<String> {
    let raw = self.engine.ctx;
    let text = super::chars::Text::new(raw, |length| unsafe {
      qjs::JS_AtomToCStringLen(raw, length, self.id.0)
    })?;
    Ok(String::from_utf8_lossy(text.bytes()).into_owned())
  }
}

impl PartialEq for Key<'_> {
  /// A name is one atom for as long as it is in use.
  fn eq(&self, other: &Self) -> bool {
    self.id == other.id
  }
}

impl Drop for Key<'_> {
  fn drop(&mut self) {
    // SAFETY: the reference taken in `Ref::key`.
    unsafe { qjs::JS_FreeAtom(self.engine.ctx, self.id.0) }
  }
}

/// The context, for the length of a call.
#[derive(Clone, Copy)]
pub struct Engine<'c> {
  ctx: *mut qjs::JSContext,
  life: PhantomData<&'c ()>,
}

impl<'c> Engine<'c> {
  #[must_use]
  pub fn new(ctx: &'c Ctx<'_>) -> Self {
    Self {
      ctx: ctx.as_raw().as_ptr(),
      life: PhantomData,
    }
  }

  fn own(self, value: qjs::JSValue) -> Result<Own<'c>> {
    // SAFETY: only looked at.
    if unsafe { qjs::JS_IsException(value) } {
      return Err(Error::Exception);
    }
    Ok(self.plain(value))
  }

  /// An object that inherits nothing.
  pub fn table(self) -> Result<Own<'c>> {
    // SAFETY: a live context.
    self.own(unsafe { qjs::JS_NewObjectProto(self.ctx, qjs::JS_NULL) })
  }

  pub fn object(self, prototype: Ref<'_, '_>) -> Result<Own<'c>> {
    // SAFETY: a live context, and a prototype of it.
    self.own(unsafe { qjs::JS_NewObjectProto(self.ctx, prototype.value) })
  }

  pub fn list(self, items: &[Ref<'_, '_>]) -> Result<Own<'c>> {
    // SAFETY: a live context. The array takes each reference made here.
    unsafe {
      let values: Vec<qjs::JSValue> = items
        .iter()
        .map(|item| qjs::JS_DupValue(self.ctx, item.value))
        .collect();
      let count = i32::try_from(values.len()).unwrap_or(i32::MAX);
      self.own(qjs::JS_NewArrayFrom(self.ctx, count, values.as_ptr()))
    }
  }

  /// An array of numbers, each whole where it can be, as the engine has them.
  pub(crate) fn number_list(self, numbers: impl Iterator<Item = f64>) -> Result<Own<'c>> {
    let values: Vec<qjs::JSValue> = numbers
      .map(|number| {
        #[allow(clippy::cast_possible_truncation)] // It is held against the number itself.
        let whole = number as i32;
        if f64::from(whole).to_bits() == number.to_bits() {
          qjs::JS_MKVAL(qjs::JS_TAG_INT, whole)
        } else {
          qjs::__JS_NewFloat64(number)
        }
      })
      .collect();
    let Ok(count) = i32::try_from(values.len()) else {
      return Err(Error::Unknown);
    };
    // SAFETY: a live context. Numbers are references to nothing.
    self.own(unsafe { qjs::JS_NewArrayFrom(self.ctx, count, values.as_ptr()) })
  }

  #[must_use]
  pub fn null(self) -> Own<'c> {
    self.plain(qjs::JS_NULL)
  }

  #[must_use]
  pub fn number(self, number: f64) -> Own<'c> {
    self.plain(unsafe { qjs::JS_NewNumber(self.ctx, number) })
  }

  /// A promise that is settled already.
  pub fn settled(self, value: Ref<'_, '_>, kept: bool) -> Result<Own<'c>> {
    // SAFETY: a live context and a value of it, which the call borrows.
    self.own(unsafe { qjs::JS_NewSettledPromise(self.ctx, !kept, value.value) })
  }

  /// A promise, and the functions that keep and break it.
  pub fn promise(self) -> Result<(Own<'c>, Own<'c>, Own<'c>)> {
    let mut settle = [qjs::JS_UNDEFINED; 2];
    // SAFETY: a live context, and room for the two functions it answers with.
    let promise = self.own(unsafe { qjs::JS_NewPromiseCapability(self.ctx, settle.as_mut_ptr()) })?;
    Ok((promise, self.plain(settle[0]), self.plain(settle[1])))
  }

  pub(crate) fn raw(self) -> *mut qjs::JSContext {
    self.ctx
  }

  pub(crate) fn plain(self, value: qjs::JSValue) -> Own<'c> {
    Own { engine: self, value }
  }

  /// The name that `text` spells.
  #[allow(unsafe_code)]
  pub fn key(self, text: &str) -> Result<Key<'c>> {
    // SAFETY: the bytes are read for the call, and the atom that is made is the
    // key's to let go of.
    let atom = unsafe { qjs::JS_NewAtomLen(self.raw(), text.as_ptr().cast(), text.len() as _) };
    if atom == qjs::JS_ATOM_NULL {
      return Err(rquickjs::Error::Exception);
    }
    Ok(Key {
      id: Id(atom),
      engine: self,
    })
  }

  /// A string.
  pub fn text(self, text: &[u8]) -> Result<Own<'c>> {
    // SAFETY: the bytes are read for the call.
    self.own(unsafe { qjs::JS_NewStringLen(self.ctx, text.as_ptr().cast(), text.len() as _) })
  }

  /// An array of these bytes, as numbers.
  pub fn bytes_list(self, bytes: &[u8]) -> Result<Own<'c>> {
    let numbers: Vec<_> = bytes
      .iter()
      .map(|byte| qjs::JS_MKVAL(qjs::JS_TAG_INT, i32::from(*byte)))
      .collect();
    let count = i32::try_from(numbers.len()).unwrap_or(i32::MAX);
    // SAFETY: numbers are references to nothing.
    self.own(unsafe { qjs::JS_NewArrayFrom(self.ctx, count, numbers.as_ptr()) })
  }

  /// A string of these units of UTF-16.
  pub fn units(self, units: &[u16]) -> Result<Own<'c>> {
    // SAFETY: the units are read for the call.
    self.own(unsafe { qjs::JS_NewStringUTF16(self.ctx, units.as_ptr(), units.len() as _) })
  }

  #[must_use]
  pub fn undefined(self) -> Own<'c> {
    self.plain(qjs::JS_UNDEFINED)
  }

  #[must_use]
  pub fn bool(self, is: bool) -> Own<'c> {
    self.plain(if is { qjs::JS_TRUE } else { qjs::JS_FALSE })
  }

  #[must_use]
  pub fn int(self, number: i32) -> Own<'c> {
    self.plain(qjs::JS_MKVAL(qjs::JS_TAG_INT, number))
  }
}

/// How deep native code of ours has gone into a script's value, which may be
/// nested deeper than any thread's stack goes.
pub struct Stack<'c> {
  engine: Engine<'c>,
  level: usize,
  probe: Option<Own<'c>>,
}

impl Engine<'_> {
  /// [`Stack::enter`] for what counts its levels itself.
  pub fn enter(self, level: usize) -> Result<()> {
    if !level.is_multiple_of(Stack::UNSEEN) {
      return Ok(());
    }
    let mut stack = Stack::new(self);
    stack.level = Stack::UNSEEN - 1;
    stack.enter()
  }
}

impl<'c> Stack<'c> {
  /// How many levels go by between two looks at what is left.
  const UNSEEN: usize = 8;

  #[must_use]
  pub fn new(engine: Engine<'c>) -> Self {
    Self {
      engine,
      level: 0,
      probe: None,
    }
  }

  /// Go a level deeper, or fail as the engine does where the realm's stack is
  /// used up.
  #[inline]
  pub fn enter(&mut self) -> Result<()> {
    self.level += 1;
    if self.level.is_multiple_of(Self::UNSEEN) {
      self.look()
    } else {
      Ok(())
    }
  }

  #[inline(never)]
  fn look(&mut self) -> Result<()> {
    /// It does nothing. The engine looks at the stack before it calls one, as
    /// it does not for one of [`super::native`]'s.
    unsafe extern "C" fn nothing(
      _: *mut qjs::JSContext,
      _: qjs::JSValue,
      _: std::ffi::c_int,
      _: *mut qjs::JSValue,
    ) -> qjs::JSValue {
      qjs::JS_UNDEFINED
    }
    let engine = self.engine;
    let probe = if let Some(probe) = self.probe.take() {
      probe
    } else {
      let kind = qjs::JSCFunctionEnum_JS_CFUNC_generic;
      // SAFETY: a live context and a function of the kind it is said to be.
      engine.own(unsafe { qjs::JS_NewCFunction2(engine.ctx, Some(nothing), c"".as_ptr(), 0, kind, 0) })?
    };
    let undefined = engine.undefined();
    probe.by_ref().call(undefined.by_ref(), &[])?;
    self.probe = Some(probe);
    Ok(())
  }

  pub fn leave(&mut self) {
    self.level -= 1;
  }
}

/// A value something else keeps alive.
#[derive(Clone, Copy)]
pub struct Ref<'a, 'c> {
  engine: Engine<'c>,
  value: qjs::JSValue,
  life: PhantomData<&'a ()>,
}

/// A value of our own.
pub struct Own<'c> {
  engine: Engine<'c>,
  value: qjs::JSValue,
}

impl Drop for Own<'_> {
  fn drop(&mut self) {
    // SAFETY: the reference is this one's to give up.
    unsafe { qjs::JS_FreeValue(self.engine.ctx, self.value) }
  }
}

/// Values on their way into arrays, those of one array after those of the one it is in, so
/// that none of them needs memory of its own meanwhile.
pub(crate) struct Pile<'c> {
  engine: Engine<'c>,
  values: Vec<qjs::JSValue>,
}

impl Drop for Pile<'_> {
  fn drop(&mut self) {
    for value in self.values.drain(..) {
      // SAFETY: the references that were put here.
      unsafe { qjs::JS_FreeValue(self.engine.ctx, value) }
    }
  }
}

impl<'c> Pile<'c> {
  pub fn new(engine: Engine<'c>) -> Self {
    Self {
      engine,
      values: Vec::new(),
    }
  }

  pub fn len(&self) -> usize {
    self.values.len()
  }

  pub fn put(&mut self, value: Own<'c>) {
    self.values.push(value.into_raw());
  }

  /// An array of all values from the one at `start` on, which are gone from here.
  pub fn list(&mut self, start: usize) -> Result<Own<'c>> {
    let values = self.values.get(start..).unwrap_or_default();
    let count = i32::try_from(values.len()).map_err(|_| Error::Unknown)?;
    // SAFETY: a live context. The array takes each reference, and lets go of them all
    // where it cannot be made, so they are not this one's any more.
    let made = unsafe { qjs::JS_NewArrayFrom(self.engine.ctx, count, values.as_ptr()) };
    self.values.truncate(start);
    self.engine.own(made)
  }
}

impl<'c> Own<'c> {
  #[must_use]
  pub fn by_ref(&self) -> Ref<'_, 'c> {
    Ref {
      engine: self.engine,
      value: self.value,
      life: PhantomData,
    }
  }

  #[must_use]
  pub fn from_value(value: Value<'_>, engine: Engine<'c>) -> Self {
    Ref::<'_, 'c> {
      engine,
      value: value.as_raw(),
      life: PhantomData,
    }
    .to_own()
  }

  pub(crate) fn into_raw(self) -> qjs::JSValue {
    let value = self.value;
    std::mem::forget(self);
    value
  }

  #[must_use]
  pub fn into_value<'js>(self, ctx: &Ctx<'js>) -> Value<'js> {
    // SAFETY: a live value of this context, whose reference goes along.
    unsafe { Value::from_raw(ctx.clone(), self.into_raw()) }
  }
}

fn done(code: std::ffi::c_int) -> Result<()> {
  if code < 0 { Err(Error::Exception) } else { Ok(()) }
}

// SAFETY for all below: `value` and whatever is passed are alive for the call, in
// the one context there is. The engine borrows what it only reads, and takes the
// reference of what it stores, which `into_raw` hands it.
impl<'a, 'c> Ref<'a, 'c> {
  #[must_use]
  pub fn of<'js: 'c>(value: &'a Value<'js>) -> Self
  where
    'a: 'c,
  {
    Self {
      engine: Engine::new(value.ctx()),
      value: value.as_raw(),
      life: PhantomData,
    }
  }

  /// # Safety
  ///
  /// `value` is alive for `'a`, in the context of `engine`.
  pub(crate) unsafe fn from_raw(engine: Engine<'c>, value: qjs::JSValue) -> Self {
    Self {
      engine,
      value,
      life: PhantomData,
    }
  }

  #[must_use]
  pub fn engine(self) -> Engine<'c> {
    self.engine
  }

  #[must_use]
  pub fn to_own(self) -> Own<'c> {
    self
      .engine
      .plain(unsafe { qjs::JS_DupValue(self.engine.ctx, self.value) })
  }

  #[must_use]
  pub fn to_value<'js>(self, ctx: &Ctx<'js>) -> Value<'js> {
    self.to_own().into_value(ctx)
  }

  pub(crate) fn raw(self) -> qjs::JSValue {
    self.value
  }

  /// Where an object is, which tells it from every other for as long as it
  /// lives.
  #[must_use]
  pub fn address(self) -> *mut std::ffi::c_void {
    // SAFETY: only an object has a place, and only the place is read.
    if self.is_object() {
      unsafe { qjs::JS_VALUE_GET_PTR(self.value) }
    } else {
      std::ptr::null_mut()
    }
  }

  /// Where a string is, which tells it from every other for as long as it lives. Two with
  /// the same text may be in two places.
  pub(crate) fn text_address(self) -> Option<usize> {
    // SAFETY: a string is a pointer, of which only the place is read.
    self
      .is_string()
      .then(|| unsafe { qjs::JS_VALUE_GET_PTR(self.value) } as usize)
  }

  #[must_use]
  pub fn is_empty_text(self) -> bool {
    self.is_string() && self.len().is_ok_and(|length| length == 0)
  }

  /// Whether both are the very same object.
  #[must_use]
  pub fn is_same(self, other: Ref<'_, '_>) -> bool {
    self.is_object()
      && other.is_object()
      && unsafe { qjs::JS_VALUE_GET_PTR(self.value) == qjs::JS_VALUE_GET_PTR(other.value) }
  }

  pub fn prototype(self) -> Result<Own<'c>> {
    self
      .engine
      .own(unsafe { qjs::JS_GetPrototype(self.engine.ctx, self.value) })
  }

  /// Whether `prototype` is anywhere on its line.
  pub fn inherits(self, prototype: Ref<'_, '_>) -> Result<bool> {
    if !self.is_object() {
      return Ok(false);
    }
    let mut line = self.prototype()?;
    while line.by_ref().is_object() {
      if line.by_ref().is_same(prototype) {
        return Ok(true);
      }
      line = line.by_ref().prototype()?;
    }
    Ok(false)
  }

  #[must_use]
  pub fn is_string(self) -> bool {
    unsafe { qjs::JS_IsString(self.value) }
  }

  #[must_use]
  pub fn is_big_int(self) -> bool {
    let tag = unsafe { qjs::JS_VALUE_GET_TAG(self.value) };
    tag == qjs::JS_TAG_BIG_INT || tag == qjs::JS_TAG_SHORT_BIG_INT
  }

  /// Whether it is a whole number that [`Self::int`] answers.
  #[must_use]
  pub fn is_int(self) -> bool {
    unsafe { qjs::JS_VALUE_GET_TAG(self.value) == qjs::JS_TAG_INT }
  }

  /// Whether it is an object of no class but `Object`'s own, whatever it inherits.
  #[must_use]
  pub fn is_plain(self) -> bool {
    /// `JS_CLASS_OBJECT`, "must be first" in the engine's own list.
    const PLAIN: qjs::JSClassID = 1;
    unsafe { qjs::JS_GetClassID(self.value) == PLAIN }
  }

  #[must_use]
  pub fn is_symbol(self) -> bool {
    unsafe { qjs::JS_VALUE_GET_TAG(self.value) == qjs::JS_TAG_SYMBOL }
  }

  #[must_use]
  pub fn is_null(self) -> bool {
    unsafe { qjs::JS_IsNull(self.value) }
  }

  #[must_use]
  pub fn is_bool(self) -> bool {
    unsafe { qjs::JS_IsBool(self.value) }
  }

  #[must_use]
  pub fn is_promise(self) -> bool {
    unsafe { qjs::JS_IsPromise(self.value) }
  }

  #[must_use]
  pub fn is_number(self) -> bool {
    unsafe { qjs::JS_IsNumber(self.value) }
  }

  #[must_use]
  pub fn as_number(self) -> Option<f64> {
    if !unsafe { qjs::JS_IsNumber(self.value) } {
      return None;
    }
    let mut number = 0.0;
    done(unsafe { qjs::JS_ToFloat64(self.engine.ctx, &raw mut number, self.value) }).ok()?;
    Some(number)
  }

  /// The bytes of a `Uint8Array`, a `Buffer` among them. They are good until
  /// anything runs that could change or detach them.
  #[must_use]
  pub fn bytes(self) -> Option<&'a [u8]> {
    unsafe {
      if qjs::JS_GetTypedArrayType(self.value) != UINT8 {
        return None;
      }
      let mut length = 0;
      let start = qjs::JS_GetUint8Array(self.engine.ctx, &raw mut length, self.value);
      if start.is_null() {
        // An empty one, or one whose memory was given away.
        qjs::JS_FreeValue(self.engine.ctx, qjs::JS_GetException(self.engine.ctx));
        return Some(&[]);
      }
      Some(std::slice::from_raw_parts(start, length as usize))
    }
  }

  /// What `then` answers with, on the engine's own promise.
  pub fn then(self, kept: Ref<'_, '_>, broken: Ref<'_, '_>) -> Result<Own<'c>> {
    self
      .engine
      .own(unsafe { qjs::JS_PromiseThen(self.engine.ctx, self.value, kept.value, broken.value) })
  }

  /// Where a promise stands: `None` while it is open, then what it came to.
  #[must_use]
  pub fn outcome(self) -> Option<std::result::Result<Own<'c>, Own<'c>>> {
    unsafe {
      let state = qjs::JS_PromiseState(self.engine.ctx, self.value);
      let result = || self.engine.plain(qjs::JS_PromiseResult(self.engine.ctx, self.value));
      if state == qjs::JSPromiseStateEnum_JS_PROMISE_FULFILLED {
        Some(Ok(result()))
      } else if state == qjs::JSPromiseStateEnum_JS_PROMISE_REJECTED {
        Some(Err(result()))
      } else {
        None
      }
    }
  }

  /// Say that a rejection of this promise is no news to anyone.
  pub fn mark_handled(self) {
    unsafe { qjs::JS_PromiseMarkAsHandled(self.engine.ctx, self.value) }
  }

  /// `Number(self)`
  pub fn to_number(self) -> Result<f64> {
    let mut number = 0.0;
    done(unsafe { qjs::JS_ToFloat64(self.engine.ctx, &raw mut number, self.value) })?;
    Ok(number)
  }

  /// `new self(...args)`
  pub fn construct(self, args: &[Ref<'_, '_>]) -> Result<Own<'c>> {
    let args: Vec<qjs::JSValue> = args.iter().map(|arg| arg.value).collect();
    let count = i32::try_from(args.len()).unwrap_or(i32::MAX);
    self
      .engine
      .own(unsafe { qjs::JS_CallConstructor(self.engine.ctx, self.value, count, args.as_ptr().cast_mut()) })
  }

  /// `Reflect.construct(self, args, of)`
  pub fn construct_as(self, of: Ref<'_, '_>, args: &[Ref<'_, '_>]) -> Result<Own<'c>> {
    let args: Vec<qjs::JSValue> = args.iter().map(|arg| arg.value).collect();
    let count = i32::try_from(args.len()).unwrap_or(i32::MAX);
    let args = args.as_ptr().cast_mut();
    self
      .engine
      .own(unsafe { qjs::JS_CallConstructor2(self.engine.ctx, self.value, of.value, count, args) })
  }

  #[must_use]
  pub fn is_undefined(self) -> bool {
    unsafe { qjs::JS_IsUndefined(self.value) }
  }

  #[must_use]
  pub fn is_nullish(self) -> bool {
    unsafe { qjs::JS_IsUndefined(self.value) || qjs::JS_IsNull(self.value) }
  }

  #[must_use]
  pub fn is_object(self) -> bool {
    unsafe { qjs::JS_IsObject(self.value) }
  }

  #[must_use]
  pub fn is_function(self) -> bool {
    unsafe { qjs::JS_IsFunction(self.engine.ctx, self.value) }
  }

  #[must_use]
  pub fn is_array(self) -> bool {
    unsafe { qjs::JS_IsArray(self.value) }
  }

  #[must_use]
  pub fn is_true(self) -> bool {
    unsafe { qjs::JS_ToBool(self.engine.ctx, self.value) == 1 }
  }

  /// `===`
  #[must_use]
  pub fn is(self, other: Ref<'_, '_>) -> bool {
    unsafe { qjs::JS_IsStrictEqual(self.engine.ctx, self.value, other.value) }
  }

  /// A whole number, or zero for anything else.
  #[must_use]
  pub fn int(self) -> i32 {
    unsafe {
      if qjs::JS_VALUE_GET_TAG(self.value) == qjs::JS_TAG_INT {
        qjs::JS_VALUE_GET_INT(self.value)
      } else {
        0
      }
    }
  }

  pub fn key(self) -> Result<Key<'c>> {
    let id = unsafe { qjs::JS_ValueToAtom(self.engine.ctx, self.value) };
    if id == qjs::JS_ATOM_NULL {
      return Err(Error::Exception);
    }
    Ok(Key {
      id: Id(id),
      engine: self.engine,
    })
  }

  pub fn get(self, name: Id) -> Result<Own<'c>> {
    self
      .engine
      .own(unsafe { qjs::JS_GetProperty(self.engine.ctx, self.value, name.0) })
  }

  /// `name in self`
  pub fn has(self, name: Id) -> Result<bool> {
    let found = unsafe { qjs::JS_HasProperty(self.engine.ctx, self.value, name.0) };
    done(found.min(0))?;
    Ok(found > 0)
  }

  pub fn set(self, name: Id, value: Own<'_>) -> Result<()> {
    done(unsafe { qjs::JS_SetProperty(self.engine.ctx, self.value, name.0, value.into_raw()) })
  }

  /// Give an object a property of its own, whatever it inherits.
  pub fn define(self, name: Id, value: Own<'_>) -> Result<()> {
    let flags = qjs::JS_PROP_C_W_E.cast_signed();
    done(unsafe { qjs::JS_DefinePropertyValue(self.engine.ctx, self.value, name.0, value.into_raw(), flags) })
  }

  /// The same as a class does it for a field, which is an error where it cannot.
  pub fn define_field(self, name: Id, value: Own<'_>) -> Result<()> {
    let flags = (qjs::JS_PROP_C_W_E | qjs::JS_PROP_THROW).cast_signed();
    done(unsafe { qjs::JS_DefinePropertyValue(self.engine.ctx, self.value, name.0, value.into_raw(), flags) })
  }

  pub fn remove(self, name: Id) -> Result<()> {
    done(unsafe { qjs::JS_DeleteProperty(self.engine.ctx, self.value, name.0, 0) })
  }

  pub fn at(self, index: u32) -> Result<Own<'c>> {
    self
      .engine
      .own(unsafe { qjs::JS_GetPropertyUint32(self.engine.ctx, self.value, index) })
  }

  pub fn put(self, index: u32, value: Own<'_>) -> Result<()> {
    done(unsafe { qjs::JS_SetPropertyUint32(self.engine.ctx, self.value, index, value.into_raw()) })
  }

  pub fn keys(self, symbols: bool) -> Result<Keys<'c>> {
    let mut flags = qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_ENUM_ONLY;
    if symbols {
      flags |= qjs::JS_GPN_SYMBOL_MASK;
    }
    let mut table = std::ptr::null_mut();
    let mut count = 0;
    done(unsafe {
      qjs::JS_GetOwnPropertyNames(
        self.engine.ctx,
        &raw mut table,
        &raw mut count,
        self.value,
        flags.cast_signed(),
      )
    })?;
    Ok(Keys {
      engine: self.engine,
      table,
      count,
    })
  }

  /// The value of a property of its own, unless there is none or it has a getter, which
  /// is not called.
  pub(crate) fn data(self, name: Id) -> Result<Option<Own<'c>>> {
    let mut found = std::mem::MaybeUninit::<qjs::JSPropertyDescriptor>::uninit();
    unsafe {
      let raw = self.engine.ctx;
      match qjs::JS_GetOwnProperty(raw, found.as_mut_ptr(), self.value, name.0) {
        0 => Ok(None),
        got if got < 0 => Err(Error::Exception),
        _ => {
          let found = found.assume_init();
          qjs::JS_FreeValue(raw, found.getter);
          qjs::JS_FreeValue(raw, found.setter);
          let value = self.engine.plain(found.value);
          Ok((found.flags & qjs::JS_PROP_GETSET.cast_signed() == 0).then_some(value))
        },
      }
    }
  }

  /// Whether it has that property of its own, and then whether it is
  /// enumerable. A getter is not called.
  pub fn own(self, name: Id) -> Result<Option<bool>> {
    let mut found = std::mem::MaybeUninit::<qjs::JSPropertyDescriptor>::uninit();
    unsafe {
      let raw = self.engine.ctx;
      match qjs::JS_GetOwnProperty(raw, found.as_mut_ptr(), self.value, name.0) {
        0 => Ok(None),
        got if got < 0 => Err(Error::Exception),
        _ => {
          let found = found.assume_init();
          for value in [found.value, found.getter, found.setter] {
            qjs::JS_FreeValue(raw, value);
          }
          Ok(Some(found.flags & qjs::JS_PROP_ENUMERABLE.cast_signed() != 0))
        },
      }
    }
  }

  /// `Object.is`.
  #[must_use]
  pub fn is_same_value(self, other: Ref<'_, '_>) -> bool {
    unsafe { qjs::JS_IsSameValue(self.engine.ctx, self.value, other.value) }
  }

  /// `==`, which may run a script's `valueOf`.
  pub fn is_loosely(self, other: Ref<'_, '_>) -> Result<bool> {
    let equal = unsafe { qjs::JS_IsEqual(self.engine.ctx, self.value, other.value) };
    done(equal.min(0))?;
    Ok(equal > 0)
  }

  /// The length of an array.
  pub fn len(self) -> Result<u32> {
    let mut length = 0;
    done(unsafe { qjs::JS_GetLength(self.engine.ctx, self.value, &raw mut length) })?;
    Ok(u32::try_from(length).unwrap_or(0))
  }

  pub fn is_empty(self) -> Result<bool> {
    Ok(self.len()? == 0)
  }

  pub fn cut(self, length: u32) -> Result<()> {
    done(unsafe { qjs::JS_SetLength(self.engine.ctx, self.value, length.into()) })
  }

  pub fn call(self, this: Ref<'_, '_>, args: &[Ref<'_, '_>]) -> Result<Own<'c>> {
    const FEW: usize = 6;
    let mut few = [qjs::JS_UNDEFINED; FEW];
    if args.len() <= FEW {
      for (place, arg) in few.iter_mut().zip(args) {
        *place = arg.value;
      }
      return self.call_raw(this, &few[..args.len()]);
    }
    let many: Vec<qjs::JSValue> = args.iter().map(|arg| arg.value).collect();
    self.call_raw(this, &many)
  }

  pub(super) fn call_raw(self, this: Ref<'_, '_>, args: &[qjs::JSValue]) -> Result<Own<'c>> {
    let count = i32::try_from(args.len()).unwrap_or(i32::MAX);
    // The engine reads the arguments, whatever the binding says.
    let args = args.as_ptr().cast_mut();
    self
      .engine
      .own(unsafe { qjs::JS_Call(self.engine.ctx, self.value, this.value, count, args) })
  }

  /// `self[name](...args)`
  pub fn invoke(self, name: Id, args: &[Ref<'_, '_>]) -> Result<Own<'c>> {
    self.get(name)?.by_ref().call(self, args)
  }
}
