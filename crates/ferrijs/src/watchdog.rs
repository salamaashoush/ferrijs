//! Stops a realm that the interrupt handler does not reach.
//!
//! The engine looks at the clock once in ten thousand steps, and a call of a native
//! function is one, however long it takes. A script that sorts a large array over and
//! over is past its deadline for minutes before that. One thread for the whole process
//! looks from outside: where the interpreter has been inside one turn of its loop since
//! before the deadline, it takes the realm's stack away. The next call then fails at
//! once instead of running, whichever it is, so the engine soon comes to its ten
//! thousand steps. The one call under way is not cut short; what memory a realm may have
//! bounds it.
//!
//! The thread sleeps while no realm runs a script, so an idle process pays nothing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use rquickjs::{Ctx, qjs};

use crate::limits::TimeoutState;

/// How often it looks.
const TICK: Duration = Duration::from_millis(50);

/// How many looks without a realm at work until it sleeps.
const IDLE: u32 = 20;

struct Realm {
  state: Arc<TimeoutState>,
  runtime: Runtime,
  /// The turn it was in at the last look, and since when that is known.
  turn: u32,
  since: Instant,
  /// How often it was late in that turn.
  late: u32,
}

struct Runtime(*mut qjs::JSRuntime);

// SAFETY: only the address is sent. It is used under the lock that `Watched` takes to
// remove it, which happens before the runtime is freed.
#[allow(unsafe_code)]
unsafe impl Send for Runtime {}

static REALMS: Mutex<Vec<Realm>> = Mutex::new(Vec::new());
static THREAD: OnceLock<Option<Thread>> = OnceLock::new();
static ASLEEP: AtomicBool = AtomicBool::new(true);

/// A realm that is watched until this is dropped, which has to be before its runtime is.
pub(crate) struct Watched(usize);

impl Watched {
  #[allow(unsafe_code)]
  pub fn new(ctx: &Ctx<'_>, state: Arc<TimeoutState>) -> Self {
    // SAFETY: a live context.
    let runtime = unsafe { qjs::JS_GetRuntime(ctx.as_raw().as_ptr()) };
    REALMS.lock().unwrap_or_else(PoisonError::into_inner).push(Realm {
      state,
      runtime: Runtime(runtime),
      turn: 0,
      since: Instant::now(),
      late: 0,
    });
    Self(runtime as usize)
  }
}

impl Drop for Watched {
  fn drop(&mut self) {
    let mut realms = REALMS.lock().unwrap_or_else(PoisonError::into_inner);
    realms.retain(|realm| realm.runtime.0 as usize != self.0);
  }
}

/// A script may run from now on.
#[inline]
pub(crate) fn wake() {
  if ASLEEP.load(Ordering::Relaxed) {
    rouse();
  }
}

#[cold]
fn rouse() {
  if !ASLEEP.swap(false, Ordering::Relaxed) {
    return;
  }
  let thread = THREAD.get_or_init(|| {
    let watch = thread::Builder::new().name("ferrijs-watchdog".into());
    // Without it the interrupt handler still works, as it did.
    let started = watch.stack_size(64 * 1024).spawn(watch_realms);
    started.map(|started| started.thread().clone()).ok()
  });
  if let Some(thread) = thread {
    thread.unpark();
  }
}

fn watch_realms() {
  let mut idle = 0;
  loop {
    thread::park_timeout(TICK);
    idle = if look() { 0 } else { idle + 1 };
    if idle < IDLE {
      continue;
    }
    ASLEEP.store(true, Ordering::Relaxed);
    // One that began just before this could not know that it had to wake us.
    thread::park_timeout(TICK);
    if ASLEEP.load(Ordering::Relaxed) && !look() {
      while ASLEEP.load(Ordering::Relaxed) {
        thread::park();
      }
    }
    ASLEEP.store(false, Ordering::Relaxed);
    idle = 0;
  }
}

/// Look at every realm once. Answers whether one is at work.
#[allow(unsafe_code)]
fn look() -> bool {
  let mut realms = REALMS.lock().unwrap_or_else(PoisonError::into_inner);
  let mut is_busy = false;
  for realm in &mut *realms {
    let Some(turn) = realm.state.inside() else { continue };
    is_busy = true;
    if turn != realm.turn {
      (realm.turn, realm.since, realm.late) = (turn, Instant::now(), 0);
      continue;
    }
    if !realm.state.is_late(realm.since.elapsed()) {
      continue;
    }
    realm.late += 1;
    // The interrupt handler had its chance: twice, so that it was a whole tick.
    if realm.late == 2 && realm.state.inside() == Some(turn) {
      realm.state.timed_out.store(true, Ordering::Relaxed);
      // SAFETY: the runtime is alive while it is in the list, which is locked. This
      // stores two numbers, which the realm's thread only compares with; whether it
      // sees the old or the new one at any moment makes no difference.
      unsafe { qjs::JS_SetMaxStackSize(realm.runtime.0, 1) };
    }
  }
  is_busy
}
