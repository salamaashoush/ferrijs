//! A queue of test groups that workers take from.
//!
//! A group is the tests one worker runs in order: a file, a serial or ordered scope, a share
//! of the tests around one `beforeAll`, or a single test ([`crate::scope::SuiteScope::grouping`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::model::TestCase;
use crate::scope::SuiteScope;

/// A single test assigned to a worker.
#[derive(Clone)]
pub struct TestAssignment {
  /// The case exactly as it was first scheduled.
  pub test: TestCase,
  pub attempt: u32,
  /// What the test is declared in: its hooks, and its serial group.
  pub scope: Arc<SuiteScope>,
}

/// Tests one worker runs, in order.
#[derive(Clone, Default)]
pub struct TestGroup {
  pub assignments: Vec<TestAssignment>,
}

impl From<TestAssignment> for TestGroup {
  fn from(assignment: TestAssignment) -> Self {
    Self {
      assignments: vec![assignment],
    }
  }
}

impl TestGroup {
  /// The tests of the group, in order.
  pub fn tests(&self) -> impl Iterator<Item = &TestCase> {
    self.assignments.iter().map(|assignment| &assignment.test)
  }

  /// Every lock the group's tests declared: all of it holds them, as it runs on one worker
  /// from first test to last.
  pub(crate) fn lock_names(&self) -> impl Iterator<Item = &str> {
    self.tests().flat_map(|test| crate::locks::names(&test.annotations))
  }

  /// The options, among `keys`, that its tests need a worker of their own for.
  pub(crate) fn worker_options(&self, keys: &[&str]) -> Option<serde_json::Value> {
    if keys.is_empty() {
      return None;
    }
    self.tests().find_map(|test| test.worker_options(keys))
  }

  pub(crate) fn repeat_each_index(&self) -> u32 {
    self.tests().next().map_or(0, |test| test.id.repeat_each_index)
  }
}

/// Work waiting for a worker, in the order it is to run. Every worker comes here after each
/// test, so taking from it is without a lock that they would all wait for.
#[derive(Clone)]
pub struct WorkQueue(Arc<QueuedWork>);

struct QueuedWork {
  items: concurrent_queue::ConcurrentQueue<TestGroup>,
}

impl Default for WorkQueue {
  fn default() -> Self {
    Self(Arc::new(QueuedWork {
      items: concurrent_queue::ConcurrentQueue::unbounded(),
    }))
  }
}

impl WorkQueue {
  /// Does nothing once it is closed.
  fn add(&self, group: TestGroup) {
    let _ = self.0.items.push(group);
  }

  fn take(&self) -> Option<TestGroup> {
    self.0.items.pop().ok()
  }

  #[must_use]
  pub fn len(&self) -> usize {
    self.0.items.len()
  }

  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.0.items.is_empty()
  }
}

/// `maxFailures`: how many failures stop a run, over all of its projects.
#[derive(Debug, Default)]
pub struct FailureLimit {
  /// 0 for none.
  most: usize,
  count: AtomicUsize,
}

impl FailureLimit {
  #[must_use]
  pub fn new(most: usize) -> Arc<Self> {
    Arc::new(Self {
      most,
      count: AtomicUsize::new(0),
    })
  }

  #[must_use]
  pub fn is_reached(&self) -> bool {
    self.most > 0 && self.count.load(Ordering::SeqCst) >= self.most
  }

  fn count(&self) {
    let failures = 1 + self.count.fetch_add(1, Ordering::SeqCst);
    if failures == self.most {
      tracing::info!(target: "ferrijs_test_runner::runner", failures, "max failures reached, stopping");
    }
  }
}

/// Queues a project's work.
pub struct Dispatcher {
  queue: WorkQueue,
  /// Workers drop what they take from here on: to close the queue alone would have them run
  /// everything that was in it when `maxFailures` was reached.
  is_stopped: AtomicBool,
  /// Shared by the projects of a run: whichever reaches it, all of them stop.
  failures: Arc<FailureLimit>,
}

impl Dispatcher {
  #[must_use]
  pub fn new(max_failures: usize) -> Self {
    Self::within(FailureLimit::new(max_failures))
  }

  /// One that stops with others that have the same limit.
  #[must_use]
  pub fn within(failures: Arc<FailureLimit>) -> Self {
    Self {
      queue: WorkQueue::default(),
      is_stopped: AtomicBool::new(false),
      failures,
    }
  }

  /// A test has failed for good. The worker it failed on says so before it takes another:
  /// whoever reads the results may be behind.
  pub(crate) fn failed(&self) {
    self.failures.count();
  }

  /// Queue `group` after what is queued already.
  pub fn enqueue(&self, group: TestGroup) {
    self.queue.add(group);
  }

  /// The queue, for a worker to take from.
  #[must_use]
  pub fn queue(&self) -> WorkQueue {
    self.queue.clone()
  }

  /// Signal no more work will be enqueued.
  pub fn close(&self) {
    self.queue.0.items.close();
  }

  /// Have workers drop what is queued instead of running it.
  pub fn stop(&self) {
    self.is_stopped.store(true, Ordering::SeqCst);
    self.close();
  }

  /// Whether a worker is to run nothing more.
  #[must_use]
  pub fn is_stopped(&self) -> bool {
    self.is_stopped.load(Ordering::SeqCst) || self.failures.is_reached()
  }
}

/// The run's `workers` slots, shared by every project running at once.
/// A worker holds its slot while its project has work queued, so a slot
/// changes project (and browser) only when one runs dry; a launch per
/// handoff is what keeps a slot from moving test by test. A freed slot
/// goes to the waiting project with the longest critical path left
/// ([`WorkerRoster::priority`]), and waits for a project still starting
/// that outranks every waiter, so a dependency chain or a project held to
/// one worker starts first rather than running alone at the end. A slot's
/// index is the `parallelIndex` of the worker holding it, unique among
/// the workers running together.
pub(crate) struct RunSlots {
  state: std::sync::Mutex<SlotState>,
}

struct SlotState {
  free: std::collections::BTreeSet<u32>,
  waiters: Vec<Waiter>,
  /// Projects launched that have not queued their tests yet.
  starting: Vec<Arc<WorkerRoster>>,
  asked: u64,
}

struct Waiter {
  roster: Arc<WorkerRoster>,
  asked: u64,
  grant: tokio::sync::oneshot::Sender<SlotLease>,
}

/// A held slot, given back when dropped.
pub(crate) struct SlotLease {
  slots: Option<Arc<RunSlots>>,
  index: u32,
  /// Tracks this slot's claim on the roster's head item until the worker
  /// actually pops its first item (or drops the lease).
  pending_grant: Option<Arc<PendingGrant>>,
}

/// Counts a granted slot against its roster's queue head until the worker
/// dequeues its first item. Without this, granting multiple free slots in
/// one `assign()` loop sees the same unpopped head item for every waiter of
/// a project and hands the entire slot budget to one project at a time.
pub(crate) struct PendingGrant {
  roster: Arc<WorkerRoster>,
  active: std::sync::atomic::AtomicBool,
}

impl PendingGrant {
  fn is_active(&self) -> bool {
    self.active.load(Ordering::SeqCst)
  }

  fn resolve_under_lock(&self, state: &mut RosterState) {
    if self.active.swap(false, std::sync::atomic::Ordering::SeqCst) {
      state.pending_grants = state.pending_grants.saturating_sub(1);
    }
  }
}

impl Drop for PendingGrant {
  fn drop(&mut self) {
    if self.active.swap(false, std::sync::atomic::Ordering::SeqCst) {
      let mut state = self.roster.lock();
      state.pending_grants = state.pending_grants.saturating_sub(1);
    }
  }
}

impl RunSlots {
  pub(crate) fn new(count: u32) -> Arc<Self> {
    Arc::new(Self {
      state: std::sync::Mutex::new(SlotState {
        free: (0..count).collect(),
        waiters: Vec::new(),
        starting: Vec::new(),
        asked: 0,
      }),
    })
  }

  /// A project about to start: until [`Self::started`], a slot it would
  /// outrank every waiter for is kept for it.
  pub(crate) fn starting(&self, roster: &Arc<WorkerRoster>) {
    self.lock().starting.push(Arc::clone(roster));
  }

  /// The project has queued its tests, or is not going to.
  pub(crate) fn started(self: &Arc<Self>, roster: &Arc<WorkerRoster>) {
    self.lock().starting.retain(|held| !Arc::ptr_eq(held, roster));
    self.assign();
  }

  /// Wait for a slot for one of `roster`'s workers.
  pub(crate) async fn take(self: &Arc<Self>, roster: &Arc<WorkerRoster>) -> SlotLease {
    loop {
      let (grant, granted) = tokio::sync::oneshot::channel();
      {
        let mut state = self.lock();
        state.asked += 1;
        let asked = state.asked;
        state.waiters.push(Waiter {
          roster: Arc::clone(roster),
          asked,
          grant,
        });
      }
      self.assign();
      // `assign` takes a waiter off the queue only to grant it a slot, so
      // a dropped grant would mean that changed; asking again keeps the
      // worker waiting rather than lost.
      if let Ok(lease) = granted.await {
        return lease;
      }
    }
  }

  /// As many as are free now and nobody waits for, `most` at the most.
  pub(crate) fn take_free(self: &Arc<Self>, most: usize) -> Vec<SlotLease> {
    let mut state = self.lock();
    let mut held = Vec::new();
    while held.len() < most
      && state.waiters.is_empty()
      && let Some(index) = state.free.pop_first()
    {
      held.push(SlotLease {
        slots: Some(Arc::clone(self)),
        index,
        pending_grant: None,
      });
    }
    held
  }

  /// Hand free slots to the waiters with the longest critical path, ties
  /// to whoever asked first.
  fn assign(self: &Arc<Self>) {
    loop {
      let mut state = self.lock();
      if state.free.is_empty() {
        return;
      }
      let Some((position, priority)) = state
        .waiters
        .iter()
        .enumerate()
        .map(|(position, waiter)| (position, waiter.roster.priority(), waiter.asked))
        .max_by(|a, b| a.1.cmp(&b.1).then(b.2.cmp(&a.2)))
        .map(|(position, priority, _)| (position, priority))
      else {
        return;
      };
      if state.starting.iter().any(|roster| roster.priority() > priority) {
        return;
      }
      let Some(index) = state.free.pop_first() else {
        return;
      };
      let waiter = state.waiters.remove(position);
      let pending_grant = waiter.roster.grant_pending();
      drop(state);
      let lease = SlotLease {
        slots: Some(Arc::clone(self)),
        index,
        pending_grant: Some(pending_grant),
      };
      // A waiter that stopped waiting leaves the slot free for the next.
      if let Err(mut unclaimed) = waiter.grant.send(lease) {
        unclaimed.slots = None;
        unclaimed.pending_grant = None;
        self.lock().free.insert(unclaimed.index);
      }
    }
  }

  fn release(self: &Arc<Self>, index: u32) {
    self.lock().free.insert(index);
    self.assign();
  }

  fn lock(&self) -> std::sync::MutexGuard<'_, SlotState> {
    self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
  }
}

impl SlotLease {
  pub(crate) fn index(&self) -> u32 {
    self.index
  }

  pub(crate) fn pending_grant(&self) -> Option<Arc<PendingGrant>> {
    self.pending_grant.as_ref().map(Arc::clone)
  }
}

impl Drop for SlotLease {
  fn drop(&mut self) {
    self.pending_grant = None;
    if let Some(slots) = self.slots.take() {
      slots.release(self.index);
    }
  }
}

/// A project's live workers and the expected length of the work queued
/// for them. A worker leaves when the project's queue is empty, giving
/// its slot to another project's waiting worker, and work queued
/// afterwards (a retry) enlists new ones. Leaving, enlisting and queueing
/// all happen under one lock, so no item is queued in the moment between
/// a worker finding the queue empty and leaving it, and the estimates
/// stay in step with the queue.
pub struct WorkerRoster {
  /// One that has to wait tries again before it sleeps, which the system's own lock does
  /// not.
  state: parking_lot::Mutex<RosterState>,
  /// How many of `queued` workers have taken.
  taken: AtomicUsize,
  /// `live` has come up to `cap`: nobody can be enlisted, which is asked after each result.
  is_full: std::sync::atomic::AtomicBool,
  /// `live` is none, which is asked after each result too.
  has_left: AtomicBool,
  /// Slots in the run: a project allowed fewer runs its queue partly in
  /// series.
  run_slots: usize,
  /// Milliseconds of work that cannot start before this project ends:
  /// the longest chain of projects that depend on it.
  after: u64,
  emptied: tokio::sync::Notify,
  /// Nobody is owed a retry any more.
  settled: tokio::sync::Notify,
}

struct RosterState {
  live: usize,
  cap: usize,
  /// Slots granted to waiters of this roster that have not yet popped their
  /// first item from `queued`.
  pending_grants: usize,
  /// Expected milliseconds of each item there was, in queue order. The first
  /// [`WorkerRoster::taken`] of them are gone.
  queued: Vec<u64>,
  /// Tests reported for another try that the runner has yet to deal with.
  owed: usize,
}

/// One worker's place on the roster, given up when dropped unless the
/// worker already left through [`RosterPlace::next_or_leave`].
pub struct RosterPlace {
  roster: Arc<WorkerRoster>,
  present: std::sync::atomic::AtomicBool,
  pending_grant: std::sync::OnceLock<Arc<PendingGrant>>,
}

impl WorkerRoster {
  /// A roster for a project of `cap` workers in a run of `run_slots`.
  #[must_use]
  pub fn new(cap: usize, run_slots: usize) -> Arc<Self> {
    Self::planned(cap, run_slots, 0, Vec::new())
  }

  /// A roster for a project not yet started, ranked meanwhile by the
  /// work it is expected to queue (`planned`, in milliseconds per item)
  /// and by `after`, the work waiting on it.
  pub(crate) fn planned(cap: usize, run_slots: usize, after: u64, mut planned: Vec<u64>) -> Arc<Self> {
    planned.sort_unstable_by(|a, b| b.cmp(a));
    Arc::new(Self {
      is_full: std::sync::atomic::AtomicBool::new(false),
      has_left: AtomicBool::new(true),
      state: parking_lot::Mutex::new(RosterState {
        live: 0,
        cap: cap.max(1),
        pending_grants: 0,
        queued: planned,
        owed: 0,
      }),
      taken: AtomicUsize::new(0),
      run_slots: run_slots.max(1),
      after,
      emptied: tokio::sync::Notify::new(),
      settled: tokio::sync::Notify::new(),
    })
  }

  fn grant_pending(self: &Arc<Self>) -> Arc<PendingGrant> {
    self.lock().pending_grants += 1;
    Arc::new(PendingGrant {
      roster: Arc::clone(self),
      active: std::sync::atomic::AtomicBool::new(true),
    })
  }

  /// The project's queue is about to be filled for real, for `cap`
  /// workers: what was planned no longer stands in for it.
  pub(crate) fn begin(&self, cap: usize) {
    let mut state = self.lock();
    state.cap = cap.max(1);
    state.queued.clear();
    self.taken.store(0, Ordering::SeqCst);
    self.note(&state);
  }

  /// Queue an item expected to take `estimate` milliseconds; `send` puts
  /// it on the dispatcher's queue.
  pub(crate) fn enqueue(&self, estimate: u64, send: impl FnOnce()) {
    let mut state = self.lock();
    state.queued.push(estimate);
    send();
  }

  /// The runner has queued a test that is to be tried again, or put it off.
  pub(crate) fn retry_settled(&self) {
    let mut state = self.lock();
    state.owed = state.owed.saturating_sub(1);
    if state.owed == 0 {
      self.settled.notify_waiters();
    }
  }

  /// How long the run has to go at the least once this project's next
  /// item starts: the item, the rest of the queue where the project is
  /// held to fewer workers than the run has (that part runs in series),
  /// and the projects waiting on it.
  pub(crate) fn priority(&self) -> u64 {
    let state = self.lock();
    let offset = state.pending_grants;
    let queued = state
      .queued
      .get(self.taken.load(Ordering::SeqCst)..)
      .unwrap_or_default();
    let Some(&head) = queued.get(offset) else {
      return if offset == 0 { self.after } else { 0 };
    };
    let mut path = head.saturating_add(self.after);
    if state.cap < self.run_slots {
      let rest: u64 = queued.iter().skip(offset + 1).sum();
      path = path.saturating_add(rest / state.cap as u64);
    }
    path
  }

  /// A place for one worker, whatever the queue holds: a worker driven
  /// by hand rather than by the runner.
  #[must_use]
  pub fn join(self: &Arc<Self>) -> RosterPlace {
    let mut state = self.lock();
    state.live += 1;
    self.note(&state);
    drop(state);
    RosterPlace {
      roster: Arc::clone(self),
      present: std::sync::atomic::AtomicBool::new(true),
      pending_grant: std::sync::OnceLock::new(),
    }
  }

  /// Places for as many new workers as the queued work can use, within
  /// the project's cap. Every live worker is busy (an idle one leaves),
  /// so each queued item past them wants a worker of its own.
  pub(crate) fn enlist(self: &Arc<Self>, queue: &WorkQueue) -> Vec<RosterPlace> {
    // A worker leaves only where it found the queue empty, so whatever is queued now was
    // queued after that, by whoever asks: it sees that there is a place.
    if queue.is_empty() || self.is_full.load(std::sync::atomic::Ordering::Acquire) {
      return Vec::new();
    }
    let mut state = self.lock();
    let wanted = state.cap.saturating_sub(state.live).min(queue.len());
    state.live += wanted;
    self.note(&state);
    drop(state);
    (0..wanted)
      .map(|_| RosterPlace {
        roster: Arc::clone(self),
        present: std::sync::atomic::AtomicBool::new(true),
        pending_grant: std::sync::OnceLock::new(),
      })
      .collect()
  }

  /// Whether no worker is left.
  pub(crate) fn is_empty(&self) -> bool {
    self.has_left.load(Ordering::SeqCst)
  }

  /// Resolve once no worker is left.
  pub(crate) async fn emptied(&self) {
    loop {
      let emptied = self.emptied.notified();
      if self.is_empty() {
        return;
      }
      emptied.await;
    }
  }

  fn leave(&self, state: &mut RosterState) {
    state.live = state.live.saturating_sub(1);
    self.note(state);
    if state.live == 0 {
      self.emptied.notify_waiters();
    }
  }

  fn note(&self, state: &RosterState) {
    self.has_left.store(state.live == 0, Ordering::SeqCst);
    let is_full = state.live >= state.cap;
    self.is_full.store(is_full, std::sync::atomic::Ordering::Release);
  }

  fn lock(&self) -> parking_lot::MutexGuard<'_, RosterState> {
    self.state.lock()
  }
}

impl RosterPlace {
  pub(crate) fn attach_pending_grant(&self, grant: Option<Arc<PendingGrant>>) {
    if let Some(grant) = grant {
      let _ = self.pending_grant.set(grant);
    }
  }

  /// A test is reported for another try, which is to find this worker's slot still here.
  pub(crate) fn owed_a_retry(&self) {
    self.roster.lock().owed += 1;
  }

  /// Work that is there for this worker without a question to the others.
  pub fn take_now(&self, queue: &WorkQueue) -> Option<TestGroup> {
    if self.pending_grant.get().is_some_and(|grant| grant.is_active()) {
      return None;
    }
    match self.take(queue)? {
      Next::Group(group) => Some(group),
      Next::Left | Next::Owed => None,
    }
  }

  /// The next group, or `None` once the queue is empty and no retry is on its way there, in
  /// which case the worker has left the roster.
  pub async fn next_or_leave(&self, queue: &WorkQueue) -> Option<TestGroup> {
    loop {
      match self.next(queue) {
        Next::Group(group) => return Some(group),
        Next::Left => return None,
        Next::Owed => {},
      }
      let settled = self.roster.settled.notified();
      tokio::pin!(settled);
      // Registered before the state is read again, which may have been settled meanwhile.
      settled.as_mut().enable();
      match self.next(queue) {
        Next::Group(group) => return Some(group),
        Next::Left => return None,
        Next::Owed => settled.await,
      }
    }
  }

  /// One that has left takes nothing, whatever is queued since: the run counts it no more,
  /// and may be over before it is done.
  fn take(&self, queue: &WorkQueue) -> Option<Next> {
    if !self.present.load(Ordering::SeqCst) {
      return None;
    }
    let group = queue.take()?;
    self.roster.taken.fetch_add(1, Ordering::SeqCst);
    Some(Next::Group(group))
  }

  fn next(&self, queue: &WorkQueue) -> Next {
    let grant = self.pending_grant.get().filter(|grant| grant.is_active());
    if grant.is_none()
      && let Some(next) = self.take(queue)
    {
      return next;
    }
    let mut state = self.roster.lock();
    if let Some(grant) = grant {
      grant.resolve_under_lock(&mut state);
    }
    // Again, where nothing can be queued before this worker has left.
    if let Some(next) = self.take(queue) {
      return next;
    }
    if state.owed > 0 {
      return Next::Owed;
    }
    if self.present.swap(false, Ordering::SeqCst) {
      self.roster.leave(&mut state);
    }
    Next::Left
  }
}

enum Next {
  Group(TestGroup),
  Owed,
  Left,
}

impl Drop for RosterPlace {
  fn drop(&mut self) {
    if self.present.swap(false, std::sync::atomic::Ordering::SeqCst) {
      self.roster.leave(&mut self.roster.lock());
    }
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use super::*;
  use crate::model::TestId;

  fn group(name: &str) -> TestGroup {
    TestGroup::from(TestAssignment {
      test: TestCase::new(
        TestId {
          file: "a.spec.ts".into(),
          name: name.into(),
          ..TestId::default()
        },
        |_| async { Ok(()) },
      ),
      attempt: 1,
      scope: Arc::default(),
    })
  }

  #[test]
  fn the_failure_that_max_failures_allows_no_more_of_stops_the_queue() {
    let dispatcher = Dispatcher::new(2);
    dispatcher.failed();
    assert!(!dispatcher.is_stopped());
    dispatcher.failed();
    assert!(dispatcher.is_stopped());
  }

  #[tokio::test]
  async fn a_worker_that_is_owed_a_retry_waits_for_it() {
    let dispatcher = Dispatcher::new(0);
    let queue = dispatcher.queue();
    let roster = WorkerRoster::new(1, 1);
    let place = roster.join();
    place.owed_a_retry();
    let mut next = Box::pin(place.next_or_leave(&queue));
    assert!(futures_util::poll!(&mut next).is_pending());
    roster.enqueue(1, || dispatcher.enqueue(group("again")));
    roster.retry_settled();
    assert!(next.await.is_some());

    place.owed_a_retry();
    let mut next = Box::pin(place.next_or_leave(&queue));
    assert!(futures_util::poll!(&mut next).is_pending());
    roster.retry_settled();
    assert!(next.await.is_none(), "one that is put off is not waited for");
    assert!(roster.is_empty());
  }

  #[tokio::test]
  async fn a_worker_that_has_left_takes_nothing_more() {
    let dispatcher = Dispatcher::new(0);
    let queue = dispatcher.queue();
    let roster = WorkerRoster::new(1, 1);
    let place = roster.join();
    assert!(place.next_or_leave(&queue).await.is_none());
    roster.enqueue(1, || dispatcher.enqueue(group("late")));
    assert!(place.take_now(&queue).is_none());
    assert!(place.next_or_leave(&queue).await.is_none());
    let others = roster.enlist(&queue);
    assert_eq!(others.len(), 1);
    assert!(others[0].take_now(&queue).is_some());
  }

  #[tokio::test]
  async fn a_worker_leaves_an_empty_queue_and_later_work_enlists_another() {
    let dispatcher = Dispatcher::new(0);
    let queue = dispatcher.queue();
    let roster = WorkerRoster::new(2, 2);
    dispatcher.enqueue(group("first"));
    let places = roster.enlist(&queue);
    assert_eq!(places.len(), 1, "one queued test wants one worker");
    let place = places.into_iter().next().expect("a place");
    assert!(place.next_or_leave(&queue).await.is_some());
    assert!(
      place.next_or_leave(&queue).await.is_none(),
      "an empty queue sends the worker away"
    );
    tokio::time::timeout(Duration::from_millis(50), roster.emptied())
      .await
      .expect("the roster empties when its last worker leaves");

    for name in ["retry", "other", "third"] {
      dispatcher.enqueue(group(name));
    }
    assert_eq!(roster.enlist(&queue).len(), 2, "no more workers than the project's cap");
  }

  #[tokio::test]
  async fn a_slot_given_back_goes_to_the_next_waiter_with_its_index() {
    let slots = RunSlots::new(2);
    let roster = WorkerRoster::new(2, 2);
    let first = slots.take(&roster).await;
    let second = slots.take(&roster).await;
    assert_ne!(first.index(), second.index());
    let waiting = tokio::spawn({
      let slots = Arc::clone(&slots);
      async move { slots.take(&roster).await.index() }
    });
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished(), "every slot is held");
    let freed = first.index();
    drop(first);
    assert_eq!(waiting.await.expect("waiter"), freed);
  }

  /// Three slots. A project held to one worker with 60s queued, and one
  /// that 30s of work depends on, outrank a project whose longest test is
  /// 40s: their work cannot be spread over the other slots, so it decides
  /// when the run ends.
  #[test]
  fn the_longest_critical_path_ranks_first() {
    let spread = WorkerRoster::planned(3, 3, 0, vec![40_000, 30_000, 30_000]);
    let serial = WorkerRoster::planned(1, 3, 0, vec![20_000, 20_000, 20_000]);
    let blocking = WorkerRoster::planned(3, 3, 30_000, vec![1_000]);
    assert_eq!(spread.priority(), 40_000);
    assert_eq!(serial.priority(), 60_000);
    assert_eq!(blocking.priority(), 31_000);
    assert!(serial.priority() > blocking.priority() && blocking.priority() < spread.priority());
  }

  #[tokio::test]
  async fn a_freed_slot_goes_to_the_waiter_with_the_longest_path_and_waits_for_a_starting_one() {
    let slots = RunSlots::new(1);
    let short = WorkerRoster::planned(1, 1, 0, vec![1_000]);
    let long = WorkerRoster::planned(1, 1, 0, vec![9_000]);
    let held = slots.take(&short).await;
    let first_asker = tokio::spawn({
      let (slots, short) = (Arc::clone(&slots), Arc::clone(&short));
      async move { slots.take(&short).await }
    });
    tokio::task::yield_now().await;
    let later_but_longer = tokio::spawn({
      let (slots, long) = (Arc::clone(&slots), Arc::clone(&long));
      async move { slots.take(&long).await }
    });
    tokio::task::yield_now().await;
    drop(held);
    let lease = later_but_longer.await.expect("the longer path gets the slot");
    assert!(!first_asker.is_finished());

    let launching = WorkerRoster::planned(1, 1, 0, vec![20_000]);
    slots.starting(&launching);
    drop(lease);
    tokio::task::yield_now().await;
    assert!(!first_asker.is_finished(), "kept for the project still starting");
    slots.started(&launching);
    first_asker.await.expect("given out once that project has started");
  }

  #[tokio::test]
  async fn multi_project_slots_distribute_across_long_tails_instead_of_starving() {
    let slots = RunSlots::new(4);
    let project_a = WorkerRoster::planned(4, 4, 0, vec![35_000, 35_000, 1_000, 1_000]);
    let project_b = WorkerRoster::planned(4, 4, 0, vec![34_000, 34_000, 1_000, 1_000]);
    // Hold all 4 slots while both projects queue their waiters, matching
    // concurrent multi-project startup.
    let blocker = WorkerRoster::new(4, 4);
    let held = vec![
      slots.take(&blocker).await,
      slots.take(&blocker).await,
      slots.take(&blocker).await,
      slots.take(&blocker).await,
    ];
    let mut a_tasks = Vec::new();
    let mut b_tasks = Vec::new();
    for _ in 0..4 {
      let (s, r) = (Arc::clone(&slots), Arc::clone(&project_a));
      a_tasks.push(tokio::spawn(async move { s.take(&r).await }));
      let (s, r) = (Arc::clone(&slots), Arc::clone(&project_b));
      b_tasks.push(tokio::spawn(async move { s.take(&r).await }));
    }
    tokio::task::yield_now().await;
    drop(held);
    tokio::task::yield_now().await;

    let a_granted = a_tasks.iter().filter(|t| t.is_finished()).count();
    let b_granted = b_tasks.iter().filter(|t| t.is_finished()).count();
    assert_eq!(
      (a_granted, b_granted),
      (2, 2),
      "each project should get 2 slots for its two 35s/34s tails"
    );
    for t in a_tasks.into_iter().chain(b_tasks) {
      t.abort();
    }
  }
}
