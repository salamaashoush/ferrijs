//! Resource ceilings, and the deadline the interrupt handler reads.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Default per-run wall-clock timeout (5 minutes).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(5);

/// Extra slack past the run deadline before the tokio-level backstop
/// fires. The interrupt handler is the preferred kill (it halts the
/// interpreter cleanly with the run's console output intact), but it
/// only runs while bytecode executes -- a script parked on a native
/// `await` (`await new Promise(() => {})`) never re-enters the
/// interpreter, so the backstop is the only thing that frees the realm.
/// The grace keeps the two mechanisms from racing.
pub const DEFAULT_BACKSTOP_GRACE: Duration = Duration::from_secs(1);

/// Default heap quota (256 MiB).
pub const DEFAULT_MEMORY_LIMIT: usize = 256 * 1024 * 1024;

/// Default JS stack size (1 MiB).
pub const DEFAULT_STACK_SIZE: usize = 1024 * 1024;

/// Default GC trigger threshold (64 MiB). `QuickJS` is reference-counted;
/// the cycle GC otherwise fires adaptively at ~1.5x live size, so an
/// object-churny program pays recurring mark-sweep stalls mid-run.
/// Raising the floor lets a typical short-lived run finish with few or
/// zero cycle-GC passes -- the same lever LLRT exposes
/// (`LLRT_GC_THRESHOLD_MB`, 20 MiB default). The memory limit remains
/// the hard backstop, and acyclic garbage is still freed immediately by
/// refcounting, so this only defers *cycle* collection.
pub const DEFAULT_GC_THRESHOLD: usize = 64 * 1024 * 1024;

/// What one realm may consume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
  /// Heap ceiling in bytes. An allocation past it fails with `out of
  /// memory`, which poisons the realm.
  pub memory: usize,
  /// JS stack ceiling in bytes. Past it a `RangeError` is thrown, which
  /// is recoverable.
  pub stack: usize,
  /// Cycle-GC trigger threshold in bytes. See [`DEFAULT_GC_THRESHOLD`].
  pub gc_threshold: usize,
  /// Wall-clock budget for one run. The interrupt handler force-halts
  /// the interpreter past it; the backstop frees a run parked on a
  /// native await.
  ///
  /// What a run leaves behind (a timer, a listener) runs after it with nothing
  /// armed. Each turn of the realm's loop then has as long as this, so a
  /// callback that never ends is halted too, and poisons the realm.
  ///
  /// `None` arms no budget: a run lasts as long as its body does, and
  /// nothing halts a script that never finishes. For a host whose runs
  /// legitimately wait for minutes or longer (an interactive console);
  /// [`RunOptions::timeout`] still bounds a single run of such a realm,
  /// and [`Deadline::arm`] still force-halts from outside. A budget too
  /// large to add to the current instant counts as `None`.
  pub timeout: Option<Duration>,
  /// Processor time for one run, `None` by default: how long the realm's thread may
  /// work while the run lasts, for this run and any beside it. Unlike
  /// [`timeout`](Self::timeout) it does not end a run because the machine is busy.
  ///
  /// It is looked at where the interpreter looks at the clock, and does not end a run
  /// that waits, nor count what other threads do for it. So it goes with a `timeout`,
  /// which may then be generous. Past it the script is halted at once, without the
  /// [`grace`](RunOptions::grace) it has after a timeout, and the realm is poisoned.
  pub cpu: Option<Duration>,
  /// See [`DEFAULT_BACKSTOP_GRACE`].
  pub backstop_grace: Duration,
  /// Whether a backstop fire poisons the realm. The default is `true`,
  /// which is the safe reading: the run's future was dropped while
  /// parked, so a half-driven promise may still hold VM state.
  ///
  /// A host that keeps one realm per unit of work (a mock file, a spec)
  /// and treats a timeout as that unit's failure rather than the
  /// realm's can set it `false`, and gets a `Timeout` it can serve the
  /// next request through. The caveat is real: a
  /// continuation that later resumes does so outside any run, with the
  /// budget of one turn.
  pub backstop_poisons: bool,
}

impl Default for Limits {
  fn default() -> Self {
    Self {
      memory: DEFAULT_MEMORY_LIMIT,
      stack: DEFAULT_STACK_SIZE,
      gc_threshold: DEFAULT_GC_THRESHOLD,
      timeout: Some(DEFAULT_TIMEOUT),
      cpu: None,
      backstop_grace: DEFAULT_BACKSTOP_GRACE,
      backstop_poisons: true,
    }
  }
}

/// Per-run overrides of the realm's [`Limits`] and console routing.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
  /// This run's budget in place of [`Limits::timeout`], which applies
  /// when this is `None`.
  pub timeout: Option<Duration>,
  /// This run's processor time in place of [`Limits::cpu`].
  pub cpu: Option<Duration>,
  pub memory: Option<usize>,
  pub stack: Option<usize>,
  pub gc_threshold: Option<usize>,
  /// Stream `console.*` entries produced during this run to `sink` instead of
  /// the realm's default capture or sink, restoring the previous routing when
  /// the run finishes.
  pub console_sink: Option<Arc<dyn crate::console::ConsoleSink>>,
  /// End the run once the realm has nothing left to do rather than when the
  /// body has answered, as Node ends a program: timers fire and promises
  /// nobody awaited settle first, within the same budget. An `unref`'d timer
  /// is not waited for. What another run of the realm is doing is, so this is
  /// for a realm with one run at a time. A realm of a
  /// [`VmCluster`](crate::VmCluster), whose engine stays on the cluster's thread,
  /// ignores it.
  pub until_idle: bool,
  /// Stops the run from outside. See [`Cancel`](crate::Cancel).
  pub cancel: Option<crate::Cancel>,
  /// How long the script may take to stop by itself once its time is up or it was
  /// cancelled. If it does, the realm goes on, and so do the other runs in it. If
  /// not, it is halted, which poisons the realm.
  ///
  /// `None` halts it at the deadline. With a [`cancel`](Self::cancel), it is
  /// [`Limits::backstop_grace`].
  pub grace: Option<Duration>,
}

impl RunOptions {
  /// Set [`until_idle`](Self::until_idle).
  #[must_use]
  pub fn until_idle(mut self) -> Self {
    self.until_idle = true;
    self
  }

  /// Route `console.*` entries for this run to `sink`.
  #[must_use]
  pub fn with_console_sink(mut self, sink: Arc<dyn crate::console::ConsoleSink>) -> Self {
    self.console_sink = Some(sink);
    self
  }
}

/// Time a host held the process stopped (a debugger, a pause at a
/// breakpoint), which a deadline must not count. The default counts
/// nothing.
pub trait PauseClock: Send + Sync {
  /// Total parked time so far, including a park still open.
  fn parked_now(&self) -> Duration;

  /// Whether this clock can ever report parked time. A host with no
  /// debugger answers `true` (the default clock does), which lets the
  /// run bracket drop the deadline arithmetic that only exists to give
  /// a stopped process its time back: a virtual call per arm, two per
  /// backstop poll, and a loop around the backstop that can never
  /// iterate twice.
  fn never_parks(&self) -> bool {
    false
  }
}

/// The clock of a host that never parks.
#[derive(Debug, Default, Clone, Copy)]
pub struct NeverParked;

impl PauseClock for NeverParked {
  fn parked_now(&self) -> Duration {
    Duration::ZERO
  }

  fn never_parks(&self) -> bool {
    true
  }
}

/// Currently-applied runtime limits, so a run can skip redundant
/// `AsyncRuntime` setter calls (each takes the runtime's async lock;
/// re-pushing identical values every run is pure overhead on a warm
/// realm running many small scripts).
pub(crate) struct AppliedLimits {
  pub memory: AtomicUsize,
  pub stack: AtomicUsize,
  pub gc: AtomicUsize,
}

impl AppliedLimits {
  pub fn new(limits: &Limits) -> Self {
    Self {
      memory: AtomicUsize::new(limits.memory),
      stack: AtomicUsize::new(limits.stack),
      gc: AtomicUsize::new(limits.gc_threshold),
    }
  }
}

/// A budget of processor time.
struct CpuBudget {
  token: u64,
  limit: Duration,
  /// What [`Cpu::spent`] will be when it is used up. Not known until the realm's thread,
  /// which alone can read its clock, begins on what comes after the arming.
  end: Option<u64>,
}

/// What the realm's thread works, in nanoseconds, kept only while somebody has a budget.
struct Cpu {
  budgets: std::sync::Mutex<Vec<CpuBudget>>,
  /// The least `end`, or [`TimeoutState::DISARMED`].
  earliest: AtomicU64,
  /// One of the budgets has no `end` yet.
  has_new: AtomicBool,
  /// Up to when the loop was left last.
  spent: AtomicU64,
  /// The thread's clock when this time in the loop began to count, or
  /// [`TimeoutState::DISARMED`]. Like `spent`, written by the realm's thread alone.
  since: AtomicU64,
  /// The limit that was passed, in milliseconds and at least 1, or 0.
  passed_ms: AtomicU64,
  /// Tells the runs of [`Self::passed_ms`].
  passed: tokio::sync::Notify,
}

impl Cpu {
  fn new() -> Self {
    Self {
      budgets: std::sync::Mutex::default(),
      earliest: AtomicU64::new(TimeoutState::DISARMED),
      has_new: AtomicBool::new(false),
      spent: AtomicU64::new(0),
      since: AtomicU64::new(TimeoutState::DISARMED),
      passed_ms: AtomicU64::new(0),
      passed: tokio::sync::Notify::new(),
    }
  }

  fn clock() -> u64 {
    let time = ferrijs_std::utils::thread_clock::thread_cpu_time().unwrap_or_default();
    u64::try_from(time.as_nanos()).unwrap_or(u64::MAX)
  }

  fn budgets(&self) -> std::sync::MutexGuard<'_, Vec<CpuBudget>> {
    self.budgets.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
  }

  fn recompute(&self, budgets: &[CpuBudget]) {
    let earliest = budgets.iter().filter_map(|budget| budget.end).min();
    self
      .earliest
      .store(earliest.unwrap_or(TimeoutState::DISARMED), Ordering::Relaxed);
  }

  fn arm(&self, token: u64, limit: Duration) {
    self.budgets().push(CpuBudget {
      token,
      limit,
      end: None,
    });
    self.has_new.store(true, Ordering::Release);
  }

  fn disarm(&self, token: u64) {
    let mut budgets = self.budgets();
    budgets.retain(|budget| budget.token != token);
    self.recompute(&budgets);
  }

  /// On the realm's thread, inside its loop. Starts to count where nothing did.
  fn spent_now(&self) -> u64 {
    let now = Self::clock();
    let since = self.since.load(Ordering::Relaxed);
    if since == TimeoutState::DISARMED {
      self.since.store(now, Ordering::Relaxed);
    }
    let spent = self.spent.load(Ordering::Relaxed);
    spent.saturating_add(now.saturating_sub(since))
  }

  fn enter(&self) {
    if self.earliest.load(Ordering::Relaxed) != TimeoutState::DISARMED {
      self.since.store(Self::clock(), Ordering::Relaxed);
    }
  }

  fn next_turn(&self) {
    if !self.has_new.load(Ordering::Acquire) {
      return;
    }
    let mut budgets = self.budgets();
    self.has_new.store(false, Ordering::Relaxed);
    let spent = self.spent_now();
    for budget in budgets.iter_mut().filter(|budget| budget.end.is_none()) {
      let limit = u64::try_from(budget.limit.as_nanos()).unwrap_or(u64::MAX);
      budget.end = Some(spent.saturating_add(limit).min(TimeoutState::DISARMED - 1));
    }
    self.recompute(&budgets);
  }

  fn leave(&self) {
    if self.since.load(Ordering::Relaxed) != TimeoutState::DISARMED {
      self.spent.store(self.spent_now(), Ordering::Relaxed);
      self.since.store(TimeoutState::DISARMED, Ordering::Relaxed);
    }
  }

  /// From the interrupt handler. The limit that is used up, as [`Self::passed_ms`] has it.
  fn used_up(&self) -> Option<u64> {
    let earliest = self.earliest.load(Ordering::Relaxed);
    if earliest == TimeoutState::DISARMED || self.spent_now() < earliest {
      return None;
    }
    let budgets = self.budgets();
    let passed = budgets.iter().find(|budget| budget.end == Some(earliest));
    let limit = passed.map_or(Duration::ZERO, |budget| budget.limit);
    Some(u64::try_from(limit.as_millis()).unwrap_or(u64::MAX).max(1))
  }
}

/// Deadline state consulted by the realm's single interrupt handler,
/// installed once at creation.
///
/// Runs may overlap: a host dispatching several handlers into one realm
/// has several budgets in flight, and the interrupt must fire at the
/// EARLIEST of them. Each armed budget is a token; the handler reads a
/// cached minimum. Between runs nothing is armed and the minimum rests
/// at [`TimeoutState::DISARMED`], so a late VM entry (a callback
/// arriving after a run finished) is never force-halted by a stale
/// deadline from the previous run.
pub(crate) struct TimeoutState {
  epoch: Instant,
  /// Lock-free single-slot fast path for the common case (one active run
  /// on a clock that never parks). Holds the deadline in ms since `epoch`,
  /// or `DISARMED` when unused.
  fast_ms: AtomicU64,
  /// The earliest armed deadline among mutex-backed budgets (overlapping
  /// runs, host `Deadline`, or pausing clocks); `DISARMED` when empty.
  earliest_ms: AtomicU64,
  /// Every mutex-backed armed budget: `(token, deadline_ms, parked_at_arm_ms)`.
  armed: std::sync::Mutex<Vec<(u64, u64, u64)>>,
  next_token: AtomicU64,
  /// Set by the interrupt handler when it force-halted the interpreter.
  /// Never cleared: the realm is poisoned from then on.
  pub timed_out: AtomicBool,
  /// Set with it. Nothing runs until a host clears it, to clean up.
  stops: AtomicBool,
  /// The watchdog had to end what the handler could not, for good.
  is_cut: AtomicBool,
  /// Runs in progress that have no budget, during which nothing is halted.
  unbounded: AtomicU32,
  /// Goes up each time the realm's loop is entered.
  turn: AtomicU32,
  /// Goes up when the loop is entered and when it is left, so it is odd inside.
  inside: AtomicU32,
  /// The turn the interrupt handler saw last, and when it first saw it.
  seen_turn: AtomicU32,
  seen_at_ms: AtomicU64,
  /// What one turn may take when no run is in progress.
  turn_limit_ms: u64,
  pub cancelled: AtomicBool,
  cpu: Cpu,
  clock: Arc<dyn PauseClock>,
  /// [`PauseClock::never_parks`], read once: it cannot change, and the
  /// interrupt handler consults it on every check.
  never_parks: bool,
}

/// The token an armed budget answers to; disarm with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArmToken(u64);

/// The token of the host's own slot ([`Deadline::arm`]), which a host
/// re-arms and disarms without holding a token.
const HOST_TOKEN: u64 = 0;

/// Sentinel token for the lock-free single-slot fast path.
const FAST_TOKEN: u64 = u64::MAX;

impl TimeoutState {
  pub const DISARMED: u64 = u64::MAX;

  pub fn new(clock: Arc<dyn PauseClock>, turn_limit: Option<Duration>) -> Self {
    Self {
      epoch: Instant::now(),
      fast_ms: AtomicU64::new(Self::DISARMED),
      earliest_ms: AtomicU64::new(Self::DISARMED),
      armed: std::sync::Mutex::new(Vec::new()),
      next_token: AtomicU64::new(1),
      timed_out: AtomicBool::new(false),
      stops: AtomicBool::new(false),
      is_cut: AtomicBool::new(false),
      unbounded: AtomicU32::new(0),
      turn: AtomicU32::new(2),
      inside: AtomicU32::new(0),
      seen_turn: AtomicU32::new(0),
      seen_at_ms: AtomicU64::new(0),
      turn_limit_ms: turn_limit.map_or(Self::DISARMED, |limit| {
        u64::try_from(limit.as_millis()).unwrap_or(Self::DISARMED)
      }),
      cancelled: AtomicBool::new(false),
      cpu: Cpu::new(),
      never_parks: clock.never_parks(),
      clock,
    }
  }

  fn deadline_ms(&self, deadline: Instant) -> u64 {
    // Rounded up, so that no run is told it took less than it may.
    let since = deadline.saturating_duration_since(self.epoch);
    let part = u64::from(since.subsec_nanos().div_ceil(1_000_000));
    let ms = since.as_secs().saturating_mul(1000).saturating_add(part);
    ms.min(Self::DISARMED - 1)
  }

  fn armed(&self) -> std::sync::MutexGuard<'_, Vec<(u64, u64, u64)>> {
    self.armed.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
  }

  fn recompute(&self, armed: &[(u64, u64, u64)]) {
    let earliest = armed.iter().map(|(_, d, _)| *d).min().unwrap_or(Self::DISARMED);
    self.earliest_ms.store(earliest, Ordering::Relaxed);
  }

  /// Arm a budget ending at `deadline`; the returned token disarms it.
  pub fn arm(&self, deadline: Instant) -> ArmToken {
    let ms = self.deadline_ms(deadline);
    if self.never_parks
      && self
        .fast_ms
        .compare_exchange(Self::DISARMED, ms, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
      return ArmToken(FAST_TOKEN);
    }
    let token = self.next_token.fetch_add(1, Ordering::Relaxed);
    let mut armed = self.armed();
    armed.push((token, ms, self.parked_ms()));
    self.recompute(&armed);
    ArmToken(token)
  }

  pub fn disarm(&self, token: ArmToken) {
    if token.0 == FAST_TOKEN {
      self.fast_ms.store(Self::DISARMED, Ordering::Relaxed);
      return;
    }
    let mut armed = self.armed();
    armed.retain(|(t, _, _)| *t != token.0);
    self.recompute(&armed);
  }

  /// Allow what is submitted from here on `limit` of processor time, until the token is
  /// given to [`Self::disarm_cpu`].
  pub fn arm_cpu(&self, limit: Duration) -> ArmToken {
    let token = self.next_token.fetch_add(1, Ordering::Relaxed);
    self.cpu.arm(token, limit);
    ArmToken(token)
  }

  pub fn disarm_cpu(&self, token: ArmToken) {
    self.cpu.disarm(token.0);
  }

  /// Hears that a budget of processor time is used up. What was halted may be a callback
  /// that a run waits for, which then never tells it.
  pub fn cpu_passed(&self) -> tokio::sync::futures::Notified<'_> {
    self.cpu.passed.notified()
  }

  /// The error for a script that this halted, if it was for its processor time.
  pub fn cpu_error(&self) -> Option<crate::ScriptError> {
    let limit_ms = self.cpu.passed_ms.load(Ordering::Acquire);
    (limit_ms != 0).then(|| crate::ScriptError::cpu_time(limit_ms))
  }

  /// Arm (or re-arm) the host's slot.
  pub fn arm_host(&self, deadline: Instant) {
    let mut armed = self.armed();
    armed.retain(|(t, _, _)| *t != HOST_TOKEN);
    armed.push((HOST_TOKEN, self.deadline_ms(deadline), self.parked_ms()));
    self.recompute(&armed);
  }

  pub fn disarm_host(&self) {
    self.disarm(ArmToken(HOST_TOKEN));
  }

  fn parked_ms(&self) -> u64 {
    if self.never_parks {
      return 0;
    }
    u64::try_from(self.clock.parked_now().as_millis()).unwrap_or(u64::MAX)
  }

  /// Whether a run with a budget, or one without, is in progress.
  fn has_run(&self) -> bool {
    self.fast_ms.load(Ordering::Relaxed) != Self::DISARMED
      || self.earliest_ms.load(Ordering::Relaxed) != Self::DISARMED
      || self.unbounded.load(Ordering::Relaxed) != 0
  }

  /// The realm's loop is entered, or starts on another job.
  ///
  /// Whose time the turn takes is settled here. A run that is submitted during a turn
  /// begins with one of its own, so what spins in this one does not get its budget.
  pub fn next_turn(&self) {
    // Written by the loop alone. The lowest bit says whether a run is in progress.
    let turn = self.turn.load(Ordering::Relaxed);
    let next = (turn | 1).wrapping_add(1) | u32::from(self.has_run());
    self.turn.store(next, Ordering::Relaxed);
    self.cpu.next_turn();
  }

  /// The realm's thread enters its loop. Scripts run only inside.
  pub fn enter(&self) {
    self.cpu.enter();
    self.next_turn();
    let inside = self.inside.load(Ordering::Relaxed).wrapping_add(1);
    self.inside.store(inside, Ordering::Relaxed);
  }

  pub fn leave(&self) {
    self.cpu.leave();
    let inside = self.inside.load(Ordering::Relaxed).wrapping_add(1);
    self.inside.store(inside, Ordering::Relaxed);
  }

  /// Which time inside its loop the realm is at, if it is.
  pub fn inside(&self) -> Option<u32> {
    let inside = self.inside.load(Ordering::Relaxed);
    (inside % 2 == 1).then_some(inside)
  }

  /// Whether the interpreter should have stopped, seen from another thread, when it is
  /// inside for `busy` now.
  pub fn is_late(&self, busy: Duration) -> bool {
    if self.expired() {
      return true;
    }
    // A realm that a debugger may hold is left to the interrupt handler.
    let is_left_behind = self.turn.load(Ordering::Relaxed) & 1 == 0;
    is_left_behind && self.never_parks && u64::try_from(busy.as_millis()).unwrap_or(u64::MAX) >= self.turn_limit_ms
  }

  /// A run without a budget begins.
  pub fn begin_unbounded(&self) {
    self.unbounded.fetch_add(1, Ordering::Relaxed);
  }

  pub fn end_unbounded(&self) {
    self.unbounded.fetch_sub(1, Ordering::Relaxed);
  }

  fn halt(&self) {
    self.timed_out.store(true, Ordering::Relaxed);
    self.stops.store(true, Ordering::Relaxed);
  }

  /// The watchdog halts the interpreter in a way that cannot be taken back.
  pub fn cut(&self) {
    self.is_cut.store(true, Ordering::Relaxed);
    self.halt();
  }

  /// Whether nothing runs any more, as opposed to having been halted once.
  pub fn is_stopped(&self) -> bool {
    self.stops.load(Ordering::Relaxed)
  }

  fn resume(&self) -> bool {
    if self.is_cut.load(Ordering::Relaxed) {
      return false;
    }
    self.stops.store(false, Ordering::Relaxed);
    true
  }

  /// Whether the interpreter is to stop where it is.
  ///
  /// What a run leaves behind, such as a timer or an answer that comes late, has no
  /// budget of a run's: each turn of the loop has as long as a run would.
  /// Nothing more runs in a realm that was halted once, unless its host has it clean up.
  pub fn halts(&self) -> bool {
    if self.stops.load(Ordering::Relaxed) || self.expired() {
      self.halt();
      return true;
    }
    if let Some(limit_ms) = self.cpu.used_up() {
      // In this order, since a run that hears of it asks whether anything was halted.
      self.halt();
      self.cpu.passed_ms.store(limit_ms, Ordering::Release);
      self.cpu.passed.notify_waiters();
      return true;
    }
    let turn = self.turn.load(Ordering::Relaxed);
    if turn & 1 == 1 || self.turn_limit_ms == Self::DISARMED {
      return false;
    }
    let elapsed = u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
    let now = elapsed.saturating_sub(self.parked_ms());
    if self.seen_turn.swap(turn, Ordering::Relaxed) != turn {
      self.seen_at_ms.store(now, Ordering::Relaxed);
      return false;
    }
    let halts = now.saturating_sub(self.seen_at_ms.load(Ordering::Relaxed)) >= self.turn_limit_ms;
    if halts {
      self.halt();
    }
    halts
  }

  /// Whether the earliest armed budget has run out. Cheap on the common
  /// path (one atomic load); the parked-time correction only runs when a
  /// deadline looks due.
  pub fn expired(&self) -> bool {
    if self.cancelled.load(Ordering::Relaxed) {
      return true;
    }
    let earliest = self
      .fast_ms
      .load(Ordering::Relaxed)
      .min(self.earliest_ms.load(Ordering::Relaxed));
    if earliest == Self::DISARMED {
      return false;
    }
    let elapsed = u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
    if elapsed < earliest {
      return false;
    }
    if self.never_parks {
      // Nothing can have given the budget time back, so the cached
      // minimum is the whole answer.
      return true;
    }
    // A run held at a debugger is not a run that is running away: give
    // each armed budget back every millisecond spent parked since it
    // was armed, and ask again.
    let parked_now = self.parked_ms();
    let armed = self.armed();
    armed.iter().any(|(_, deadline, parked_at_arm)| {
      let parked = parked_now.saturating_sub(*parked_at_arm);
      elapsed >= deadline.saturating_add(parked)
    })
  }

  pub fn clock(&self) -> &Arc<dyn PauseClock> {
    &self.clock
  }
}

/// Cloneable handle to a realm's interrupt deadline, for a host that
/// arms a budget of its own around work it drives through
/// [`crate::Runtime::with`] (a test runner extending a per-test budget).
/// One slot: arming again replaces the previous host budget.
#[derive(Clone)]
pub struct Deadline(pub(crate) Arc<TimeoutState>);

impl Deadline {
  /// Arm the host slot `timeout` from now.
  pub fn arm(&self, timeout: Duration) {
    self.0.arm_host(Instant::now() + timeout);
  }

  /// Clear the host slot.
  pub fn disarm(&self) {
    self.0.disarm_host();
  }

  /// Whether the interrupt handler force-halted the interpreter.
  ///
  /// A force-halt stops the VM wherever it happened to be -- mid-await,
  /// mid-property-write -- so the realm is not trustworthy afterwards
  /// even though its state still LOOKS intact. A plain JS throw is not
  /// a force-halt and leaves the realm usable.
  #[must_use]
  pub fn force_halted(&self) -> bool {
    self.0.timed_out.load(Ordering::Relaxed)
  }

  /// Let a halted realm run again, for a host to have it clean up what it holds, such as the
  /// fixtures of a test. Give that a limit of its own first, or the one that has passed
  /// halts it again. Call it on the realm's loop, where what was halted has let go: before
  /// that, it would go on.
  ///
  /// The realm stays one that was [halted](Self::force_halted), and is fit for nothing else.
  /// Answers whether it runs again, which it does not where the engine was stuck in a call
  /// of its own.
  pub fn resume(&self) -> bool {
    self.0.resume()
  }
}

/// The error [`run_within`] answers when `limit` elapses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timedout;

/// Drive `fut` for at most `limit` of un-parked time.
///
/// # Errors
///
/// [`Timedout`] when `limit` elapses without the future finishing, not
/// counting time the [`PauseClock`] reports as parked.
pub async fn run_within<F: std::future::Future>(
  clock: &Arc<dyn PauseClock>,
  limit: Duration,
  fut: F,
) -> Result<F::Output, Timedout> {
  Budget::start(clock, limit).run(fut).await
}

/// A [`run_within`] budget whose clock starts before the future is
/// handed over, so the timer behind it can be started later without the
/// wait before it going uncounted.
pub(crate) struct Budget<'a> {
  clock: &'a Arc<dyn PauseClock>,
  limit: Duration,
  started: Instant,
  /// The clock counts the whole process, so only what it gains from the
  /// start on belongs to this budget -- otherwise work that runs after a
  /// long stop would inherit that stop's grace and never time out.
  parked_before: Duration,
}

impl<'a> Budget<'a> {
  pub(crate) fn start(clock: &'a Arc<dyn PauseClock>, limit: Duration) -> Self {
    Self::starting_at(clock, limit, Instant::now())
  }

  /// [`Self::start`] from an instant the caller already read.
  pub(crate) fn starting_at(clock: &'a Arc<dyn PauseClock>, limit: Duration, started: Instant) -> Self {
    let never_parks = clock.never_parks();
    Self {
      clock,
      limit,
      started,
      parked_before: if never_parks {
        Duration::ZERO
      } else {
        clock.parked_now()
      },
    }
  }

  /// Drive `fut`, starting the timer only once `parked` is raised.
  ///
  /// A future that finishes without parking is never timed: the budget
  /// exists for a run stuck on an await outside the VM, which only a
  /// parked one can be, and a timer registration per run is a lock on
  /// the runtime's timer wheel that every realm on it shares.
  pub(crate) async fn run_once_parked<F: std::future::Future>(
    self,
    parked: &crate::vm::Parked,
    fut: F,
  ) -> Result<F::Output, Timedout> {
    let mut fut = std::pin::pin!(fut);
    let quick = std::future::poll_fn(|cx| {
      if let std::task::Poll::Ready(out) = fut.as_mut().poll(cx) {
        return std::task::Poll::Ready(Some(out));
      }
      if parked.poll_parked(cx) {
        std::task::Poll::Ready(None)
      } else {
        std::task::Poll::Pending
      }
    })
    .await;
    match quick {
      Some(out) => Ok(out),
      None => self.run(fut).await,
    }
  }

  /// Wait until it is over.
  pub(crate) async fn run_out(self) {
    let _ = self.run(std::future::pending::<()>()).await;
  }

  pub(crate) async fn run<F: std::future::Future>(self, fut: F) -> Result<F::Output, Timedout> {
    let Self {
      clock,
      limit,
      started,
      parked_before,
    } = self;
    if clock.never_parks() {
      // The deadline cannot move, so there is nothing for the loop below
      // to re-derive: one timer, one select, no clock reads per pass.
      return tokio::time::timeout_at(tokio::time::Instant::from_std(started + limit), fut)
        .await
        .map_err(|_| Timedout);
    }
    run_until(clock, started, limit, parked_before, fut).await
  }
}

async fn run_until<F: std::future::Future>(
  clock: &Arc<dyn PauseClock>,
  started: Instant,
  limit: Duration,
  parked_before: Duration,
  fut: F,
) -> Result<F::Output, Timedout> {
  let deadline_now = || started + limit + clock.parked_now().saturating_sub(parked_before);
  let mut fut = std::pin::pin!(fut);
  loop {
    let deadline = deadline_now();
    tokio::select! {
      out = &mut fut => return Ok(out),
      () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
        // The deadline may have moved while we slept (a park opened
        // and closed); only give up when it is really behind us.
        if Instant::now() >= deadline_now() {
          return Err(Timedout);
        }
      },
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn run_within_lets_a_quick_future_through() {
    let clock: Arc<dyn PauseClock> = Arc::new(NeverParked);
    let out = run_within(&clock, Duration::from_secs(5), async { 7 }).await;
    assert_eq!(out, Ok(7));
  }

  #[tokio::test]
  async fn run_within_times_out_a_parked_future() {
    let clock: Arc<dyn PauseClock> = Arc::new(NeverParked);
    let out = run_within(&clock, Duration::from_millis(20), std::future::pending::<()>()).await;
    assert_eq!(out, Err(Timedout));
  }

  #[test]
  fn disarmed_deadline_never_expires() {
    let state = TimeoutState::new(Arc::new(NeverParked), None);
    assert!(!state.expired());
    let token = state.arm(Instant::now().checked_sub(Duration::from_secs(1)).unwrap());
    assert!(state.expired());
    state.disarm(token);
    assert!(!state.expired());
  }

  #[test]
  fn the_earliest_of_several_budgets_wins_and_survives_the_others_ending() {
    let state = TimeoutState::new(Arc::new(NeverParked), None);
    let far = state.arm(Instant::now() + Duration::from_mins(1));
    let near = state.arm(Instant::now().checked_sub(Duration::from_secs(1)).unwrap());
    assert!(state.expired());
    // The far budget ending does not unarm the near one.
    state.disarm(far);
    assert!(state.expired());
    state.disarm(near);
    assert!(!state.expired());
    // The host slot re-arms in place.
    state.arm_host(Instant::now().checked_sub(Duration::from_secs(1)).unwrap());
    state.arm_host(Instant::now() + Duration::from_mins(1));
    assert!(!state.expired());
    state.disarm_host();
  }
}
