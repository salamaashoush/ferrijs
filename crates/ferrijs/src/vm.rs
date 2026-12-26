//! Single-owner VM event loop.
//!
//! rquickjs's schedular wake queue holds a SINGLE `AtomicWaker` slot,
//! re-registered by whichever future last polled the schedular. Any
//! short-lived `async_with!` that awaits inside its closure polls the
//! schedular, steals that slot, and dies with it — after which every
//! external completion of a schedular task (a backend response resolving
//! an awaited `page.evaluate`, an mpsc send into a `ctx.spawn` pump)
//! wakes a dead task and the VM never resumes. `AsyncRuntime::drive()`
//! is no fix: it contends for the same single slot, is only woken by
//! new spawns (never by wakes of existing tasks), and crashes under
//! multi-thread load (SIGSEGV in its lock-release path).
//!
//! The fix is the architecture every production QuickJS embedding
//! converges on (LLRT, txiki.js, quickjs-libc, Deno's isolate loop):
//! exactly ONE never-completing future owns the VM and its schedular;
//! everything else sends messages. [`spawn_vm_loop`] starts that future
//! (a single persistent `async_with` per session VM); [`VmHandle::with`]
//! submits a closure as a job which the loop `ctx.spawn`s onto the
//! schedular, so jobs run concurrently with each other and with the
//! loop's own `recv` — an execute parked on a host await never blocks a
//! route/exposeFunction/WS dispatch job arriving behind it. Because the
//! loop future never completes, every wake — schedular queue slot,
//! spawner `listen`, channel recv — always targets a live task.

use crate::arena::Watch;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::Poll;

use futures_util::task::AtomicWaker;

use rquickjs::{AsyncContext, Ctx, Value};
use tracing::Instrument;

use crate::error::{ScriptError, ScriptErrorKind};
use crate::limits::TimeoutState;

pub const DEFAULT_VM_CAPACITY: usize = 1024;

/// A unit of work executed inside the session's VM event loop. The
/// closure runs under the runtime lock on the loop's execution context;
/// its future is `ctx.spawn`ed so it interleaves with other jobs.
pub type VmJob = Box<dyn for<'js> FnOnce(Ctx<'js>) -> Pin<Box<dyn Future<Output = ()> + Send + 'js>> + Send>;

type InlineJob = Box<
  dyn for<'js> FnOnce(Ctx<'js>, &mut std::task::Context<'_>) -> Option<Pin<Box<dyn Future<Output = ()> + Send + 'js>>>
    + Send,
>;

pub(crate) enum VmMessage {
  Inline(InlineJob),
  Spawn(VmJob),
}

/// Cloneable submission handle to a session's VM event loop.
#[derive(Clone)]
pub struct VmHandle {
  tx: tokio::sync::mpsc::UnboundedSender<VmMessage>,
  shared: Arc<Shared>,
}

struct Shared {
  /// How many more jobs there may be.
  admission: AtomicUsize,
  ended: Arc<Ended>,
}

/// Why the loop ended, when something in the realm ended it.
#[derive(Default)]
pub(crate) struct Ended(OnceLock<ScriptError>);

struct VmPermit(Arc<Shared>);

impl Drop for VmPermit {
  fn drop(&mut self) {
    self.0.admission.fetch_add(1, Ordering::Relaxed);
  }
}

pub(crate) struct VmReservation<'a> {
  handle: &'a VmHandle,
  permit: VmPermit,
}

impl VmHandle {
  /// Run `f` inside the VM event loop and await its result.
  ///
  /// Errors when capacity is exhausted or the loop is gone. Dropping
  /// the caller cancels its job on the VM owner at the next yield.
  pub async fn with<R, F>(&self, f: F) -> Result<R, ScriptError>
  where
    R: Send + 'static,
    F: for<'js> FnOnce(Ctx<'js>) -> Pin<Box<dyn Future<Output = R> + Send + 'js>> + Send + 'static,
  {
    self.reserve()?.with(f).await
  }

  /// Run a synchronous closure `f` directly inside the VM event loop and await
  /// its result, with zero inner `Pin<Box<dyn Future>>` allocation and zero
  /// QuickJS async-scheduler involvement.
  ///
  /// Prefer this over [`Self::with`] whenever the VM work does not `.await`
  /// (host callbacks, reporter notifications, state reads/writes, synchronous
  /// JS function invocations).
  ///
  /// # Errors
  ///
  /// Errors when capacity is exhausted or the loop is gone.
  pub async fn with_sync<R, F>(&self, f: F) -> Result<R, ScriptError>
  where
    R: Send + 'static,
    F: for<'js> FnOnce(&Ctx<'js>) -> R + Send + 'static,
  {
    self.reserve()?.with_sync(f).await
  }

  /// Queue `job` past the admission count, for work that must not be
  /// refused for capacity (releasing a value the loop owns). Hands the
  /// job back when the loop is gone.
  pub(crate) fn submit_unadmitted(&self, job: VmJob) -> Result<(), VmJob> {
    self.tx.send(VmMessage::Spawn(job)).map_err(|error| match error.0 {
      VmMessage::Spawn(job) => job,
      VmMessage::Inline(_) => unreachable!(),
    })
  }

  /// Whether the loop has ended, after which the realm's engine may be
  /// freed at any moment.
  pub(crate) fn is_closed(&self) -> bool {
    self.tx.is_closed()
  }

  /// Until the loop has ended.
  pub(crate) async fn closed(&self) {
    self.tx.closed().await;
  }

  /// Wait for what a job sends, or for the loop to end.
  ///
  /// The loop can end under a job: a native function that panics inside a promise takes it
  /// down, while the job stays with the engine and its sender with it.
  async fn answer<R>(&self, mut rx: tokio::sync::oneshot::Receiver<R>) -> Result<R, ScriptError> {
    let answer = tokio::select! {
      biased;
      answer = &mut rx => answer.ok(),
      () = self.tx.closed() => rx.try_recv().ok(),
    };
    answer.ok_or_else(|| self.gone("the realm stopped before the job ended"))
  }

  fn gone(&self, otherwise: &str) -> ScriptError {
    let known = self.shared.ended.0.get().cloned();
    known.unwrap_or_else(|| ScriptError::internal(otherwise))
  }

  pub(crate) fn ended(&self) -> Arc<Ended> {
    Arc::clone(&self.shared.ended)
  }

  pub(crate) fn reserve(&self) -> Result<VmReservation<'_>, ScriptError> {
    // Waiting for capacity here can deadlock a browser callback behind
    // the script that is awaiting that callback.
    self
      .shared
      .admission
      .try_update(Ordering::Relaxed, Ordering::Relaxed, |available| {
        available.checked_sub(1)
      })
      .map_err(|_| ScriptError::internal("VM job capacity exhausted"))?;
    let permit = VmPermit(Arc::clone(&self.shared));
    Ok(VmReservation { handle: self, permit })
  }
}

/// Raised the first time a job's future parks: it returned `Pending`, so
/// it waits on something outside the VM rather than running to the end
/// in one poll. A caller that only needs to act on a parked job (start a
/// timer, say) waits for this instead of paying for it on every job.
#[derive(Default)]
pub(crate) struct Parked {
  parked: AtomicBool,
  waker: AtomicWaker,
}

/// What a job does the first time it parks. `()` does nothing and
/// compiles away, so a job nobody watches carries no hook at all.
pub(crate) trait OnPark: Send + Sync + 'static {
  fn raise(&self);
}

impl OnPark for () {
  #[inline]
  fn raise(&self) {}
}

impl OnPark for Arc<Parked> {
  fn raise(&self) {
    if !self.parked.swap(true, Ordering::AcqRel) {
      self.waker.wake();
    }
  }
}

impl Parked {
  /// Whether the job has parked, registering `cx` to hear when it does.
  pub(crate) fn poll_parked(&self, cx: &mut std::task::Context<'_>) -> bool {
    self.waker.register(cx.waker());
    self.parked.load(Ordering::Acquire)
  }

  /// Reset for reuse on a subsequent single-flight run.
  pub(crate) fn reset(&self) {
    self.parked.store(false, Ordering::Relaxed);
    let _ = self.waker.take();
  }
}

impl VmReservation<'_> {
  /// Not `async`: handing back the inner future keeps a dispatch to one
  /// state machine rather than one wrapped in another.
  pub(crate) fn with<R, F>(self, f: F) -> impl Future<Output = Result<R, ScriptError>>
  where
    R: Send + 'static,
    F: for<'js> FnOnce(Ctx<'js>) -> Pin<Box<dyn Future<Output = R> + Send + 'js>> + Send + 'static,
  {
    self.with_parked(f, ())
  }

  /// Synchronous variant of [`Self::with`]: executes `f(&ctx)` inline on the
  /// VM loop with no inner boxed future allocation.
  pub(crate) async fn with_sync<R, F>(self, f: F) -> Result<R, ScriptError>
  where
    R: Send + 'static,
    F: for<'js> FnOnce(&Ctx<'js>) -> R + Send + 'static,
  {
    let permit = self.permit;
    let (tx, rx) = tokio::sync::oneshot::channel::<R>();
    let span = tracing::Span::current();
    let job: InlineJob = Box::new(move |ctx, _cx| {
      if tx.is_closed() {
        drop(permit);
        return None;
      }
      let result = if span.is_disabled() {
        f(&ctx)
      } else {
        let _entered = span.enter();
        f(&ctx)
      };
      drop(permit);
      let _ = tx.send(result);
      None
    });
    self
      .handle
      .tx
      .send(VmMessage::Inline(job))
      .map_err(|_| self.handle.gone("session VM loop is gone"))?;
    self.handle.answer(rx).await
  }

  /// [`Self::with`], raising `parked` the first time the job parks.
  pub(crate) async fn with_parked<R, F, P: OnPark>(self, f: F, parked: P) -> Result<R, ScriptError>
  where
    R: Send + 'static,
    F: for<'js> FnOnce(Ctx<'js>) -> Pin<Box<dyn Future<Output = R> + Send + 'js>> + Send + 'static,
  {
    let permit = self.permit;
    let (mut tx, rx) = tokio::sync::oneshot::channel::<R>();
    let span = tracing::Span::current();
    // Poll synchronously once on arrival in the VM loop. The common case
    // (synchronous evaluation, host calls, JSON conversion) finishes on that
    // first poll without allocating an outer wrapper future or touching
    // QuickJS's async schedular queue.
    let job: InlineJob = Box::new(move |ctx, cx| {
      if tx.is_closed() {
        drop(permit);
        return None;
      }
      let span_disabled = span.is_disabled();
      let mut future = if span_disabled {
        f(ctx)
      } else {
        let _entered = span.enter();
        f(ctx)
      };
      let first_poll = if span_disabled {
        future.as_mut().poll(cx)
      } else {
        let _entered = span.enter();
        future.as_mut().poll(cx)
      };
      if let Poll::Ready(result) = first_poll {
        drop(future);
        // A reply may immediately submit another job on another thread.
        drop(permit);
        let _ = tx.send(result);
        return None;
      }
      parked.raise();
      let cont = async move {
        let permit = permit;
        let result = std::future::poll_fn(|cx| {
          if tx.is_closed() {
            return Poll::Ready(None);
          }
          if let Poll::Ready(result) = future.as_mut().poll(cx) {
            return Poll::Ready(Some(result));
          }
          tx.poll_closed(cx).map(|()| None)
        })
        .await;
        drop(future);
        drop(permit);
        if let Some(result) = result {
          let _ = tx.send(result);
        }
      };
      Some(if span_disabled {
        Box::pin(cont)
      } else {
        Box::pin(cont.instrument(span))
      })
    });
    self
      .handle
      .tx
      .send(VmMessage::Inline(job))
      .map_err(|_| self.handle.gone("session VM loop is gone"))?;
    self.handle.answer(rx).await
  }
}

/// Signals the VM event loop to finish. Dropping it (with the session)
/// makes the loop break out of `recv`, so the loop future completes
/// normally and releases its `AsyncContext` on its own task — never
/// abort the loop task: tearing the `WithFuture` down mid-flight on a
/// foreign thread leaves live GC objects behind and trips QuickJS's
/// `JS_FreeRuntime` `gc_obj_list` assertion.
pub struct VmShutdown {
  _tx: tokio::sync::oneshot::Sender<()>,
}

/// Spawn the session's single persistent VM driver. The loop runs until
/// the returned [`VmShutdown`] is dropped (or every `VmHandle` clone is
/// gone); until then the task holds a clone of `ctx` (keeping the
/// runtime alive) and is the only future that ever polls the runtime's
/// schedular.
pub fn spawn_vm_loop(ctx: &AsyncContext) -> (VmHandle, VmShutdown) {
  {
    let turns = Arc::new(TimeoutState::new(Arc::new(crate::limits::NeverParked), None));
    spawn_vm_loop_with_capacity(ctx, DEFAULT_VM_CAPACITY, false, Arc::default(), turns)
  }
}

pub(crate) fn vm_channel_pair(
  capacity: usize,
) -> (
  VmHandle,
  VmShutdown,
  tokio::sync::mpsc::UnboundedReceiver<VmMessage>,
  tokio::sync::oneshot::Receiver<()>,
) {
  let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<VmMessage>();
  let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
  (
    VmHandle {
      tx,
      shared: Arc::new(Shared {
        admission: AtomicUsize::new(capacity),
        ended: Arc::default(),
      }),
    },
    VmShutdown { _tx: shutdown_tx },
    rx,
    shutdown_rx,
  )
}

pub(crate) async fn drive_vm_loop(
  loop_ctx: AsyncContext,
  mut rx: tokio::sync::mpsc::UnboundedReceiver<VmMessage>,
  mut shutdown_rx: tokio::sync::oneshot::Receiver<()>,
  arenas: Arc<Watch>,
  turns: Arc<TimeoutState>,
  ended: Arc<Ended>,
) {
  let looping = loop_ctx.async_with(async |ctx| {
    let _ending = ferrijs_std::ending::Ending::new(&ctx);
    let background = ferrijs_std::background::Background::install(&ctx);
    let _watched = crate::watchdog::Watched::new(&ctx, Arc::clone(&turns));
    let failed = ferrijs_std::uncaught::failed_job(&ctx);
    let mut failure = None;
    let mut lost = None;
    loop {
      tokio::select! {
        // Polled in order rather than from a random start: the order
        // is no fairness question with a shutdown branch that fires
        // once, and the random start costs a thread-local RNG draw on
        // every job.
        biased;
        msg = rx.recv() => match msg {
          Some(first) => {
            let mut cur = Some(first);
            while let Some(msg) = cur {
              turns.next_turn();
              match msg {
                VmMessage::Inline(f) => {
                  let mut f = Some(f);
                  let cont = std::future::poll_fn(|cx| {
                    Poll::Ready(f.take().and_then(|job| job(ctx.clone(), cx)))
                  })
                  .await;
                  if let Some(fut) = cont {
                    ctx.spawn(fut);
                  }
                },
                VmMessage::Spawn(job) => ctx.spawn(job(ctx.clone())),
              }
              cur = rx.try_recv().ok();
            }
          },
          None => break,
        },
        () = std::future::poll_fn(|cx| {
          background.poll(cx);
          if let Some(job) = failed.take() {
            failure = Some(job);
            return Poll::Ready(());
          }
          // Where there is no room to queue what waits for a promise, the engine drops
          // it and leaves no other sign than this.
          if ctx.has_exception() {
            let error = ending(&ctx, ctx.catch());
            // Any other is what somebody asked and did not look at the answer of.
            if error.kind == ScriptErrorKind::MemoryLimit {
              lost = Some(error);
              return Poll::Ready(());
            }
          }
          arenas.settle();
          std::pin::Pin::new(&mut shutdown_rx).poll(cx).map(|_| ())
        }) => break,
      }
    }
    #[cfg(feature = "napi")]
    ferrijs_napi::teardown_env(&ctx);
    (failure, lost)
  });
  let mut looping = std::pin::pin!(looping);
  let done = std::future::poll_fn(|cx| {
    turns.enter();
    crate::watchdog::wake();
    let progress = looping.as_mut().poll(cx);
    turns.leave();
    progress
  })
  .await;
  // A job of the engine's own failed, which only a halt or a lack of memory can make it
  // do. Whatever waited for it waits in vain.
  let error = match done {
    Ok((None, None)) => return,
    Ok((None, Some(lost))) => lost,
    Ok((Some(failure), _)) | Err(failure) => loop_ctx.with(|ctx| why(&ctx, failure)).await,
  };
  let _ = ended.0.set(error);
}

fn why(ctx: &Ctx<'_>, failure: rquickjs::JobError) -> ScriptError {
  let thrown = failure.into_value(ctx);
  ending(ctx, thrown.unwrap_or_else(|_| Value::new_null(ctx.clone())))
}

fn ending<'js>(ctx: &Ctx<'js>, thrown: Value<'js>) -> ScriptError {
  let mut error = if thrown.is_null() || thrown.is_undefined() {
    // There was no room for the error itself.
    ScriptError::internal("out of memory")
  } else {
    let error = ctx.throw(thrown);
    ScriptError::from_caught_unmapped(rquickjs::CaughtError::from_error(ctx, error), "", 0)
  };
  if error.message.contains("out of memory") {
    error.kind = ScriptErrorKind::MemoryLimit;
  }
  error
}

pub(crate) fn spawn_vm_loop_with_capacity(
  ctx: &AsyncContext,
  capacity: usize,
  may_load_addons: bool,
  arenas: Arc<Watch>,
  turns: Arc<TimeoutState>,
) -> (VmHandle, VmShutdown) {
  let (handle, shutdown, rx, shutdown_rx) = vm_channel_pair(capacity);
  let vm_loop = drive_vm_loop(ctx.clone(), rx, shutdown_rx, arenas, turns, handle.ended());
  #[cfg(feature = "napi")]
  if may_load_addons && tokio::runtime::Handle::current().runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
  {
    tokio::spawn(pin_once_an_addon_loads(vm_loop));
    return (handle, shutdown);
  }
  let _ = may_load_addons;
  tokio::spawn(vm_loop);
  (handle, shutdown)
}

/// Drive `vm_loop` as an ordinary task until the realm loads its first
/// native addon, and on that same OS thread from then on.
///
/// Node-API guarantees a realm's `napi_env` one thread for its lifetime
/// (`napi-rs` v3 keeps promise slots in `thread_local!` and checks
/// `ThreadId` on deferred drops). A thread of its own costs every dispatch
/// two cross-thread wakeups, about 8 us on macOS against 0.3 us for a task,
/// so a realm that is merely allowed to load addons does not pay for it.
///
/// The environment is created inside a poll of the loop, and the switch
/// happens before that poll returns, so the loop has no chance to move
/// between the two.
#[cfg(feature = "napi")]
async fn pin_once_an_addon_loads(vm_loop: impl Future<Output = ()> + Send) {
  let mut vm_loop = std::pin::pin!(vm_loop);
  std::future::poll_fn(|cx| {
    // Another realm's leftover: only what this poll creates counts.
    let _ = ferrijs_napi::take_env_created();
    let progress = vm_loop.as_mut().poll(cx);
    if progress.is_pending() && ferrijs_napi::take_env_created() {
      let runtime = tokio::runtime::Handle::current();
      tokio::task::block_in_place(|| runtime.block_on(vm_loop.as_mut()));
      return Poll::Ready(());
    }
    progress
  })
  .await;
}

/// [`VmHandle::with`] with `async_with!` ergonomics: the body runs on
/// the VM event loop with `$ctx: Ctx<'js>` in scope.
#[macro_export]
macro_rules! vm_with {
  ($vm:expr => |$ctx:ident| { $($t:tt)* }) => {
    $vm.with(move |$ctx| {
      // SAFETY: identical argument to rquickjs's own `async_with!`
      // uplift. Everything is moved into the closure (enforced Send),
      // the future is created and driven only under the runtime lock
      // (the loop `ctx.spawn`s it onto the schedular, polled by the
      // single loop future), and nothing borrowed can escape — so
      // recasting the future's lifetime and marking it Send is sound.
      #[allow(unsafe_code)]
      unsafe fn uplift<'a, 'b, R>(
        f: ::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = R> + 'a>>,
      ) -> ::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = R> + 'b + ::core::marker::Send>>
      {
        unsafe { ::core::mem::transmute(f) }
      }
      let fut = ::std::boxed::Box::pin(async move { $($t)* });
      #[allow(unsafe_code)]
      unsafe {
        uplift(fut)
      }
    })
  };
}

/// [`vm_with!`] for a body that itself answers `Result<T, ScriptError>`:
/// the loop's failure and the body's are one `Result`. A future, awaited
/// like `vm_with!`.
#[macro_export]
macro_rules! vm_try {
  ($vm:expr => |$ctx:ident| { $($t:tt)* }) => {
    async { $crate::vm_with!($vm => |$ctx| { $($t)* }).await.and_then(|inner| inner) }
  };
}

/// [`vm_with!`] on a reservation, raising a [`Parked`] when the job
/// parks. Crate-internal: the run bracket is its one user.
macro_rules! vm_with_parked {
  ($reservation:expr, $parked:expr => |$ctx:ident| { $($t:tt)* }) => {
    $reservation.with_parked(
      move |$ctx| {
        // SAFETY: the same argument as `vm_with!`, whose uplift this is.
        #[allow(unsafe_code)]
        unsafe fn uplift<'a, 'b, R>(
          f: ::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = R> + 'a>>,
        ) -> ::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = R> + 'b + ::core::marker::Send>> {
          unsafe { ::core::mem::transmute(f) }
        }
        let fut = ::std::boxed::Box::pin(async move { $($t)* });
        #[allow(unsafe_code)]
        unsafe {
          uplift(fut)
        }
      },
      $parked,
    )
  };
}
pub(crate) use vm_with_parked;
