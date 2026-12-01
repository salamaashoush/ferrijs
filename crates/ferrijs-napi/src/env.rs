//! Per-realm Node-API environment, arena handle scopes, custom QuickJS classes,
//! weak metadata map, and event-loop completion pump.

#![allow(unsafe_code)]

use std::cell::{Cell, UnsafeCell};
use std::collections::VecDeque;
use std::ffi::{CString, c_void};
use std::ptr::{self, NonNull};
use std::rc::Weak;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak as SyncWeak};

use rquickjs::{Ctx, JsLifetime, qjs};
use tokio::sync::mpsc;

use crate::async_work::{NapiAsyncWork, NapiTsfn};
use crate::sys::{
  self, Status, napi_async_cleanup_hook, napi_cleanup_hook, napi_env, napi_extended_error_info, napi_finalize,
  napi_status, napi_type_tag, napi_value, node_api_basic_finalize,
};

const HANDLE_CHUNK_SIZE: usize = 256;

#[inline]
pub(crate) const fn js_undefined() -> qjs::JSValue {
  qjs::JSValue {
    u: qjs::JSValueUnion { int32: 0 },
    tag: qjs::JS_TAG_UNDEFINED as i64,
  }
}

#[inline]
pub(crate) const fn js_null() -> qjs::JSValue {
  qjs::JSValue {
    u: qjs::JSValueUnion { int32: 0 },
    tag: qjs::JS_TAG_NULL as i64,
  }
}

#[inline]
pub(crate) const fn js_bool(v: bool) -> qjs::JSValue {
  qjs::JSValue {
    u: qjs::JSValueUnion { int32: v as i32 },
    tag: qjs::JS_TAG_BOOL as i64,
  }
}

#[inline]
pub(crate) const fn js_exception() -> qjs::JSValue {
  qjs::JSValue {
    u: qjs::JSValueUnion { int32: 0 },
    tag: qjs::JS_TAG_EXCEPTION as i64,
  }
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

/// A finalizer entry attached via `napi_wrap` or `napi_add_finalizer`.
pub(crate) struct FinalizerEntry {
  pub(crate) data: *mut c_void,
  pub(crate) finalize_cb: napi_finalize,
  pub(crate) finalize_hint: *mut c_void,
}

/// Per-object N-API metadata (wrap pointer, finalizers, type tag, weak refs).
///
/// Stored directly as the QuickJS opaque pointer on `NapiWrappedObject`
/// instances (created by `napi_define_class`), and via `env.meta_weakmap` for
/// arbitrary plain JS objects.
pub(crate) struct NapiObjectMeta {
  pub(crate) env: Arc<NapiEnvBox>,
  pub(crate) wrap: Option<FinalizerEntry>,
  pub(crate) finalizers: Vec<FinalizerEntry>,
  pub(crate) type_tag: Option<napi_type_tag>,
  pub(crate) weak_refs: Vec<Weak<Cell<bool>>>,
}

impl NapiObjectMeta {
  pub(crate) fn new(env: Arc<NapiEnvBox>) -> Self {
    Self {
      env,
      wrap: None,
      finalizers: Vec::new(),
      type_tag: None,
      weak_refs: Vec::new(),
    }
  }

  /// Mark all weak `napi_ref`s dead and run attached finalizers.
  pub(crate) unsafe fn finalize_and_drop(mut this: Self) {
    for weak in this.weak_refs.drain(..) {
      if let Some(alive) = weak.upgrade() {
        alive.set(false);
      }
    }
    let env_ptr = this.env.as_napi_env();
    if let Some(entry) = this.wrap.take()
      && let Some(cb) = entry.finalize_cb
    {
      unsafe { cb(env_ptr, entry.data, entry.finalize_hint) };
    }
    for entry in this.finalizers.drain(..) {
      if let Some(cb) = entry.finalize_cb {
        unsafe { cb(env_ptr, entry.data, entry.finalize_hint) };
      }
    }
  }
}

/// Payload for `napi_create_external`.
pub(crate) struct NapiExternalData {
  pub(crate) env: Arc<NapiEnvBox>,
  pub(crate) data: *mut c_void,
  pub(crate) finalize_cb: napi_finalize,
  pub(crate) finalize_hint: *mut c_void,
}

/// Event pushed from background threads (AsyncWork / ThreadsafeFunction / post_finalizer)
/// onto the realm's VM event loop.
pub(crate) enum NapiLoopEvent {
  AsyncWorkComplete {
    work: *mut NapiAsyncWork,
    status: napi_status,
  },
  TsfnDrain(Arc<NapiTsfn>),
  PostFinalizer {
    finalize_cb: node_api_basic_finalize,
    data: *mut c_void,
    hint: *mut c_void,
  },
}

// SAFETY: `NapiLoopEvent` only carries thread-safe handles (`Arc<NapiTsfn>`) or
// raw addon pointers explicitly sent back to the VM thread per Node-API rules.
unsafe impl Send for NapiLoopEvent {}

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

/// The per-realm Node-API environment.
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
  /// Cached built-ins and WeakMap for plain-object metadata.
  pub(crate) builtins: CachedBuiltins,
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
  /// Active module filename for `node_api_get_module_file_name`.
  pub(crate) module_filename: Option<CString>,
  /// Per-realm cache of loaded `.node` addon exports (canonical path -> exports JSValue).
  pub(crate) loaded_addons: rustc_hash::FxHashMap<std::path::PathBuf, qjs::JSValue>,
  /// Tracked external memory delta for `napi_adjust_external_memory`.
  pub(crate) external_memory: i64,
  /// True once `teardown` has started/completed (`ctx` may no longer run JS).
  pub(crate) torn_down: AtomicBool,
  /// Deferred finalizers queued while `JS_FreeRuntime` is not active.
  pub(crate) pending_finalizers: VecDeque<(node_api_basic_finalize, *mut c_void, *mut c_void)>,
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

/// Stored in `ctx` userdata so every realm has at most one `NapiEnv`,
/// created lazily when the first `.node` addon loads.
struct NapiEnvUd {
  env: Arc<NapiEnvBox>,
}

unsafe impl JsLifetime<'_> for NapiEnvUd {
  type Changed<'to> = NapiEnvUd;
}

impl Drop for NapiEnvUd {
  fn drop(&mut self) {
    // Fallback teardown if `teardown_env(&ctx)` was not called before context drop.
    // At this point `JS_FreeContext` may already have run while `JSRuntime` is still
    // live inside `RawRuntime::drop` (`opaque.clear()`).
    unsafe { self.env.get_mut().teardown(false) };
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
    self.last_error.error_message = c"".as_ptr();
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

  /// Ensure `WeakMap` and its methods are initialized.
  pub(crate) unsafe fn ensure_weakmap(&mut self) -> Result<(), napi_status> {
    if unsafe { qjs::JS_VALUE_GET_TAG(self.builtins.weakmap) } != qjs::JS_TAG_UNDEFINED {
      return Ok(());
    }
    let ctx = self.ctx;
    let global = unsafe { qjs::JS_GetGlobalObject(ctx) };
    let wm_ctor = unsafe { qjs::JS_GetPropertyStr(ctx, global, c"WeakMap".as_ptr()) };
    unsafe { qjs::JS_FreeValue(ctx, global) };
    if js_is_exception(wm_ctor) {
      return Err(self.set_last_error(Status::napi_pending_exception));
    }
    let wm = unsafe { qjs::JS_CallConstructor(ctx, wm_ctor, 0, ptr::null_mut()) };
    let proto = unsafe { qjs::JS_GetPropertyStr(ctx, wm_ctor, c"prototype".as_ptr()) };
    unsafe { qjs::JS_FreeValue(ctx, wm_ctor) };
    if js_is_exception(wm) || js_is_exception(proto) {
      unsafe {
        qjs::JS_FreeValue(ctx, wm);
        qjs::JS_FreeValue(ctx, proto);
      }
      return Err(self.set_last_error(Status::napi_pending_exception));
    }
    let get_fn = unsafe { qjs::JS_GetPropertyStr(ctx, proto, c"get".as_ptr()) };
    let set_fn = unsafe { qjs::JS_GetPropertyStr(ctx, proto, c"set".as_ptr()) };
    let del_fn = unsafe { qjs::JS_GetPropertyStr(ctx, proto, c"delete".as_ptr()) };
    unsafe { qjs::JS_FreeValue(ctx, proto) };
    self.builtins.weakmap = wm;
    self.builtins.weakmap_get = get_fn;
    self.builtins.weakmap_set = set_fn;
    self.builtins.weakmap_delete = del_fn;
    Ok(())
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
    if unsafe { qjs::JS_VALUE_GET_TAG(self.builtins.weakmap) } == qjs::JS_TAG_UNDEFINED {
      return Ok(None);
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
    let Some(env_arc) = self.arc() else {
      return Err(self.set_last_error(Status::napi_generic_failure));
    };
    // If `obj` is a NapiWrappedObject whose opaque wasn't populated yet, attach directly.
    if unsafe { qjs::JS_GetClassID(obj) } == self.wrapped_class_id {
      let raw = Box::into_raw(Box::new(NapiObjectMeta::new(env_arc)));
      unsafe { qjs::JS_SetOpaque(obj, raw.cast()) };
      return Ok(raw);
    }
    // Plain JS object: allocate a `NapiObjectMeta` holder object in `meta_weakmap`.
    unsafe { self.ensure_weakmap()? };
    let holder = unsafe { qjs::JS_NewObjectClass(self.ctx, self.meta_class_id) };
    if js_is_exception(holder) {
      return Err(self.set_last_error(Status::napi_pending_exception));
    }
    let raw = Box::into_raw(Box::new(NapiObjectMeta::new(env_arc)));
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

  /// Run teardown: cleanup hooks, TSFN drain/finalize, instance data finalize, and free all JSValues.
  pub(crate) unsafe fn teardown(&mut self, ctx_alive: bool) {
    if self.torn_down.swap(true, Ordering::AcqRel) {
      return;
    }
    let env_ptr = self.as_napi_env();

    // 1. Run synchronous cleanup hooks in LIFO order (matching Node.js).
    while let Some(hook) = self.cleanup_hooks.pop() {
      if let Some(fun) = hook.fun {
        unsafe { fun(hook.arg) };
      }
    }

    // 2. Run async cleanup hooks in LIFO order.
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

    // 3. Abort & finalize any still-live ThreadsafeFunctions.
    let tsfns: Vec<SyncWeak<NapiTsfn>> = std::mem::take(&mut self.tsfns);
    for weak in tsfns {
      if let Some(tsfn) = weak.upgrade() {
        unsafe { tsfn.teardown_on_env_exit(self, ctx_alive) };
      }
    }

    // 4. Run deferred post_finalizer callbacks.
    while let Some((cb, data, hint)) = self.pending_finalizers.pop_front() {
      if let Some(fun) = cb {
        unsafe { fun(env_ptr.cast(), data, hint) };
      }
    }

    // 5. Finalize per-env instance data.
    if let Some(entry) = self.instance_data.take()
      && let Some(cb) = entry.finalize_cb
    {
      unsafe { cb(env_ptr, entry.data, entry.finalize_hint) };
    }

    // 6. Free all JSValues owned directly by `NapiEnv` using `JS_FreeValueRT`
    // (safe whether or not `JS_FreeContext` has already run).
    let rt = self.rt;
    for (_, val) in self.loaded_addons.drain() {
      unsafe { qjs::JS_FreeValueRT(rt, val) };
    }
    unsafe {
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

/// QuickJS class finalizer for `NapiWrappedObject` and `NapiObjectMeta`.
unsafe extern "C" fn meta_object_finalizer(_rt: *mut qjs::JSRuntime, val: qjs::JSValue) {
  let class_id = unsafe { qjs::JS_GetClassID(val) };
  let ptr = unsafe { qjs::JS_GetOpaque(val, class_id) };
  if !ptr.is_null() {
    unsafe { qjs::JS_SetOpaque(val, ptr::null_mut()) };
    let meta = unsafe { Box::from_raw(ptr.cast::<NapiObjectMeta>()) };
    unsafe { NapiObjectMeta::finalize_and_drop(*meta) };
  }
}

/// QuickJS class finalizer for `NapiExternal`.
unsafe extern "C" fn external_object_finalizer(_rt: *mut qjs::JSRuntime, val: qjs::JSValue) {
  let class_id = unsafe { qjs::JS_GetClassID(val) };
  let ptr = unsafe { qjs::JS_GetOpaque(val, class_id) };
  if !ptr.is_null() {
    unsafe { qjs::JS_SetOpaque(val, ptr::null_mut()) };
    let ext = unsafe { Box::from_raw(ptr.cast::<NapiExternalData>()) };
    let env_ptr = ext.env.as_napi_env();
    if let Some(cb) = ext.finalize_cb {
      unsafe { cb(env_ptr, ext.data, ext.finalize_hint) };
    }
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

/// Get or lazily create the realm's `NapiEnv`.
pub(crate) fn get_or_init_env(ctx: &Ctx<'_>) -> Arc<NapiEnvBox> {
  if let Some(ud) = ctx.userdata::<NapiEnvUd>() {
    return Arc::clone(&ud.env);
  }

  let raw_ctx = ctx.as_raw().as_ptr();
  let rt = unsafe { qjs::JS_GetRuntime(raw_ctx) };

  let callable_class_id = register_class(
    rt,
    c"NapiFunction",
    Some(crate::function::napi_callable_finalizer),
    Some(crate::function::napi_callable_call),
  );
  let wrapped_class_id = register_class(rt, c"NapiObject", Some(meta_object_finalizer), None);
  let external_class_id = register_class(rt, c"NapiExternal", Some(external_object_finalizer), None);
  let meta_class_id = register_class(rt, c"NapiMeta", Some(meta_object_finalizer), None);

  // Give `NapiFunction` instances `Function.prototype` so `typeof`, `.call`, `.apply`, `.bind`,
  // `instanceof Function` work natively.
  unsafe {
    let fn_proto = qjs::JS_GetFunctionProto(raw_ctx);
    qjs::JS_SetClassProto(raw_ctx, callable_class_id, fn_proto);
  }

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
        error_message: c"".as_ptr(),
        engine_reserved: ptr::null_mut(),
        engine_error_code: 0,
        error_code: Status::napi_ok,
      },
      callable_class_id,
      wrapped_class_id,
      external_class_id,
      meta_class_id,
      builtins: CachedBuiltins::default(),
      instance_data: None,
      cleanup_hooks: Vec::new(),
      async_cleanup_hooks: Vec::new(),
      next_async_cleanup_id: 1,
      tsfns: Vec::new(),
      loop_tx,
      module_filename: None,
      loaded_addons: rustc_hash::FxHashMap::default(),
      external_memory: 0,
      torn_down: AtomicBool::new(false),
      pending_finalizers: VecDeque::new(),
    }),
  });

  // Start one lightweight persistent pump on the realm's VM loop to handle
  // AsyncWork completions, ThreadsafeFunction calls, and posted finalizers.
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
      while pump_ctx.execute_pending_job() {}
      process_loop_event(&pump_ctx, &pump_env, first);
      while pump_ctx.execute_pending_job() {}
      // Batch-drain any queued events under the same runtime lock acquisition.
      while let Ok(next) = loop_rx.try_recv() {
        if pump_env.is_torn_down() {
          break;
        }
        process_loop_event(&pump_ctx, &pump_env, next);
        while pump_ctx.execute_pending_job() {}
      }
    }
  });

  let _ = ctx.store_userdata(NapiEnvUd {
    env: Arc::clone(&env_arc),
  });
  env_arc
}

fn process_loop_event(ctx: &Ctx<'_>, env_box: &Arc<NapiEnvBox>, event: NapiLoopEvent) {
  let env = unsafe { env_box.get_mut() };
  match event {
    NapiLoopEvent::AsyncWorkComplete { work, status } => {
      unsafe { crate::async_work::complete_async_work(ctx, env, work, status) };
    },
    NapiLoopEvent::TsfnDrain(tsfn) => {
      unsafe { tsfn.drain_on_js_thread(ctx, env) };
    },
    NapiLoopEvent::PostFinalizer {
      finalize_cb,
      data,
      hint,
    } => {
      if let Some(cb) = finalize_cb {
        let env_ptr = env.as_napi_env().cast::<sys::node_api_basic_env__>();
        unsafe { cb(env_ptr, data, hint) };
      }
    },
  }
}

/// Tear down the realm's `NapiEnv` (if one was created) while `ctx` is still live.
///
/// Called by the VM loop right before `AsyncContext` drops so `napi_add_env_cleanup_hook`
/// callbacks and finalizers run while JS execution is still valid.
pub fn teardown_env(ctx: &Ctx<'_>) {
  if let Some(ud) = ctx.userdata::<NapiEnvUd>() {
    let env = Arc::clone(&ud.env);
    drop(ud);
    unsafe { env.get_mut().teardown(true) };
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
