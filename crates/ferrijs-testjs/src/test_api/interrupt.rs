//! What ends the running test early: `test.abort()`, and a failure that nothing caught, as
//! an `expect()` in a listener or a timer is. Playwright's worker ends a test on an
//! `uncaughtException` and an `unhandledRejection` the same way.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use ferrijs::ScriptError;

use super::thrown::Thrown;

/// One for each realm, which has one test at a time.
#[derive(Clone, Default)]
pub(crate) struct Interrupt(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
  is_running: bool,
  /// The first stands.
  error: Option<ScriptError>,
  waiting: Option<Waker>,
}

impl Interrupt {
  fn lock(&self) -> MutexGuard<'_, State> {
    self.0.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// A test begins.
  pub(super) fn open(&self) {
    *self.lock() = State {
      is_running: true,
      ..State::default()
    };
  }

  /// The test is over. Answers what no phase of it was told.
  pub(super) fn close(&self) -> Option<ScriptError> {
    std::mem::take(&mut *self.lock()).error
  }

  /// End the running test with `error`, or hand it back where none runs.
  pub(crate) fn raise(&self, error: ScriptError) -> Result<(), ScriptError> {
    let mut state = self.lock();
    if !state.is_running {
      return Err(error);
    }
    state.error.get_or_insert(error);
    let waiting = state.waiting.take();
    drop(state);
    if let Some(waiting) = waiting {
      waiting.wake();
    }
    Ok(())
  }

  /// Run a phase of the test until it is interrupted. One that threw keeps its own error,
  /// which has the stack; one that swallowed the interruption fails all the same. The
  /// phase that is told reports it, so that those after it can still clean up.
  pub(super) async fn race<T>(&self, phase: impl Future<Output = Result<T, Thrown>>) -> Result<T, Thrown> {
    let mut phase = std::pin::pin!(phase);
    std::future::poll_fn(|cx| {
      let ended = phase.as_mut().poll(cx);
      let mut state = self.lock();
      if let Some(error) = state.error.take() {
        return Poll::Ready(match ended {
          Poll::Ready(Err(thrown)) => Err(thrown),
          _ => Err(error.into()),
        });
      }
      if ended.is_pending() && !state.waiting.as_ref().is_some_and(|known| known.will_wake(cx.waker())) {
        state.waiting = Some(cx.waker().clone());
      }
      ended
    })
    .await
  }
}
