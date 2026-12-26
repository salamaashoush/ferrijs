//! Keeping the engine's small-block arenas from being built over and over.
//!
//! quickjs-ng serves blocks up to 512 bytes from 4 KiB arenas, one size class
//! to an arena, and frees an arena the moment its last block goes. Work that
//! needs one block more than the realm has free therefore builds an arena,
//! empties it and frees it each time round: up to 10,000 instructions an
//! `await`, measured. Which class that is depends on everything the realm
//! holds, the host's own bindings included, so nothing chosen in advance can
//! prevent it.
//!
//! The engine gets every arena from its allocator, which can see one come and
//! go. A class that does is given a block that is never freed, in an arena of
//! its own, and that arena then stays.

#![allow(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering::Relaxed};

use rquickjs::allocator::Allocator;
use rquickjs::qjs;

/// `arena_block_sizes` in `quickjs.c`, each including an 8-byte header.
const BLOCK_SIZES: [usize; 31] = [
  16, 24, 32, 40, 48, 56, 64, 72, 80, 88, 96, 104, 112, 120, 128, 144, 160, 176, 192, 208, 224, 240, 256, 288, 320,
  352, 384, 416, 448, 480, 512,
];
const BLOCK_HEADER: usize = 8;

/// The sizes an arena can have: a whole number of blocks in 4 KiB, and its
/// header.
const ARENA_SIZES: std::ops::RangeInclusive<usize> = 3584..=4096;
/// Where an arena's header says which class it is of.
const ARENA_CLASS: usize = 32;

/// How often a class may lose an arena it has only just got.
const TOLERATED: u8 = 3;
/// The most arenas held open: 4 KiB each, for a class and for a realm.
const MOST_OF_A_CLASS: u8 = 8;
const MOST: u32 = 64;
/// How many of the newest arenas are watched. One that is built again and again
/// is always among them.
const NEWEST: usize = 8;

/// What the allocator has seen, for the realm to act on.
#[derive(Default)]
pub(crate) struct Watch {
  lost: [AtomicU8; BLOCK_SIZES.len()],
  held: [AtomicU8; BLOCK_SIZES.len()],
  all_held: AtomicU32,
  opened: AtomicU32,
  pending: AtomicBool,
  /// The block a buffer is leaving the realm with. See [`ferrijs_std::utils::loose`].
  parting: Arc<AtomicPtr<u8>>,
  /// Null until the realm wants arenas held, and for one that does not.
  runtime: AtomicPtr<qjs::JSRuntime>,
}

impl Watch {
  /// Hold arenas for the runtime of `ctx` from now on.
  pub(crate) fn begin(&self, ctx: &rquickjs::Ctx<'_>) {
    // SAFETY: a live context, asked for its runtime.
    let runtime = unsafe { qjs::JS_GetRuntime(ctx.as_raw().as_ptr()) };
    self.runtime.store(runtime, Relaxed);
  }

  /// What moves a buffer out of the realm.
  pub(crate) fn blocks(&self) -> ferrijs_std::utils::loose::Blocks {
    ferrijs_std::utils::loose::Blocks {
      parting: Arc::clone(&self.parting),
      free: crate::alloc::free_block,
    }
  }

  fn lose(&self, class: usize) {
    if self.runtime.load(Relaxed).is_null() {
      return;
    }
    let (Some(lost), Some(held)) = (self.lost.get(class), self.held.get(class)) else {
      return;
    };
    let count = lost.load(Relaxed).saturating_add(1);
    lost.store(count, Relaxed);
    if count >= TOLERATED && held.load(Relaxed) < MOST_OF_A_CLASS && self.all_held.load(Relaxed) < MOST {
      self.pending.store(true, Relaxed);
    }
  }

  /// Hold open an arena of every class that keeps losing one. Called on the
  /// realm's thread, between jobs or from the interrupt handler, where the
  /// engine is in no allocation of its own.
  #[inline]
  pub(crate) fn settle(&self) {
    if self.pending.load(Relaxed) {
      self.hold();
    }
  }

  #[cold]
  fn hold(&self) {
    let runtime = self.runtime.load(Relaxed);
    self.pending.store(false, Relaxed);
    for (class, size) in BLOCK_SIZES.iter().enumerate() {
      if self.lost[class].load(Relaxed) < TOLERATED {
        continue;
      }
      self.lost[class].store(0, Relaxed);
      if self.held[class].load(Relaxed) < MOST_OF_A_CLASS && self.open(runtime, size - BLOCK_HEADER) {
        self.held[class].fetch_add(1, Relaxed);
        self.all_held.fetch_add(1, Relaxed);
      }
    }
  }

  /// Take blocks until one comes out of a new arena, keep that one and give the
  /// rest back. It is not freed again: the engine lets go of every arena as the
  /// runtime ends.
  fn open(&self, runtime: *mut qjs::JSRuntime, size: usize) -> bool {
    // More than the free blocks of any realm at the edge of its arenas.
    const ENOUGH: usize = 1024;
    let before = self.opened.load(Relaxed);
    let mut spare = Vec::new();
    let mut opened = false;
    while spare.len() < ENOUGH {
      // SAFETY: the runtime is alive while it calls its handler or its loop
      // runs, and this is its thread.
      let block = unsafe { qjs::js_malloc_rt(runtime, size as _) };
      if block.is_null() {
        break;
      }
      if self.opened.load(Relaxed) != before {
        opened = true;
        break;
      }
      spare.push(block);
    }
    for block in spare {
      // SAFETY: taken just above, from the same runtime.
      unsafe { qjs::js_free_rt(runtime, block) };
    }
    opened
  }
}

/// `A`, watched for arenas.
pub(crate) struct Watched<A> {
  inner: A,
  newest: [*mut u8; NEWEST],
  next: usize,
  watch: Arc<Watch>,
}

// SAFETY: the pointers are only compared, or read by the allocator they came
// from, which goes where the runtime goes.
unsafe impl<A: Send> Send for Watched<A> {}

impl<A> Watched<A> {
  pub(crate) fn new(inner: A) -> (Self, Arc<Watch>) {
    let watch = Arc::new(Watch::default());
    let watched = Self {
      inner,
      newest: [std::ptr::null_mut(); NEWEST],
      next: 0,
      watch: Arc::clone(&watch),
    };
    (watched, watch)
  }
}

// SAFETY: every method answers what `inner` does, whose contract is the same.
unsafe impl<A: Allocator> Allocator for Watched<A> {
  #[inline]
  fn alloc(&mut self, size: usize) -> *mut u8 {
    if !ARENA_SIZES.contains(&size) {
      return self.inner.alloc(size);
    }
    let block = self.inner.alloc(size);
    if block.is_null() {
      return block;
    }
    // SAFETY: within the block. It is so that there is something to read where
    // one of this size turns out to be no arena.
    unsafe { block.add(ARENA_CLASS).write(0) };
    self.newest[self.next] = block;
    self.next = (self.next + 1) % NEWEST;
    self.watch.opened.fetch_add(1, Relaxed);
    block
  }

  #[inline]
  fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
    self.inner.calloc(count, size)
  }

  #[inline]
  unsafe fn dealloc(&mut self, ptr: *mut u8) {
    if ptr == self.watch.parting.load(Relaxed) && !ptr.is_null() {
      self.watch.parting.store(std::ptr::null_mut(), Relaxed);
      return;
    }
    if !ptr.is_null()
      && let Some(place) = self.newest.iter_mut().find(|known| **known == ptr)
    {
      *place = std::ptr::null_mut();
      // SAFETY: at least `ARENA_SIZES` long and written when it was made.
      let class = unsafe { ptr.add(ARENA_CLASS).read() };
      self.watch.lose(class.into());
    }
    // SAFETY: the caller's pointer, from `inner`.
    unsafe { self.inner.dealloc(ptr) }
  }

  #[inline]
  unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
    // An arena is never resized; what was no arena is watched no longer.
    if let Some(place) = self.newest.iter_mut().find(|known| **known == ptr) {
      *place = std::ptr::null_mut();
    }
    // SAFETY: as above.
    unsafe { self.inner.realloc(ptr, new_size) }
  }

  #[inline]
  unsafe fn usable_size(ptr: *mut u8) -> usize {
    // SAFETY: as above.
    unsafe { A::usable_size(ptr) }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use rquickjs::{Context, Runtime};

  /// Whatever a host leaves in the heap, work that comes back to where it
  /// started comes to build no arenas.
  #[test]
  fn work_that_repeats_stops_building_arenas() {
    for kept in (0..120).step_by(7) {
      let (alloc, watch) = Watched::new(crate::alloc::MiAllocator);
      let runtime = Runtime::new_with_alloc(alloc).expect("runtime");
      let context = Context::full(&runtime).expect("context");
      context.with(|ctx| {
        watch.begin(&ctx);
        let host = format!("globalThis.kept = Array.from({{ length: {kept} }}, (_, i) => ({{ i }})); 0");
        ctx.eval::<i32, _>(host).expect("host");
        let round = || {
          ctx
            .eval::<i32, _>(
              "{ const all = []; for (let i = 0; i < 40; i++) all.push({ a: i, b: [i], c: () => i, d: `${i}-text` }); all.length }",
            )
            .expect("round");
          watch.settle();
        };
        (0..200).for_each(|_| round());
        let before = watch.opened.load(Relaxed);
        (0..200).for_each(|_| round());
        let built = watch.opened.load(Relaxed) - before;
        assert!(built == 0, "{built} arenas built over 200 rounds, with {kept} objects kept");
        assert!(watch.all_held.load(Relaxed) <= MOST);
      });
    }
  }

  #[test]
  fn a_heap_that_only_grows_has_next_to_nothing_held() {
    let (alloc, watch) = Watched::new(crate::alloc::MiAllocator);
    let runtime = Runtime::new_with_alloc(alloc).expect("runtime");
    let context = Context::full(&runtime).expect("context");
    context.with(|ctx| {
      watch.begin(&ctx);
      ctx
        .eval::<i32, _>("globalThis.all = Array.from({ length: 20000 }, (_, i) => ({ i })); all.length")
        .expect("grow");
      watch.settle();
      let (opened, held) = (watch.opened.load(Relaxed), watch.all_held.load(Relaxed));
      assert!(opened > 100 && held * 50 < opened, "{held} held of {opened}");
    });
  }
}
