#![cfg(all(feature = "napi", unix))]
#![allow(clippy::expect_used, clippy::unwrap_used)]
//! Node-API behaviour Node's own suite (`test/js-native-api`,
//! `test/node-api`) holds an implementation to, where getting it wrong
//! corrupts memory or runs JS that Node would not.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use ferrijs::{Permissions, RealmOptions, RunOptions, Runtime};
use serde_json::{Value, json};

const PRELUDE: &str = r"
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <pthread.h>
#include <unistd.h>
typedef struct napi_env__* napi_env; typedef struct napi_value__* napi_value; typedef struct napi_ref__* napi_ref;
typedef struct napi_callback_info__* napi_callback_info; typedef struct napi_async_work__* napi_async_work;
typedef struct napi_threadsafe_function__* napi_threadsafe_function; typedef struct napi_deferred__* napi_deferred;
typedef int napi_status; typedef napi_value (*napi_callback)(napi_env, napi_callback_info);
typedef void (*napi_finalize)(napi_env, void*, void*);
typedef struct { const char* error_message; void* engine_reserved; uint32_t engine_error_code; napi_status error_code; } napi_extended_error_info;
#define A(name, ...) extern napi_status name(napi_env, __VA_ARGS__)
A(napi_create_function, const char*, size_t, napi_callback, void*, napi_value*);
A(napi_set_named_property, napi_value, const char*, napi_value);
A(napi_get_cb_info, napi_callback_info, size_t*, napi_value*, napi_value*, void**);
A(napi_create_int32, int32_t, napi_value*); A(napi_get_boolean, bool, napi_value*); A(napi_get_undefined, napi_value*);
A(napi_create_string_utf8, const char*, size_t, napi_value*); A(napi_throw_error, const char*, const char*);
A(napi_call_function, napi_value, napi_value, size_t, const napi_value*, napi_value*);
A(napi_get_and_clear_last_exception, napi_value*); A(napi_get_last_error_info, const napi_extended_error_info**);
A(napi_wrap, napi_value, void*, napi_finalize, void*, napi_ref*); A(napi_add_finalizer, napi_value, void*, napi_finalize, void*, napi_ref*);
A(napi_create_reference, napi_value, uint32_t, napi_ref*); A(napi_delete_reference, napi_ref); A(napi_get_reference_value, napi_ref, napi_value*);
A(napi_reference_unref, napi_ref, uint32_t*); A(napi_reference_ref, napi_ref, uint32_t*);
A(napi_set_instance_data, void*, napi_finalize, void*); A(napi_get_instance_data, void**);
A(napi_create_async_work, napi_value, napi_value, void (*)(napi_env, void*), void (*)(napi_env, napi_status, void*), void*, napi_async_work*);
A(napi_queue_async_work, napi_async_work); A(napi_cancel_async_work, napi_async_work); A(napi_delete_async_work, napi_async_work);
A(napi_create_bigint_words, int, size_t, const uint64_t*, napi_value*);
A(napi_create_external_arraybuffer, void*, size_t, napi_finalize, void*, napi_value*);
A(node_api_create_sharedarraybuffer, size_t, void**, napi_value*); A(node_api_is_sharedarraybuffer, napi_value, bool*);
A(node_api_set_prototype, napi_value, napi_value); A(napi_create_typedarray, int, size_t, napi_value, size_t, napi_value*);
extern napi_status napi_create_threadsafe_function(napi_env, napi_value, napi_value, napi_value, size_t, size_t, void*, napi_finalize, void*, void (*)(napi_env, napi_value, void*, void*), napi_threadsafe_function*);
extern napi_status napi_call_threadsafe_function(napi_threadsafe_function, void*, int);
extern napi_status napi_release_threadsafe_function(napi_threadsafe_function, int);
#define ARGS(n) size_t argc = n; napi_value argv[n], self; void* data; napi_get_cb_info(env, info, &argc, argv, &self, &data)
#define EXPORT(fn) do { napi_value f; napi_create_function(env, #fn, (size_t)-1, fn, NULL, &f); napi_set_named_property(env, exports, #fn, f); } while (0)
#define F(name) static napi_value name(napi_env env, napi_callback_info info)
static napi_value num(napi_env env, int n) { napi_value v; napi_create_int32(env, n, &v); return v; }
";

const ADDON: &str = r#"
static int finalized = 0;
static void count(napi_env env, void* d, void* h) { finalized++; }
/* For the finalizers nothing counts: every test shares this library. */
static void uncounted(napi_env env, void* d, void* h) {}
F(finalizedCount) { return num(env, finalized); }

/* Two finalizers over one allocation, each deleting both references. */
typedef struct { napi_ref a, b; } Twice;
static int freed = 0;
static void free_twice(napi_env env, void* d, void* h) { Twice* t = d; napi_delete_reference(env, t->a); napi_delete_reference(env, t->b); freed++; free(t); }
F(wrapTwice) { ARGS(1); Twice* t = calloc(1, sizeof *t); napi_wrap(env, argv[0], t, free_twice, NULL, &t->a); napi_add_finalizer(env, argv[0], t, free_twice, NULL, &t->b); return NULL; }
F(freedCount) { return num(env, freed); }
F(cancelled) { ARGS(1); napi_ref r; napi_add_finalizer(env, argv[0], NULL, count, NULL, &r); napi_delete_reference(env, r); return NULL; }

static napi_ref on_finalize;
static void call_js(napi_env env, void* d, void* h) { napi_value f, u, r; napi_get_reference_value(env, on_finalize, &f); napi_get_undefined(env, &u); napi_call_function(env, u, f, 0, NULL, &r); }
F(finalizeInto) { ARGS(2); napi_create_reference(env, argv[1], 1, &on_finalize); napi_add_finalizer(env, argv[0], NULL, call_js, NULL, NULL); return NULL; }

F(callWhilePending) { ARGS(1); napi_value u, r; napi_get_undefined(env, &u); napi_throw_error(env, NULL, "first");
  int status = napi_call_function(env, u, argv[0], 0, NULL, &r); napi_get_and_clear_last_exception(env, &r); return num(env, status); }
F(messageWhenOk) { const napi_extended_error_info* e; napi_value r; napi_get_undefined(env, &r); napi_get_last_error_info(env, &e); napi_get_boolean(env, e->error_message == NULL, &r); return r; }

static napi_ref kept;
F(weak) { ARGS(1); napi_create_reference(env, argv[0], 1, &kept); napi_reference_unref(env, kept, NULL); return NULL; }
F(weakValue) { napi_value v; napi_get_reference_value(env, kept, &v); return v; }
F(reviveCount) { uint32_t n = 99; napi_reference_ref(env, kept, &n); return num(env, (int)n); }

static void slow(napi_env env, void* d) { usleep(30000); ++*(int*)d; }
static void none(napi_env env, void* d) {}
static void fired(napi_env env, napi_status s, void* d) { }
F(noComplete) { napi_value n; napi_async_work w; napi_create_string_utf8(env, "w", 1, &n); int s = napi_create_async_work(env, NULL, n, none, NULL, NULL, &w); if (!s) napi_delete_async_work(env, w); return num(env, s); }
typedef struct { napi_async_work work; } Job;
static int cancelledJobs = 0;
static void drop_job(napi_env env, napi_status s, void* d) { Job* j = d; if (s == 11) cancelledJobs++; napi_delete_async_work(env, j->work); free(j); }
F(cancelMany) { for (int i = 0; i < 2000; i++) { napi_value n; Job* j = calloc(1, sizeof *j); napi_create_string_utf8(env, "w", 1, &n); napi_create_async_work(env, NULL, n, none, drop_job, j, &j->work); napi_queue_async_work(env, j->work); napi_cancel_async_work(env, j->work); } return NULL; }

F(negative) { uint64_t w[2] = { 5, 1 }; napi_value v; napi_create_bigint_words(env, 1, 2, w, &v); return v; }
F(hugeBigint) { uint64_t w = 1; napi_value v = NULL; return num(env, napi_create_bigint_words(env, 0, (size_t)INT32_MAX + 1, &w, &v)); }
F(shared) { void* p; napi_value v; bool is; node_api_create_sharedarraybuffer(env, 4, &p, &v); ((char*)p)[1] = 7; node_api_is_sharedarraybuffer(env, v, &is); return is ? v : NULL; }
F(halves) { ARGS(1); napi_value v = NULL; napi_create_typedarray(env, 11, 2, argv[0], 0, &v); return v; }
F(reproto) { ARGS(2); node_api_set_prototype(env, argv[0], argv[1]); return argv[0]; }
F(nullBuffer) { napi_value v; napi_create_external_arraybuffer(env, NULL, 100, uncounted, NULL, &v); return v; }

/* A thread that outlives the function it was given. */
static napi_threadsafe_function fn;
static volatile int lastStatus = -1;
static void ignore(napi_env env, napi_value f, void* c, void* d) {}
static void* late(void* arg) { usleep(20000); lastStatus = napi_call_threadsafe_function(fn, NULL, 1); return NULL; }
F(abortUnderThread) { napi_value n; pthread_t t; napi_create_string_utf8(env, "t", 1, &n);
  napi_create_threadsafe_function(env, NULL, NULL, n, 0, 2, NULL, uncounted, NULL, ignore, &fn); pthread_create(&t, NULL, late, NULL); pthread_detach(t);
  napi_release_threadsafe_function(fn, 1); return NULL; }
F(lateStatus) { return num(env, lastStatus); }

/* What ending the realm still owes, written where the test can read it. */
static int* ledger;
static void owed(napi_env env, void* d) { ((volatile int*)d)[2] = 1; usleep(30000); ++*(int*)d; }
static void settle(napi_env env, void* d, void* h) { ledger[1] = ledger[0]; }
F(oweAtTeardown) { ARGS(1); napi_value n; napi_async_work w; ledger = (int*)calloc(3, sizeof(int)); napi_create_string_utf8(env, "w", 1, &n);
  napi_add_finalizer(env, argv[0], NULL, settle, NULL, NULL); napi_create_async_work(env, NULL, n, owed, fired, ledger, &w); napi_queue_async_work(env, w);
  /* A realm that ends first cancels the work instead, as Node does. */
  while (!((volatile int*)ledger)[2]) usleep(1000); return NULL; }
__attribute__((visibility("default"))) int ledger_settled(void) { return ledger ? ledger[1] : -1; }

__attribute__((visibility("default"))) napi_value napi_register_module_v1(napi_env env, napi_value exports) {
  EXPORT(finalizedCount); EXPORT(wrapTwice); EXPORT(freedCount); EXPORT(cancelled); EXPORT(finalizeInto); EXPORT(callWhilePending);
  EXPORT(messageWhenOk); EXPORT(weak); EXPORT(weakValue); EXPORT(reviveCount); EXPORT(noComplete); EXPORT(cancelMany); EXPORT(negative);
  EXPORT(hugeBigint); EXPORT(shared); EXPORT(halves); EXPORT(reproto); EXPORT(nullBuffer); EXPORT(abortUnderThread); EXPORT(lateStatus); EXPORT(oweAtTeardown);
  return exports;
}
__attribute__((visibility("default"))) int32_t node_api_module_get_api_version_v1(void) { return 10; }
"#;

const INSTANCE: &str = r#"
static int mine;
F(setInstance) { ARGS(1); napi_set_instance_data(env, &mine, NULL, NULL); return NULL; }
F(ownsInstance) { void* p = NULL; napi_value v; napi_get_instance_data(env, &p); napi_get_boolean(env, p == &mine, &v); return v; }
__attribute__((visibility("default"))) napi_value napi_register_module_v1(napi_env env, napi_value exports) { EXPORT(setInstance); EXPORT(ownsInstance); return exports; }
"#;

const MISSING: &str = r#"
extern int uv_a_function_no_host_has(void);
F(call) { return num(env, uv_a_function_no_host_has()); }
__attribute__((visibility("default"))) napi_value napi_register_module_v1(napi_env env, napi_value exports) { EXPORT(call); return exports; }
"#;

fn addons() -> &'static Path {
  static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
  DIR
    .get_or_init(|| {
      let dir = tempfile::tempdir().expect("tempdir");
      for (name, body) in [
        ("main", ADDON),
        ("one", INSTANCE),
        ("two", INSTANCE),
        ("missing", MISSING),
      ] {
        let source = dir.path().join(format!("{name}.c"));
        std::fs::write(&source, format!("{PRELUDE}{body}")).expect("write");
        let mut cc = Command::new("cc");
        cc.args(["-shared", "-fPIC", "-O1", "-w"]);
        #[cfg(target_os = "macos")]
        cc.args(["-undefined", "dynamic_lookup"]);
        #[cfg(not(target_os = "macos"))]
        cc.arg("-pthread");
        let built = cc
          .arg(&source)
          .arg("-o")
          .arg(dir.path().join(format!("{name}.node")))
          .status();
        assert!(built.expect("cc").success(), "{name}");
      }
      dir
    })
    .path()
}

fn addon(name: &str) -> PathBuf {
  addons().join(format!("{name}.node"))
}

async fn realm() -> Runtime {
  Runtime::builder()
    .permissions(Permissions::none().allow_ffi([addons()]).allow_read([addons()]))
    .build()
    .await
    .expect("runtime")
}

async fn eval(rt: &Runtime, source: &str) -> Value {
  let source =
    format!("const addon = require(args[0]); const turn = () => new Promise((r) => setTimeout(r, 2)); {source}");
  let run = rt
    .eval_script(&source, &[json!(addon("main"))], RunOptions::default())
    .await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_reference_cancels_the_finalizer_it_came_with() {
  let out = eval(
    &realm().await,
    "for (let i = 0; i < 500; i++) addon.wrapTwice({});
     const before = addon.finalizedCount(); addon.cancelled({}); await turn();
     return [addon.freedCount(), addon.finalizedCount() - before]",
  )
  .await;
  assert_eq!(out, json!([500, 0]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finalizer_that_calls_js_waits_until_js_may_run() {
  let out = eval(
    &realm().await,
    "const log = []; (() => { let o = {}; addon.finalizeInto(o, () => log.push('finalized')); })(); log.push('dropped');
     await turn(); return log",
  )
  .await;
  assert_eq!(out, json!(["dropped", "finalized"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn js_is_refused_while_an_exception_is_pending() {
  let out = eval(
    &realm().await,
    "let ran = false; return [addon.callWhilePending(() => { ran = true }), ran, addon.messageWhenOk()]",
  )
  .await;
  assert_eq!(out, json!([10, false, true]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_weak_reference_never_reads_a_dead_value() {
  let out = eval(
    &realm().await,
    "const seen = [];
     for (const make of [() => ({ a: 1 }), () => Symbol('local'), () => 'a string made at run time ' + Math.random(), () => 2n ** 100n]) {
       let value = make(); const held = typeof value === 'object' || typeof value === 'symbol';
       addon.weak(value); const live = addon.weakValue() === value; value = null; await turn();
       for (let i = 0; i < 100; i++) make();
       seen.push([live === held, addon.weakValue() === undefined, addon.reviveCount()]);
     }
     const kept = Symbol.for('registered'); addon.weak(kept); seen.push(addon.weakValue() === kept); return seen",
  )
  .await;
  let dead = json!([true, true, 0]);
  assert_eq!(out, json!([dead, dead, dead, dead, true]));
}

#[tokio::test(flavor = "multi_thread")]
async fn async_work_survives_being_cancelled_and_deleted_before_its_thread_starts() {
  let out = eval(
    &realm().await,
    "const status = addon.noComplete(); addon.cancelMany(); await turn(); await turn(); return status",
  )
  .await;
  assert_eq!(out, json!(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_may_still_call_a_function_that_was_aborted() {
  let out = eval(
    &realm().await,
    "addon.abortUnderThread(); while (addon.lateStatus() === -1) await turn(); return addon.lateStatus()",
  )
  .await;
  assert_eq!(out, json!(16));
}

#[tokio::test(flavor = "multi_thread")]
async fn buffers_and_bigints_match_node() {
  let rt = Runtime::builder()
    .permissions(Permissions::none().allow_ffi([addons()]).allow_read([addons()]))
    .realm(RealmOptions {
      eval: false,
      ..RealmOptions::default()
    })
    .build()
    .await
    .expect("runtime");
  let out = eval(
    &rt,
    "const shared = addon.shared(); const proto = { inherited: 1 };
     return [addon.negative() === -(2n ** 64n + 5n), addon.hugeBigint(), shared instanceof SharedArrayBuffer, new Uint8Array(shared)[1],
       addon.halves(new ArrayBuffer(4)) instanceof Float16Array, addon.halves(shared).length, addon.reproto({}, proto).inherited,
       addon.nullBuffer().detached]",
  )
  .await;
  assert_eq!(out, json!([true, 1, true, 7, true, 2, 1, true]));
}

#[tokio::test(flavor = "multi_thread")]
async fn each_addon_has_instance_data_of_its_own() {
  let run = realm()
    .await
    .eval_script(
      "const [one, two] = args.map((p) => require(p)); one.setInstance(1); two.setInstance(2);
       return [one.ownsInstance(), two.ownsInstance()]",
      &[json!(addon("one")), json!(addon("two"))],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.expect("run"), json!([true, true]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_addon_that_needs_a_function_the_host_lacks_is_refused_by_name() {
  let run = realm()
    .await
    .eval_script(
      "try { require(args[0]); return 'loaded' } catch (error) { return error.message }",
      &[json!(addon("missing"))],
      RunOptions::default(),
    )
    .await;
  let message = run.result.expect("run");
  assert!(
    message.as_str().expect("message").contains("uv_a_function_no_host_has"),
    "{message}"
  );
}

/// The worker writes memory the finalizer reads: ending the realm waits for
/// the first and then runs the second.
#[tokio::test(flavor = "multi_thread")]
async fn ending_a_realm_waits_for_its_workers_then_runs_its_finalizers() {
  let rt = realm().await;
  eval(&rt, "globalThis.held = {}; addon.oweAtTeardown(held); return 0").await;
  drop(rt);
  // SAFETY: the addon stays loaded for the life of the process.
  #[allow(unsafe_code)]
  let settled = unsafe {
    let library = libloading::Library::new(addon("main")).expect("open");
    let settled = *library
      .get::<unsafe extern "C" fn() -> i32>(b"ledger_settled\0")
      .expect("symbol");
    std::mem::forget(library);
    settled
  };
  for _ in 0..200 {
    #[allow(unsafe_code)]
    if unsafe { settled() } == 1 {
      return;
    }
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
  }
  panic!("the finalizer did not run after the worker finished");
}
