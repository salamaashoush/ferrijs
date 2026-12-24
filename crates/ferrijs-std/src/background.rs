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
    let _ = ctx.store_userdata(background.clone());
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

/// Run `future` without keeping the realm busy. In a realm whose loop polls no
/// background set it is an ordinary one.
pub(crate) fn spawn<'js>(ctx: &Ctx<'js>, future: impl Future<Output = ()> + 'js) {
  let background = ctx.userdata::<Background<'js>>().map(|background| background.clone());
  let Some(background) = background else {
    ctx.spawn(future);
    return;
  };
  // Tokio gives a task so much I/O a turn, and all of these are one task: the
  // first few would use it up and the rest wait. The set takes turns itself,
  // and lets the realm's thread go in between.
  let future = tokio::task::unconstrained(future);
  background.0.added.borrow_mut().push(Box::pin(future));
  background.0.any.set(true);
  // The loop looks again when an ordinary future finishes, and this one does
  // so at once.
  ctx.spawn(async {});
}
