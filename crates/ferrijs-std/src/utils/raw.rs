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

/// The name of a property, made once.
#[derive(JsLifetime)]
pub struct Name<'js> {
  id: Id,
  /// What keeps `id` in use.
  atom: Atom<'js>,
}

/// An atom, for as long as something else keeps it in use.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Id(qjs::JSAtom);

// SAFETY: a number.
unsafe impl JsLifetime<'_> for Id {
  type Changed<'to> = Id;
}

impl<'js> Name<'js> {
  pub fn new(ctx: &Ctx<'js>, text: &str) -> Result<Self> {
    Self::of(&rquickjs::String::from_str(ctx.clone(), text)?.into_value())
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
    Ok(Self { id, atom })
  }

  pub fn id(&self) -> Id {
    self.id
  }

  pub fn atom(&self) -> Atom<'js> {
    self.atom.clone()
  }
}

/// A name made from a value for the length of a call.
pub struct Key<'c> {
  id: Id,
  engine: Engine<'c>,
}

impl Key<'_> {
  pub fn id(&self) -> Id {
    self.id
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

  fn plain(self, value: qjs::JSValue) -> Own<'c> {
    Own { engine: self, value }
  }

  pub fn undefined(self) -> Own<'c> {
    self.plain(qjs::JS_UNDEFINED)
  }

  pub fn bool(self, is: bool) -> Own<'c> {
    self.plain(if is { qjs::JS_TRUE } else { qjs::JS_FALSE })
  }

  pub fn int(self, number: i32) -> Own<'c> {
    self.plain(qjs::JS_MKVAL(qjs::JS_TAG_INT, number))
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

impl<'c> Own<'c> {
  pub fn by_ref(&self) -> Ref<'_, 'c> {
    Ref {
      engine: self.engine,
      value: self.value,
      life: PhantomData,
    }
  }

  fn into_raw(self) -> qjs::JSValue {
    let value = self.value;
    std::mem::forget(self);
    value
  }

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
  pub(super) unsafe fn from_raw(engine: Engine<'c>, value: qjs::JSValue) -> Self {
    Self {
      engine,
      value,
      life: PhantomData,
    }
  }

  pub fn engine(self) -> Engine<'c> {
    self.engine
  }

  pub fn to_own(self) -> Own<'c> {
    self
      .engine
      .plain(unsafe { qjs::JS_DupValue(self.engine.ctx, self.value) })
  }

  pub fn to_value<'js>(self, ctx: &Ctx<'js>) -> Value<'js> {
    self.to_own().into_value(ctx)
  }

  pub fn is_undefined(self) -> bool {
    unsafe { qjs::JS_IsUndefined(self.value) }
  }

  pub fn is_nullish(self) -> bool {
    unsafe { qjs::JS_IsUndefined(self.value) || qjs::JS_IsNull(self.value) }
  }

  pub fn is_object(self) -> bool {
    unsafe { qjs::JS_IsObject(self.value) }
  }

  pub fn is_function(self) -> bool {
    unsafe { qjs::JS_IsFunction(self.engine.ctx, self.value) }
  }

  pub fn is_array(self) -> bool {
    unsafe { qjs::JS_IsArray(self.value) }
  }

  pub fn is_true(self) -> bool {
    unsafe { qjs::JS_ToBool(self.engine.ctx, self.value) == 1 }
  }

  /// `===`
  pub fn is(self, other: Ref<'_, '_>) -> bool {
    unsafe { qjs::JS_IsStrictEqual(self.engine.ctx, self.value, other.value) }
  }

  /// A whole number, or zero for anything else.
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

  pub fn set(self, name: Id, value: Own<'_>) -> Result<()> {
    done(unsafe { qjs::JS_SetProperty(self.engine.ctx, self.value, name.0, value.into_raw()) })
  }

  /// Give an object a property of its own, whatever it inherits.
  pub fn define(self, name: Id, value: Own<'_>) -> Result<()> {
    let flags = qjs::JS_PROP_C_W_E.cast_signed();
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

  /// The length of an array.
  pub fn len(self) -> Result<u32> {
    let mut length = 0;
    done(unsafe { qjs::JS_GetLength(self.engine.ctx, self.value, &raw mut length) })?;
    Ok(u32::try_from(length).unwrap_or(0))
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
