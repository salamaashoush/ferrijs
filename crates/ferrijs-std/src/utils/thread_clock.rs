//! The processor time the calling thread has used.

use std::time::Duration;

/// How long the calling thread has run on a processor, or `None` where the system does not
/// say. Only the difference of two readings on one thread means anything.
#[cfg(unix)]
#[must_use]
pub fn thread_cpu_time() -> Option<Duration> {
  let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
  // SAFETY: the clock is a constant and `time` is valid for the write.
  #[allow(unsafe_code)]
  let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut time) };
  let seconds = u64::try_from(time.tv_sec).ok().filter(|_| status == 0)?;
  Some(Duration::new(seconds, u32::try_from(time.tv_nsec).ok()?))
}

/// See above. Windows counts it in steps of its scheduler, some 16 ms.
#[cfg(windows)]
#[must_use]
pub fn thread_cpu_time() -> Option<Duration> {
  use windows_sys::Win32::Foundation::FILETIME;
  use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};

  const ZERO: FILETIME = FILETIME {
    dwLowDateTime: 0,
    dwHighDateTime: 0,
  };
  let (mut created, mut exited, mut kernel, mut user) = (ZERO, ZERO, ZERO, ZERO);
  // SAFETY: the pseudo handle is always valid and each of the four is valid for the write.
  #[allow(unsafe_code)]
  let is_known = unsafe {
    GetThreadTimes(
      GetCurrentThread(),
      &raw mut created,
      &raw mut exited,
      &raw mut kernel,
      &raw mut user,
    )
  } != 0;
  let ticks = |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
  is_known.then(|| Duration::from_nanos((ticks(kernel) + ticks(user)).saturating_mul(100)))
}

#[cfg(not(any(unix, windows)))]
#[must_use]
pub fn thread_cpu_time() -> Option<Duration> {
  None
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn work_counts_and_sleep_does_not() {
    let start = thread_cpu_time().expect("a clock");
    let used = || thread_cpu_time().expect("a clock").saturating_sub(start);
    std::thread::sleep(Duration::from_millis(200));
    let slept = used();
    assert!(slept < Duration::from_millis(100), "{slept:?}");
    let begun = std::time::Instant::now();
    while used() < slept + Duration::from_millis(40) {
      assert!(begun.elapsed() < Duration::from_mins(1), "the clock stands still");
    }
  }
}
