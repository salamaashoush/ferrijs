//! Node-API Promises, AsyncWork, ThreadsafeFunction, cleanup hooks, instance data, and runtime metadata.

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use rquickjs::{Ctx, qjs};
use tokio::sync::mpsc;

use crate::env::{
  AsyncCleanupHandle, AsyncCleanupHook, CleanupHook, FinalizerEntry, NapiEnv, NapiEnvBox, NapiLoopEvent, check_arg,
  check_env, js_is_exception, js_undefined, preamble, read_val, report_pending_exception, with_handle_scope,
};
use crate::sys::{
  NAPI_VERSION, Status, ThreadsafeFunctionCallMode, ThreadsafeFunctionReleaseMode, napi_async_cleanup_hook,
  napi_async_cleanup_hook_handle, napi_async_complete_callback, napi_async_execute_callback, napi_async_work,
  napi_cleanup_hook, napi_deferred, napi_env, napi_finalize, napi_node_version, napi_status, napi_threadsafe_function,
  napi_threadsafe_function_call_js, napi_threadsafe_function_call_mode, napi_threadsafe_function_release_mode,
  napi_value, uv_loop_s, uv_run_mode,
};

// --- Promises ---

struct NapiDeferred {
  resolve: qjs::JSValue,
  reject: qjs::JSValue,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_promise(
  env: napi_env,
  deferred: *mut napi_deferred,
  promise: *mut napi_value,
) -> napi_status {
  let env = preamble!(env);
  check_arg!(env, deferred);
  check_arg!(env, promise);
  let mut resolving = [js_undefined(); 2];
  let p = unsafe { qjs::JS_NewPromiseCapability(env.ctx, resolving.as_mut_ptr()) };
  if js_is_exception(p) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  let def = Box::into_raw(Box::new(NapiDeferred {
    resolve: resolving[0],
    reject: resolving[1],
  }));
  unsafe {
    *deferred = def.cast();
    *promise = env.push_value(p);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_resolve_deferred(
  env: napi_env,
  deferred: napi_deferred,
  resolution: napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, deferred);
  let val = read_val!(env, resolution);
  let def = unsafe { Box::from_raw(deferred.cast::<NapiDeferred>()) };
  let mut args = [val];
  let r = unsafe { qjs::JS_Call(env.ctx, def.resolve, js_undefined(), 1, args.as_mut_ptr()) };
  unsafe {
    qjs::JS_FreeValue(env.ctx, def.resolve);
    qjs::JS_FreeValue(env.ctx, def.reject);
  }
  if js_is_exception(r) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { qjs::JS_FreeValue(env.ctx, r) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reject_deferred(
  env: napi_env,
  deferred: napi_deferred,
  rejection: napi_value,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, deferred);
  let val = read_val!(env, rejection);
  let def = unsafe { Box::from_raw(deferred.cast::<NapiDeferred>()) };
  let mut args = [val];
  let r = unsafe { qjs::JS_Call(env.ctx, def.reject, js_undefined(), 1, args.as_mut_ptr()) };
  unsafe {
    qjs::JS_FreeValue(env.ctx, def.resolve);
    qjs::JS_FreeValue(env.ctx, def.reject);
  }
  if js_is_exception(r) {
    return env.set_last_error(Status::napi_pending_exception);
  }
  unsafe { qjs::JS_FreeValue(env.ctx, r) };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_promise(env: napi_env, value: napi_value, is_promise: *mut bool) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, is_promise);
  let val = read_val!(env, value);
  unsafe { *is_promise = qjs::JS_IsPromise(val) };
  Status::napi_ok
}

// --- AsyncWork ---

const WORK_IDLE: u8 = 0;
const WORK_QUEUED: u8 = 1;
const WORK_RUNNING: u8 = 2;
const WORK_CANCELLED: u8 = 3;

/// The half of a work item its worker thread uses. The addon may delete the
/// item as soon as it completes, or is cancelled, while the worker is still
/// on its way in or out, so the worker holds this rather than the item.
struct WorkProgress {
  state: AtomicU8,
  finished: Mutex<bool>,
  done: Condvar,
}

pub(crate) struct NapiAsyncWork {
  id: u64,
  execute: napi_async_execute_callback,
  complete: napi_async_complete_callback,
  data: *mut c_void,
  progress: Arc<WorkProgress>,
}

/// What `execute` is called with, sent to a worker thread.
struct Execution {
  execute: napi_async_execute_callback,
  env: Arc<NapiEnvBox>,
  data: *mut c_void,
}

// SAFETY: Node-API hands `data` to a worker thread for `execute` by contract,
// and `env` only as an opaque pointer `execute` may not call JS through.
unsafe impl Send for Execution {}

impl Execution {
  unsafe fn run(self) {
    if let Some(execute) = self.execute {
      unsafe { execute(self.env.as_napi_env(), self.data) };
    }
  }
}

pub(crate) unsafe fn complete_async_work(
  ctx: &Ctx<'_>,
  env: &mut NapiEnv,
  work: *mut NapiAsyncWork,
  status: napi_status,
) {
  // Read out first: `complete` usually deletes the item.
  let (complete, data) = {
    let item = unsafe { &*work };
    item.progress.state.store(WORK_IDLE, Ordering::Release);
    (item.complete, item.data)
  };
  if let Some(cb) = complete {
    let raw_ctx = env.ctx;
    unsafe {
      with_handle_scope(env, |env| cb(env.as_napi_env(), status, data));
      report_pending_exception(ctx, raw_ctx);
    }
  }
}

/// Whether an addon still owes the realm something: work it queued, or a
/// function another thread may call and that it did not `unref`.
pub(crate) fn keeps_busy(env: &NapiEnv) -> bool {
  !env.works.is_empty()
    || env
      .tsfns
      .iter()
      .filter_map(std::sync::Weak::upgrade)
      .any(|tsfn| tsfn.reffed.load(Ordering::Relaxed) && !tsfn.lock().finalized)
}

/// Cancel the work no thread has started, wait for the rest, and complete it
/// all: a worker still running owns data the finalizers are about to free.
pub(crate) unsafe fn finish_outstanding(env: &mut NapiEnv, ctx: Option<&Ctx<'_>>) {
  let mut works: Vec<(u64, *mut NapiAsyncWork)> = env.works.drain().collect();
  works.sort_unstable_by_key(|(id, _)| *id);
  for (_, work) in works {
    let progress = Arc::clone(&unsafe { &*work }.progress);
    let cancelled = progress
      .state
      .compare_exchange(WORK_QUEUED, WORK_CANCELLED, Ordering::AcqRel, Ordering::Acquire)
      .map_or_else(|state| state == WORK_CANCELLED, |_| true);
    if !cancelled {
      let mut finished = progress.finished.lock().unwrap_or_else(PoisonError::into_inner);
      while !*finished {
        finished = progress.done.wait(finished).unwrap_or_else(PoisonError::into_inner);
      }
    }
    if let Some(ctx) = ctx {
      let status = if cancelled {
        Status::napi_cancelled
      } else {
        Status::napi_ok
      };
      unsafe { complete_async_work(ctx, env, work, status) };
    }
  }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_async_work(
  env: napi_env,
  _async_resource: napi_value,
  async_resource_name: napi_value,
  execute: napi_async_execute_callback,
  complete: napi_async_complete_callback,
  data: *mut c_void,
  result: *mut napi_async_work,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, async_resource_name);
  check_arg!(env, result);
  // `complete` may be null: the work is then only a thread to run on.
  if execute.is_none() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let work = Box::into_raw(Box::new(NapiAsyncWork {
    id: 0,
    execute,
    complete,
    data,
    progress: Arc::new(WorkProgress {
      state: AtomicU8::new(WORK_IDLE),
      finished: Mutex::new(false),
      done: Condvar::new(),
    }),
  }));
  unsafe { *result = work.cast() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_async_work(env: napi_env, work: napi_async_work) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, work);
  let work = unsafe { Box::from_raw(work.cast::<NapiAsyncWork>()) };
  env.works.remove(&work.id);
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_queue_async_work(env: napi_env, work: napi_async_work) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, work);
  let Some(env_arc) = env.arc() else {
    return env.set_last_error(Status::napi_generic_failure);
  };
  env.next_work_id += 1;
  let id = env.next_work_id;
  let item = unsafe { &mut *work.cast::<NapiAsyncWork>() };
  // A completed item may be queued again, and the last run's thread may not
  // have let go of its progress yet.
  item.id = id;
  item.progress = Arc::new(WorkProgress {
    state: AtomicU8::new(WORK_QUEUED),
    finished: Mutex::new(false),
    done: Condvar::new(),
  });
  env.works.insert(id, work.cast());

  let progress = Arc::clone(&item.progress);
  let loop_tx = env.loop_tx.clone();
  let execution = Execution {
    execute: item.execute,
    env: env_arc,
    data: item.data,
  };
  let run = move || {
    if progress
      .state
      .compare_exchange(WORK_QUEUED, WORK_RUNNING, Ordering::AcqRel, Ordering::Acquire)
      .is_err()
    {
      // Cancelled first, and whoever cancelled it completes it.
      return;
    }
    unsafe { execution.run() };
    *progress.finished.lock().unwrap_or_else(PoisonError::into_inner) = true;
    progress.done.notify_all();
    let _ = loop_tx.send(NapiLoopEvent::AsyncWorkComplete {
      id,
      status: Status::napi_ok,
    });
  };

  if let Ok(handle) = tokio::runtime::Handle::try_current() {
    handle.spawn_blocking(run);
  } else {
    std::thread::spawn(run);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_cancel_async_work(env: napi_env, work: napi_async_work) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, work);
  let item = unsafe { &*work.cast::<NapiAsyncWork>() };
  if item
    .progress
    .state
    .compare_exchange(WORK_QUEUED, WORK_CANCELLED, Ordering::AcqRel, Ordering::Acquire)
    .is_err()
  {
    return env.set_last_error(Status::napi_generic_failure);
  }
  let _ = env.loop_tx.send(NapiLoopEvent::AsyncWorkComplete {
    id: item.id,
    status: Status::napi_cancelled,
  });
  Status::napi_ok
}

// --- ThreadsafeFunction (`napi_threadsafe_function`) ---

struct TsfnState {
  queue: VecDeque<*mut c_void>,
  thread_count: usize,
  closing: bool,
  aborted: bool,
  finalized: bool,
  scheduled: bool,
}

unsafe impl Send for TsfnState {}

pub(crate) struct NapiTsfn {
  loop_tx: mpsc::UnboundedSender<NapiLoopEvent>,
  max_queue_size: usize,
  /// Strong `JSValue` when `func` was provided; freed on VM thread at finalize.
  func: Mutex<Option<qjs::JSValue>>,
  context: *mut c_void,
  call_js_cb: napi_threadsafe_function_call_js,
  finalize_cb: napi_finalize,
  finalize_data: *mut c_void,
  state: Mutex<TsfnState>,
  cv: Condvar,
  reffed: AtomicBool,
  /// The count the addon's handle stands for. Given up once the function is
  /// finalized and no thread it was given to can still use the handle.
  handle: Mutex<Option<Arc<NapiTsfn>>>,
}

unsafe impl Send for NapiTsfn {}
unsafe impl Sync for NapiTsfn {}

/// Borrow the function behind a handle the addon holds, keeping it alive for
/// the call even if another thread gives up the last use meanwhile.
unsafe fn borrow_tsfn(func: napi_threadsafe_function) -> Arc<NapiTsfn> {
  unsafe {
    Arc::increment_strong_count(func.cast::<NapiTsfn>());
    Arc::from_raw(func.cast::<NapiTsfn>())
  }
}

impl NapiTsfn {
  fn lock(&self) -> MutexGuard<'_, TsfnState> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Drop the handle's own count when nothing can use the handle any more.
  /// The caller holds another.
  fn release_handle_if_unused(&self, state: &TsfnState) {
    if state.finalized && state.thread_count == 0 {
      drop(self.handle.lock().unwrap_or_else(PoisonError::into_inner).take());
    }
  }

  /// One thread is told the function is closing, which ends its use of it.
  fn refuse_closing(&self, state: &mut TsfnState) -> napi_status {
    if state.thread_count == 0 {
      return Status::napi_invalid_arg;
    }
    state.thread_count -= 1;
    self.release_handle_if_unused(state);
    Status::napi_closing
  }

  pub(crate) unsafe fn drain_on_js_thread(self: &Arc<Self>, ctx: &Ctx<'_>, env: &mut NapiEnv) {
    loop {
      let (batch, aborted, should_finalize) = {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let items: Vec<*mut c_void> = st.queue.drain(..).collect();
        if !items.is_empty() && self.max_queue_size > 0 {
          self.cv.notify_all();
        }
        let fin = st.closing && st.queue.is_empty() && !st.finalized;
        if fin {
          st.finalized = true;
        }
        if items.is_empty() {
          st.scheduled = false;
        }
        (items, st.aborted, fin)
      };

      for data in batch {
        unsafe { self.invoke_one(ctx, env, data, aborted) };
      }

      if should_finalize {
        unsafe { self.run_finalize(env, Some(ctx)) };
        return;
      }

      // Check if more items arrived while invoking JS.
      let more = {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !st.queue.is_empty() || (st.closing && !st.finalized) {
          true
        } else {
          st.scheduled = false;
          false
        }
      };
      if !more {
        return;
      }
    }
  }

  unsafe fn invoke_one(&self, ctx: &Ctx<'_>, env: &mut NapiEnv, data: *mut c_void, aborted: bool) {
    let raw_ctx = env.ctx;
    if aborted || env.is_torn_down() {
      if let Some(cb) = self.call_js_cb {
        unsafe { cb(ptr::null_mut(), ptr::null_mut(), self.context, data) };
      }
      return;
    }
    let js_func = *self.func.lock().unwrap_or_else(PoisonError::into_inner);
    unsafe {
      with_handle_scope(env, |env| {
        let env_ptr = env.as_napi_env();
        let func_handle = match js_func {
          Some(f) => {
            let dup = qjs::JS_DupValue(env.ctx, f);
            env.push_value(dup)
          },
          None => ptr::null_mut(),
        };
        if let Some(cb) = self.call_js_cb {
          cb(env_ptr, func_handle, self.context, data);
        } else if let Some(f) = js_func {
          let r = qjs::JS_Call(env.ctx, f, js_undefined(), 0, ptr::null_mut());
          if !js_is_exception(r) {
            qjs::JS_FreeValue(env.ctx, r);
          }
        }
      });
      report_pending_exception(ctx, raw_ctx);
    }
  }

  unsafe fn run_finalize(&self, env: &mut NapiEnv, ctx: Option<&Ctx<'_>>) {
    let func = self.func.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(func) = func {
      unsafe { qjs::JS_FreeValueRT(env.rt, func) };
    }
    if let Some(finalize) = self.finalize_cb {
      unsafe {
        with_handle_scope(env, |env| finalize(env.as_napi_env(), self.finalize_data, self.context));
        if let Some(ctx) = ctx {
          report_pending_exception(ctx, env.ctx);
        }
      }
    }
    self.release_handle_if_unused(&self.lock());
  }

  /// Close the function under every thread still using it. Their next call
  /// is told so; what they had queued is handed back with no environment.
  pub(crate) unsafe fn teardown_on_env_exit(&self, env: &mut NapiEnv) {
    let (remaining, finalize) = {
      let mut st = self.lock();
      st.closing = true;
      st.aborted = true;
      self.cv.notify_all();
      let items: Vec<*mut c_void> = st.queue.drain(..).collect();
      (items, !std::mem::replace(&mut st.finalized, true))
    };
    for data in remaining {
      if let Some(cb) = self.call_js_cb {
        unsafe { cb(ptr::null_mut(), ptr::null_mut(), self.context, data) };
      }
    }
    if finalize {
      unsafe { self.run_finalize(env, None) };
    }
  }
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn napi_create_threadsafe_function(
  env: napi_env,
  func: napi_value,
  _async_resource: napi_value,
  async_resource_name: napi_value,
  max_queue_size: usize,
  initial_thread_count: usize,
  thread_finalize_data: *mut c_void,
  thread_finalize_cb: napi_finalize,
  context: *mut c_void,
  call_js_cb: napi_threadsafe_function_call_js,
  result: *mut napi_threadsafe_function,
) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, async_resource_name);
  check_arg!(env, result);
  if initial_thread_count == 0 {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  // Per modern Node-API (Node >= 10.17, Bun, Deno, napi-rs v3): `func` may be NULL when `call_js_cb` is set.
  if func.is_null() && call_js_cb.is_none() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let func_val = if func.is_null() {
    None
  } else {
    let f = read_val!(env, func);
    if !unsafe { qjs::JS_IsFunction(env.ctx, f) } {
      return env.set_last_error(Status::napi_function_expected);
    }
    Some(unsafe { qjs::JS_DupValue(env.ctx, f) })
  };
  let tsfn = Arc::new(NapiTsfn {
    loop_tx: env.loop_tx.clone(),
    max_queue_size,
    func: Mutex::new(func_val),
    context,
    call_js_cb,
    finalize_cb: thread_finalize_cb,
    finalize_data: thread_finalize_data,
    state: Mutex::new(TsfnState {
      queue: VecDeque::new(),
      thread_count: initial_thread_count,
      closing: false,
      aborted: false,
      finalized: false,
      scheduled: false,
    }),
    cv: Condvar::new(),
    reffed: AtomicBool::new(true),
    handle: Mutex::new(None),
  });
  env.tsfns.push(Arc::downgrade(&tsfn));
  *tsfn.handle.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&tsfn));
  unsafe { *result = Arc::as_ptr(&tsfn).cast_mut().cast() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_threadsafe_function_context(
  func: napi_threadsafe_function,
  result: *mut *mut c_void,
) -> napi_status {
  if func.is_null() || result.is_null() {
    return Status::napi_invalid_arg;
  }
  let tsfn = unsafe { &*func.cast::<NapiTsfn>() };
  unsafe { *result = tsfn.context };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_call_threadsafe_function(
  func: napi_threadsafe_function,
  data: *mut c_void,
  is_blocking: napi_threadsafe_function_call_mode,
) -> napi_status {
  if func.is_null() {
    return Status::napi_invalid_arg;
  }
  let tsfn = unsafe { borrow_tsfn(func) };
  let mut st = tsfn.lock();
  loop {
    if st.closing || st.aborted {
      return tsfn.refuse_closing(&mut st);
    }
    if tsfn.max_queue_size == 0 || st.queue.len() < tsfn.max_queue_size {
      break;
    }
    if is_blocking == ThreadsafeFunctionCallMode::nonblocking {
      return Status::napi_queue_full;
    }
    st = tsfn.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
  }
  st.queue.push_back(data);
  if !st.scheduled {
    st.scheduled = tsfn.loop_tx.send(NapiLoopEvent::TsfnDrain(Arc::clone(&tsfn))).is_ok();
    if !st.scheduled {
      st.queue.pop_back();
      return tsfn.refuse_closing(&mut st);
    }
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_acquire_threadsafe_function(func: napi_threadsafe_function) -> napi_status {
  if func.is_null() {
    return Status::napi_invalid_arg;
  }
  let tsfn = unsafe { borrow_tsfn(func) };
  let mut st = tsfn.lock();
  if st.closing || st.aborted {
    return Status::napi_closing;
  }
  st.thread_count += 1;
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_release_threadsafe_function(
  func: napi_threadsafe_function,
  mode: napi_threadsafe_function_release_mode,
) -> napi_status {
  if func.is_null() {
    return Status::napi_invalid_arg;
  }
  let tsfn = unsafe { borrow_tsfn(func) };
  let mut st = tsfn.lock();
  if st.thread_count == 0 {
    return Status::napi_invalid_arg;
  }
  st.thread_count -= 1;
  if mode == ThreadsafeFunctionReleaseMode::abort {
    st.aborted = true;
  }
  if st.thread_count == 0 || st.aborted {
    st.closing = true;
    tsfn.cv.notify_all();
  }
  if st.closing && !st.scheduled && !st.finalized {
    st.scheduled = tsfn.loop_tx.send(NapiLoopEvent::TsfnDrain(Arc::clone(&tsfn))).is_ok();
  }
  tsfn.release_handle_if_unused(&st);
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_ref_threadsafe_function(env: napi_env, func: napi_threadsafe_function) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, func);
  let tsfn = unsafe { &*func.cast::<NapiTsfn>() };
  tsfn.reffed.store(true, Ordering::Relaxed);
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_unref_threadsafe_function(env: napi_env, func: napi_threadsafe_function) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, func);
  let tsfn = unsafe { &*func.cast::<NapiTsfn>() };
  tsfn.reffed.store(false, Ordering::Relaxed);
  Status::napi_ok
}

// --- Cleanup Hooks, Instance Data, Runtime Version, External Memory ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_add_env_cleanup_hook(
  env: napi_env,
  fun: napi_cleanup_hook,
  arg: *mut c_void,
) -> napi_status {
  let env = check_env!(env);
  if fun.is_none() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  env.cleanup_hooks.push(CleanupHook { fun, arg });
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_remove_env_cleanup_hook(
  env: napi_env,
  fun: napi_cleanup_hook,
  arg: *mut c_void,
) -> napi_status {
  let env = check_env!(env);
  if let Some(pos) = env.cleanup_hooks.iter().rposition(|h| {
    // Compare function pointer addresses as raw pointers per Node-API spec (`napi_remove_env_cleanup_hook`).
    let a = h.fun.map_or(0usize, |f| f as *const () as usize);
    let b = fun.map_or(0usize, |f| f as *const () as usize);
    a == b && h.arg == arg
  }) {
    env.cleanup_hooks.remove(pos);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_add_async_cleanup_hook(
  env: napi_env,
  hook: napi_async_cleanup_hook,
  arg: *mut c_void,
  remove_handle: *mut napi_async_cleanup_hook_handle,
) -> napi_status {
  let env = check_env!(env);
  if hook.is_none() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let id = env.next_async_cleanup_id;
  env.next_async_cleanup_id += 1;
  env.async_cleanup_hooks.push(AsyncCleanupHook {
    id,
    hook,
    arg,
    removed: false,
  });
  if !remove_handle.is_null() {
    let Some(env_arc) = env.arc() else {
      return env.set_last_error(Status::napi_generic_failure);
    };
    let h = Box::into_raw(Box::new(AsyncCleanupHandle { env: env_arc, id }));
    unsafe { *remove_handle = h.cast() };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_remove_async_cleanup_hook(remove_handle: napi_async_cleanup_hook_handle) -> napi_status {
  if remove_handle.is_null() {
    return Status::napi_invalid_arg;
  }
  let handle = unsafe { Box::from_raw(remove_handle.cast::<AsyncCleanupHandle>()) };
  if !handle.env.is_torn_down() {
    let env = unsafe { handle.env.get_mut() };
    for h in &mut env.async_cleanup_hooks {
      if h.id == handle.id {
        h.removed = true;
        break;
      }
    }
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_instance_data(
  env: napi_env,
  data: *mut c_void,
  finalize_cb: napi_finalize,
  finalize_hint: *mut c_void,
) -> napi_status {
  let env = check_env!(env);
  // Replacing it does not finalize what was there: the addon still has it.
  env.instance_data = Some(FinalizerEntry {
    data,
    finalize_cb,
    finalize_hint,
  });
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_instance_data(env: napi_env, data: *mut *mut c_void) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, data);
  unsafe {
    *data = env.instance_data.as_ref().map_or(ptr::null_mut(), |e| e.data);
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_adjust_external_memory(
  env: napi_env,
  change_in_bytes: i64,
  adjusted_value: *mut i64,
) -> napi_status {
  let env = check_env!(env);
  env.external_memory = env.external_memory.saturating_add(change_in_bytes);
  if !adjusted_value.is_null() {
    unsafe { *adjusted_value = env.external_memory };
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_version(env: napi_env, result: *mut u32) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  unsafe { *result = NAPI_VERSION };
  Status::napi_ok
}

struct SyncNodeVersion(napi_node_version);
unsafe impl Sync for SyncNodeVersion {}

static NODE_VERSION: SyncNodeVersion = SyncNodeVersion(napi_node_version {
  major: ferrijs_std::identity::NODE_RELEASE[0],
  minor: ferrijs_std::identity::NODE_RELEASE[1],
  patch: ferrijs_std::identity::NODE_RELEASE[2],
  release: c"node".as_ptr(),
});

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_node_version(env: napi_env, version: *mut *const napi_node_version) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, version);
  unsafe { *version = &raw const NODE_VERSION.0 };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_get_module_file_name(env: napi_env, result: *mut *const c_char) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, result);
  unsafe {
    *result = env.module_filename.as_ref().map_or(c"".as_ptr(), |s| s.as_ptr());
  }
  Status::napi_ok
}

// --- libuv stubs (ferrijs runs on Tokio, not libuv) ---

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_uv_event_loop(env: napi_env, loop_: *mut *mut uv_loop_s) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, loop_);
  unsafe { *loop_ = ptr::null_mut() };
  env.set_last_error(Status::napi_generic_failure)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_run(_loop: *mut uv_loop_s, _mode: uv_run_mode) -> c_int {
  0
}
