//! Per-realm Node-API environment, arena handle scopes, custom QuickJS classes,
//! weak metadata map, and event-loop completion pump.

#![allow(unsafe_code)]

use std::cell::{Cell, UnsafeCell};
use std::collections::VecDeque;
use std::ffi::{CString, c_void};
use std::marker::PhantomPinned;
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak as SyncWeak};

use rquickjs::{Ctx, JsLifetime, qjs};
use tokio::sync::mpsc;

use crate::async_work::{NapiAsyncWork, NapiTsfn};
use crate::sys::{
  self, Status, napi_async_cleanup_hook, napi_cleanup_hook, napi_env, napi_extended_error_info, napi_finalize,
  napi_status, napi_type_tag, napi_value,
};
use crate::wrap::NapiRef;

const HANDLE_CHUNK_SIZE: usize = 256;
/// How many dead objects a script that never yields may leave unfinalized.
const MAX_DUE_FINALIZERS: usize = 1024;

#[inline]
pub(crate) const fn js_undefined() -> qjs::JSValue {
  qjs::JS_UNDEFINED
}

#[inline]
pub(crate) const fn js_null() -> qjs::JSValue {
  qjs::JS_NULL
}

#[inline]
pub(crate) const fn js_bool(v: bool) -> qjs::JSValue {
  if v { qjs::JS_TRUE } else { qjs::JS_FALSE }
}

#[inline]
pub(crate) const fn js_exception() -> qjs::JSValue {
  qjs::JS_EXCEPTION
}

#[inline]
pub(crate) fn js_is_exception(v: qjs::JSValue) -> bool {
  unsafe { qjs::JS_VALUE_GET_NORM_TAG(v) == qjs::JS_TAG_EXCEPTION }
}

/// Chunked stable-address arena for `napi_value` handles.
///
/// Each `Box<[JSValue; 256]>` keeps a fixed heap address while the arena grows,
/// so pointers handed out as `napi_value` remain valid until the enclosing
/// `HandleScope` closes. After warmup, opening/pushing/closing scopes perform
/// zero heap allocations.
pub(crate) struct HandleArena {
  chunks: Vec<Box<[qjs::JSValue; HANDLE_CHUNK_SIZE]>>,
  chunk_idx: usize,
  slot_idx: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct ScopeMark {
  pub(crate) chunk_idx: usize,
  pub(crate) slot_idx: usize,
}

impl HandleArena {
  fn new() -> Self {
    Self {
      chunks: vec![Box::new([js_undefined(); HANDLE_CHUNK_SIZE])],
      chunk_idx: 0,
      slot_idx: 0,
    }
  }

  #[inline]
  pub(crate) fn mark(&self) -> ScopeMark {
    ScopeMark {
      chunk_idx: self.chunk_idx,
      slot_idx: self.slot_idx,
    }
  }

  /// Store an owned `JSValue` in the current scope and return its stable `napi_value` handle.
  #[inline]
  pub(crate) fn push(&mut self, val: qjs::JSValue) -> napi_value {
    if self.slot_idx == HANDLE_CHUNK_SIZE {
      self.chunk_idx += 1;
      self.slot_idx = 0;
      if self.chunk_idx == self.chunks.len() {
        self.chunks.push(Box::new([js_undefined(); HANDLE_CHUNK_SIZE]));
      }
    }
    let slot = &mut self.chunks[self.chunk_idx][self.slot_idx];
    *slot = val;
    self.slot_idx += 1;
    ptr::from_mut(slot).cast()
  }

  /// Reserve a slot in the current scope for an `EscapableHandleScope` to write into later.
  #[inline]
  pub(crate) fn reserve_escape_slot(&mut self) -> *mut qjs::JSValue {
    self.push(js_undefined()).cast()
  }

  /// Free all `JSValue`s allocated after `mark` and rewind the cursor.
  #[inline]
  pub(crate) unsafe fn rewind(&mut self, rt: *mut qjs::JSRuntime, mark: ScopeMark) {
    let end_chunk = self.chunk_idx;
    let end_slot = self.slot_idx;
    if mark.chunk_idx == end_chunk && mark.slot_idx == end_slot {
      return;
    }
    let mut c = mark.chunk_idx;
    let mut s = mark.slot_idx;
    while c < end_chunk {
      let chunk = &mut self.chunks[c];
      for slot in &mut chunk[s..HANDLE_CHUNK_SIZE] {
        let val = *slot;
        if unsafe { qjs::JS_VALUE_HAS_REF_COUNT(val) } {
          unsafe { qjs::JS_FreeValueRT(rt, val) };
        }
      }
      c += 1;
      s = 0;
    }
    let last = &mut self.chunks[end_chunk];
    for slot in &mut last[s..end_slot] {
      let val = *slot;
      if unsafe { qjs::JS_VALUE_HAS_REF_COUNT(val) } {
        unsafe { qjs::JS_FreeValueRT(rt, val) };
      }
    }
    self.chunk_idx = mark.chunk_idx;
    self.slot_idx = mark.slot_idx;
  }
}

/// A `napi_finalize` waiting for what it is attached to to die.
pub(crate) struct FinalizerEntry {
  pub(crate) data: *mut c_void,
  pub(crate) finalize_cb: napi_finalize,
  pub(crate) finalize_hint: *mut c_void,
}

/// Names one entry of a [`FinalizerTable`], and nothing once it has run or
/// was cancelled, even after its slot is reused.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FinalizerId {
  index: u32,
  generation: u32,
}

/// Every finalizer an environment still owes a call.
///
/// They live here rather than on the objects, because three things can end
/// one: its object dying, its reference being deleted (which cancels it),
/// and the environment ending, which runs what is left while the addon can
/// still be called.
#[derive(Default)]
pub(crate) struct FinalizerTable {
  slots: Vec<FinalizerSlot>,
  free: Vec<u32>,
  added: u64,
}

struct FinalizerSlot {
  generation: u32,
  order: u64,
  entry: Option<FinalizerEntry>,
}

impl FinalizerTable {
  fn insert(&mut self, entry: FinalizerEntry) -> FinalizerId {
    self.added += 1;
    if let Some(index) = self.free.pop() {
      let slot = &mut self.slots[index as usize];
      slot.order = self.added;
      slot.entry = Some(entry);
      return FinalizerId {
        index,
        generation: slot.generation,
      };
    }
    let index = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
    self.slots.push(FinalizerSlot {
      generation: 0,
      order: self.added,
      entry: Some(entry),
    });
    FinalizerId { index, generation: 0 }
  }

  fn take(&mut self, id: FinalizerId) -> Option<FinalizerEntry> {
    let slot = self.slots.get_mut(id.index as usize)?;
    if slot.generation != id.generation {
      return None;
    }
    let entry = slot.entry.take()?;
    slot.generation = slot.generation.wrapping_add(1);
    self.free.push(id.index);
    Some(entry)
  }

  /// The live entries, newest first.
  fn newest_first(&self) -> Vec<FinalizerId> {
    let mut live: Vec<(u64, FinalizerId)> = (0u32..)
      .zip(&self.slots)
      .filter(|(_, slot)| slot.entry.is_some())
      .map(|(index, slot)| {
        (
          slot.order,
          FinalizerId {
            index,
            generation: slot.generation,
          },
        )
      })
      .collect();
    live.sort_unstable_by_key(|(order, _)| std::cmp::Reverse(*order));
    live.into_iter().map(|(_, id)| id).collect()
  }
}

/// Native data tied to a JS object by one addon, and the finalizer that
/// addon gave for it.
pub(crate) struct Attached {
  pub(crate) env: Arc<NapiEnvBox>,
  pub(crate) data: *mut c_void,
  pub(crate) finalizer: Option<FinalizerId>,
}

impl Attached {
  /// The JS side is gone: the finalizer is due.
  pub(crate) fn died(&self) {
    if let Some(id) = self.finalizer {
      // SAFETY: JS objects die on the realm's thread, or once the realm is
      // over and its table is empty.
      unsafe { self.env.get_mut() }.finalizer_due(id);
    }
  }
}

impl Attached {
  /// [`Self::died`] for a buffer, whose finalizer waits for the loop
  /// whatever the addon was built for, as Node's does.
  pub(crate) fn buffer_died(&self) {
    if let Some(id) = self.finalizer
      && !self.env.is_torn_down()
    {
      // SAFETY: as for `died`.
      unsafe { self.env.get_mut() }.schedule_finalizer(id);
    }
  }
}

/// Per-object N-API metadata (wrap pointer, finalizers, type tag, liveness).
///
/// Stored directly as the QuickJS opaque pointer on `NapiWrappedObject`
/// instances (created by `napi_define_class`), and through the realm's
/// `WeakMap` for arbitrary plain JS objects.
pub(crate) struct NapiObjectMeta {
  pub(crate) wrap: Option<Attached>,
  pub(crate) finalizers: Vec<Attached>,
  pub(crate) type_tag: Option<napi_type_tag>,
  /// Cleared when the object dies; every weak reference to it shares this.
  pub(crate) alive: Rc<Cell<bool>>,
}

impl NapiObjectMeta {
  fn new() -> Self {
    Self {
      wrap: None,
      finalizers: Vec::new(),
      type_tag: None,
      alive: Rc::new(Cell::new(true)),
    }
  }

  fn died(&self) {
    self.alive.set(false);
    for attached in self.wrap.iter().chain(&self.finalizers) {
      attached.died();
    }
  }
}

/// Event pushed from background threads (AsyncWork / ThreadsafeFunction / post_finalizer)
/// onto the realm's VM event loop.
pub(crate) enum NapiLoopEvent {
  AsyncWorkComplete { id: u64, status: napi_status },
  TsfnDrain(Arc<NapiTsfn>),
  RunFinalizers,
}

pub(crate) struct CleanupHook {
  pub(crate) fun: napi_cleanup_hook,
  pub(crate) arg: *mut c_void,
}

pub(crate) struct AsyncCleanupHook {
  pub(crate) id: usize,
  pub(crate) hook: napi_async_cleanup_hook,
  pub(crate) arg: *mut c_void,
  pub(crate) removed: bool,
}

pub(crate) struct AsyncCleanupHandle {
  pub(crate) env: Arc<NapiEnvBox>,
  pub(crate) id: usize,
}

/// Cached built-in constructors/prototypes, populated lazily to keep realm startup free.
pub(crate) struct CachedBuiltins {
  pub(crate) error_ctor: qjs::JSValue,
  pub(crate) type_error_ctor: qjs::JSValue,
  pub(crate) range_error_ctor: qjs::JSValue,
  pub(crate) syntax_error_ctor: qjs::JSValue,
  pub(crate) dataview_ctor: qjs::JSValue,
  pub(crate) shared_buffer_ctor: qjs::JSValue,
  pub(crate) buffer_ctor: qjs::JSValue,
  pub(crate) buffer_proto: qjs::JSValue,
  pub(crate) bigint_ctor: qjs::JSValue,
  pub(crate) weakmap: qjs::JSValue,
  pub(crate) weakmap_get: qjs::JSValue,
  pub(crate) weakmap_set: qjs::JSValue,
  pub(crate) weakmap_delete: qjs::JSValue,
}

impl Default for CachedBuiltins {
  fn default() -> Self {
    Self {
      error_ctor: js_undefined(),
      type_error_ctor: js_undefined(),
      range_error_ctor: js_undefined(),
      syntax_error_ctor: js_undefined(),
      dataview_ctor: js_undefined(),
      shared_buffer_ctor: js_undefined(),
      buffer_ctor: js_undefined(),
      buffer_proto: js_undefined(),
      bigint_ctor: js_undefined(),
      weakmap: js_undefined(),
      weakmap_get: js_undefined(),
      weakmap_set: js_undefined(),
      weakmap_delete: js_undefined(),
    }
  }
}

impl CachedBuiltins {
  unsafe fn free_all(&mut self, rt: *mut qjs::JSRuntime) {
    let vals = [
      &mut self.error_ctor,
      &mut self.type_error_ctor,
      &mut self.range_error_ctor,
      &mut self.syntax_error_ctor,
      &mut self.dataview_ctor,
      &mut self.shared_buffer_ctor,
      &mut self.buffer_ctor,
      &mut self.buffer_proto,
      &mut self.bigint_ctor,
      &mut self.weakmap,
      &mut self.weakmap_get,
      &mut self.weakmap_set,
      &mut self.weakmap_delete,
    ];
    for slot in vals {
      unsafe { qjs::JS_FreeValueRT(rt, *slot) };
      *slot = js_undefined();
    }
  }
}

/// The class ids every environment of a runtime uses, so that an external or
/// a wrap one addon made is recognised by another, as in Node.
#[derive(Clone, Copy)]
struct ClassIds {
  callable: qjs::JSClassID,
  wrapped: qjs::JSClassID,
  external: qjs::JSClassID,
  meta: qjs::JSClassID,
}

/// What a realm's addons share. Each addon has a [`NapiEnv`] of its own over
/// it, since instance data, cleanup hooks and the last error are per addon.
struct NapiRealm {
  ctx: *mut qjs::JSContext,
  rt: *mut qjs::JSRuntime,
  classes: ClassIds,
  /// The `WeakMap` that finds the metadata of a plain object.
  metadata: CachedBuiltins,
  envs: Vec<Arc<NapiEnvBox>>,
  /// Exports by canonical path.
  loaded: rustc_hash::FxHashMap<std::path::PathBuf, qjs::JSValue>,
  /// The canonical path each path asked for resolved to.
  canonical: rustc_hash::FxHashMap<std::path::PathBuf, std::path::PathBuf>,
  torn_down: bool,
}

/// One addon's Node-API environment in one realm.
pub(crate) struct NapiEnv {
  pub(crate) ctx: *mut qjs::JSContext,
  pub(crate) rt: *mut qjs::JSRuntime,
  /// Weak back-reference to the owning `Arc<NapiEnvBox>`.
  pub(crate) self_weak: SyncWeak<NapiEnvBox>,
  /// Immortal primitive handles (never need handle-scope allocation or freeing).
  pub(crate) v_undefined: qjs::JSValue,
  pub(crate) v_null: qjs::JSValue,
  pub(crate) v_true: qjs::JSValue,
  pub(crate) v_false: qjs::JSValue,
  /// Handle-scope arena.
  pub(crate) arena: HandleArena,
  pub(crate) open_handle_scopes: usize,
  pub(crate) last_error: napi_extended_error_info,
  /// Custom QuickJS class IDs registered on `rt`.
  pub(crate) callable_class_id: qjs::JSClassID,
  pub(crate) wrapped_class_id: qjs::JSClassID,
  pub(crate) external_class_id: qjs::JSClassID,
  pub(crate) meta_class_id: qjs::JSClassID,
  /// `SharedArrayBuffer`'s class id, which the engine does not name.
  pub(crate) shared_buffer_class_id: Option<qjs::JSClassID>,
  /// Cached built-ins and WeakMap for plain-object metadata.
  pub(crate) builtins: CachedBuiltins,
  /// The Node-API version the addon was built for.
  pub(crate) api_version: i32,
  /// Per-env instance data (`napi_set_instance_data`).
  pub(crate) instance_data: Option<FinalizerEntry>,
  /// Cleanup hooks (run in LIFO order at teardown).
  pub(crate) cleanup_hooks: Vec<CleanupHook>,
  pub(crate) async_cleanup_hooks: Vec<AsyncCleanupHook>,
  pub(crate) next_async_cleanup_id: usize,
  /// Live `ThreadsafeFunction` handles so teardown can abort/finalize them cleanly.
  pub(crate) tsfns: Vec<SyncWeak<NapiTsfn>>,
  /// Channel back to the VM event loop for AsyncWork / TSFN / post_finalizer.
  pub(crate) loop_tx: mpsc::UnboundedSender<NapiLoopEvent>,
  /// The addon's file, for `node_api_get_module_file_name`.
  pub(crate) module_filename: Option<CString>,
  /// Tracked external memory delta for `napi_adjust_external_memory`.
  pub(crate) external_memory: i64,
  /// True once teardown has begun: no more JS runs for this addon.
  pub(crate) torn_down: AtomicBool,
  finalizers: FinalizerTable,
  /// Finalizers whose object has died, in that order.
  due: VecDeque<FinalizerId>,
  /// Whether the loop has been asked to run `due`.
  due_scheduled: bool,
  /// Head of the list of every live `napi_ref`.
  pub(crate) references: *mut NapiRef,
  /// Async work queued and not yet completed, by id.
  pub(crate) works: rustc_hash::FxHashMap<u64, *mut NapiAsyncWork>,
  pub(crate) next_work_id: u64,
  pub(crate) open_callback_scopes: usize,
  /// `napi_env` hands out this struct's address, and a callback that calls
  /// back into Node-API reaches it again while an outer call still holds a
  /// `&mut`. Being `!Unpin` is what keeps the compiler from assuming that
  /// reference is the only one.
  _shared: PhantomPinned,
}

/// Thread-safe shell around `NapiEnv` so finalizers and TSFNs can hold an `Arc`
/// without risking dangling `napi_env` pointers during `JS_FreeRuntime`.
pub(crate) struct NapiEnvBox {
  inner: UnsafeCell<NapiEnv>,
}

// SAFETY: `NapiEnv`'s JS fields are only touched on the realm's VM thread under
// the runtime lock. Cross-thread components (`NapiTsfn`, `NapiAsyncWork`) only
// read `torn_down` (atomic) or send through `loop_tx` (Sync/Send).
unsafe impl Send for NapiEnvBox {}
unsafe impl Sync for NapiEnvBox {}

impl NapiEnvBox {
  #[inline]
  pub(crate) fn as_napi_env(&self) -> napi_env {
    self.inner.get().cast()
  }

  #[inline]
  // SAFETY: `NapiEnvBox` provides interior mutability via `UnsafeCell`, only accessed
  // on the realm's single VM loop thread under the QuickJS runtime lock.
  #[allow(clippy::mut_from_ref)]
  pub(crate) unsafe fn get_mut(&self) -> &mut NapiEnv {
    unsafe { &mut *self.inner.get() }
  }

  #[inline]
  pub(crate) fn is_torn_down(&self) -> bool {
    unsafe { (*self.inner.get()).torn_down.load(Ordering::Acquire) }
  }
}

/// Stored in `ctx` userdata, created when the realm's first addon loads.
struct NapiRealmUd {
  realm: Rc<UnsafeCell<NapiRealm>>,
}

unsafe impl JsLifetime<'_> for NapiRealmUd {
  type Changed<'to> = NapiRealmUd;
}

impl Drop for NapiRealmUd {
  fn drop(&mut self) {
    // Fallback teardown if `teardown_env(&ctx)` was not called before context drop.
    // At this point `JS_FreeContext` may already have run while `JSRuntime` is still
    // live inside `RawRuntime::drop` (`opaque.clear()`).
    unsafe { (*self.realm.get()).teardown(None) };
  }
}

impl NapiEnv {
  #[inline]
  pub(crate) unsafe fn from_raw<'a>(env: napi_env) -> Option<&'a mut Self> {
    if env.is_null() {
      return None;
    }
    Some(unsafe { &mut *env.cast::<Self>() })
  }

  #[inline]
  pub(crate) fn arc(&self) -> Option<Arc<NapiEnvBox>> {
    self.self_weak.upgrade()
  }

  #[inline]
  pub(crate) fn as_napi_env(&mut self) -> napi_env {
    ptr::from_mut(self).cast()
  }

  #[inline]
  pub(crate) fn is_torn_down(&self) -> bool {
    self.torn_down.load(Ordering::Acquire)
  }

  #[inline]
  pub(crate) fn clear_last_error(&mut self) {
    self.last_error.error_code = Status::napi_ok;
    self.last_error.error_message = ptr::null();
    self.last_error.engine_error_code = 0;
    self.last_error.engine_reserved = ptr::null_mut();
  }

  #[inline]
  pub(crate) fn set_last_error(&mut self, code: napi_status) -> napi_status {
    self.last_error.error_code = code;
    self.last_error.error_message = sys::status_message(code);
    self.last_error.engine_error_code = 0;
    self.last_error.engine_reserved = ptr::null_mut();
    code
  }

  /// Why JS may not run for this addon right now, if it may not: an
  /// exception is waiting to be thrown, or the realm is ending.
  #[inline]
  pub(crate) fn js_refusal(&self) -> Option<napi_status> {
    if self.is_torn_down() {
      return Some(if self.api_version >= 10 {
        Status::napi_cannot_run_js
      } else {
        Status::napi_pending_exception
      });
    }
    unsafe { qjs::JS_HasException(self.ctx) }.then_some(Status::napi_pending_exception)
  }

  /// Owe `finalize_cb` a call. `None` when there is nothing to call.
  pub(crate) fn track_finalizer(
    &mut self,
    data: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
  ) -> Option<FinalizerId> {
    finalize_cb?;
    Some(self.finalizers.insert(FinalizerEntry {
      data,
      finalize_cb,
      finalize_hint,
    }))
  }

  pub(crate) fn cancel_finalizer(&mut self, id: FinalizerId) {
    let _ = self.finalizers.take(id);
  }

  /// Run `id` when JS next can. An object dies inside the engine's own
  /// bookkeeping, a reference count reaching zero or a collection, where a
  /// finalizer that calls back into JS would corrupt it.
  ///
  /// An addon built with `NAPI_EXPERIMENTAL` promises finalizers that do not
  /// touch JS, and gets them at once, as in Node.
  pub(crate) fn finalizer_due(&mut self, id: FinalizerId) {
    if self.is_torn_down() {
      return;
    }
    if self.api_version == crate::sys::NAPI_VERSION_EXPERIMENTAL {
      if let Some(entry) = self.finalizers.take(id)
        && let Some(cb) = entry.finalize_cb
      {
        unsafe { cb(self.as_napi_env(), entry.data, entry.finalize_hint) };
      }
      return;
    }
    self.schedule_finalizer(id);
  }

  pub(crate) fn schedule_finalizer(&mut self, id: FinalizerId) {
    self.due.push_back(id);
    if !self.due_scheduled {
      self.due_scheduled = self.loop_tx.send(NapiLoopEvent::RunFinalizers).is_ok();
    }
  }

  /// Run the due finalizers. Only where JS may run.
  pub(crate) unsafe fn run_due_finalizers(&mut self) {
    self.due_scheduled = false;
    while let Some(id) = self.due.pop_front() {
      if let Some(entry) = self.finalizers.take(id) {
        unsafe { self.run_finalizer(&entry) };
      }
    }
  }

  /// A script that never yields would otherwise keep the native half of
  /// every object it drops until it ends.
  #[inline]
  pub(crate) fn has_finalizer_backlog(&self) -> bool {
    self.due.len() >= MAX_DUE_FINALIZERS
  }

  unsafe fn run_finalizer(&mut self, entry: &FinalizerEntry) {
    if let Some(cb) = entry.finalize_cb {
      unsafe {
        with_handle_scope(self, |env| cb(env.as_napi_env(), entry.data, entry.finalize_hint));
        report_uncaught(self.ctx);
      }
    }
  }

  /// Return `napi_ok` or `napi_pending_exception` if `val` is `JS_EXCEPTION`.
  #[inline]
  pub(crate) fn check_js(&mut self, val: qjs::JSValue) -> Result<qjs::JSValue, napi_status> {
    if js_is_exception(val) {
      Err(self.set_last_error(Status::napi_pending_exception))
    } else {
      Ok(val)
    }
  }

  /// Push an owned `JSValue` into the active handle scope.
  #[inline]
  pub(crate) fn push_value(&mut self, val: qjs::JSValue) -> napi_value {
    self.arena.push(val)
  }

  /// Read a `napi_value` (borrowing without altering refcount).
  #[inline]
  pub(crate) unsafe fn read_value(val: napi_value) -> Option<qjs::JSValue> {
    if val.is_null() {
      None
    } else {
      Some(unsafe { *val.cast::<qjs::JSValue>() })
    }
  }

  /// Look up existing `NapiObjectMeta` on `obj` (O(1) pointer load for class instances,
  /// WeakMap fallback for plain objects).
  pub(crate) unsafe fn get_object_meta(
    &mut self,
    obj: qjs::JSValue,
  ) -> Result<Option<*mut NapiObjectMeta>, napi_status> {
    let direct = unsafe { qjs::JS_GetOpaque(obj, self.wrapped_class_id) };
    if !direct.is_null() {
      return Ok(Some(direct.cast::<NapiObjectMeta>()));
    }
    let mut args = [obj];
    let found = unsafe {
      qjs::JS_Call(
        self.ctx,
        self.builtins.weakmap_get,
        self.builtins.weakmap,
        1,
        args.as_mut_ptr(),
      )
    };
    if js_is_exception(found) {
      return Err(self.set_last_error(Status::napi_pending_exception));
    }
    let ptr = if unsafe { qjs::JS_VALUE_GET_TAG(found) } == qjs::JS_TAG_OBJECT {
      let p = unsafe { qjs::JS_GetOpaque(found, self.meta_class_id) };
      if p.is_null() {
        None
      } else {
        Some(p.cast::<NapiObjectMeta>())
      }
    } else {
      None
    };
    unsafe { qjs::JS_FreeValue(self.ctx, found) };
    Ok(ptr)
  }

  /// Get or create `NapiObjectMeta` for `obj`.
  pub(crate) unsafe fn get_or_create_object_meta(
    &mut self,
    obj: qjs::JSValue,
  ) -> Result<*mut NapiObjectMeta, napi_status> {
    if let Some(existing) = unsafe { self.get_object_meta(obj)? } {
      return Ok(existing);
    }
    // If `obj` is a NapiWrappedObject whose opaque wasn't populated yet, attach directly.
    if unsafe { qjs::JS_GetClassID(obj) } == self.wrapped_class_id {
      let raw = Box::into_raw(Box::new(NapiObjectMeta::new()));
      unsafe { qjs::JS_SetOpaque(obj, raw.cast()) };
      return Ok(raw);
    }
    // Plain JS object: allocate a `NapiObjectMeta` holder object in the `WeakMap`.
    let holder = unsafe { qjs::JS_NewObjectClass(self.ctx, self.meta_class_id) };
    if js_is_exception(holder) {
      return Err(self.set_last_error(Status::napi_pending_exception));
    }
    let raw = Box::into_raw(Box::new(NapiObjectMeta::new()));
    unsafe { qjs::JS_SetOpaque(holder, raw.cast()) };
    let mut args = [obj, holder];
    let res = unsafe {
      qjs::JS_Call(
        self.ctx,
        self.builtins.weakmap_set,
        self.builtins.weakmap,
        2,
        args.as_mut_ptr(),
      )
    };
    unsafe { qjs::JS_FreeValue(self.ctx, holder) };
    if js_is_exception(res) {
      return Err(self.set_last_error(Status::napi_pending_exception));
    }
    unsafe { qjs::JS_FreeValue(self.ctx, res) };
    Ok(raw)
  }

  /// Cache and return a global constructor (`Error`, `TypeError`, `DataView`, `BigInt`, etc.).
  pub(crate) unsafe fn get_builtin_ctor(
    &mut self,
    slot: fn(&mut CachedBuiltins) -> &mut qjs::JSValue,
    name: &std::ffi::CStr,
  ) -> Result<qjs::JSValue, napi_status> {
    let cur = *slot(&mut self.builtins);
    if unsafe { qjs::JS_VALUE_GET_TAG(cur) } != qjs::JS_TAG_UNDEFINED {
      return Ok(cur);
    }
    let global = unsafe { qjs::JS_GetGlobalObject(self.ctx) };
    let val = unsafe { qjs::JS_GetPropertyStr(self.ctx, global, name.as_ptr()) };
    unsafe { qjs::JS_FreeValue(self.ctx, global) };
    if js_is_exception(val) {
      return Err(self.set_last_error(Status::napi_pending_exception));
    }
    *slot(&mut self.builtins) = val;
    Ok(val)
  }

  /// Ensure `Buffer` constructor and prototype are initialized (triggering ferrijs's lazy global if needed).
  pub(crate) unsafe fn ensure_buffer_builtin(&mut self) -> Result<(qjs::JSValue, qjs::JSValue), napi_status> {
    if unsafe { qjs::JS_VALUE_GET_TAG(self.builtins.buffer_ctor) } != qjs::JS_TAG_UNDEFINED {
      return Ok((self.builtins.buffer_ctor, self.builtins.buffer_proto));
    }
    let global = unsafe { qjs::JS_GetGlobalObject(self.ctx) };
    let ctor = unsafe { qjs::JS_GetPropertyStr(self.ctx, global, c"Buffer".as_ptr()) };
    unsafe { qjs::JS_FreeValue(self.ctx, global) };
    if js_is_exception(ctor) {
      return Err(self.set_last_error(Status::napi_pending_exception));
    }
    let proto = if unsafe { qjs::JS_IsFunction(self.ctx, ctor) } {
      unsafe { qjs::JS_GetPropertyStr(self.ctx, ctor, c"prototype".as_ptr()) }
    } else {
      js_undefined()
    };
    if js_is_exception(proto) {
      unsafe { qjs::JS_FreeValue(self.ctx, ctor) };
      return Err(self.set_last_error(Status::napi_pending_exception));
    }
    self.builtins.buffer_ctor = ctor;
    self.builtins.buffer_proto = proto;
    Ok((ctor, proto))
  }

  /// End the environment: cleanup hooks, thread-safe functions, async work,
  /// then every finalizer still owed, and last the JS values it held. `ctx`
  /// is `None` when the context is already gone.
  unsafe fn teardown(&mut self, ctx: Option<&Ctx<'_>>) {
    if self.is_torn_down() {
      return;
    }

    while let Some(hook) = self.cleanup_hooks.pop() {
      if let Some(fun) = hook.fun {
        unsafe { fun(hook.arg) };
      }
    }
    let async_hooks: Vec<AsyncCleanupHook> = std::mem::take(&mut self.async_cleanup_hooks);
    for hook in async_hooks.into_iter().rev() {
      if !hook.removed
        && let Some(fun) = hook.hook
        && let Some(env_arc) = self.arc()
      {
        let handle = Box::into_raw(Box::new(AsyncCleanupHandle {
          env: env_arc,
          id: hook.id,
        }))
        .cast::<sys::napi_async_cleanup_hook_handle__>();
        unsafe { fun(handle, hook.arg) };
      }
    }

    self.torn_down.store(true, Ordering::Release);
    let tsfns: Vec<SyncWeak<NapiTsfn>> = std::mem::take(&mut self.tsfns);
    for weak in tsfns {
      if let Some(tsfn) = weak.upgrade() {
        unsafe { tsfn.teardown_on_env_exit(self) };
      }
    }
    unsafe { crate::async_work::finish_outstanding(self, ctx) };

    self.due.clear();
    for id in self.finalizers.newest_first() {
      // One finalizer may delete the reference another belongs to.
      if let Some(entry) = self.finalizers.take(id) {
        unsafe { self.run_finalizer(&entry) };
      }
    }
    if let Some(entry) = self.instance_data.take() {
      unsafe { self.run_finalizer(&entry) };
    }

    // `JS_FreeValueRT` is safe whether or not `JS_FreeContext` has already run.
    let rt = self.rt;
    unsafe {
      crate::wrap::release_references(self);
      self.builtins.free_all(rt);
      self.arena.rewind(
        rt,
        ScopeMark {
          chunk_idx: 0,
          slot_idx: 0,
        },
      );
    }
  }
}

impl NapiRealm {
  unsafe fn teardown(&mut self, ctx: Option<&Ctx<'_>>) {
    if std::mem::replace(&mut self.torn_down, true) {
      return;
    }
    for env in std::mem::take(&mut self.envs).into_iter().rev() {
      unsafe { env.get_mut().teardown(ctx) };
    }
    for (_, exports) in self.loaded.drain() {
      unsafe { qjs::JS_FreeValueRT(self.rt, exports) };
    }
    unsafe { self.metadata.free_all(self.rt) };
  }
}

/// QuickJS class finalizer for `NapiWrappedObject` and `NapiObjectMeta`.
unsafe extern "C" fn meta_object_finalizer(_rt: *mut qjs::JSRuntime, val: qjs::JSValue) {
  let class_id = unsafe { qjs::JS_GetClassID(val) };
  let ptr = unsafe { qjs::JS_GetOpaque(val, class_id) };
  if !ptr.is_null() {
    unsafe { qjs::JS_SetOpaque(val, ptr::null_mut()) };
    unsafe { Box::from_raw(ptr.cast::<NapiObjectMeta>()) }.died();
  }
}

/// QuickJS class finalizer for `NapiExternal`.
unsafe extern "C" fn external_object_finalizer(_rt: *mut qjs::JSRuntime, val: qjs::JSValue) {
  let class_id = unsafe { qjs::JS_GetClassID(val) };
  let ptr = unsafe { qjs::JS_GetOpaque(val, class_id) };
  if !ptr.is_null() {
    unsafe { qjs::JS_SetOpaque(val, ptr::null_mut()) };
    unsafe { Box::from_raw(ptr.cast::<Attached>()) }.died();
  }
}

fn register_class(
  rt: *mut qjs::JSRuntime,
  name: &'static std::ffi::CStr,
  finalizer: qjs::JSClassFinalizer,
  call: qjs::JSClassCall,
) -> qjs::JSClassID {
  let mut id: qjs::JSClassID = 0;
  unsafe { qjs::JS_NewClassID(rt, &raw mut id) };
  let def = qjs::JSClassDef {
    class_name: name.as_ptr(),
    finalizer,
    gc_mark: None,
    call,
    exotic: ptr::null_mut(),
  };
  unsafe { qjs::JS_NewClass(rt, id, &raw const def) };
  id
}

thread_local! {
  static ENV_CREATED: Cell<bool> = const { Cell::new(false) };
}

/// Whether a realm created its Node-API environment on this thread since
/// the last call. The VM loop asks after each poll: an environment belongs
/// to the thread that made it, so that is when the loop has to stop moving.
#[must_use]
pub fn take_env_created() -> bool {
  ENV_CREATED.replace(false)
}

/// The realm's Node-API state, created on the first use.
fn realm_of(ctx: &Ctx<'_>) -> rquickjs::Result<Rc<UnsafeCell<NapiRealm>>> {
  if let Some(ud) = ctx.userdata::<NapiRealmUd>() {
    return Ok(Rc::clone(&ud.realm));
  }
  let raw_ctx = ctx.as_raw().as_ptr();
  let rt = unsafe { qjs::JS_GetRuntime(raw_ctx) };
  let classes = ClassIds {
    callable: register_class(
      rt,
      c"NapiFunction",
      Some(crate::function::napi_callable_finalizer),
      Some(crate::function::napi_callable_call),
    ),
    wrapped: register_class(rt, c"NapiObject", Some(meta_object_finalizer), None),
    external: register_class(rt, c"NapiExternal", Some(external_object_finalizer), None),
    meta: register_class(rt, c"NapiMeta", Some(meta_object_finalizer), None),
  };
  // Give `NapiFunction` instances `Function.prototype` so `typeof`, `.call`, `.apply`, `.bind`,
  // `instanceof Function` work natively.
  unsafe {
    let fn_proto = qjs::JS_GetFunctionProto(raw_ctx);
    qjs::JS_SetClassProto(raw_ctx, classes.callable, fn_proto);
  }

  // Held as raw values the teardown frees; `Object` only reads them out.
  let weakmap_ctor: rquickjs::function::Constructor<'_> = ctx.globals().get("WeakMap")?;
  let proto: rquickjs::Object<'_> = weakmap_ctor.get("prototype")?;
  let weakmap: rquickjs::Value<'_> = weakmap_ctor.construct(())?;
  let take = |value: rquickjs::Value<'_>| unsafe { qjs::JS_DupValue(raw_ctx, value.as_raw()) };
  let metadata = CachedBuiltins {
    weakmap: take(weakmap),
    weakmap_get: take(proto.get("get")?),
    weakmap_set: take(proto.get("set")?),
    ..CachedBuiltins::default()
  };
  let realm = Rc::new(UnsafeCell::new(NapiRealm {
    ctx: raw_ctx,
    rt,
    classes,
    metadata,
    envs: Vec::new(),
    loaded: rustc_hash::FxHashMap::default(),
    canonical: rustc_hash::FxHashMap::default(),
    torn_down: false,
  }));
  let _ = ctx.store_userdata(NapiRealmUd {
    realm: Rc::clone(&realm),
  });
  ENV_CREATED.set(true);
  Ok(realm)
}

/// The canonical form of `path`, remembered for the realm's life as Node
/// remembers what a specifier resolved to.
pub(crate) fn canonical_path(ctx: &Ctx<'_>, path: &std::path::Path) -> rquickjs::Result<std::path::PathBuf> {
  let realm = realm_of(ctx)?;
  // SAFETY: one thread, and nothing below runs JS while the borrow lasts.
  let known = unsafe { &mut (*realm.get()).canonical };
  if let Some(found) = known.get(path) {
    return Ok(found.clone());
  }
  let canonical = std::fs::canonicalize(path).map_err(|e| {
    rquickjs::Exception::throw_message(ctx, &format!("cannot resolve native addon {}: {e}", path.display()))
  })?;
  if path.is_absolute() {
    known.insert(path.to_path_buf(), canonical.clone());
  }
  Ok(canonical)
}

/// The exports of the addon at `canonical`, when this realm has loaded it.
pub(crate) fn loaded_exports<'js>(
  ctx: &Ctx<'js>,
  canonical: &std::path::Path,
) -> rquickjs::Result<Option<rquickjs::Value<'js>>> {
  let realm = realm_of(ctx)?;
  let found = unsafe { (*realm.get()).loaded.get(canonical).copied() };
  Ok(found.map(|exports| unsafe {
    let dup = qjs::JS_DupValue(ctx.as_raw().as_ptr(), exports);
    rquickjs::Value::from_raw(ctx.clone(), dup)
  }))
}

pub(crate) fn remember_exports<'js>(
  ctx: &Ctx<'js>,
  canonical: std::path::PathBuf,
  exports: &rquickjs::Value<'js>,
) -> rquickjs::Result<()> {
  let realm = realm_of(ctx)?;
  let dup = unsafe { qjs::JS_DupValue(ctx.as_raw().as_ptr(), exports.as_raw()) };
  let replaced = unsafe { (*realm.get()).loaded.insert(canonical, dup) };
  if let Some(old) = replaced {
    unsafe { qjs::JS_FreeValue(ctx.as_raw().as_ptr(), old) };
  }
  Ok(())
}

/// Create the environment for one load of the addon at `file`.
pub(crate) fn new_env(ctx: &Ctx<'_>, file: &std::path::Path, api_version: i32) -> rquickjs::Result<Arc<NapiEnvBox>> {
  let realm = realm_of(ctx)?;
  let (raw_ctx, rt, classes) = unsafe { ((*realm.get()).ctx, (*realm.get()).rt, (*realm.get()).classes) };
  let shared = |value: qjs::JSValue| unsafe { qjs::JS_DupValue(raw_ctx, value) };
  let builtins = {
    let metadata = unsafe { &(*realm.get()).metadata };
    CachedBuiltins {
      weakmap: shared(metadata.weakmap),
      weakmap_get: shared(metadata.weakmap_get),
      weakmap_set: shared(metadata.weakmap_set),
      ..CachedBuiltins::default()
    }
  };

  let (loop_tx, mut loop_rx) = mpsc::unbounded_channel::<NapiLoopEvent>();
  let env_arc = Arc::new_cyclic(|weak| NapiEnvBox {
    inner: UnsafeCell::new(NapiEnv {
      ctx: raw_ctx,
      rt,
      self_weak: weak.clone(),
      v_undefined: js_undefined(),
      v_null: js_null(),
      v_true: js_bool(true),
      v_false: js_bool(false),
      arena: HandleArena::new(),
      open_handle_scopes: 0,
      last_error: napi_extended_error_info {
        error_message: ptr::null(),
        engine_reserved: ptr::null_mut(),
        engine_error_code: 0,
        error_code: Status::napi_ok,
      },
      callable_class_id: classes.callable,
      wrapped_class_id: classes.wrapped,
      external_class_id: classes.external,
      meta_class_id: classes.meta,
      shared_buffer_class_id: None,
      builtins,
      api_version,
      instance_data: None,
      cleanup_hooks: Vec::new(),
      async_cleanup_hooks: Vec::new(),
      next_async_cleanup_id: 1,
      tsfns: Vec::new(),
      loop_tx,
      module_filename: url::Url::from_file_path(file)
        .ok()
        .and_then(|url| CString::new(url.as_str()).ok()),
      external_memory: 0,
      torn_down: AtomicBool::new(false),
      finalizers: FinalizerTable::default(),
      due: VecDeque::new(),
      due_scheduled: false,
      references: ptr::null_mut(),
      works: rustc_hash::FxHashMap::default(),
      next_work_id: 0,
      open_callback_scopes: 0,
      _shared: PhantomPinned,
    }),
  });

  // Start one lightweight persistent pump on the realm's VM loop to handle
  // AsyncWork completions, ThreadsafeFunction calls, and due finalizers.
  let pump_env = Arc::clone(&env_arc);
  let pump_ctx = ctx.clone();
  ctx.spawn(async move {
    while let Some(first) = loop_rx.recv().await {
      if pump_env.is_torn_down() {
        break;
      }
      // Drain pending JS microtasks before entering a native macrotask
      // completion (matching Node/libuv's microtask checkpoint discipline,
      // which `napi-rs` v3 thenable promises rely on so `then(resolve, reject)`
      // registers resolvers before a fast background completion settles).
      ferrijs_std::uncaught::drain(&pump_ctx);
      process_loop_event(&pump_ctx, &pump_env, first);
      ferrijs_std::uncaught::drain(&pump_ctx);
      // Batch-drain any queued events under the same runtime lock acquisition.
      while let Ok(next) = loop_rx.try_recv() {
        if pump_env.is_torn_down() {
          break;
        }
        process_loop_event(&pump_ctx, &pump_env, next);
        ferrijs_std::uncaught::drain(&pump_ctx);
      }
    }
  });

  unsafe { (*realm.get()).envs.push(Arc::clone(&env_arc)) };
  Ok(env_arc)
}

fn process_loop_event(ctx: &Ctx<'_>, env_box: &Arc<NapiEnvBox>, event: NapiLoopEvent) {
  let env = unsafe { env_box.get_mut() };
  match event {
    NapiLoopEvent::AsyncWorkComplete { id, status } => {
      if let Some(work) = env.works.remove(&id) {
        unsafe { crate::async_work::complete_async_work(ctx, env, work, status) };
      }
    },
    NapiLoopEvent::TsfnDrain(tsfn) => {
      unsafe { tsfn.drain_on_js_thread(ctx, env) };
    },
    NapiLoopEvent::RunFinalizers => unsafe { env.run_due_finalizers() },
  }
}

/// Tear down the environments of the realm's addons while `ctx` is still live.
///
/// Called by the VM loop right before `AsyncContext` drops so `napi_add_env_cleanup_hook`
/// callbacks and finalizers run while the engine is still valid.
pub fn teardown_env(ctx: &Ctx<'_>) {
  let realm = ctx.userdata::<NapiRealmUd>().map(|ud| Rc::clone(&ud.realm));
  if let Some(realm) = realm {
    unsafe { (*realm.get()).teardown(Some(ctx)) };
  }
}

/// Whether an addon of this realm still has something to report to it.
#[must_use]
pub fn keeps_busy(ctx: &Ctx<'_>) -> bool {
  let realm = ctx.userdata::<NapiRealmUd>().map(|ud| Rc::clone(&ud.realm));
  // SAFETY: on the realm's own thread, under the engine lock, with no addon
  // call in progress.
  realm.is_some_and(|realm| {
    unsafe { &*realm.get() }
      .envs
      .iter()
      .any(|env| crate::async_work::keeps_busy(unsafe { env.get_mut() }))
  })
}

/// [`report_pending_exception`] for code that has only the raw context.
unsafe fn report_uncaught(raw_ctx: *mut qjs::JSContext) {
  if unsafe { qjs::JS_HasException(raw_ctx) }
    && let Some(live) = NonNull::new(raw_ctx)
  {
    let ctx = unsafe { Ctx::from_raw(live) };
    unsafe { report_pending_exception(&ctx, raw_ctx) };
  }
}

/// Helper to create a temporary `Ctx` reference from a raw `*mut JSContext`
/// on the VM thread (for reporting uncaught exceptions to `ferrijs_std::uncaught`).
pub(crate) unsafe fn report_pending_exception(ctx: &Ctx<'_>, raw_ctx: *mut qjs::JSContext) {
  if unsafe { qjs::JS_HasException(raw_ctx) } {
    let exc = unsafe { qjs::JS_GetException(raw_ctx) };
    if let Some(non_null) = NonNull::new(raw_ctx) {
      let _ = non_null;
      let val = unsafe { rquickjs::Value::from_raw(ctx.clone(), exc) };
      ferrijs_std::uncaught::report(ctx, val);
    } else {
      unsafe { qjs::JS_FreeValue(raw_ctx, exc) };
    }
  }
}

/// Helper to run a closure with a fresh handle scope that automatically cleans up on return.
pub(crate) unsafe fn with_handle_scope<R>(env: &mut NapiEnv, f: impl FnOnce(&mut NapiEnv) -> R) -> R {
  let mark = env.arena.mark();
  env.open_handle_scopes += 1;
  let result = f(env);
  env.open_handle_scopes = env.open_handle_scopes.saturating_sub(1);
  unsafe { env.arena.rewind(env.rt, mark) };
  result
}

/// Macro reducing boilerplate across N-API C entry points: validates `env`,
/// clears `last_error`, and returns `napi_invalid_arg` on null `env`.
macro_rules! check_env {
  ($env:expr) => {{
    let Some(e) = (unsafe { $crate::env::NapiEnv::from_raw($env) }) else {
      return $crate::sys::Status::napi_invalid_arg;
    };
    e.clear_last_error();
    e
  }};
}
pub(crate) use check_env;

/// [`check_env`] for an entry point that can run JS, which Node refuses
/// while an exception is pending or the environment is ending. The last
/// error is left alone then, bar the refusal itself.
macro_rules! preamble {
  ($env:expr) => {{
    let Some(e) = (unsafe { $crate::env::NapiEnv::from_raw($env) }) else {
      return $crate::sys::Status::napi_invalid_arg;
    };
    if let Some(refusal) = e.js_refusal() {
      return e.set_last_error(refusal);
    }
    e.clear_last_error();
    e
  }};
}
pub(crate) use preamble;

macro_rules! check_arg {
  ($env:expr, $ptr:expr) => {{
    if ($ptr).is_null() {
      return ($env).set_last_error($crate::sys::Status::napi_invalid_arg);
    }
  }};
}
pub(crate) use check_arg;

macro_rules! read_val {
  ($env:expr, $val:expr) => {{
    let Some(v) = (unsafe { $crate::env::NapiEnv::read_value($val) }) else {
      return ($env).set_last_error($crate::sys::Status::napi_invalid_arg);
    };
    v
  }};
}
pub(crate) use read_val;
