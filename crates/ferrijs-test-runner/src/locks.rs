//! Playwright's test locks: tests that name the same `lock` never run at
//! the same time, across files, workers and projects.
//!
//! Workers and projects all run in this process, so one table of named
//! mutexes covers them. A worker takes the locks of the work it picked up
//! before it starts, in name order so two workers wanting the same pair
//! cannot each hold one, and waiting for a lock is not time the test is
//! charged for.
//!
//! [`EXCLUSIVE_LOCK`] keeps every other test from running. All tests share a barrier that
//! one with this lock has for itself, and it is taken before any named lock, so that the two
//! cannot wait for each other.
//!
//! `cargo nextest` gives every test a process of its own, where neither the barrier nor the
//! table is shared. There the same locks are taken as file locks too, in the same order.

use std::fs::File;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use rustc_hash::FxHashMap;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use crate::model::TestAnnotation;

static TABLE: LazyLock<Mutex<FxHashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Mutex::default);

/// The lock, built into Playwright, of a test that runs while no other does.
pub const EXCLUSIVE_LOCK: &str = "-exclusive-";

static BARRIER: LazyLock<Arc<RwLock<()>>> = LazyLock::new(Arc::default);

static IS_UNDER_NEXTEST: LazyLock<bool> = LazyLock::new(|| std::env::var_os("NEXTEST").is_some_and(|on| on == "1"));

enum Passed {
  With { _guard: OwnedRwLockReadGuard<()> },
  Alone { _guard: OwnedRwLockWriteGuard<()> },
}

/// The locks held for one piece of work; dropping it releases them, the barrier last.
pub struct Held {
  files: Vec<File>,
  _guards: Vec<tokio::sync::OwnedMutexGuard<()>>,
  _barrier: Passed,
}

impl Drop for Held {
  fn drop(&mut self) {
    // Closing a file is not enough: a child process being started holds a
    // copy of it, and the lock with it, until it executes its program.
    for file in &self.files {
      if let Err(error) = file.unlock() {
        tracing::debug!(target: "ferrijs_test_runner::runner", "a test lock stays held: {error}");
      }
    }
  }
}

/// The lock names a test declared, on itself or through its suites.
pub fn names(annotations: &[TestAnnotation]) -> impl Iterator<Item = &str> {
  annotations.iter().filter_map(|a| match a {
    TestAnnotation::Lock(name) => Some(name.as_str()),
    _ => None,
  })
}

/// Those of [`names`], each once.
pub(crate) fn declared(annotations: &[TestAnnotation]) -> Vec<String> {
  let mut declared: Vec<String> = Vec::new();
  for name in names(annotations) {
    if !declared.iter().any(|known| known == name) {
      declared.push(name.to_owned());
    }
  }
  declared
}

/// Take every lock in `names`, waiting for whoever holds one: of this process, and under
/// nextest of any that works under `root`.
pub async fn acquire<'a>(names: impl Iterator<Item = &'a str>, root: &Path) -> Held {
  let mut wanted: Vec<&str> = names.collect();
  wanted.sort_unstable();
  wanted.dedup();
  let mut held = pass(&BARRIER, &wanted).await;
  if *IS_UNDER_NEXTEST {
    match acquire_files(&wanted, root).await {
      Ok(files) => held.files = files,
      Err(error) => {
        tracing::error!(target: "ferrijs_test_runner::runner", "test locks do not reach other processes: {error}");
      },
    }
  }
  held
}

async fn pass(barrier: &Arc<RwLock<()>>, names: &[&str]) -> Held {
  let barrier = Arc::clone(barrier);
  let barrier = if names.contains(&EXCLUSIVE_LOCK) {
    Passed::Alone {
      _guard: barrier.write_owned().await,
    }
  } else {
    Passed::With {
      _guard: barrier.read_owned().await,
    }
  };
  let mut guards = Vec::with_capacity(names.len());
  for name in names.iter().filter(|name| **name != EXCLUSIVE_LOCK) {
    let lock = {
      let mut table = TABLE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
      Arc::clone(table.entry((*name).to_string()).or_default())
    };
    guards.push(lock.lock_owned().await);
  }
  Held {
    files: Vec::new(),
    _guards: guards,
    _barrier: barrier,
  }
}

/// The lock file `name` stands for under `root`, created when missing and
/// never removed: a lock on a deleted file excludes nobody.
pub(crate) fn lock_file(root: &Path, name: &str) -> std::io::Result<File> {
  let dir = root.join(crate::reporter::product().data_dir).join("locks");
  std::fs::create_dir_all(&dir)?;
  File::options()
    .create(true)
    .truncate(false)
    .write(true)
    .open(dir.join(crate::identity::sha1_hex(name.as_bytes())))
}

/// `names` are in order.
async fn acquire_files(names: &[&str], root: &Path) -> std::io::Result<Vec<File>> {
  let is_alone = names.contains(&EXCLUSIVE_LOCK);
  let mut held = Vec::with_capacity(names.len() + 1);
  held.push(wait_for(lock_file(root, EXCLUSIVE_LOCK)?, is_alone).await?);
  for name in names.iter().filter(|name| **name != EXCLUSIVE_LOCK) {
    held.push(wait_for(lock_file(root, name)?, true).await?);
  }
  Ok(held)
}

/// Polled, so that dropping the future gives up the wait; a thread blocked
/// in the lock call could not be cancelled.
async fn wait_for(file: File, is_alone: bool) -> std::io::Result<File> {
  loop {
    let attempt = if is_alone {
      file.try_lock()
    } else {
      file.try_lock_shared()
    };
    match attempt {
      Ok(()) => return Ok(file),
      Err(std::fs::TryLockError::WouldBlock) => tokio::time::sleep(Duration::from_millis(25)).await,
      Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Of a barrier of its own: the others of this process are those of other tests.
  async fn take(barrier: &Arc<RwLock<()>>, names: &[&str]) -> Held {
    pass(barrier, names).await
  }

  #[tokio::test]
  async fn a_shared_name_serializes_and_distinct_names_do_not() {
    let barrier = Arc::default();
    let first = take(&barrier, &["locks-test-a", "locks-test-b"]).await;
    let other = take(&barrier, &["locks-test-c"]).await;
    let mut blocked = Box::pin(take(&barrier, &["locks-test-a", "locks-test-b"]));
    assert!(futures_util::poll!(&mut blocked).is_pending());
    drop(first);
    drop(blocked.await);
    drop(other);
  }

  #[tokio::test]
  async fn the_exclusive_lock_waits_for_all_others_and_they_for_it() {
    let barrier = Arc::default();
    let (one, other) = (take(&barrier, &[]).await, take(&barrier, &["locks-test-d"]).await);
    let mut alone = Box::pin(take(&barrier, &[EXCLUSIVE_LOCK, "locks-test-d"]));
    assert!(futures_util::poll!(&mut alone).is_pending());
    drop(one);
    assert!(futures_util::poll!(&mut alone).is_pending(), "the other still runs");
    let mut late = Box::pin(take(&barrier, &["locks-test-d"]));
    assert!(futures_util::poll!(&mut late).is_pending(), "behind the one that waits");
    drop(other);
    let alone = alone.await;
    assert!(futures_util::poll!(&mut late).is_pending());
    drop(alone);
    drop(late.await);
  }

  #[tokio::test]
  async fn file_locks_hold_off_the_same_name_and_the_exclusive_lock() {
    let root = tempfile::tempdir().expect("tempdir");
    let first = acquire_files(&["db"], root.path()).await.expect("free lock");
    let other = acquire_files(&["mail"], root.path()).await.expect("another name");
    let mut same = Box::pin(acquire_files(&["db"], root.path()));
    let mut alone = Box::pin(acquire_files(&[EXCLUSIVE_LOCK], root.path()));
    assert!(futures_util::poll!(&mut same).is_pending());
    assert!(futures_util::poll!(&mut alone).is_pending());

    drop(first);
    drop(same.await.expect("released"));
    assert!(futures_util::poll!(&mut alone).is_pending(), "`mail` still runs");
    drop(other);
    alone.await.expect("nothing else runs");
  }
}
