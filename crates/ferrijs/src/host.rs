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

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::ptr::NonNull;
use std::sync::Arc;

use rquickjs::function::IntoArgs;
use rquickjs::{Ctx, FromJs, Function, JsLifetime, Persistent, Value, qjs};

use crate::error::ScriptError;
use crate::vm::VmHandle;

/// One host value in a realm's userdata.
struct Slot<T>(RefCell<T>);

// SAFETY: `T: 'static` holds no `'js` value, so the context lifetime it
// is stored under can be restated to any other.
#[allow(unsafe_code)]
unsafe impl<T: 'static> JsLifetime<'_> for Slot<T> {
  type Changed<'to> = Slot<T>;
}

/// Store `value`, replacing the one of its type already there.
pub fn set<T: 'static>(ctx: &Ctx<'_>, value: T) {
  if let Some(slot) = ctx.userdata::<Slot<T>>() {
    *slot.0.borrow_mut() = value;
    return;
  }
  let _ = ctx.store_userdata(Slot(RefCell::new(value)));
}

/// Run `f` with the stored `T`, or answer `None` when there is none.
///
/// `f` must not run script: script may call a binding that reaches the
/// same `T`, which is borrowed. Take what a call needs out first, with
/// [`get`] or inside `f`.
pub fn with<T: 'static, R>(ctx: &Ctx<'_>, f: impl FnOnce(&mut T) -> R) -> Option<R> {
  let slot = ctx.userdata::<Slot<T>>()?;
  let mut value = slot.0.borrow_mut();
  Some(f(&mut value))
}

/// [`with`], storing `T::default()` first when there is none.
pub fn with_or_default<T: Default + 'static, R>(ctx: &Ctx<'_>, f: impl FnOnce(&mut T) -> R) -> R {
  if ctx.userdata::<Slot<T>>().is_none() {
    let _ = ctx.store_userdata(Slot(RefCell::new(T::default())));
  }
  match ctx.userdata::<Slot<T>>() {
    Some(slot) => f(&mut slot.0.borrow_mut()),
    // Storing fails only while another userdata guard is held; `f` then
    // sees a default that is not kept.
    None => f(&mut T::default()),
  }
}

/// A clone of the stored `T`: the way to reach host state from code that
/// then runs script (an `Arc` handle, a channel sender).
pub fn get<T: Clone + 'static>(ctx: &Ctx<'_>) -> Option<T> {
  with(ctx, |value: &mut T| value.clone())
}

/// Remove the stored `T` and hand it back.
pub fn take<T: 'static>(ctx: &Ctx<'_>) -> Option<T> {
  ctx
    .remove_userdata::<Slot<T>>()
    .ok()
    .flatten()
    .map(|slot| slot.0.into_inner())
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
    let vm = self.0.vm.clone();
    crate::vm_with!(vm => |ctx| {
      let function = this.restore(&ctx);
      f(&ctx, function)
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
      while let Some(message) = receiver.recv().await {
        if let Err(error) = handle(&pump_ctx, message) {
          ferrijs_std::uncaught::report_error(&pump_ctx, &error);
        }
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
