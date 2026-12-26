//! Memory a script holds that the engine did not allocate.
//!
//! The engine counts its own and refuses more past its limit. What Rust allocates for a
//! script, the bytes of a buffer above all, is counted here, and the engine's limit is
//! lowered by as much. So the limit of a realm is one for both.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rquickjs::{ArrayBuffer, Ctx, JsLifetime, Result, TypedArray, Value, qjs};

use super::loose::Loose;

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
    crate::web::shared::install(ctx, self);
  }

  /// Count so many bytes more, if there is room. The engine hears of it with the next
  /// that is counted: whoever has them may be on another thread.
  pub(crate) fn take(&self, bytes: usize) -> bool {
    let is_there = bytes <= self.room();
    if is_there {
      self.held.fetch_add(bytes, Ordering::Relaxed);
    }
    is_there
  }

  pub(crate) fn give(&self, bytes: usize) {
    self.held.fetch_sub(bytes, Ordering::Relaxed);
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

/// Refuse to have more wait to be read elsewhere than a realm may hold.
pub(crate) fn check_queued(ctx: &Ctx<'_>, bytes: usize) -> Result<()> {
  let limit = weight(ctx).map_or(0, |weight| weight.limit.load(Ordering::Relaxed));
  if limit == 0 || bytes <= limit {
    return Ok(());
  }
  // SAFETY: a live context, in which this leaves the error pending.
  #[allow(unsafe_code)]
  unsafe {
    qjs::JS_ThrowOutOfMemory(ctx.as_raw().as_ptr())
  };
  Err(rquickjs::Error::Exception)
}

/// Whether the memory that this realm shares is counted here.
pub(crate) fn is_installed(ctx: &Ctx<'_>) -> bool {
  weight(ctx).is_some()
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

/// What the engine is given to free a buffer with. The head is first, for whoever does
/// not know what bytes they are.
#[repr(C)]
struct Owned<T> {
  head: Head,
  bytes: T,
  _charge: Charge,
}

struct Head {
  /// Whether [`part`] is taking the bytes, and the engine is to free nothing.
  is_parting: Cell<bool>,
  /// Lets go of it all, with or without an answer.
  end: unsafe fn(*mut c_void, bool) -> Loose,
}

/// # Safety
///
/// `owned` is a box made by [`owned`] of the same `T`, and goes with this.
#[allow(unsafe_code)]
unsafe fn end<T: AsMut<[u8]> + Send + 'static>(owned: *mut c_void, keeps: bool) -> Loose {
  let owned = unsafe { Box::from_raw(owned.cast::<Owned<T>>()) };
  if keeps {
    Loose::of(owned.bytes)
  } else {
    Loose::default()
  }
}

#[allow(unsafe_code)]
pub(super) unsafe extern "C" fn free(
  _: *mut qjs::JSRuntime,
  owned: *mut c_void,
  _: *mut c_void,
  size: qjs::size_t,
) -> *mut c_void {
  if size == 0 && !owned.is_null() {
    // SAFETY: the box made in `owned`, which the engine gives up once, and whose head is
    // where it starts.
    unsafe {
      let head = &*owned.cast::<Head>();
      if !head.is_parting.get() {
        let end = head.end;
        drop(end(owned, false));
      }
    }
  }
  ptr::null_mut()
}

/// The bytes of a buffer that [`free`] is to free, which `detach` has the engine do.
///
/// # Safety
///
/// `owned` is what that buffer is freed with.
#[allow(unsafe_code)]
pub(super) unsafe fn part(owned: *mut c_void, detach: impl FnOnce()) -> Loose {
  unsafe {
    let end = {
      let head = &*owned.cast::<Head>();
      head.is_parting.set(true);
      head.end
    };
    detach();
    end(owned, true)
  }
}

/// An `ArrayBuffer` of these bytes, without a copy, that counts against the limit.
///
/// # Errors
///
/// When there is no room for them.
pub fn buffer<'js, T: AsMut<[u8]> + Send + 'static>(ctx: &Ctx<'js>, mut bytes: T) -> Result<ArrayBuffer<'js>> {
  if bytes.as_mut().is_empty() {
    return ArrayBuffer::new_copy(ctx.clone(), [0u8; 0]);
  }
  Ok(owned(ctx, bytes)?.0)
}

/// The same, with what it is freed with.
#[allow(unsafe_code)]
pub(super) fn owned<'js, T: AsMut<[u8]> + Send + 'static>(
  ctx: &Ctx<'js>,
  mut bytes: T,
) -> Result<(ArrayBuffer<'js>, *mut c_void)> {
  let length = bytes.as_mut().len();
  let charge = Charge::of(ctx, length)?;
  let mut owned = Box::new(Owned {
    head: Head {
      is_parting: Cell::new(false),
      end: end::<T>,
    },
    bytes,
    _charge: charge,
  });
  let start = owned.bytes.as_mut().as_mut_ptr();
  let owned = Box::into_raw(owned);
  // SAFETY: `start` is `length` bytes that `owned` keeps until `free`, and nobody else
  // has. With no larger length allowed, the engine only ever asks to free them.
  let made = unsafe {
    let raw = ctx.as_raw().as_ptr();
    let made = qjs::JS_NewArrayBuffer(raw, start, length as _, 0, Some(free), owned.cast(), false);
    if qjs::JS_IsException(made) {
      drop(Box::from_raw(owned));
      return Err(rquickjs::Error::Exception);
    }
    Value::from_raw(ctx.clone(), made)
  };
  let made = ArrayBuffer::from_value(made).ok_or(rquickjs::Error::Unknown)?;
  Ok((made, owned.cast()))
}

/// A `Uint8Array` of these bytes, likewise.
///
/// # Errors
///
/// The same.
pub fn view<'js, T: AsMut<[u8]> + Send + 'static>(ctx: &Ctx<'js>, bytes: T) -> Result<TypedArray<'js, u8>> {
  TypedArray::from_arraybuffer(buffer(ctx, bytes)?)
}
