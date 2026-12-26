//! Time that the process is held, at a debugger or by whoever looks at a page, which no
//! limit is to count.
//!
//! Limits stand still for as long and go on after it: a test that hangs once it is let go
//! still times out. Playwright does the same around a context that is paused.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

struct Clock {
  /// The parks that are open, and since when one has been.
  open: Option<(usize, std::time::Instant)>,
  /// What those took that are over.
  total: Duration,
}

static CLOCK: Mutex<Clock> = Mutex::new(Clock {
  open: None,
  total: Duration::ZERO,
});

/// Most processes never are, and are not to take a lock to hear so.
static HAS_PARKED: AtomicBool = AtomicBool::new(false);

fn clock() -> MutexGuard<'static, Clock> {
  CLOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Hold all limits until the guard is dropped. Where several are held, the last one counts.
#[must_use]
pub fn park() -> ParkGuard {
  HAS_PARKED.store(true, Ordering::Release);
  let mut clock = clock();
  let (parks, since) = clock.open.unwrap_or_else(|| (0, std::time::Instant::now()));
  clock.open = Some((parks + 1, since));
  ParkGuard(())
}

/// Ends the park it was made for.
pub struct ParkGuard(());

impl Drop for ParkGuard {
  fn drop(&mut self) {
    let mut clock = clock();
    clock.open = match clock.open {
      Some((parks, since)) if parks > 1 => Some((parks - 1, since)),
      Some((_, since)) => {
        clock.total += since.elapsed();
        None
      },
      None => None,
    };
  }
}

/// For how long the process has been held so far, a park that is open included.
#[must_use]
pub fn parked() -> Duration {
  if !HAS_PARKED.load(Ordering::Acquire) {
    return Duration::ZERO;
  }
  let clock = clock();
  clock.total + clock.open.map_or(Duration::ZERO, |(_, since)| since.elapsed())
}

#[must_use]
pub fn is_parked() -> bool {
  HAS_PARKED.load(Ordering::Acquire) && clock().open.is_some()
}

/// The time ran out.
#[derive(Debug)]
pub struct Timedout;

impl std::fmt::Display for Timedout {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("deadline exceeded")
  }
}

impl std::error::Error for Timedout {}

/// The end of a time that stands still while the process is held.
#[derive(Debug, Clone, Copy)]
pub struct Deadline {
  /// `None` is later than the clock can tell.
  at: Option<Instant>,
  parked_before: Duration,
}

impl Deadline {
  /// `limit` from now.
  #[must_use]
  pub fn after(limit: Duration) -> Self {
    Self {
      at: Instant::now().checked_add(limit),
      parked_before: parked(),
    }
  }

  /// When it is, if the process is not held again.
  #[must_use]
  pub fn at(&self) -> Option<Instant> {
    self.at?.checked_add(parked().saturating_sub(self.parked_before))
  }

  /// What is left of the time.
  #[must_use]
  pub fn remaining(&self) -> Duration {
    self
      .at()
      .map_or(Duration::MAX, |at| at.saturating_duration_since(Instant::now()))
  }

  /// Wait for it.
  pub async fn reached(&self) {
    /// How often to look again where next to nothing is left and the process is held.
    const LOOK: Duration = Duration::from_millis(20);
    loop {
      let Some(at) = self.at() else {
        return std::future::pending().await;
      };
      let now = Instant::now();
      if at <= now {
        return;
      }
      let at = if is_parked() { at.max(now + LOOK) } else { at };
      tokio::time::sleep_until(at).await;
    }
  }
}

/// Run `future` for at most `limit`. It goes on while the process is held, since it may be
/// what lets go.
///
/// # Errors
///
/// [`Timedout`] when `limit` has passed first.
pub async fn run_within<F: Future>(limit: Duration, future: F) -> Result<F::Output, Timedout> {
  let deadline = Deadline::after(limit);
  tokio::select! {
    biased;
    output = future => Ok(output),
    () = deadline.reached() => Err(Timedout),
  }
}
