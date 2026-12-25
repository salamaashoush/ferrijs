//! What a host keeps in a realm, and how it calls back into script.
//!
//! - State: any `'static` Rust value, found again from any binding by its
//!   type ([`set`], [`with`], [`with_or_default`], [`get`], [`take`]). A
//!   host needs no `unsafe impl JsLifetime` of its own.
//! - [`Callback`]: a script function kept past the call that handed it
//!   over, and called later.
//! - [`SendCallback`]: the same, as a handle any thread may hold, clone
//!   and drop, which reaches the function on the realm's own loop.
//! - [`enter`], [`scoped`] and [`with_current`]: the realm's context for
//!   synchronous host code that was not handed one, such as a library
//!   callback a host future drives, which then calls back into script.
//! - [`Pump`]: a channel from any thread into the realm's event loop, for
//!   events the host raises on its own tasks (a page event, a socket
//!   frame). Its handler runs on the loop, between runs as well as during
//!   one, so a listener fires while a script is parked on an await.
//!
//! Nothing else here may be touched from another thread with the realm's
//! context: a host task reaches the realm through [`crate::VmHandle`]
//! (`vm_with!`, `vm_try!`), a [`SendCallback`], or by sending into a
//! [`Pump`].

use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::hash::Hash;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;

use ferrijs_std::utils::userdata::keep;
use rquickjs::class::JsClass;
use rquickjs::function::{Constructor, IntoArgs};
use rquickjs::{Ctx, FromJs, Function, JsLifetime, Object, Persistent, Value, qjs};
use rustc_hash::FxHashMap;

use crate::error::ScriptError;
use crate::vm::VmHandle;

/// Every value a host keeps, by its type. The engine's own store takes nothing new while
/// anyone looks at what is in it, so this is one thing in there from the start.
#[derive(Default)]
struct Slots {
  shared: RefCell<FxHashMap<TypeId, Rc<dyn Any>>>,
  local: RefCell<FxHashMap<(usize, TypeId), Rc<dyn Any>>>,
}

// SAFETY: every stored value is `'static` and holds no `'js` value, so the context
// lifetime it is stored under can be restated to any other.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Slots {
  type Changed<'to> = Slots;
}

/// One value, empty once it was taken.
type Slot<T> = RefCell<Option<T>>;

/// Make room for what a host keeps, before anything can hold on to the engine's store.
pub(crate) fn prepare(ctx: &Ctx<'_>) {
  if ctx.userdata::<Slots>().is_none() {
    keep(ctx, Slots::default());
  }
}

fn slots<R>(ctx: &Ctx<'_>, f: impl FnOnce(&Slots) -> R) -> R {
  prepare(ctx);
  let slots = ctx.userdata::<Slots>();
  // One is there unless the realm is not of this crate's making and its store is in use.
  f(slots.as_deref().unwrap_or(&Slots::default()))
}

fn slot_of<T: 'static>(ctx: &Ctx<'_>) -> Option<Rc<Slot<T>>> {
  let found = slots(ctx, |slots| slots.shared.borrow().get(&TypeId::of::<T>()).cloned())?;
  found.downcast().ok()
}

fn slot_or_new<T: 'static>(ctx: &Ctx<'_>) -> Rc<Slot<T>> {
  slot_of(ctx).unwrap_or_else(|| {
    let slot = Rc::new(Slot::<T>::new(None));
    let kept = Rc::clone(&slot);
    slots(ctx, |slots| slots.shared.borrow_mut().insert(TypeId::of::<T>(), kept));
    slot
  })
}

/// Store `value`, replacing the one of its type already there.
///
/// # Panics
///
/// Inside [`with`] of the same type.
pub fn set<T: 'static>(ctx: &Ctx<'_>, value: T) {
  let old = slot_or_new(ctx).borrow_mut().replace(value);
  drop(old);
}

/// Run `f` with the stored `T`, or answer `None` when there is none.
///
/// `f` must not run script: script may call a binding that reaches the
/// same `T`, which is borrowed. Take what a call needs out first, with
/// [`get`] or inside `f`.
///
/// # Panics
///
/// Inside another [`with`] of the same type.
pub fn with<T: 'static, R>(ctx: &Ctx<'_>, f: impl FnOnce(&mut T) -> R) -> Option<R> {
  slot_of(ctx)?.borrow_mut().as_mut().map(f)
}

/// [`with`], storing `T::default()` first when there is none.
///
/// # Panics
///
/// As [`with`].
pub fn with_or_default<T: Default + 'static, R>(ctx: &Ctx<'_>, f: impl FnOnce(&mut T) -> R) -> R {
  f(slot_or_new(ctx).borrow_mut().get_or_insert_with(T::default))
}

/// A clone of the stored `T`: the way to reach host state from code that
/// then runs script (an `Arc` handle, a channel sender).
pub fn get<T: Clone + 'static>(ctx: &Ctx<'_>) -> Option<T> {
  with(ctx, |value: &mut T| value.clone())
}

/// Remove the stored `T` and hand it back. `None` as well inside [`with`] of it.
pub fn take<T: 'static>(ctx: &Ctx<'_>) -> Option<T> {
  slot_of(ctx)?.try_borrow_mut().ok()?.take()
}

/// Context-keyed host state for runtimes hosting multiple `JSContext`s.
///
/// `rquickjs::Ctx::store_userdata` stores values per `JSRuntime`, so two
/// `Context`s sharing one `JSRuntime` collide on [`set`] / [`with`]. Every
/// function in this module keys by `(JSContext*, TypeId)` inside a single
/// runtime-level table instead, isolating secondary contexts cleanly.
///
/// Call [`local::clear`] before dropping a secondary `JSContext` so its slots are
/// freed promptly and cannot collide if a later context reuses the same
/// allocator address.
pub mod local {
  use std::any::TypeId;
  use std::rc::Rc;

  use rquickjs::Ctx;

  use super::{Slot, slots};

  fn key<T: 'static>(ctx: &Ctx<'_>) -> (usize, TypeId) {
    (ctx.as_raw().as_ptr() as usize, TypeId::of::<T>())
  }

  fn slot_of<T: 'static>(ctx: &Ctx<'_>) -> Option<Rc<Slot<T>>> {
    let found = slots(ctx, |slots| slots.local.borrow().get(&key::<T>(ctx)).cloned())?;
    found.downcast().ok()
  }

  fn slot_or_new<T: 'static>(ctx: &Ctx<'_>) -> Rc<Slot<T>> {
    slot_of(ctx).unwrap_or_else(|| {
      let slot = Rc::new(Slot::<T>::new(None));
      let kept = Rc::clone(&slot);
      slots(ctx, |slots| slots.local.borrow_mut().insert(key::<T>(ctx), kept));
      slot
    })
  }

  /// Store `value` scoped to `ctx`, replacing any previous `T` on that
  /// context without touching other contexts in the same runtime.
  ///
  /// # Panics
  ///
  /// Inside [`with`] of the same type.
  pub fn set<T: 'static>(ctx: &Ctx<'_>, value: T) {
    let old = slot_or_new(ctx).borrow_mut().replace(value);
    drop(old);
  }

  /// Run `f` with the `T` stored on `ctx`, or answer `None`.
  ///
  /// # Panics
  ///
  /// Inside another [`with`] of the same type.
  pub fn with<T: 'static, R>(ctx: &Ctx<'_>, f: impl FnOnce(&mut T) -> R) -> Option<R> {
    slot_of(ctx)?.borrow_mut().as_mut().map(f)
  }

  /// [`with`], inserting `T::default()` for `ctx` first when absent.
  ///
  /// # Panics
  ///
  /// As [`with`].
  pub fn with_or_default<T: Default + 'static, R>(ctx: &Ctx<'_>, f: impl FnOnce(&mut T) -> R) -> R {
    f(slot_or_new(ctx).borrow_mut().get_or_insert_with(T::default))
  }

  /// Clone the `T` stored on `ctx`.
  pub fn get<T: Clone + 'static>(ctx: &Ctx<'_>) -> Option<T> {
    with(ctx, |value: &mut T| value.clone())
  }

  /// Remove and return the `T` stored on `ctx`. `None` as well inside [`with`] of it.
  pub fn take<T: 'static>(ctx: &Ctx<'_>) -> Option<T> {
    slot_of(ctx)?.try_borrow_mut().ok()?.take()
  }

  /// Remove every context-scoped slot belonging to `ctx`, returning how many
  /// entries were removed.
  pub fn clear(ctx: &Ctx<'_>) -> usize {
    let (own, _) = key::<()>(ctx);
    // Dropped after the table is let go of: a value may reach for another.
    let removed: Vec<_> = slots(ctx, |slots| {
      slots
        .local
        .borrow_mut()
        .extract_if(|(context, _), _| *context == own)
        .collect()
    });
    removed.len()
  }
}

/// A script function kept for later, by the host or in host state.
///
/// Cloning is cheap; every clone calls the same function. Keep it in the
/// realm it came from: restoring it into another is an error.
///
/// Not `Send`, and not because of a missing marker: cloning or dropping
/// it changes the function's reference count inside the engine, which
/// only the thread holding the realm's lock may do. A value that has to
/// cross threads (one held by a `Send + Sync` trait object, say) is a
/// [`SendCallback`], whose clones and drops never touch the engine off
/// the realm's loop.
#[derive(Clone)]
pub struct Callback(Persistent<Function<'static>>);

impl Callback {
  /// Whether it is this very function, as `off(listener)` asks.
  #[must_use]
  pub fn is(&self, function: &Function<'_>) -> bool {
    let kept = self.0.clone().restore(function.ctx());
    kept.is_ok_and(|kept| kept.as_value() == function.as_value())
  }

  /// Keep `function`.
  #[must_use]
  pub fn save<'js>(ctx: &Ctx<'js>, function: Function<'js>) -> Self {
    Self(Persistent::save(ctx, function))
  }

  /// The function itself, for an identity comparison or a call of the
  /// host's own.
  ///
  /// # Errors
  ///
  /// When the callback belongs to another realm.
  pub fn restore<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
    self.0.clone().restore(ctx)
  }

  /// Call it and convert what it returns.
  ///
  /// # Errors
  ///
  /// What it threw, or a failed conversion.
  pub fn call<'js, A, R>(&self, ctx: &Ctx<'js>, args: A) -> rquickjs::Result<R>
  where
    A: IntoArgs<'js>,
    R: FromJs<'js>,
  {
    self.restore(ctx)?.call(args)
  }

  /// Call it and await what it returns when that is a promise, as script
  /// awaits an async listener.
  ///
  /// # Errors
  ///
  /// What it threw or rejected with.
  pub async fn call_async<'js, A>(&self, ctx: &Ctx<'js>, args: A) -> rquickjs::Result<Value<'js>>
  where
    A: IntoArgs<'js>,
  {
    let value: Value<'js> = self.call(ctx, args)?;
    crate::value::await_value(ctx, value).await
  }
}

thread_local! {
  /// The context of the realm whose host code this thread is running,
  /// set only for the length of an [`enter`] or one poll of a [`scoped`]
  /// future.
  static CURRENT: Cell<Option<NonNull<qjs::JSContext>>> = const { Cell::new(None) };
}

/// Puts back the context that was current before, also on unwind, so
/// scopes nest and none outlives its call.
struct Entered(Option<NonNull<qjs::JSContext>>);

impl Entered {
  fn new(ctx: &Ctx<'_>) -> Self {
    Self(CURRENT.with(|current| current.replace(Some(ctx.as_raw()))))
  }
}

impl Drop for Entered {
  fn drop(&mut self) {
    CURRENT.with(|current| current.set(self.0));
  }
}

/// Run `f` with `ctx` as the current context, for [`with_current`] to
/// find from code that has no `Ctx` of its own.
///
/// For a synchronous binding that calls into host code (a library
/// interpreter, say) which may need to call back into script. A host
/// future wraps itself in [`scoped`] instead.
pub fn enter<R>(ctx: &Ctx<'_>, f: impl FnOnce() -> R) -> R {
  let _entered = Entered::new(ctx);
  f()
}

/// `future`, with `ctx` the current context for the length of each poll.
///
/// Per poll rather than once around the whole future: between polls the
/// realm's loop runs other work, and the loop may resume on another
/// worker thread. Every poll of a host future runs on the loop under the
/// realm's lock, which is what makes the context safe to hand to
/// [`with_current`] while it runs.
pub fn scoped<'js, F>(ctx: &Ctx<'js>, future: F) -> impl Future<Output = F::Output> + 'js
where
  F: Future + 'js,
{
  let ctx = ctx.clone();
  let mut future = Box::pin(future);
  std::future::poll_fn(move |cx| {
    let _entered = Entered::new(&ctx);
    future.as_mut().poll(cx)
  })
}

/// Call `f` with the current context: the one an enclosing [`enter`] or
/// [`scoped`] poll set on this thread. `None` outside one.
///
/// This is how synchronous host code with no `Ctx` in its signature (a
/// trait method a library calls from inside a host future) calls a
/// script function: it runs on the realm's own thread, under the lock
/// the enclosing poll holds, so it calls straight in rather than
/// dispatching to the loop, which would wait on itself. `f` is handed
/// the context for its own length only; what it keeps past that is a
/// [`Callback`], a [`SendCallback`] or a Rust value.
pub fn with_current<R>(f: impl for<'js> FnOnce(&Ctx<'js>) -> R) -> Option<R> {
  let raw = CURRENT.with(Cell::get)?;
  // SAFETY: `raw` was set by an `Entered` on this thread from a `Ctx`
  // that is still alive (the `enter` borrowing it has not returned, or
  // the `scoped` future owning a clone is mid-poll), and the `Entered`
  // clears it before either ends. That `Ctx` is used on this thread
  // under the realm's lock, as every `Ctx` is, so a second handle to it
  // here is used under that same lock. `from_raw` takes its own
  // reference, released when `ctx` drops at the end of this call.
  #[allow(unsafe_code)]
  let ctx = unsafe { Ctx::from_raw(raw) };
  Some(f(&ctx))
}

/// A script function as a handle any thread may hold: `Send`, `Sync`
/// and cheap to clone.
///
/// The function itself never leaves the realm's loop. A clone is a
/// reference count on the handle, not on the function, and the last
/// drop, on whatever thread, hands the function to the loop to release
/// there. To call it, either
///
/// - [`Self::call`] (or [`Self::restore`]) where a `Ctx` of its realm is
///   at hand, including through [`with_current`] from synchronous host
///   code, or
/// - [`Self::dispatch`] from anywhere, which runs on the realm's loop.
///
/// Like any kept function, drop it before the realm: once the realm is
/// gone a late drop can only leak the function, and every use answers
/// an error.
#[derive(Clone)]
pub struct SendCallback(Arc<Shared>);

struct Shared {
  /// The engine the function lives in, compared before the function is
  /// touched, so a context of another realm never reaches it.
  runtime: usize,
  /// `Some` until the last handle drops.
  function: Option<Persistent<Function<'static>>>,
  vm: VmHandle,
}

// SAFETY: `function` is only touched where the realm's lock is held: by
// `restore`, which first checks that the `Ctx` it was given belongs to
// the function's engine, whose lock that `Ctx` implies; and by `Drop`,
// which moves it into a job the realm's loop drops under its lock, or
// leaks it when the loop is gone. `runtime` is an address compared, never
// dereferenced, and `VmHandle` is itself `Send + Sync`.
#[allow(unsafe_code)]
unsafe impl Send for Shared {}
#[allow(unsafe_code)]
unsafe impl Sync for Shared {}

/// A value moved into a job for the realm's loop to drop.
struct OnLoop<T>(T);

// SAFETY: the value is only dropped, and only by the job, which runs on
// the realm's loop under its lock (or is dropped with the loop's queue,
// also under it).
#[allow(unsafe_code)]
unsafe impl<T> Send for OnLoop<T> {}

impl Drop for Shared {
  fn drop(&mut self) {
    let Some(function) = self.function.take() else {
      return;
    };
    let kept = OnLoop(function);
    let job: crate::vm::VmJob = Box::new(move |_ctx| {
      drop(kept);
      Box::pin(async {})
    });
    if let Err(job) = self.vm.submit_unadmitted(job) {
      // The loop is gone and the engine with it, or about to be: freeing
      // the function from this thread would race the teardown, so it is
      // leaked instead.
      std::mem::forget(job);
    }
  }
}

fn runtime_of(ctx: &Ctx<'_>) -> usize {
  // SAFETY: reads the runtime pointer of a live context.
  #[allow(unsafe_code)]
  let runtime = unsafe { qjs::JS_GetRuntime(ctx.as_raw().as_ptr()) };
  runtime as usize
}

impl SendCallback {
  /// Keep `function` for any thread to hold.
  ///
  /// # Errors
  ///
  /// When `ctx` is not a ferrijs realm's, which has no loop to call it on.
  pub fn save<'js>(ctx: &Ctx<'js>, function: Function<'js>) -> rquickjs::Result<Self> {
    let vm = crate::runtime::vm_handle(ctx)
      .ok_or_else(|| rquickjs::Exception::throw_internal(ctx, "a SendCallback needs a ferrijs realm"))?;
    Ok(Self(Arc::new(Shared {
      runtime: runtime_of(ctx),
      function: Some(Persistent::save(ctx, function)),
      vm,
    })))
  }

  /// The function, in `ctx`'s realm.
  ///
  /// # Errors
  ///
  /// When `ctx` belongs to another realm, or the function's realm is
  /// gone.
  pub fn restore<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
    let shared = &self.0;
    // The loop ends before its engine is freed, so a closed loop also
    // rules out another engine since allocated at the same address.
    if shared.vm.is_closed() || runtime_of(ctx) != shared.runtime {
      return Err(rquickjs::Error::UnrelatedRuntime);
    }
    match &shared.function {
      Some(function) => function.clone().restore(ctx),
      None => Err(rquickjs::Error::UnrelatedRuntime),
    }
  }

  /// Call it in `ctx`'s realm and convert what it returns.
  ///
  /// # Errors
  ///
  /// What it threw, a failed conversion, or another realm's `ctx`.
  pub fn call<'js, A, R>(&self, ctx: &Ctx<'js>, args: A) -> rquickjs::Result<R>
  where
    A: IntoArgs<'js>,
    R: FromJs<'js>,
  {
    self.restore(ctx)?.call(args)
  }

  /// Run `f` with the function on the realm's loop, from any thread, and
  /// answer what it returns. `f` makes the call itself, so it decides the
  /// arguments and what to make of the result.
  ///
  /// Not for code already running on the realm's thread inside a host
  /// call and blocking on the answer: the loop that would run `f` is the
  /// one waiting. That code calls through [`with_current`] instead.
  ///
  /// # Errors
  ///
  /// When the realm is gone or at its job capacity.
  pub async fn dispatch<R, F>(&self, f: F) -> Result<R, ScriptError>
  where
    R: Send + 'static,
    F: for<'js> FnOnce(&Ctx<'js>, rquickjs::Result<Function<'js>>) -> R + Send + 'static,
  {
    let this = self.clone();
    self
      .0
      .vm
      .with_sync(move |ctx| {
        let function = this.restore(ctx);
        f(ctx, function)
      })
      .await
  }
}

impl std::fmt::Debug for SendCallback {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("SendCallback").finish_non_exhaustive()
  }
}

/// Why a [`Pump::try_send`] did not deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
  /// The pump is at capacity: the handler is behind.
  Full,
  /// The realm is gone.
  Closed,
}

impl std::fmt::Display for SendError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Full => write!(f, "the pump is full"),
      Self::Closed => write!(f, "the realm is gone"),
    }
  }
}

impl std::error::Error for SendError {}

/// The sending end of a pump: cloneable, `Send`, usable from any thread.
pub struct Pump<T> {
  sender: tokio::sync::mpsc::Sender<T>,
}

impl<T> Clone for Pump<T> {
  fn clone(&self) -> Self {
    Self {
      sender: self.sender.clone(),
    }
  }
}

impl<T: Send + 'static> Pump<T> {
  /// Start a pump on the realm's event loop. Up to `capacity` messages
  /// wait for the handler; each is handled in the order sent.
  ///
  /// A handler's failure is reported as uncaught (it fails the run in
  /// progress, as a throwing listener ends a Node process); a handler
  /// that means to swallow a listener's throw catches it itself.
  pub fn start(
    ctx: &Ctx<'_>,
    capacity: usize,
    handle: impl for<'js> Fn(&Ctx<'js>, T) -> rquickjs::Result<()> + 'static,
  ) -> Self {
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<T>(capacity.max(1));
    let pump_ctx = ctx.clone();
    ctx.spawn(async move {
      // Drain up to `MAX_BURST` queued messages per wakeup via `try_recv()`
      // so bursts of events (CDP, network, console, reporter lines) pay one
      // scheduler wakeup instead of one per message.
      const MAX_BURST: usize = 64;
      while let Some(first) = receiver.recv().await {
        if let Err(error) = handle(&pump_ctx, first) {
          ferrijs_std::uncaught::report_error(&pump_ctx, &error);
        }
        let mut drained = 1usize;
        while drained < MAX_BURST {
          match receiver.try_recv() {
            Ok(message) => {
              if let Err(error) = handle(&pump_ctx, message) {
                ferrijs_std::uncaught::report_error(&pump_ctx, &error);
              }
              drained += 1;
            },
            Err(_) => break,
          }
        }
      }
    });
    Self { sender }
  }

  /// Like [`Self::start`], handing the handler a slice of all currently queued
  /// messages (up to `max_batch`) per wakeup so hosts can coalesce work across
  /// a burst in a single JS turn.
  pub fn start_batched(
    ctx: &Ctx<'_>,
    capacity: usize,
    max_batch: usize,
    handle: impl for<'js> Fn(&Ctx<'js>, &mut Vec<T>) -> rquickjs::Result<()> + 'static,
  ) -> Self {
    let cap = capacity.max(1);
    let batch_limit = max_batch.max(1).min(cap);
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<T>(cap);
    let pump_ctx = ctx.clone();
    ctx.spawn(async move {
      let mut batch = Vec::with_capacity(batch_limit.min(64));
      while let Some(first) = receiver.recv().await {
        batch.clear();
        batch.push(first);
        while batch.len() < batch_limit {
          match receiver.try_recv() {
            Ok(message) => batch.push(message),
            Err(_) => break,
          }
        }
        if let Err(error) = handle(&pump_ctx, &mut batch) {
          ferrijs_std::uncaught::report_error(&pump_ctx, &error);
        }
        batch.clear();
      }
    });
    Self { sender }
  }

  /// Deliver `message` without waiting.
  ///
  /// # Errors
  ///
  /// [`SendError::Full`] when the handler is `capacity` messages behind,
  /// [`SendError::Closed`] when the realm is gone.
  pub fn try_send(&self, message: T) -> Result<(), SendError> {
    self.sender.try_send(message).map_err(|error| match error {
      tokio::sync::mpsc::error::TrySendError::Full(_) => SendError::Full,
      tokio::sync::mpsc::error::TrySendError::Closed(_) => SendError::Closed,
    })
  }

  /// Deliver `message`, waiting for room.
  ///
  /// # Errors
  ///
  /// [`SendError::Closed`] when the realm is gone.
  pub async fn send(&self, message: T) -> Result<(), SendError> {
    self.sender.send(message).await.map_err(|_| SendError::Closed)
  }
}

/// Any script value kept past the call that handed it over: an object, a class
/// instance, a value. A function to call later is better kept as a [`Callback`].
///
/// The rules of [`Callback`] hold: it stays on the realm's own thread.
pub use rquickjs::Persistent as Saved;

struct Identities<K, C>(WeakIdentityCache<K>, std::marker::PhantomData<C>);

/// The one object a script has for `key`: the same each time for as long as the
/// script holds it, and made anew by `make` otherwise. `page.mainFrame() ===
/// page.mainFrame()` takes this and nothing else.
///
/// Objects of different classes are kept apart, so a key need only be unique within
/// its class.
///
/// # Errors
///
/// What `make` fails with.
pub fn object_for<'js, C, K>(
  ctx: &Ctx<'js>,
  key: K,
  make: impl FnOnce() -> rquickjs::Result<C>,
) -> rquickjs::Result<rquickjs::Class<'js, C>>
where
  C: JsClass<'js>,
  <C as JsLifetime<'js>>::Changed<'static>: 'static,
  K: Eq + Hash + 'static,
{
  type Of<'js, K, C> = Identities<K, <C as JsLifetime<'js>>::Changed<'static>>;
  let known = with(ctx, |all: &mut Of<'js, K, C>| all.0.get(ctx, &key)).flatten();
  if let Some(known) = known {
    return rquickjs::Class::from_value(known.as_value());
  }
  // Not while the others are borrowed: this may run script.
  let fresh = rquickjs::Class::instance(ctx.clone(), make()?)?;
  if with(ctx, |_: &mut Of<'js, K, C>| ()).is_none() {
    let none: Of<'js, K, C> = Identities(WeakIdentityCache::new(), std::marker::PhantomData);
    set(ctx, none);
  }
  let kept = with(ctx, |all: &mut Of<'js, K, C>| all.0.insert(ctx, key, fresh.as_inner()));
  kept.unwrap_or(Ok(()))?;
  Ok(fresh)
}

/// An O(1) identity cache mapping host keys `K` to JS objects via `WeakRef`,
/// so returning the same host resource to script yields the exact same JS
/// wrapper (`===`) without pinning it alive across garbage collection.
///
/// Dead entries whose target objects have been collected are pruned lazily on
/// lookup and periodically swept when the table grows past its sweep
/// threshold. Like [`Callback`], this holds engine references and must stay on
/// the realm's loop (for example inside [`set`] / [`with`] host state).
pub struct WeakIdentityCache<K> {
  entries: FxHashMap<K, Persistent<Object<'static>>>,
  weak_ref_ctor: Option<Persistent<Constructor<'static>>>,
  deref_fn: Option<Persistent<Function<'static>>>,
  sweep_threshold: usize,
}

impl<K> Default for WeakIdentityCache<K> {
  fn default() -> Self {
    Self::new()
  }
}

impl<K> std::fmt::Debug for WeakIdentityCache<K> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("WeakIdentityCache")
      .field("len", &self.entries.len())
      .field("sweep_threshold", &self.sweep_threshold)
      .finish_non_exhaustive()
  }
}

impl<K> WeakIdentityCache<K> {
  const INITIAL_SWEEP_THRESHOLD: usize = 64;

  /// Create an empty cache.
  #[must_use]
  pub fn new() -> Self {
    Self {
      entries: FxHashMap::default(),
      weak_ref_ctor: None,
      deref_fn: None,
      sweep_threshold: Self::INITIAL_SWEEP_THRESHOLD,
    }
  }

  /// Number of slots currently tracked (including any not-yet-swept dead refs).
  #[must_use]
  pub fn len(&self) -> usize {
    self.entries.len()
  }

  /// Whether no entries are tracked.
  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  /// Drop all cached `WeakRef` handles.
  pub fn clear(&mut self) {
    self.entries.clear();
    self.sweep_threshold = Self::INITIAL_SWEEP_THRESHOLD;
  }

  fn ensure_primordials<'js>(&mut self, ctx: &Ctx<'js>) -> rquickjs::Result<(Constructor<'js>, Function<'js>)> {
    if let (Some(ctor), Some(deref)) = (&self.weak_ref_ctor, &self.deref_fn) {
      return Ok((ctor.clone().restore(ctx)?, deref.clone().restore(ctx)?));
    }
    let ctor: Constructor<'js> = ctx.globals().get("WeakRef")?;
    let proto: Object<'js> = ctor.get("prototype")?;
    let deref: Function<'js> = proto.get("deref")?;
    self.weak_ref_ctor = Some(Persistent::save(ctx, ctor.clone()));
    self.deref_fn = Some(Persistent::save(ctx, deref.clone()));
    Ok((ctor, deref))
  }

  fn deref_entry<'js>(
    ctx: &Ctx<'js>,
    deref: &Function<'js>,
    weak_ref: &Persistent<Object<'static>>,
  ) -> rquickjs::Result<Option<Object<'js>>> {
    let weak_obj = weak_ref.clone().restore(ctx)?;
    let val: Value<'js> = deref.call((rquickjs::function::This(weak_obj),))?;
    if val.is_undefined() || val.is_null() {
      Ok(None)
    } else {
      Ok(val.into_object())
    }
  }
}

impl<K: Eq + Hash> WeakIdentityCache<K> {
  /// Look up a live JS object for `key`, pruning the entry if its target has
  /// already been garbage-collected.
  pub fn get<'js>(&mut self, ctx: &Ctx<'js>, key: &K) -> Option<Object<'js>> {
    let (_, deref) = self.ensure_primordials(ctx).ok()?;
    let weak_ref = self.entries.get(key)?;
    if let Ok(Some(obj)) = Self::deref_entry(ctx, &deref, weak_ref) {
      Some(obj)
    } else {
      self.entries.remove(key);
      None
    }
  }

  /// Record `value` under `key` via a `WeakRef`.
  ///
  /// # Errors
  ///
  /// When `WeakRef` is unavailable or construction fails.
  pub fn insert<'js>(&mut self, ctx: &Ctx<'js>, key: K, value: &Object<'js>) -> rquickjs::Result<()> {
    let (ctor, _) = self.ensure_primordials(ctx)?;
    let weak_ref: Object<'js> = ctor.construct((value.clone(),))?;
    self.entries.insert(key, Persistent::save(ctx, weak_ref));
    if self.entries.len() >= self.sweep_threshold {
      self.sweep(ctx);
      self.sweep_threshold = (self.entries.len() * 2).max(Self::INITIAL_SWEEP_THRESHOLD);
    }
    Ok(())
  }

  /// Return the live cached object for `key`, or build, cache, and return a
  /// fresh one via `make`.
  ///
  /// # Errors
  ///
  /// Propagates `make` or `WeakRef` construction errors.
  pub fn get_or_insert_with<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    key: K,
    make: impl FnOnce() -> rquickjs::Result<Object<'js>>,
  ) -> rquickjs::Result<Object<'js>> {
    if let Some(existing) = self.get(ctx, &key) {
      return Ok(existing);
    }
    let fresh = make()?;
    self.insert(ctx, key, &fresh)?;
    Ok(fresh)
  }

  /// Remove `key` from the cache, returning whether an entry was present.
  pub fn remove(&mut self, key: &K) -> bool {
    self.entries.remove(key).is_some()
  }

  /// Prune all entries whose target objects have been collected, returning the
  /// number of entries removed.
  pub fn sweep(&mut self, ctx: &Ctx<'_>) -> usize {
    let Ok((_, deref)) = self.ensure_primordials(ctx) else {
      return 0;
    };
    let before = self.entries.len();
    self
      .entries
      .retain(|_, weak_ref| matches!(Self::deref_entry(ctx, &deref, weak_ref), Ok(Some(_))));
    before - self.entries.len()
  }
}
