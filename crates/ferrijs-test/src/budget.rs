//! A test's time budget: one deadline shared by the phases that run under
//! it (fixture setup, hooks, the body), which `test.slow()` and
//! `testInfo.setTimeout()` can move while the test runs.

use std::future::Future;
use std::time::{Duration, Instant};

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

/// The moment a budget started counting. Phases that run one after
/// another under one budget each pass the same start, so the time the
/// earlier ones spent is already gone when the later ones begin.
#[derive(Debug, Clone, Copy)]
pub struct BudgetStart {
  started: Instant,
}

impl BudgetStart {
  #[must_use]
  pub fn now() -> Self {
    Self {
      started: Instant::now(),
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
  start: BudgetStart,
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
      result = async {
        if limit.is_zero() {
          Ok(fut.as_mut().await)
        } else {
          run_within(remaining, fut.as_mut()).await
        }
      } => return result,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn phases_from_one_start_share_its_budget() {
    let (_tx, updates) = tokio::sync::watch::channel(Duration::from_millis(200));
    let start = BudgetStart::now();
    let first = run_within_updates_from(start, updates.clone(), tokio::time::sleep(Duration::from_millis(120))).await;
    assert!(first.is_ok());
    let second = run_within_updates_from(start, updates, tokio::time::sleep(Duration::from_millis(120))).await;
    assert!(second.is_err(), "the second phase only had what the first left");
  }

  #[tokio::test]
  async fn a_raised_budget_reaches_a_running_phase() {
    let (tx, updates) = tokio::sync::watch::channel(Duration::from_millis(50));
    let raise = async {
      tokio::time::sleep(Duration::from_millis(10)).await;
      tx.send_replace(Duration::from_millis(400));
    };
    let (result, ()) = tokio::join!(
      run_within_updates_from(
        BudgetStart::now(),
        updates,
        tokio::time::sleep(Duration::from_millis(150))
      ),
      raise
    );
    assert!(result.is_ok());
  }

  #[tokio::test]
  async fn a_zero_budget_never_expires() {
    let (_tx, updates) = tokio::sync::watch::channel(Duration::ZERO);
    let result = run_within_updates_from(
      BudgetStart::now(),
      updates,
      tokio::time::sleep(Duration::from_millis(20)),
    )
    .await;
    assert!(result.is_ok());
  }
}
