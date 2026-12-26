//! A test's time budget: one deadline shared by the phases that run under
//! it (fixture setup, hooks, the body), which `test.slow()` and
//! `testInfo.setTimeout()` can move while the test runs.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::time::Sleep;

/// A deadline ran out.
#[derive(Debug)]
pub struct Timedout;

impl std::fmt::Display for Timedout {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("deadline exceeded")
  }
}

impl std::error::Error for Timedout {}

/// Run `fut` under `limit`.
///
/// # Errors
///
/// [`Timedout`] when `limit` elapses before the future finishes.
pub async fn run_within<F: Future>(limit: Duration, fut: F) -> Result<F::Output, Timedout> {
  tokio::time::timeout(limit, fut).await.map_err(|_| Timedout)
}

/// A timer that the phases of a worker's tests have one after the other. All timers of a
/// runtime are behind one lock, so to register one for each phase makes the workers wait for
/// each other. This stays registered: where it goes off before the time of the phase that
/// has it now, it is set again.
#[derive(Debug, Default)]
pub struct Watchdog {
  idle: Mutex<Option<Pin<Box<Sleep>>>>,
}

impl Watchdog {
  /// Wait until `limit` from now has passed.
  async fn wait(&self, limit: Duration) {
    /// The timer, for as long as a phase has it.
    struct Held<'a> {
      dog: &'a Watchdog,
      timer: Option<Pin<Box<Sleep>>>,
    }
    impl Drop for Held<'_> {
      fn drop(&mut self) {
        *self.dog.lock() = self.timer.take();
      }
    }

    let deadline = tokio::time::Instant::now() + limit;
    let idle = self.lock().take().filter(|timer| !timer.is_elapsed());
    let mut held = Held { dog: self, timer: idle };
    let timer = held
      .timer
      .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(deadline)));
    if timer.deadline() > deadline {
      timer.as_mut().reset(deadline);
    }
    loop {
      timer.as_mut().await;
      if tokio::time::Instant::now() >= deadline {
        return;
      }
      timer.as_mut().reset(deadline);
    }
  }

  fn lock(&self) -> std::sync::MutexGuard<'_, Option<Pin<Box<Sleep>>>> {
    self.idle.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
  }
}

/// The moment a budget started counting. Phases that run one after
/// another under one budget each pass the same start, so the time the
/// earlier ones spent is already gone when the later ones begin.
#[derive(Debug, Clone)]
pub struct BudgetStart {
  started: Instant,
  watchdog: Arc<Watchdog>,
}

impl BudgetStart {
  #[must_use]
  pub fn now() -> Self {
    Self::watched_by(Arc::default())
  }

  /// [`Self::now`], timed by a worker's own.
  #[must_use]
  pub fn watched_by(watchdog: Arc<Watchdog>) -> Self {
    Self {
      started: Instant::now(),
      watchdog,
    }
  }
}

/// Run `fut` against the budget `updates` carries, counted from `start`.
/// An update replaces the total budget, including time already spent; a
/// zero budget disables the deadline.
///
/// # Errors
///
/// [`Timedout`] when the current budget expires.
pub async fn run_within_updates_from<F: Future>(
  start: &BudgetStart,
  mut updates: tokio::sync::watch::Receiver<Duration>,
  fut: F,
) -> Result<F::Output, Timedout> {
  let mut fut = std::pin::pin!(fut);
  let mut updates_open = true;
  loop {
    let limit = *updates.borrow_and_update();
    let remaining = limit.saturating_sub(start.started.elapsed());
    if !limit.is_zero() && remaining.is_zero() {
      return Err(Timedout);
    }
    tokio::select! {
      biased;
      changed = updates.changed(), if updates_open => {
        updates_open = changed.is_ok();
      },
      output = fut.as_mut() => return Ok(output),
      () = start.watchdog.wait(remaining), if !limit.is_zero() => return Err(Timedout),
    }
  }
}

/// Run `fut` against `limit`, counted from `start`, which nothing moves. Zero is no limit.
///
/// # Errors
///
/// [`Timedout`] when the budget expires.
pub async fn run_within_from<F: Future>(start: &BudgetStart, limit: Duration, fut: F) -> Result<F::Output, Timedout> {
  if limit.is_zero() {
    return Ok(fut.await);
  }
  let remaining = limit.saturating_sub(start.started.elapsed());
  if remaining.is_zero() {
    return Err(Timedout);
  }
  tokio::select! {
    biased;
    output = fut => Ok(output),
    () = start.watchdog.wait(remaining) => Err(Timedout),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn phases_from_one_start_share_its_budget() {
    let (_tx, updates) = tokio::sync::watch::channel(Duration::from_millis(200));
    let start = BudgetStart::now();
    let first = run_within_updates_from(&start, updates.clone(), tokio::time::sleep(Duration::from_millis(120))).await;
    assert!(first.is_ok());
    let second = run_within_updates_from(&start, updates, tokio::time::sleep(Duration::from_millis(120))).await;
    assert!(second.is_err(), "the second phase only had what the first left");
  }

  #[tokio::test]
  async fn a_raised_budget_reaches_a_running_phase() {
    let (tx, updates) = tokio::sync::watch::channel(Duration::from_millis(50));
    let raise = async {
      tokio::time::sleep(Duration::from_millis(10)).await;
      tx.send_replace(Duration::from_millis(400));
    };
    let start = BudgetStart::now();
    let (result, ()) = tokio::join!(
      run_within_updates_from(&start, updates, tokio::time::sleep(Duration::from_millis(150))),
      raise
    );
    assert!(result.is_ok());
  }

  #[tokio::test]
  async fn a_zero_budget_never_expires() {
    let (_tx, updates) = tokio::sync::watch::channel(Duration::ZERO);
    let result = run_within_updates_from(
      &BudgetStart::now(),
      updates,
      tokio::time::sleep(Duration::from_millis(20)),
    )
    .await;
    assert!(result.is_ok());
  }

  /// Each phase has its own time, though the timer was set for another.
  #[tokio::test]
  async fn one_timer_keeps_the_time_of_every_phase() {
    let watchdog = Arc::new(Watchdog::default());
    let run = async |limit: u64, takes: u64| {
      let (_tx, updates) = tokio::sync::watch::channel(Duration::from_millis(limit));
      let start = BudgetStart::watched_by(Arc::clone(&watchdog));
      let began = Instant::now();
      let result = run_within_updates_from(&start, updates, tokio::time::sleep(Duration::from_millis(takes))).await;
      (result.is_ok(), began.elapsed())
    };
    // One that is set for later than it is wanted, then sooner, then has gone off.
    assert!(run(10_000, 5).await.0);
    let (is_done, took) = run(30, 5_000).await;
    assert!(
      !is_done && took >= Duration::from_millis(30) && took < Duration::from_secs(2),
      "{took:?}"
    );
    assert!(run(60, 5).await.0);
    assert!(
      run(5_000, 120).await.0,
      "the timer of the phase before went off within this one"
    );
    let (is_done, took) = run(80, 5_000).await;
    assert!(!is_done && took >= Duration::from_millis(80), "{took:?}");
  }
}
