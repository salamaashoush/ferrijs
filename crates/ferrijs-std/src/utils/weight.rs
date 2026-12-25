//! Memory a script holds that the engine did not allocate.
//!
//! The engine counts its own and refuses more past its limit. What Rust allocates for a
//! script, the bytes of a buffer above all, is counted here, and the engine's limit is
//! lowered by as much. So the limit of a realm is one for both.

use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rquickjs::{ArrayBuffer, Ctx, JsLifetime, Result, TypedArray, Value, qjs};

/// Below this the object around the bytes weighs about as much, which the engine counts.
pub const SMALL: usize = 1024;

/// How far the engine's limit may be behind, so that not every buffer sets it.
const STEP: usize = 64 * 1024;

/// What a realm holds beside the engine's own.
#[derive(Default)]
pub struct Weight {
  /// The limit for both. 0 is none.
  limit: AtomicUsize,
  held: AtomicUsize,
  /// How much of it the engine's limit was lowered by.
  told: AtomicUsize,
  /// Past this, garbage that only the collector finds is looked for.
  collect_at: AtomicUsize,
}

struct Held(Arc<Weight>);

// SAFETY: it has no value of a script's.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Held {
  type Changed<'to> = Held;
}

impl Weight {
  #[must_use]
  pub fn new(limit: usize) -> Arc<Self> {
    let weight = Self::default();
    weight.set_limit(limit);
    Arc::new(weight)
  }

  /// Have buffers of this realm counted.
  pub fn install(self: &Arc<Self>, ctx: &Ctx<'_>) {
    crate::utils::userdata::keep(ctx, Held(Arc::clone(self)));
  }

  /// Say what the limit is from now on. Answers with the engine's part of it.
  pub fn set_limit(&self, limit: usize) -> usize {
    self.limit.store(limit, Ordering::Relaxed);
    self.collect_at.store(limit / 4, Ordering::Relaxed);
    self.told.store(self.held.load(Ordering::Relaxed), Ordering::Relaxed);
    self.of_engine()
  }

  fn of_engine(&self) -> usize {
    match self.limit.load(Ordering::Relaxed) {
      0 => 0,
      limit => limit.saturating_sub(self.told.load(Ordering::Relaxed)).max(1),
    }
  }

  fn room(&self) -> usize {
    match self.limit.load(Ordering::Relaxed) {
      0 => usize::MAX,
      limit => limit.saturating_sub(self.held.load(Ordering::Relaxed)),
    }
  }

  /// # Safety
  ///
  /// `runtime` is alive, and this is the thread that has it.
  #[allow(unsafe_code)]
  unsafe fn tell(&self, runtime: *mut qjs::JSRuntime) {
    let held = self.held.load(Ordering::Relaxed);
    if held.abs_diff(self.told.load(Ordering::Relaxed)) >= STEP && self.limit.load(Ordering::Relaxed) != 0 {
      self.told.store(held, Ordering::Relaxed);
      unsafe { qjs::JS_SetMemoryLimit(runtime, self.of_engine() as _) };
    }
  }
}

fn weight(ctx: &Ctx<'_>) -> Option<Arc<Weight>> {
  Some(Arc::clone(&ctx.userdata::<Held>()?.0))
}

#[allow(unsafe_code)]
fn runtime(ctx: &Ctx<'_>) -> *mut qjs::JSRuntime {
  // SAFETY: a live context.
  unsafe { qjs::JS_GetRuntime(ctx.as_raw().as_ptr()) }
}

/// Refuse what there is no room for, before anything allocates it.
///
/// # Errors
///
/// The engine's own out-of-memory error.
#[allow(unsafe_code)]
pub fn check_room(ctx: &Ctx<'_>, bytes: usize) -> Result<()> {
  let Some(weight) = weight(ctx) else { return Ok(()) };
  let held = weight.held.load(Ordering::Relaxed);
  if bytes > weight.room() || held.saturating_add(bytes) > weight.collect_at.load(Ordering::Relaxed) {
    // SAFETY: a live runtime, on its thread. Collecting may happen wherever the engine
    // allocates, so nothing here holds what it could not.
    unsafe { qjs::JS_RunGC(runtime(ctx)) };
    let left = weight.held.load(Ordering::Relaxed);
    let next = left.saturating_mul(2).max(weight.limit.load(Ordering::Relaxed) / 4);
    weight.collect_at.store(next, Ordering::Relaxed);
  }
  if bytes > weight.room() {
    // SAFETY: a live context, in which this leaves the error pending.
    unsafe { qjs::JS_ThrowOutOfMemory(ctx.as_raw().as_ptr()) };
    return Err(rquickjs::Error::Exception);
  }
  Ok(())
}

/// Bytes that count until this is dropped, on the thread of the realm.
#[derive(Default)]
pub struct Charge(Option<(Arc<Weight>, *mut qjs::JSRuntime, usize)>);

impl Charge {
  /// # Errors
  ///
  /// When there is no room for them.
  #[allow(unsafe_code)]
  pub fn of(ctx: &Ctx<'_>, bytes: usize) -> Result<Self> {
    if bytes < SMALL {
      return Ok(Self(None));
    }
    check_room(ctx, bytes)?;
    let Some(weight) = weight(ctx) else {
      return Ok(Self(None));
    };
    weight.held.fetch_add(bytes, Ordering::Relaxed);
    let runtime = runtime(ctx);
    // SAFETY: the realm is alive and this is its thread.
    unsafe { weight.tell(runtime) };
    Ok(Self(Some((weight, runtime, bytes))))
  }
}

impl Charge {
  #[must_use]
  pub fn bytes(&self) -> usize {
    self.0.as_ref().map_or(0, |(_, _, bytes)| *bytes)
  }

  /// Have it count for no more than `bytes`.
  #[allow(unsafe_code)]
  pub fn shrink(&mut self, bytes: usize) {
    if let Some((weight, runtime, known)) = &mut self.0
      && let Some(less) = known.checked_sub(bytes)
    {
      weight.held.fetch_sub(less, Ordering::Relaxed);
      *known = bytes;
      // SAFETY: as in `drop`.
      unsafe { weight.tell(*runtime) };
    }
  }
}

impl Drop for Charge {
  #[allow(unsafe_code)]
  fn drop(&mut self) {
    if let Some((weight, runtime, bytes)) = self.0.take() {
      weight.held.fetch_sub(bytes, Ordering::Relaxed);
      // SAFETY: what holds this is freed by the engine, which is alive for that.
      unsafe { weight.tell(runtime) };
    }
  }
}

struct Owned<T> {
  bytes: T,
  _charge: Charge,
}

#[allow(unsafe_code)]
unsafe extern "C" fn free<T>(
  _: *mut qjs::JSRuntime,
  owned: *mut c_void,
  _: *mut c_void,
  size: qjs::size_t,
) -> *mut c_void {
  if size == 0 && !owned.is_null() {
    // SAFETY: the box made in `buffer`, which the engine gives up once.
    drop(unsafe { Box::from_raw(owned.cast::<Owned<T>>()) });
  }
  ptr::null_mut()
}

/// An `ArrayBuffer` of these bytes, without a copy, that counts against the limit.
///
/// # Errors
///
/// When there is no room for them.
#[allow(unsafe_code)]
pub fn buffer<'js, T: AsMut<[u8]> + 'static>(ctx: &Ctx<'js>, mut bytes: T) -> Result<ArrayBuffer<'js>> {
  let length = bytes.as_mut().len();
  if length == 0 {
    return ArrayBuffer::new_copy(ctx.clone(), [0u8; 0]);
  }
  let charge = Charge::of(ctx, length)?;
  let mut owned = Box::new(Owned { bytes, _charge: charge });
  let start = owned.bytes.as_mut().as_mut_ptr();
  let owned = Box::into_raw(owned);
  // SAFETY: `start` is `length` bytes that `owned` keeps until `free`, and nobody else
  // has. With no larger length allowed, the engine only ever asks to free them.
  let made = unsafe {
    let raw = ctx.as_raw().as_ptr();
    let made = qjs::JS_NewArrayBuffer(raw, start, length as _, 0, Some(free::<T>), owned.cast(), false);
    if qjs::JS_IsException(made) {
      drop(Box::from_raw(owned));
      return Err(rquickjs::Error::Exception);
    }
    Value::from_raw(ctx.clone(), made)
  };
  ArrayBuffer::from_value(made).ok_or(rquickjs::Error::Unknown)
}

/// A `Uint8Array` of these bytes, likewise.
///
/// # Errors
///
/// The same.
pub fn view<'js, T: AsMut<[u8]> + 'static>(ctx: &Ctx<'js>, bytes: T) -> Result<TypedArray<'js, u8>> {
  TypedArray::from_arraybuffer(buffer(ctx, bytes)?)
}
