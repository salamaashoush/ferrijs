//! Memory that realms share, and what waits for a change of it.
//!
//! A `SharedArrayBuffer` outlives the realm that made it for as long as another has it,
//! so its memory is counted here and not by the engine, and it weighs on the realm that
//! asked for it. `Atomics.wait` is ours too: the engine's would sleep through its
//! realm being told to stop.

#![allow(unsafe_code)] // Memory by its address, which is what is shared.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::thread::Thread;
use std::time::{Duration, Instant};

use rquickjs::{Coerced, Ctx, Error, JsLifetime, Object, Result, Value, qjs};

use crate::node::util::types::{Class as Kind, class_of};
use crate::utils::native::{Call, Native, methods};
use crate::utils::weight::Weight;

/// What stands before the bytes.
#[repr(C, align(16))]
struct Header {
  count: AtomicUsize,
  size: usize,
  weight: Arc<Weight>,
}

fn layout(size: usize) -> Option<Layout> {
  let whole = size.checked_add(size_of::<Header>())?;
  Layout::from_size_align(whole, align_of::<Header>()).ok()
}

unsafe extern "C" fn allocate(weight: *mut c_void, size: qjs::size_t) -> *mut c_void {
  let size = size as usize;
  // SAFETY: the address of the weight that `install` was given, which its realm keeps
  // for as long as it runs a script.
  let weight = unsafe {
    let weight = weight.cast::<Weight>().cast_const();
    Arc::increment_strong_count(weight);
    Arc::from_raw(weight)
  };
  let Some(layout) = layout(size).filter(|_| weight.take(size)) else {
    return ptr::null_mut();
  };
  // SAFETY: a layout of more than nothing, with the header's own alignment. The header is
  // written before anyone sees it.
  #[allow(clippy::cast_ptr_alignment)]
  unsafe {
    let start = alloc_zeroed(layout).cast::<Header>();
    if start.is_null() {
      weight.give(size);
      return ptr::null_mut();
    }
    start.write(Header {
      count: AtomicUsize::new(1),
      size,
      weight,
    });
    start.add(1).cast()
  }
}

/// # Safety
///
/// `bytes` is what [`allocate`] answered with, and still in use.
unsafe fn header(bytes: *mut c_void) -> *mut Header {
  unsafe { bytes.cast::<Header>().sub(1) }
}

unsafe extern "C" fn again(_: *mut c_void, bytes: *mut c_void) {
  // SAFETY: the engine passes memory of ours that it has.
  unsafe { (*header(bytes)).count.fetch_add(1, Ordering::Relaxed) };
}

unsafe extern "C" fn release(_: *mut c_void, bytes: *mut c_void) {
  // SAFETY: as above. Whoever gives up the last count is the only one left to it.
  unsafe {
    let header = header(bytes);
    if (*header).count.fetch_sub(1, Ordering::Release) != 1 {
      return;
    }
    fence(Ordering::Acquire);
    let known = header.read();
    known.weight.give(known.size);
    if let Some(layout) = layout(known.size) {
      dealloc(header.cast(), layout);
    }
  }
}

/// Have the realm's shared memory come from here. The runtime keeps `weight` until it
/// has run its last script.
pub(crate) fn install(ctx: &Ctx<'_>, weight: &Arc<Weight>) {
  let functions = qjs::JSSharedArrayBufferFunctions {
    sab_alloc: Some(allocate),
    sab_free: Some(release),
    sab_dup: Some(again),
    sab_opaque: Arc::as_ptr(weight).cast_mut().cast(),
  };
  // SAFETY: a live runtime, which copies them.
  unsafe {
    let runtime = qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
    qjs::JS_SetSharedArrayBufferFunctions(runtime, &raw const functions);
  }
}

/// Memory on its way from one realm to another.
pub(crate) struct Memory {
  bytes: NonNull<c_void>,
  length: usize,
  /// How far it may grow, if it may.
  limit: Option<usize>,
}

// SAFETY: a counted address. The bytes are for any thread to touch, as scripts do.
unsafe impl Send for Memory {}
unsafe impl Sync for Memory {}

impl Clone for Memory {
  fn clone(&self) -> Self {
    // SAFETY: this one's count keeps it.
    unsafe { again(ptr::null_mut(), self.bytes.as_ptr()) };
    Self { ..*self }
  }
}

impl Drop for Memory {
  fn drop(&mut self) {
    // SAFETY: the count this one has.
    unsafe { release(ptr::null_mut(), self.bytes.as_ptr()) };
  }
}

impl Memory {
  /// That of a `SharedArrayBuffer`.
  pub fn of<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Self> {
    if !crate::utils::weight::is_installed(ctx) {
      let message = "#<SharedArrayBuffer> could not be cloned.".to_owned();
      return Err(super::clone::data_clone(ctx, message));
    }
    let object: Object<'js> = value.get()?;
    let limit = if object.get::<_, Option<bool>>("growable")?.unwrap_or(false) {
      Some(object.get("maxByteLength")?)
    } else {
      None
    };
    let mut length = 0;
    // SAFETY: a live value. Its memory is ours, as all of the realm's is.
    let bytes = unsafe {
      let bytes = qjs::JS_GetArrayBuffer(ctx.as_raw().as_ptr(), &raw mut length, value.as_raw());
      let bytes = NonNull::new(bytes.cast::<c_void>()).ok_or(Error::Exception)?;
      again(ptr::null_mut(), bytes.as_ptr());
      bytes
    };
    let length = length as usize;
    Ok(Self { bytes, length, limit })
  }

  /// A `SharedArrayBuffer` over it.
  pub fn value<'js>(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    let (length, limit) = (self.length as qjs::size_t, self.limit.unwrap_or(0) as qjs::size_t);
    // SAFETY: memory of ours, of which the engine takes a count of its own.
    unsafe {
      let raw = ctx.as_raw().as_ptr();
      let made = qjs::JS_NewArrayBuffer(
        raw,
        self.bytes.as_ptr().cast(),
        length,
        limit,
        None,
        ptr::null_mut(),
        true,
      );
      if qjs::JS_IsException(made) {
        return Err(Error::Exception);
      }
      Ok(Value::from_raw(ctx.clone(), made))
    }
  }
}

/// Tells whether the realm is to stop, for what waits in the middle of a script.
#[derive(Clone)]
pub struct Halts(pub Arc<dyn Fn() -> bool + Send + Sync>);

// SAFETY: holds no value of a script's.
unsafe impl JsLifetime<'_> for Halts {
  type Changed<'to> = Self;
}

enum Who {
  Thread(Thread),
  Task(Mutex<Option<Waker>>),
}

struct Sleeper {
  address: usize,
  woken: AtomicBool,
  who: Who,
}

/// Those who wait, by the address they wait at.
static SLEEPERS: [Mutex<Vec<Arc<Sleeper>>>; 64] = [const { Mutex::new(Vec::new()) }; 64];

/// How long a thread sleeps before it looks whether it is to stop.
const LOOK: Duration = Duration::from_millis(50);

fn bucket(address: usize) -> MutexGuard<'static, Vec<Arc<Sleeper>>> {
  // Eight bytes are the widest that is waited for.
  let place = (address >> 3) % SLEEPERS.len();
  SLEEPERS[place].lock().unwrap_or_else(PoisonError::into_inner)
}

impl Sleeper {
  /// Take it off the list, unless it was woken meanwhile. Whether it was.
  fn give_up(self: &Arc<Self>) -> bool {
    let mut list = bucket(self.address);
    if self.woken.load(Ordering::Acquire) {
      return true;
    }
    list.retain(|one| !Arc::ptr_eq(one, self));
    false
  }
}

/// An element of a typed array of shared memory.
struct Place {
  address: usize,
  is_wide: bool,
}

fn named<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> String {
  match class_of(ctx, value.as_raw()).view() {
    Some(name) => format!("[object {name}]"),
    None => crate::web::wire::shown(ctx, value),
  }
}

/// The place that `Atomics.wait` and `notify` are asked about. `None` where the memory is
/// nobody else's.
fn place<'js>(call: &Call<'_, 'js>, waits: bool) -> Result<Option<Place>> {
  let (ctx, array) = (call.ctx(), call.arg(0));
  let kind = class_of(ctx, array.as_raw());
  let is_wide = kind == Kind::BigInt64Array;
  if !is_wide && kind != Kind::Int32Array {
    let message = format!("{} is not an int32 or BigInt64 typed array.", named(ctx, &array));
    return Err(rquickjs::Exception::throw_type(ctx, &message));
  }
  let object: Object<'js> = array.get()?;
  let memory: Value<'js> = object.get("buffer")?;
  let is_shared = class_of(ctx, memory.as_raw()) == Kind::SharedArrayBuffer;
  if waits && !is_shared {
    let message = format!("{} is not a shared typed array.", named(ctx, &array));
    return Err(rquickjs::Exception::throw_type(ctx, &message));
  }
  let index = call.arg(1);
  let index = if index.is_undefined() {
    0.0
  } else {
    index.get::<Coerced<f64>>()?.0
  };
  let index = if index.is_nan() { 0.0 } else { index.trunc() };
  let length: f64 = object.get("length")?;
  if index < 0.0 || index >= length {
    let message = "Invalid atomic access index";
    return Err(rquickjs::Exception::throw_range(ctx, message));
  }
  if !is_shared {
    return Ok(None);
  }
  // The array may start further in than its memory.
  let before: usize = object.get("byteOffset")?;
  let mut length = 0;
  // SAFETY: a live value, which shared memory never goes from.
  let start = unsafe { qjs::JS_GetArrayBuffer(ctx.as_raw().as_ptr(), &raw mut length, memory.as_raw()) };
  if start.is_null() {
    return Err(Error::Exception);
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the array.
  let address = start as usize + before + index as usize * if is_wide { 8 } else { 4 };
  Ok(Some(Place { address, is_wide }))
}

/// What is waited for: a value to be there, and until when.
struct Wanted {
  place: Place,
  value: i64,
  until: Option<Instant>,
  is_over: bool,
}

fn wanted(call: &Call<'_, '_>) -> Result<Wanted> {
  let place = place(call, true)?.ok_or(Error::Unknown)?;
  let value = if place.is_wide {
    let mut value = 0;
    // SAFETY: a live value; what is no `BigInt` leaves an exception pending.
    let failed = unsafe { qjs::JS_ToBigInt64(call.ctx().as_raw().as_ptr(), &raw mut value, call.arg(2).as_raw()) } < 0;
    if failed {
      return Err(Error::Exception);
    }
    value
  } else {
    i64::from(call.arg(2).get::<Coerced<i32>>()?.0)
  };
  let limit = call.arg(3);
  let limit = if limit.is_undefined() {
    f64::INFINITY
  } else {
    limit.get::<Coerced<f64>>()?.0
  };
  let limit = if limit.is_nan() { f64::INFINITY } else { limit.max(0.0) };
  // One that no clock comes to is none.
  let until = Duration::try_from_secs_f64(limit / 1000.0)
    .ok()
    .and_then(|limit| Instant::now().checked_add(limit));
  Ok(Wanted {
    place,
    value,
    until,
    is_over: limit == 0.0,
  })
}

impl Wanted {
  /// Join those who wait there, if the value is still what it was. It is looked at under
  /// the lock that whoever changes it takes to wake us.
  fn sleep(&self, who: Who) -> std::result::Result<Arc<Sleeper>, &'static str> {
    let mut list = bucket(self.place.address);
    // SAFETY: within shared memory that the caller's array keeps, at a multiple of its
    // own width.
    let found = unsafe {
      if self.place.is_wide {
        (*(self.place.address as *const AtomicI64)).load(Ordering::SeqCst)
      } else {
        i64::from((*(self.place.address as *const AtomicI32)).load(Ordering::SeqCst))
      }
    };
    if found != self.value {
      return Err("not-equal");
    }
    if self.is_over {
      return Err("timed-out");
    }
    let sleeper = Arc::new(Sleeper {
      address: self.place.address,
      woken: AtomicBool::new(false),
      who,
    });
    list.push(Arc::clone(&sleeper));
    Ok(sleeper)
  }
}

fn wait<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let wanted = wanted(&call)?;
  let sleeper = match wanted.sleep(Who::Thread(std::thread::current())) {
    Ok(sleeper) => sleeper,
    Err(why) => return call.answer(why),
  };
  let halts = call.ctx().userdata::<Halts>().map(|halts| halts.clone());
  while !sleeper.woken.load(Ordering::Acquire) {
    let left = wanted
      .until
      .map(|until| until.saturating_duration_since(Instant::now()));
    if left.is_some_and(|left| left.is_zero()) {
      return call.answer(if sleeper.give_up() { "ok" } else { "timed-out" });
    }
    if halts.as_ref().is_some_and(|halts| (halts.0)()) {
      sleeper.give_up();
      return Err(interrupted(call.ctx()));
    }
    std::thread::park_timeout(left.map_or(LOOK, |left| left.min(LOOK)));
  }
  call.answer("ok")
}

/// What the engine throws in a script that is to stop, which it cannot catch.
fn interrupted(ctx: &Ctx<'_>) -> Error {
  let error = rquickjs::Exception::from_message(ctx.clone(), "interrupted");
  let Ok(error) = error else {
    return Error::Exception;
  };
  let error = error.into_value();
  // SAFETY: a live error of this context, of which this sets a mark.
  unsafe { qjs::JS_SetUncatchableError(ctx.as_raw().as_ptr(), error.as_raw()) };
  ctx.throw(error)
}

/// `Atomics.waitAsync`: the same, with a promise.
fn wait_async<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (wanted, answer) = (wanted(&call)?, Object::new(ctx.clone())?);
  let sleeper = match wanted.sleep(Who::Task(Mutex::new(None))) {
    Ok(sleeper) => sleeper,
    Err(why) => {
      answer.set("async", false)?;
      answer.set("value", why)?;
      return call.answer(answer);
    },
  };
  let (promise, done, _) = ctx.promise()?;
  answer.set("async", true)?;
  answer.set("value", promise)?;
  // The memory is not to go before whoever waits at it does.
  let memory: Value<'js> = call.arg(0);
  let own = ctx.clone();
  crate::background::spawn(ctx, async move {
    let leaves = Leaves(sleeper);
    let woken = std::future::poll_fn(|cx| {
      if let Who::Task(waker) = &leaves.0.who {
        *waker.lock().unwrap_or_else(PoisonError::into_inner) = Some(cx.waker().clone());
      }
      if leaves.0.woken.load(Ordering::Acquire) {
        Poll::Ready(())
      } else {
        Poll::Pending
      }
    });
    let is_woken = if let Some(until) = wanted.until {
      tokio::select! {
        biased;
        () = woken => true,
        () = tokio::time::sleep_until(until.into()) => leaves.0.give_up(),
      }
    } else {
      woken.await;
      true
    };
    crate::background::turn(&own).await;
    let said = done.call::<_, ()>((if is_woken { "ok" } else { "timed-out" },));
    if let Err(error) = said {
      crate::uncaught::report_error(&own, &error);
    }
    drop(memory);
    crate::uncaught::drain(&own);
  });
  call.answer(answer)
}

/// Takes one off the list with the realm it was of.
struct Leaves(Arc<Sleeper>);

impl Drop for Leaves {
  fn drop(&mut self) {
    self.0.give_up();
  }
}

fn notify<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let place = place(&call, false)?;
  let most = if call.arg_ref(2).is_undefined() {
    f64::INFINITY
  } else {
    call.arg(2).get::<Coerced<f64>>()?.0
  };
  let most = if most.is_nan() { 0.0 } else { most.trunc() };
  let Some(place) = place else {
    return call.answer(0);
  };
  let mut woken = Vec::new();
  bucket(place.address).retain(|one| {
    #[allow(clippy::cast_precision_loss)] // Not so many wait.
    let is_one = one.address == place.address && (woken.len() as f64) < most;
    if is_one {
      one.woken.store(true, Ordering::Release);
      woken.push(Arc::clone(one));
    }
    !is_one
  });
  for one in &woken {
    match &one.who {
      Who::Thread(thread) => thread.unpark(),
      Who::Task(waker) => {
        let waker = waker.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(waker) = waker {
          waker.wake();
        }
      },
    }
  }
  #[allow(clippy::cast_precision_loss)]
  call.answer(woken.len() as f64)
}

const MEMBERS: &[(&str, i32, Native)] = &[("wait", 4, wait), ("notify", 3, notify), ("waitAsync", 4, wait_async)];

/// Put ours in the place of the engine's.
pub(crate) fn install_atomics(ctx: &Ctx<'_>) -> Result<()> {
  let atomics: Value<'_> = ctx.globals().get("Atomics")?;
  match atomics.as_object() {
    Some(atomics) => methods(atomics, false, MEMBERS),
    None => Ok(()),
  }
}
