//! Node-API Promises, AsyncWork, ThreadsafeFunction, cleanup hooks, instance data, and runtime metadata.

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use rquickjs::{Ctx, qjs};
use tokio::sync::mpsc;

use crate::env::{
  AsyncCleanupHandle, AsyncCleanupHook, CleanupHook, FinalizerEntry, NapiEnv, NapiEnvBox, NapiLoopEvent, check_arg,
  check_env, js_is_exception, js_undefined, read_val, report_pending_exception, with_handle_scope,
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
  let env = check_env!(env);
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

const WORK_CREATED: u8 = 0;
const WORK_QUEUED: u8 = 1;
const WORK_RUNNING: u8 = 2;
const WORK_CANCELLED: u8 = 3;
const WORK_COMPLETED: u8 = 4;

pub(crate) struct NapiAsyncWork {
  env: Arc<NapiEnvBox>,
  loop_tx: mpsc::UnboundedSender<NapiLoopEvent>,
  execute: napi_async_execute_callback,
  complete: napi_async_complete_callback,
  data: *mut c_void,
  state: AtomicU8,
}

// SAFETY: `NapiAsyncWork` is specifically designed to run `execute` on a worker thread
// and `complete` back on the JS event-loop thread, per the Node-API AsyncWork contract.
unsafe impl Send for NapiAsyncWork {}
unsafe impl Sync for NapiAsyncWork {}

struct WorkPtr(*mut NapiAsyncWork);
unsafe impl Send for WorkPtr {}

pub(crate) unsafe fn complete_async_work(
  ctx: &Ctx<'_>,
  env: &mut NapiEnv,
  work_ptr: *mut NapiAsyncWork,
  status: napi_status,
) {
  if work_ptr.is_null() {
    return;
  }
  let complete = unsafe { (*work_ptr).complete };
  let data = unsafe { (*work_ptr).data };
  unsafe { (*work_ptr).state.store(WORK_COMPLETED, Ordering::Release) };
  if let Some(cb) = complete {
    let raw_ctx = env.ctx;
    unsafe {
      with_handle_scope(env, |env| {
        let env_ptr = env.as_napi_env();
        cb(env_ptr, status, data);
      });
      report_pending_exception(ctx, raw_ctx);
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
  if execute.is_none() || complete.is_none() {
    return env.set_last_error(Status::napi_invalid_arg);
  }
  let Some(env_arc) = env.arc() else {
    return env.set_last_error(Status::napi_generic_failure);
  };
  let work = Box::into_raw(Box::new(NapiAsyncWork {
    env: env_arc,
    loop_tx: env.loop_tx.clone(),
    execute,
    complete,
    data,
    state: AtomicU8::new(WORK_CREATED),
  }));
  unsafe { *result = work.cast() };
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_async_work(env: napi_env, work: napi_async_work) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, work);
  drop(unsafe { Box::from_raw(work.cast::<NapiAsyncWork>()) });
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_queue_async_work(env: napi_env, work: napi_async_work) -> napi_status {
  let env = check_env!(env);
  check_arg!(env, work);
  let w = unsafe { &*work.cast::<NapiAsyncWork>() };
  w.state.store(WORK_QUEUED, Ordering::Release);
  let work_ptr = WorkPtr(work.cast());

  let run = move || {
    let work_ptr = work_ptr;
    let w = unsafe { &*work_ptr.0 };
    if w
      .state
      .compare_exchange(WORK_QUEUED, WORK_RUNNING, Ordering::AcqRel, Ordering::Acquire)
      .is_err()
    {
      // Cancelled before worker started: `napi_cancel_async_work` already scheduled completion.
      return;
    }
    if let Some(exec) = w.execute {
      let env_ptr = w.env.as_napi_env();
      unsafe { exec(env_ptr, w.data) };
    }
    let _ = w.loop_tx.send(NapiLoopEvent::AsyncWorkComplete {
      work: work_ptr.0,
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
  let w = unsafe { &*work.cast::<NapiAsyncWork>() };
  if w
    .state
    .compare_exchange(WORK_QUEUED, WORK_CANCELLED, Ordering::AcqRel, Ordering::Acquire)
    .is_ok()
  {
    let _ = w.loop_tx.send(NapiLoopEvent::AsyncWorkComplete {
      work: work.cast(),
      status: Status::napi_cancelled,
    });
    Status::napi_ok
  } else {
    env.set_last_error(Status::napi_generic_failure)
  }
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
  env: Arc<NapiEnvBox>,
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
  /// Keeps the self-`Arc` alive until finalized (released via `Arc::from_raw` on finalize).
  self_ptr: Mutex<Option<*const NapiTsfn>>,
}

unsafe impl Send for NapiTsfn {}
unsafe impl Sync for NapiTsfn {}

impl NapiTsfn {
  pub(crate) unsafe fn drain_on_js_thread(self: &Arc<Self>, ctx: &Ctx<'_>, env: &mut NapiEnv) {
    loop {
      let (batch, aborted, should_finalize) = {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
        unsafe { self.run_finalize(env, true) };
        return;
      }

      // Check if more items arrived while invoking JS.
      let more = {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
    let js_func = *self.func.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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

  unsafe fn run_finalize(&self, env: &mut NapiEnv, _ctx_alive: bool) {
    let func_val = self
      .func
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .take();
    if let Some(f) = func_val {
      unsafe { qjs::JS_FreeValueRT(env.rt, f) };
    }
    if let Some(fcb) = self.finalize_cb {
      let env_ptr = env.as_napi_env();
      unsafe { fcb(env_ptr, self.finalize_data, self.context) };
    }
    // Release the owning `Arc` created in `napi_create_threadsafe_function`.
    let raw = self
      .self_ptr
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .take();
    if let Some(p) = raw {
      drop(unsafe { Arc::from_raw(p) });
    }
  }

  pub(crate) unsafe fn teardown_on_env_exit(&self, env: &mut NapiEnv, ctx_alive: bool) {
    let (remaining, should_finalize) = {
      let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
      st.closing = true;
      st.aborted = true;
      self.cv.notify_all();
      let items: Vec<*mut c_void> = st.queue.drain(..).collect();
      let fin = !st.finalized;
      st.finalized = true;
      (items, fin)
    };
    for data in remaining {
      if let Some(cb) = self.call_js_cb {
        unsafe { cb(ptr::null_mut(), ptr::null_mut(), self.context, data) };
      }
    }
    if should_finalize {
      unsafe { self.run_finalize(env, ctx_alive) };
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
  let Some(env_arc) = env.arc() else {
    if let Some(f) = func_val {
      unsafe { qjs::JS_FreeValue(env.ctx, f) };
    }
    return env.set_last_error(Status::napi_generic_failure);
  };
  let tsfn = Arc::new(NapiTsfn {
    env: env_arc,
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
    self_ptr: Mutex::new(None),
  });
  env.tsfns.push(Arc::downgrade(&tsfn));
  let raw = Arc::into_raw(tsfn);
  unsafe {
    *(*raw)
      .self_ptr
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(raw);
    *result = raw.cast_mut().cast();
  }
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
  // Borrow without decrementing the strong count.
  let tsfn_ref = unsafe { &*func.cast::<NapiTsfn>() };
  if tsfn_ref.env.is_torn_down() {
    return Status::napi_closing;
  }
  let mut st = tsfn_ref.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
  loop {
    if st.closing || st.aborted {
      return Status::napi_closing;
    }
    if tsfn_ref.max_queue_size > 0 && st.queue.len() >= tsfn_ref.max_queue_size {
      if is_blocking == ThreadsafeFunctionCallMode::nonblocking {
        return Status::napi_queue_full;
      }
      st = tsfn_ref.cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
      continue;
    }
    break;
  }
  st.queue.push_back(data);
  if !st.scheduled {
    st.scheduled = true;
    unsafe { Arc::increment_strong_count(func.cast::<NapiTsfn>()) };
    let arc = unsafe { Arc::from_raw(func.cast::<NapiTsfn>()) };
    if tsfn_ref.loop_tx.send(NapiLoopEvent::TsfnDrain(arc)).is_err() {
      st.scheduled = false;
      return Status::napi_closing;
    }
  }
  Status::napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_acquire_threadsafe_function(func: napi_threadsafe_function) -> napi_status {
  if func.is_null() {
    return Status::napi_invalid_arg;
  }
  let tsfn = unsafe { &*func.cast::<NapiTsfn>() };
  let mut st = tsfn.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
  let tsfn = unsafe { &*func.cast::<NapiTsfn>() };
  let mut st = tsfn.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
  if st.thread_count == 0 {
    return Status::napi_invalid_arg;
  }
  st.thread_count -= 1;
  if mode == ThreadsafeFunctionReleaseMode::abort {
    st.closing = true;
    st.aborted = true;
    tsfn.cv.notify_all();
  }
  if st.thread_count == 0 {
    st.closing = true;
    tsfn.cv.notify_all();
  }
  if (st.closing || st.aborted) && !st.scheduled && !st.finalized {
    st.scheduled = true;
    unsafe { Arc::increment_strong_count(func.cast::<NapiTsfn>()) };
    let arc = unsafe { Arc::from_raw(func.cast::<NapiTsfn>()) };
    let _ = tsfn.loop_tx.send(NapiLoopEvent::TsfnDrain(arc));
  }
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
  if let Some(prev) = env.instance_data.take()
    && let Some(cb) = prev.finalize_cb
  {
    let env_ptr = env.as_napi_env();
    unsafe { cb(env_ptr, prev.data, prev.finalize_hint) };
  }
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
  major: 22,
  minor: 0,
  patch: 0,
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
