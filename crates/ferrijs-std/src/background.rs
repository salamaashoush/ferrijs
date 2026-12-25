//! Futures that do not keep a realm busy: an `unref`'d timer, the clock of an
//! `AbortSignal.timeout`.
//!
//! What a realm is still waiting for is what `ctx.spawn` holds, and that is
//! what decides whether a script has more to do. These are polled beside it by
//! the realm's own loop, so they run as long as something else keeps the realm
//! going and never do so themselves.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use futures_util::stream::{FuturesUnordered, Stream as _};
use rquickjs::{Ctx, JsLifetime};

use crate::node::async_context;

type Task<'js> = Pin<Box<dyn Future<Output = ()> + 'js>>;

#[derive(Default)]
struct Tasks<'js> {
  running: RefCell<FuturesUnordered<Task<'js>>>,
  /// Started since the last poll, which may be by a task being polled.
  added: RefCell<Vec<Task<'js>>>,
  /// Whether there is any of either: the loop asks after every job, and in
  /// most realms there never is.
  any: Cell<bool>,
}

/// The realm's background futures, for the loop that drives them.
#[derive(Clone, Default)]
pub struct Background<'js>(Rc<Tasks<'js>>);

// SAFETY: every `'js` value inside is tied to the context the userdata is
// stored on, and `Changed` only renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Background<'js> {
  type Changed<'to> = Background<'to>;
}

impl<'js> Background<'js> {
  /// Give the realm its background set. The caller polls it from then on.
  #[must_use]
  pub fn install(ctx: &Ctx<'js>) -> Self {
    let background = Self::default();
    crate::utils::userdata::keep(ctx, background.clone());
    background
  }

  /// Poll what is due.
  #[inline]
  pub fn poll(&self, cx: &mut Context<'_>) {
    if self.0.any.get() {
      self.poll_tasks(cx);
    }
  }

  fn poll_tasks(&self, cx: &mut Context<'_>) {
    let tasks = &self.0;
    loop {
      // Taken out, since a task runs script, which may start another.
      let mut running = tasks.running.take();
      running.extend(tasks.added.borrow_mut().drain(..));
      while let Poll::Ready(Some(())) = Pin::new(&mut running).poll_next(cx) {}
      let idle = running.is_empty();
      *tasks.running.borrow_mut() = running;
      if tasks.added.borrow().is_empty() {
        tasks.any.set(!idle);
        return;
      }
    }
  }
}

/// Let go of them all, for the end of the realm.
pub(crate) fn stop<'js>(ctx: &Ctx<'js>) {
  let background = ctx.userdata::<Background<'js>>().map(|background| background.clone());
  if let Some(background) = background {
    let (running, added) = (background.0.running.take(), background.0.added.take());
    drop((running, added));
  }
}

/// Wait until no microtask is queued.
///
/// What a script is told from outside, it is told once it has finished what it was
/// at: its ticks and microtasks come first, also those of the callback before. The
/// engine polls futures before it looks for jobs, so a future that calls into
/// script asks for its turn.
pub(crate) async fn turn(ctx: &Ctx<'_>) {
  std::future::poll_fn(|cx| {
    // SAFETY: a live runtime, which is only asked.
    #[allow(unsafe_code)]
    let busy = unsafe {
      let runtime = rquickjs::qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
      rquickjs::qjs::JS_IsJobPending(runtime)
    };
    if !busy {
      return Poll::Ready(());
    }
    // Woken by a job behind those there are: the engine would poll one that wakes
    // itself again and again, and never come to its jobs.
    if ctx.userdata::<Waiting>().is_none() {
      crate::utils::userdata::keep(ctx, Waiting::default());
    }
    let Some(waiting) = ctx.userdata::<Waiting>() else {
      return Poll::Ready(());
    };
    let first = waiting.0.borrow().is_empty();
    waiting.0.borrow_mut().push(cx.waker().clone());
    drop(waiting);
    if first {
      let queued = crate::uncaught::tick(
        ctx,
        |ctx, _| {
          let woken = ctx.userdata::<Waiting>().map(|waiting| waiting.0.take());
          woken.into_iter().flatten().for_each(std::task::Waker::wake);
          Ok(())
        },
        &[],
      );
      if queued.is_err() {
        return Poll::Ready(());
      }
    }
    Poll::Pending
  })
  .await;
}

/// The futures that wait for the microtasks to be done.
#[derive(Default)]
struct Waiting(RefCell<Vec<std::task::Waker>>);

// SAFETY: holds no JS value.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Waiting {
  type Changed<'to> = Waiting;
}

/// What a script is told once this is done, it hears in the frame it asked in.
fn framed<'js>(ctx: &Ctx<'js>, future: impl Future<Output = ()> + 'js) -> impl Future<Output = ()> + 'js {
  let frame = async_context::frame(ctx);
  let frame = (!frame.is_undefined()).then(|| (ctx.clone(), frame));
  async move {
    let mut future = std::pin::pin!(future);
    let poll = |cx: &mut Context<'_>| match &frame {
      Some((ctx, frame)) => async_context::within(ctx, frame.clone(), || future.as_mut().poll(cx)),
      None => future.as_mut().poll(cx),
    };
    std::future::poll_fn(poll).await;
  }
}

/// Run `future`, for which the realm waits.
pub fn start<'js>(ctx: &Ctx<'js>, future: impl Future<Output = ()> + 'js) {
  ctx.spawn(framed(ctx, future));
}

/// Run `future` without keeping the realm busy. In a realm whose loop polls no
/// background set it is an ordinary one.
pub fn spawn<'js>(ctx: &Ctx<'js>, future: impl Future<Output = ()> + 'js) {
  let background = ctx.userdata::<Background<'js>>().map(|background| background.clone());
  let Some(background) = background else {
    start(ctx, future);
    return;
  };
  // Tokio gives a task so much I/O a turn, and all of these are one task: the
  // first few would use it up and the rest wait. The set takes turns itself,
  // and lets the realm's thread go in between.
  let future = tokio::task::unconstrained(framed(ctx, future));
  background.0.added.borrow_mut().push(Box::pin(future));
  background.0.any.set(true);
  // The loop looks again when an ordinary future finishes, and this one does
  // so at once.
  ctx.spawn(async {});
}
