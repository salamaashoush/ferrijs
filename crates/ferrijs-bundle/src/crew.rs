//! The threads that share the work of one compile.
//!
//! A graph is found wave by wave, and most waves are done in less time than it takes to
//! start a thread for each core. So these stay for the next one, and only as many come as
//! there is work left for: whoever takes an item calls in one more while others wait.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::Scope;

/// How much text takes longer to compile than to share: about 0.1 ms.
const WORTH_SHARING: u64 = 32 * 1024;

/// Whatever threads are at work on.
trait Work: Send + Sync {
  /// Take items until none is left, calling `more` while there are others.
  fn help(&self, more: &dyn Fn());
}

pub(crate) struct Crew<'scope, 'env> {
  scope: &'scope Scope<'scope, 'env>,
  office: Arc<Office<'scope>>,
}

struct Office<'scope> {
  state: Mutex<State<'scope>>,
  called: Condvar,
  most: usize,
}

#[derive(Default)]
struct State<'scope> {
  work: Option<Arc<dyn Work + 'scope>>,
  /// How much work there has been, to tell what is new from what one has helped with.
  round: usize,
  threads: usize,
  idle: usize,
  is_closed: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
  mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<'scope> Office<'scope> {
  fn call<'env>(self: &Arc<Self>, scope: &'scope Scope<'scope, 'env>) {
    let mut state = lock(&self.state);
    if state.idle > 0 {
      drop(state);
      self.called.notify_one();
    } else if state.threads < self.most {
      state.threads += 1;
      drop(state);
      let office = Arc::clone(self);
      let hired = std::thread::Builder::new().spawn_scoped(scope, move || office.attend(scope));
      if hired.is_err() {
        lock(&self.state).threads -= 1;
      }
    }
  }

  /// What each thread does until the compile is over.
  fn attend<'env>(self: Arc<Self>, scope: &'scope Scope<'scope, 'env>) {
    let mut seen = 0;
    let mut state = lock(&self.state);
    while !state.is_closed {
      if state.round != seen
        && let Some(work) = state.work.clone()
      {
        seen = state.round;
        drop(state);
        work.help(&|| self.call(scope));
        drop(work);
        state = lock(&self.state);
        continue;
      }
      state.idle += 1;
      state = self.called.wait(state).unwrap_or_else(PoisonError::into_inner);
      state.idle -= 1;
    }
  }
}

impl Drop for Crew<'_, '_> {
  fn drop(&mut self) {
    lock(&self.office.state).is_closed = true;
    self.office.called.notify_all();
  }
}

struct Batch<T, R, S, New, Do> {
  items: Vec<Mutex<Option<T>>>,
  next: AtomicUsize,
  done: Mutex<Vec<(usize, Option<R>)>>,
  finished: Condvar,
  new_state: New,
  work: Do,
  state: std::marker::PhantomData<fn() -> S>,
}

impl<T, R, S, New, Do> Work for Batch<T, R, S, New, Do>
where
  T: Send,
  R: Send,
  New: Fn() -> S + Send + Sync,
  Do: Fn(&mut S, T) -> R + Send + Sync,
{
  fn help(&self, more: &dyn Fn()) {
    let mut state = None;
    let mut own = Vec::new();
    loop {
      let index = self.next.fetch_add(1, Ordering::Relaxed);
      let Some(place) = self.items.get(index) else {
        break;
      };
      if own.is_empty() && index + 1 < self.items.len() {
        more();
      }
      let item = lock(place).take();
      let answer = catch_unwind(AssertUnwindSafe(|| {
        item.map(|item| (self.work)(state.get_or_insert_with(&self.new_state), item))
      }));
      if answer.is_err() {
        state = None;
      }
      own.push((index, answer.ok().flatten()));
    }
    // What the state is made of may borrow from what the caller drops next.
    drop(state);
    if !own.is_empty() {
      lock(&self.done).append(&mut own);
      self.finished.notify_all();
    }
  }
}

impl<'scope, 'env> Crew<'scope, 'env> {
  pub(crate) fn new(scope: &'scope Scope<'scope, 'env>) -> Self {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let office = Office {
      state: Mutex::default(),
      called: Condvar::new(),
      most: cores - 1,
    };
    Self {
      scope,
      office: Arc::new(office),
    }
  }

  /// What `work` makes of each item, in their order. `None` stands for one it panicked over.
  /// Each thread that helps has a state of its own. `size` is that of the texts to work on:
  /// a few small ones are done before anyone else is here.
  pub(crate) fn map<T, R, S>(
    &self,
    items: Vec<T>,
    size: u64,
    new_state: impl Fn() -> S + Send + Sync + 'scope,
    work: impl Fn(&mut S, T) -> R + Send + Sync + 'scope,
  ) -> Vec<Option<R>>
  where
    T: Send + 'scope,
    R: Send + 'scope,
    S: 'scope,
  {
    let count = items.len();
    let batch = Arc::new(Batch {
      items: items.into_iter().map(|item| Mutex::new(Some(item))).collect(),
      next: AtomicUsize::new(0),
      done: Mutex::new(Vec::with_capacity(count)),
      finished: Condvar::new(),
      new_state,
      work,
      state: std::marker::PhantomData,
    });
    let is_shared = count > 1 && size >= WORTH_SHARING;
    if is_shared {
      let mut state = lock(&self.office.state);
      state.work = Some(Arc::clone(&batch) as Arc<dyn Work + 'scope>);
      state.round += 1;
    }
    batch.help(&|| {
      if is_shared {
        self.office.call(self.scope);
      }
    });
    let mut done = lock(&batch.done);
    while done.len() < count {
      done = batch.finished.wait(done).unwrap_or_else(PoisonError::into_inner);
    }
    let mut done = std::mem::take(&mut *done);
    lock(&self.office.state).work = None;
    done.sort_unstable_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, answer)| answer).collect()
  }
}

#[cfg(test)]
mod tests {
  use super::Crew;

  #[test]
  fn answers_are_in_order_and_a_panic_is_only_its_own_item() {
    let offset = 1;
    std::thread::scope(|scope| {
      let crew = Crew::new(scope);
      for count in [0, 1, 2, 7, 500] {
        let answers = crew.map(
          (0..count).collect(),
          super::WORTH_SHARING,
          || 0,
          |calls, item: usize| {
            *calls += 1;
            assert!(item != 5, "the sixth");
            (item + offset, *calls > 0)
          },
        );
        let expected: Vec<_> = (0..count)
          .map(|item| (item != 5).then_some((item + offset, true)))
          .collect();
        assert_eq!(answers, expected);
      }
    });
  }
}
