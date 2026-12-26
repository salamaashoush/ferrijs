//! The heap the engine runs on.
//!
//! `QuickJS` is allocation-bound: every object, shape, string and
//! property table is a separate `malloc`, and the interpreter frees and
//! re-allocates constantly because it is reference counted. The
//! platform allocator is the wrong tool for that shape (macOS's in
//! particular takes a lock per size class), so the realm points the
//! engine at mimalloc instead.
//!
//! `rquickjs`'s own [`rquickjs::allocator::RustAllocator`] would route
//! through the Rust global allocator, but it prefixes every block with
//! a size header because Rust's `dealloc` needs the layout back. That
//! is 16 bytes of overhead on allocations whose median size is a few
//! dozen, and it hides the real block size from the engine's own
//! accounting. mimalloc answers `mi_usable_size` for any pointer it
//! owns, so this implementation carries no header at all: the memory
//! limit is enforced against the size the allocator actually reserved.

use std::ffi::c_void;

use rquickjs::allocator::Allocator;

/// The engine's allocator: mimalloc, with no per-block header.
///
/// `QuickJS` requires every block to be aligned for a `u64`; mimalloc
/// guarantees at least 16-byte alignment for any size it serves, so the
/// plain (unaligned) entry points are enough.
#[derive(Debug, Clone, Copy, Default)]
pub struct MiAllocator;

// SAFETY: every method forwards to the matching mimalloc entry point.
// `alloc` / `calloc` answer a null pointer or a block of at least the
// requested size aligned to 16 (mimalloc's guarantee, which covers the
// `u64` alignment the trait demands); `dealloc` and `realloc` are only
// ever called with pointers this allocator produced, which is the
// caller's documented obligation; and `usable_size` is mimalloc's own
// answer for such a pointer.
#[allow(unsafe_code)]
unsafe impl Allocator for MiAllocator {
  fn alloc(&mut self, size: usize) -> *mut u8 {
    unsafe { libmimalloc_sys::mi_malloc(size).cast::<u8>() }
  }

  fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
    unsafe { libmimalloc_sys::mi_calloc(count, size).cast::<u8>() }
  }

  unsafe fn dealloc(&mut self, ptr: *mut u8) {
    unsafe { libmimalloc_sys::mi_free(ptr.cast::<c_void>()) }
  }

  unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
    unsafe { libmimalloc_sys::mi_realloc(ptr.cast::<c_void>(), new_size).cast::<u8>() }
  }

  unsafe fn usable_size(ptr: *mut u8) -> usize {
    unsafe { libmimalloc_sys::mi_usable_size(ptr.cast::<c_void>()) }
  }
}

/// Free a block of either allocator, whose realm may be on another thread or gone.
///
/// # Safety
///
/// It is one that they answered with, and that was not freed.
#[allow(unsafe_code)]
pub(crate) unsafe fn free_block(block: *mut u8) {
  unsafe { libmimalloc_sys::mi_free(block.cast::<c_void>()) }
}

/// A dedicated per-realm mimalloc heap (`mi_heap_t`) for realms pinned to a
/// single OS thread (such as those spawned on [`crate::VmCluster`]).
///
/// Each realm gets its own isolated mimalloc heap with zero cross-realm heap
/// interleaving and fast bulk reclamation via `mi_heap_delete` when the realm
/// tears down.
///
/// # Thread Affinity
///
/// mimalloc requires that `mi_heap_new`, `mi_heap_malloc`, `mi_heap_calloc`,
/// `mi_heap_realloc`, and `mi_heap_delete` all execute on the SAME OS thread
/// (`mi_free` may be called from any thread). [`crate::VmCluster`] guarantees
/// this invariant by constructing, driving, and dropping both the
/// `AsyncRuntime` and its `AsyncContext` exclusively on the realm's pinned
/// shard thread.
pub struct MiRealmAllocator {
  heap: *mut libmimalloc_sys::mi_heap_t,
}

// SAFETY: `rquickjs::AsyncRuntime::new_with_alloc` requires `Allocator + Send`
// because the `AsyncRuntime` handle is `Send`. `MiRealmAllocator` is only
// constructed inside `VmCluster` shard tasks where the `AsyncRuntime`, its
// `AsyncContext`, and its VM loop never leave that pinned OS thread. Callers
// constructing `MiRealmAllocator` directly via [`Self::new_pinned`] must uphold
// the same single-thread ownership invariant.
#[allow(unsafe_code)]
unsafe impl Send for MiRealmAllocator {}

impl std::fmt::Debug for MiRealmAllocator {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("MiRealmAllocator").finish_non_exhaustive()
  }
}

impl MiRealmAllocator {
  /// Create a new mimalloc heap bound to the calling OS thread.
  ///
  /// # Safety
  ///
  /// Every `alloc`, `calloc`, `realloc`, and `Drop` call on this allocator
  /// MUST occur on the same OS thread that called `new_pinned`.
  #[must_use]
  #[allow(unsafe_code)]
  pub unsafe fn new_pinned() -> Self {
    let heap = unsafe { libmimalloc_sys::mi_heap_new() };
    Self { heap }
  }
}

#[allow(unsafe_code)]
impl Drop for MiRealmAllocator {
  fn drop(&mut self) {
    if !self.heap.is_null() {
      // `mi_heap_delete` deletes the heap cleanly without invalidating any
      // block that might still be freed later (safer than `mi_heap_destroy`
      // while still returning empty pages promptly).
      unsafe { libmimalloc_sys::mi_heap_delete(self.heap) };
      self.heap = std::ptr::null_mut();
    }
  }
}

// SAFETY: forwards to the per-heap mimalloc entry points on the owning thread
// (fallback to default `mi_malloc` only if `mi_heap_new` returned null).
// Alignment, usable-size, and dealloc invariants match `MiAllocator`.
#[allow(unsafe_code)]
unsafe impl Allocator for MiRealmAllocator {
  fn alloc(&mut self, size: usize) -> *mut u8 {
    if self.heap.is_null() {
      return unsafe { libmimalloc_sys::mi_malloc(size).cast::<u8>() };
    }
    unsafe { libmimalloc_sys::mi_heap_malloc(self.heap, size).cast::<u8>() }
  }

  fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
    if self.heap.is_null() {
      return unsafe { libmimalloc_sys::mi_calloc(count, size).cast::<u8>() };
    }
    unsafe { libmimalloc_sys::mi_heap_calloc(self.heap, count, size).cast::<u8>() }
  }

  unsafe fn dealloc(&mut self, ptr: *mut u8) {
    unsafe { libmimalloc_sys::mi_free(ptr.cast::<c_void>()) }
  }

  unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
    if self.heap.is_null() {
      return unsafe { libmimalloc_sys::mi_realloc(ptr.cast::<c_void>(), new_size).cast::<u8>() };
    }
    unsafe { libmimalloc_sys::mi_heap_realloc(self.heap, ptr.cast::<c_void>(), new_size).cast::<u8>() }
  }

  unsafe fn usable_size(ptr: *mut u8) -> usize {
    unsafe { libmimalloc_sys::mi_usable_size(ptr.cast::<c_void>()) }
  }
}

/// mimalloc as the process-wide Rust allocator, for a binary that wants
/// the host side of the runtime (every `String`, `Vec` and future the
/// bindings build) on the same heap as the engine.
///
/// A library must never install one of these; `ferrijs-cli` does.
///
/// ```ignore
/// #[global_allocator]
/// static GLOBAL: ferrijs::alloc::MiGlobal = ferrijs::alloc::MiGlobal;
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct MiGlobal;

// SAFETY: `GlobalAlloc`'s contract is that `alloc` answers a block of
// at least `layout.size()` bytes aligned to `layout.align()`, and that
// `dealloc` is called with the layout the block was allocated under.
// The aligned mimalloc entry points take the alignment explicitly and
// `mi_free` accepts any pointer they returned, so the layout's
// alignment is honoured on both sides.
#[allow(unsafe_code)]
unsafe impl std::alloc::GlobalAlloc for MiGlobal {
  unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
    unsafe { libmimalloc_sys::mi_malloc_aligned(layout.size(), layout.align()).cast::<u8>() }
  }

  unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
    unsafe { libmimalloc_sys::mi_zalloc_aligned(layout.size(), layout.align()).cast::<u8>() }
  }

  unsafe fn dealloc(&self, ptr: *mut u8, _layout: std::alloc::Layout) {
    unsafe { libmimalloc_sys::mi_free(ptr.cast::<c_void>()) }
  }

  unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
    unsafe { libmimalloc_sys::mi_realloc_aligned(ptr.cast::<c_void>(), new_size, layout.align()).cast::<u8>() }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn usable_size_covers_the_request() {
    let mut a = MiAllocator;
    for size in [1usize, 8, 33, 512, 4096] {
      let p = a.alloc(size);
      assert!(!p.is_null());
      #[allow(unsafe_code)]
      unsafe {
        assert!(MiAllocator::usable_size(p) >= size);
        assert_eq!(p as usize % 8, 0);
        a.dealloc(p);
      }
    }
  }

  #[test]
  fn calloc_zeroes_and_realloc_keeps_the_prefix() {
    let mut a = MiAllocator;
    let p = a.calloc(16, 4);
    assert!(!p.is_null());
    #[allow(unsafe_code)]
    unsafe {
      assert!(std::slice::from_raw_parts(p, 64).iter().all(|b| *b == 0));
      std::ptr::write_bytes(p, 0xAB, 64);
      let q = a.realloc(p, 256);
      assert!(!q.is_null());
      assert!(std::slice::from_raw_parts(q, 64).iter().all(|b| *b == 0xAB));
      a.dealloc(q);
    }
  }

  #[test]
  fn realm_allocator_allocates_and_reclaims_on_owning_thread() {
    #[allow(unsafe_code)]
    let mut a = unsafe { MiRealmAllocator::new_pinned() };
    let p = a.alloc(128);
    assert!(!p.is_null());
    #[allow(unsafe_code)]
    unsafe {
      assert!(MiRealmAllocator::usable_size(p) >= 128);
      std::ptr::write_bytes(p, 0x5A, 128);
      let q = a.realloc(p, 512);
      assert!(!q.is_null());
      assert!(std::slice::from_raw_parts(q, 128).iter().all(|b| *b == 0x5A));
      a.dealloc(q);
    }
    drop(a);
  }
}
