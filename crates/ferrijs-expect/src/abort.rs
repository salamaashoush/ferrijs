//! Cancellation for a running assertion: the runner scopes a test's
//! [`AbortSignal`] around its body, and polling matchers stop when it
//! fires, failing the way a timeout would.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A cancellation signal. Clones share one state.
#[derive(Clone, Default)]
pub struct AbortSignal {
  inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
  aborted: AtomicBool,
  reason: Mutex<Option<String>>,
  notify: tokio::sync::Notify,
}

impl std::fmt::Debug for AbortSignal {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("AbortSignal")
      .field("aborted", &self.is_aborted())
      .finish()
  }
}

impl AbortSignal {
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// Fire the signal with `reason`; only the first call counts.
  pub fn abort(&self, reason: impl Into<String>) {
    let mut slot = self
      .inner
      .reason
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    if self.inner.aborted.swap(true, Ordering::AcqRel) {
      return;
    }
    *slot = Some(reason.into());
    drop(slot);
    self.inner.notify.notify_waiters();
  }

  #[must_use]
  pub fn is_aborted(&self) -> bool {
    self.inner.aborted.load(Ordering::Acquire)
  }

  /// The reason the signal fired with, once it has.
  #[must_use]
  pub fn reason(&self) -> Option<String> {
    self
      .inner
      .reason
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .clone()
  }

  /// Resolves once the signal fires.
  pub async fn aborted(&self) {
    loop {
      let notified = self.inner.notify.notified();
      if self.is_aborted() {
        return;
      }
      notified.await;
    }
  }
}

tokio::task_local! {
  static CURRENT: AbortSignal;
}

/// Run `fut` with `signal` as the current task's signal.
pub fn scope<F: Future>(signal: AbortSignal, fut: F) -> impl Future<Output = F::Output> {
  CURRENT.scope(signal, fut)
}

/// The signal of the task this runs on, if it has one.
#[must_use]
pub fn current() -> Option<AbortSignal> {
  CURRENT.try_with(Clone::clone).ok()
}

/// Sleep `duration`, waking early when the current signal fires.
pub async fn sleep(duration: Duration) {
  match current() {
    Some(signal) => {
      tokio::select! {
        () = tokio::time::sleep(duration) => {},
        () = signal.aborted() => {},
      }
    },
    None => tokio::time::sleep(duration).await,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn sleep_wakes_when_the_scoped_signal_fires() {
    let signal = AbortSignal::new();
    let aborter = signal.clone();
    tokio::spawn(async move { aborter.abort("stop") });
    scope(signal.clone(), sleep(Duration::from_secs(60))).await;
    assert_eq!(signal.reason().as_deref(), Some("stop"));
  }

  #[tokio::test]
  async fn outside_a_scope_there_is_no_signal() {
    assert!(current().is_none());
  }
}
