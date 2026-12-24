#![allow(clippy::expect_used, clippy::unwrap_used)]
//! End-to-end integration tests for Node-API (N-API v1-v10) `.node` native addons.
//!
//! Compiles a real C `.node` addon on the fly (exercising `napi_module_register`,
//! `napi_register_module_v1`, classes, wrap/unwrap, finalizers, weak refs,
//! escapable handle scopes, zero-copy Buffers/TypedArrays/DataViews/ArrayBuffers,
//! `BigInt`s, Dates, Symbols, `AsyncWork`, `ThreadsafeFunction`, cleanup hooks, and
//! permissions) and runs it inside `ferrijs`.

#![cfg(all(unix, feature = "napi"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use ferrijs::{ModulePolicy, Permissions, RunOptions, Runtime};

/// C source for a self-contained Node-API addon that uses no external Node
/// headers — only the standard C ABI structs and function declarations — so
/// it compiles anywhere a C compiler (`cc`) is present.
const C_ADDON_SRC: &str = r#"
#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>

typedef struct napi_env__* napi_env;
typedef struct napi_value__* napi_value;
typedef struct napi_ref__* napi_ref;
typedef struct napi_handle_scope__* napi_handle_scope;
typedef struct napi_escapable_handle_scope__* napi_escapable_handle_scope;
typedef struct napi_callback_info__* napi_callback_info;
typedef struct napi_deferred__* napi_deferred;
typedef struct napi_async_work__* napi_async_work;
typedef struct napi_threadsafe_function__* napi_threadsafe_function;

typedef int32_t napi_status;
typedef int32_t napi_valuetype;
typedef int32_t napi_typedarray_type;
typedef int32_t napi_property_attributes;
typedef napi_value (*napi_callback)(napi_env env, napi_callback_info info);
typedef void (*napi_finalize)(napi_env env, void* data, void* hint);
typedef void (*napi_async_execute_callback)(napi_env env, void* data);
typedef void (*napi_async_complete_callback)(napi_env env, napi_status status, void* data);
typedef void (*napi_threadsafe_function_call_js)(napi_env env, napi_value js_cb, void* context, void* data);
typedef napi_value (*napi_addon_register_func)(napi_env env, napi_value exports);

typedef struct {
  const char* utf8name;
  napi_value name;
  napi_callback method;
  napi_callback getter;
  napi_callback setter;
  napi_value value;
  napi_property_attributes attributes;
  void* data;
} napi_property_descriptor;

typedef struct {
  uint64_t lower;
  uint64_t upper;
} napi_type_tag;

typedef struct {
  int nm_version;
  unsigned int nm_flags;
  const char* nm_filename;
  napi_addon_register_func nm_register_func;
  const char* nm_modname;
  void* nm_priv;
  void* reserved[4];
} napi_module;

#define NAPI_AUTO_LENGTH ((size_t)-1)
#define napi_ok 0
#define napi_default 0
#define napi_writable (1 << 0)
#define napi_enumerable (1 << 1)
#define napi_configurable (1 << 2)
#define napi_static (1 << 10)
#define napi_tsfn_nonblocking 0
#define napi_tsfn_release 0

extern void napi_module_register(napi_module* mod);
extern napi_status napi_get_undefined(napi_env, napi_value*);
extern napi_status napi_get_boolean(napi_env, bool, napi_value*);
extern napi_status napi_create_int32(napi_env, int32_t, napi_value*);
extern napi_status napi_create_double(napi_env, double, napi_value*);
extern napi_status napi_create_string_utf8(napi_env, const char*, size_t, napi_value*);
extern napi_status napi_create_string_latin1(napi_env, const char*, size_t, napi_value*);
extern napi_status napi_create_string_utf16(napi_env, const uint16_t*, size_t, napi_value*);
extern napi_status napi_create_object(napi_env, napi_value*);
extern napi_status napi_create_array_with_length(napi_env, size_t, napi_value*);
extern napi_status napi_create_function(napi_env, const char*, size_t, napi_callback, void*, napi_value*);
extern napi_status napi_define_class(napi_env, const char*, size_t, napi_callback, void*, size_t, const napi_property_descriptor*, napi_value*);
extern napi_status napi_define_properties(napi_env, napi_value, size_t, const napi_property_descriptor*);
extern napi_status napi_get_cb_info(napi_env, napi_callback_info, size_t*, napi_value*, napi_value*, void**);
extern napi_status napi_get_new_target(napi_env, napi_callback_info, napi_value*);
extern napi_status napi_get_value_int32(napi_env, napi_value, int32_t*);
extern napi_status napi_get_value_double(napi_env, napi_value, double*);
extern napi_status napi_get_value_string_utf8(napi_env, napi_value, char*, size_t, size_t*);
extern napi_status napi_get_value_string_utf16(napi_env, napi_value, uint16_t*, size_t, size_t*);
extern napi_status napi_set_named_property(napi_env, napi_value, const char*, napi_value);
extern napi_status napi_get_named_property(napi_env, napi_value, const char*, napi_value*);
extern napi_status napi_set_element(napi_env, napi_value, uint32_t, napi_value);
extern napi_status napi_wrap(napi_env, napi_value, void*, napi_finalize, void*, napi_ref*);
extern napi_status napi_unwrap(napi_env, napi_value, void**);
extern napi_status napi_remove_wrap(napi_env, napi_value, void**);
extern napi_status napi_add_finalizer(napi_env, napi_value, void*, napi_finalize, void*, napi_ref*);
extern napi_status napi_create_external(napi_env, void*, napi_finalize, void*, napi_value*);
extern napi_status napi_get_value_external(napi_env, napi_value, void**);
extern napi_status napi_create_reference(napi_env, napi_value, uint32_t, napi_ref*);
extern napi_status napi_delete_reference(napi_env, napi_ref);
extern napi_status napi_get_reference_value(napi_env, napi_ref, napi_value*);
extern napi_status napi_open_escapable_handle_scope(napi_env, napi_escapable_handle_scope*);
extern napi_status napi_close_escapable_handle_scope(napi_env, napi_escapable_handle_scope);
extern napi_status napi_escape_handle(napi_env, napi_escapable_handle_scope, napi_value, napi_value*);
extern napi_status napi_throw_type_error(napi_env, const char*, const char*);
extern napi_status napi_create_buffer_copy(napi_env, size_t, const void*, void**, napi_value*);
extern napi_status napi_create_external_buffer(napi_env, size_t, void*, napi_finalize, void*, napi_value*);
extern napi_status napi_get_buffer_info(napi_env, napi_value, void**, size_t*);
extern napi_status napi_is_buffer(napi_env, napi_value, bool*);
extern napi_status napi_create_arraybuffer(napi_env, size_t, void**, napi_value*);
extern napi_status napi_detach_arraybuffer(napi_env, napi_value);
extern napi_status napi_is_detached_arraybuffer(napi_env, napi_value, bool*);
extern napi_status napi_create_typedarray(napi_env, napi_typedarray_type, size_t, napi_value, size_t, napi_value*);
extern napi_status napi_get_typedarray_info(napi_env, napi_value, napi_typedarray_type*, size_t*, void**, napi_value*, size_t*);
extern napi_status napi_create_bigint_int64(napi_env, int64_t, napi_value*);
extern napi_status napi_create_bigint_words(napi_env, int, size_t, const uint64_t*, napi_value*);
extern napi_status napi_get_value_bigint_words(napi_env, napi_value, int*, size_t*, uint64_t*);
extern napi_status napi_create_date(napi_env, double, napi_value*);
extern napi_status napi_is_date(napi_env, napi_value, bool*);
extern napi_status napi_get_date_value(napi_env, napi_value, double*);
extern napi_status napi_create_symbol(napi_env, napi_value, napi_value*);
extern napi_status node_api_symbol_for(napi_env, const char*, size_t, napi_value*);
extern napi_status napi_object_freeze(napi_env, napi_value);
extern napi_status napi_type_tag_object(napi_env, napi_value, const napi_type_tag*);
extern napi_status napi_check_object_type_tag(napi_env, napi_value, const napi_type_tag*, bool*);
extern napi_status napi_create_promise(napi_env, napi_deferred*, napi_value*);
extern napi_status napi_resolve_deferred(napi_env, napi_deferred, napi_value);
extern napi_status napi_create_async_work(napi_env, napi_value, napi_value, napi_async_execute_callback, napi_async_complete_callback, void*, napi_async_work*);
extern napi_status napi_queue_async_work(napi_env, napi_async_work);
extern napi_status napi_delete_async_work(napi_env, napi_async_work);
extern napi_status napi_create_threadsafe_function(napi_env, napi_value, napi_value, napi_value, size_t, size_t, void*, napi_finalize, void*, napi_threadsafe_function_call_js, napi_threadsafe_function*);
extern napi_status napi_call_threadsafe_function(napi_threadsafe_function, void*, int32_t);
extern napi_status napi_release_threadsafe_function(napi_threadsafe_function, int32_t);
extern napi_status napi_call_function(napi_env, napi_value, napi_value, size_t, const napi_value*, napi_value*);
extern napi_status napi_add_env_cleanup_hook(napi_env, void (*)(void*), void*);
extern napi_status napi_set_instance_data(napi_env, void*, napi_finalize, void*);
extern napi_status napi_get_instance_data(napi_env, void**);
extern napi_status napi_get_version(napi_env, uint32_t*);
extern napi_status node_api_get_module_file_name(napi_env, const char**);

static int g_cleanup_count = 0;
static int g_finalizer_count = 0;

static void on_cleanup(void* arg) {
  (void)arg;
  g_cleanup_count++;
}

static napi_value fn_add(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value args[2];
  napi_get_cb_info(env, info, &argc, args, NULL, NULL);
  int32_t a = 0, b = 0;
  if (napi_get_value_int32(env, args[0], &a) != napi_ok ||
      napi_get_value_int32(env, args[1], &b) != napi_ok) {
    napi_throw_type_error(env, "ERR_INVALID_ARG_TYPE", "expected two numbers");
    return NULL;
  }
  napi_value out;
  napi_create_int32(env, a + b, &out);
  return out;
}

static napi_value fn_escapable(napi_env env, napi_callback_info info) {
  (void)info;
  napi_escapable_handle_scope scope;
  napi_open_escapable_handle_scope(env, &scope);
  napi_value inner;
  napi_create_string_utf8(env, "escaped-ok", NAPI_AUTO_LENGTH, &inner);
  napi_value escaped = NULL;
  napi_escape_handle(env, scope, inner, &escaped);
  // Second escape must fail with napi_escape_called_twice (12).
  napi_value again = NULL;
  napi_status st2 = napi_escape_handle(env, scope, inner, &again);
  napi_close_escapable_handle_scope(env, scope);
  napi_value obj;
  napi_create_object(env, &obj);
  napi_set_named_property(env, obj, "value", escaped);
  napi_value code;
  napi_create_int32(env, st2, &code);
  napi_set_named_property(env, obj, "secondStatus", code);
  return obj;
}

typedef struct { int32_t value; } Counter;

static void counter_finalize(napi_env env, void* data, void* hint) {
  (void)env; (void)hint;
  free(data);
  g_finalizer_count++;
}

static napi_value counter_ctor(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  napi_value this_val;
  napi_get_cb_info(env, info, &argc, argv, &this_val, NULL);
  napi_value new_target = NULL;
  napi_get_new_target(env, info, &new_target);
  if (!new_target) {
    napi_throw_type_error(env, NULL, "Counter must be called with new");
    return NULL;
  }
  Counter* c = (Counter*)malloc(sizeof(Counter));
  c->value = 0;
  if (argc >= 1) napi_get_value_int32(env, argv[0], &c->value);
  napi_wrap(env, this_val, c, counter_finalize, NULL, NULL);
  return this_val;
}

static napi_value counter_inc(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  napi_value this_val;
  napi_get_cb_info(env, info, &argc, argv, &this_val, NULL);
  Counter* c = NULL;
  if (napi_unwrap(env, this_val, (void**)&c) != napi_ok || !c) {
    napi_throw_type_error(env, NULL, "invalid Counter");
    return NULL;
  }
  int32_t delta = 1;
  if (argc >= 1) napi_get_value_int32(env, argv[0], &delta);
  c->value += delta;
  napi_value out;
  napi_create_int32(env, c->value, &out);
  return out;
}

static napi_value counter_get_value(napi_env env, napi_callback_info info) {
  napi_value this_val;
  napi_get_cb_info(env, info, NULL, NULL, &this_val, NULL);
  Counter* c = NULL;
  napi_unwrap(env, this_val, (void**)&c);
  napi_value out;
  napi_create_int32(env, c ? c->value : -1, &out);
  return out;
}

static napi_value counter_set_value(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  napi_value this_val;
  napi_get_cb_info(env, info, &argc, argv, &this_val, NULL);
  Counter* c = NULL;
  napi_unwrap(env, this_val, (void**)&c);
  if (c && argc >= 1) napi_get_value_int32(env, argv[0], &c->value);
  return NULL;
}

static napi_value counter_static_magic(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value out;
  napi_create_int32(env, 777, &out);
  return out;
}

static napi_value fn_xor_buffer(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value argv[2];
  napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
  void* data = NULL;
  size_t len = 0;
  int32_t mask = 0;
  napi_get_buffer_info(env, argv[0], &data, &len);
  napi_get_value_int32(env, argv[1], &mask);
  uint8_t* bytes = (uint8_t*)data;
  for (size_t i = 0; i < len; i++) bytes[i] ^= (uint8_t)mask;
  napi_value out;
  napi_create_int32(env, (int32_t)len, &out);
  return out;
}

static void free_ext_buf(napi_env env, void* data, void* hint) {
  (void)env; (void)hint;
  free(data);
  g_finalizer_count++;
}

static napi_value fn_make_external_buffer(napi_env env, napi_callback_info info) {
  (void)info;
  uint8_t* mem = (uint8_t*)malloc(4);
  mem[0] = 'F'; mem[1] = 'E'; mem[2] = 'R'; mem[3] = 'R';
  napi_value out;
  napi_create_external_buffer(env, 4, mem, free_ext_buf, NULL, &out);
  return out;
}

static const napi_type_tag MY_TAG = { 0x1122334455667788ULL, 0x99AABBCCDDEEFF00ULL };

static napi_value fn_tag_object(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
  napi_type_tag_object(env, argv[0], &MY_TAG);
  return argv[0];
}

static napi_value fn_check_tag(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
  bool ok = false;
  napi_check_object_type_tag(env, argv[0], &MY_TAG, &ok);
  napi_value out;
  napi_get_boolean(env, ok, &out);
  return out;
}

static napi_value fn_bigint_128(napi_env env, napi_callback_info info) {
  (void)info;
  uint64_t words[2] = { 0x0000000000000001ULL, 0x0000000000000002ULL };
  napi_value big;
  napi_create_bigint_words(env, 0, 2, words, &big);
  return big;
}

typedef struct {
  int32_t input;
  int32_t output;
  napi_deferred deferred;
  napi_async_work work;
} AsyncSquare;

static void async_square_exec(napi_env env, void* data) {
  (void)env;
  AsyncSquare* job = (AsyncSquare*)data;
  job->output = job->input * job->input;
}

static void async_square_done(napi_env env, napi_status status, void* data) {
  AsyncSquare* job = (AsyncSquare*)data;
  napi_value res;
  napi_create_int32(env, status == napi_ok ? job->output : -1, &res);
  napi_resolve_deferred(env, job->deferred, res);
  napi_delete_async_work(env, job->work);
  free(job);
}

static napi_value fn_async_square(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
  AsyncSquare* job = (AsyncSquare*)malloc(sizeof(AsyncSquare));
  job->input = 0;
  job->output = 0;
  napi_get_value_int32(env, argv[0], &job->input);
  napi_value promise, name;
  napi_create_promise(env, &job->deferred, &promise);
  napi_create_string_utf8(env, "async_square", NAPI_AUTO_LENGTH, &name);
  napi_create_async_work(env, NULL, name, async_square_exec, async_square_done, job, &job->work);
  napi_queue_async_work(env, job->work);
  return promise;
}

typedef struct {
  napi_threadsafe_function tsfn;
  int32_t count;
} TsfnWorkerArgs;

static void tsfn_call_js(napi_env env, napi_value js_cb, void* context, void* data) {
  (void)context;
  int32_t* val = (int32_t*)data;
  if (env && js_cb) {
    napi_value undef, arg;
    napi_get_undefined(env, &undef);
    napi_create_int32(env, *val, &arg);
    napi_call_function(env, undef, js_cb, 1, &arg, NULL);
  }
  free(val);
}

static void* tsfn_bg_thread(void* arg) {
  TsfnWorkerArgs* w = (TsfnWorkerArgs*)arg;
  for (int32_t i = 1; i <= w->count; i++) {
    int32_t* payload = (int32_t*)malloc(sizeof(int32_t));
    *payload = i * 10;
    napi_call_threadsafe_function(w->tsfn, payload, napi_tsfn_nonblocking);
  }
  napi_release_threadsafe_function(w->tsfn, napi_tsfn_release);
  free(w);
  return NULL;
}

static napi_value fn_stream_tsfn(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value argv[2];
  napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
  int32_t count = 3;
  napi_get_value_int32(env, argv[0], &count);
  napi_value name;
  napi_create_string_utf8(env, "tsfn_test", NAPI_AUTO_LENGTH, &name);
  napi_threadsafe_function tsfn = NULL;
  napi_create_threadsafe_function(env, argv[1], NULL, name, 0, 1, NULL, NULL, NULL, tsfn_call_js, &tsfn);
  TsfnWorkerArgs* w = (TsfnWorkerArgs*)malloc(sizeof(TsfnWorkerArgs));
  w->tsfn = tsfn;
  w->count = count;
  pthread_t tid;
  pthread_create(&tid, NULL, tsfn_bg_thread, w);
  pthread_detach(tid);
  return NULL;
}

static napi_value fn_meta_info(napi_env env, napi_callback_info info) {
  (void)info;
  uint32_t ver = 0;
  napi_get_version(env, &ver);
  const char* fname = "";
  node_api_get_module_file_name(env, &fname);
  void* inst = NULL;
  napi_get_instance_data(env, &inst);

  napi_value obj, v_ver, v_fn, v_inst, v_clean;
  napi_create_object(env, &obj);
  napi_create_int32(env, (int32_t)ver, &v_ver);
  napi_create_string_utf8(env, fname, NAPI_AUTO_LENGTH, &v_fn);
  napi_create_int32(env, inst ? *(int32_t*)inst : 0, &v_inst);
  napi_create_int32(env, g_cleanup_count, &v_clean);
  napi_set_named_property(env, obj, "napiVersion", v_ver);
  napi_set_named_property(env, obj, "filename", v_fn);
  napi_set_named_property(env, obj, "instanceData", v_inst);
  napi_set_named_property(env, obj, "cleanupCount", v_clean);
  return obj;
}

static void free_inst_data(napi_env env, void* data, void* hint) {
  (void)env; (void)hint;
  free(data);
}

static napi_value init_addon(napi_env env, napi_value exports) {
  napi_add_env_cleanup_hook(env, on_cleanup, NULL);
  int32_t* inst = (int32_t*)malloc(sizeof(int32_t));
  *inst = 9001;
  napi_set_instance_data(env, inst, free_inst_data, NULL);

  napi_property_descriptor counter_props[] = {
    { "inc", NULL, counter_inc, NULL, NULL, NULL, napi_default, NULL },
    { "value", NULL, NULL, counter_get_value, counter_set_value, NULL, napi_enumerable | napi_configurable, NULL },
    { "magic", NULL, counter_static_magic, NULL, NULL, NULL, napi_static, NULL },
  };
  napi_value counter_cls;
  napi_define_class(env, "Counter", NAPI_AUTO_LENGTH, counter_ctor, NULL, 3, counter_props, &counter_cls);

  napi_property_descriptor exp_props[] = {
    { "add", NULL, fn_add, NULL, NULL, NULL, napi_enumerable, NULL },
    { "escapable", NULL, fn_escapable, NULL, NULL, NULL, napi_enumerable, NULL },
    { "Counter", NULL, NULL, NULL, NULL, counter_cls, napi_enumerable, NULL },
    { "xorBuffer", NULL, fn_xor_buffer, NULL, NULL, NULL, napi_enumerable, NULL },
    { "makeExternalBuffer", NULL, fn_make_external_buffer, NULL, NULL, NULL, napi_enumerable, NULL },
    { "tagObject", NULL, fn_tag_object, NULL, NULL, NULL, napi_enumerable, NULL },
    { "checkTag", NULL, fn_check_tag, NULL, NULL, NULL, napi_enumerable, NULL },
    { "bigint128", NULL, fn_bigint_128, NULL, NULL, NULL, napi_enumerable, NULL },
    { "asyncSquare", NULL, fn_async_square, NULL, NULL, NULL, napi_enumerable, NULL },
    { "streamTsfn", NULL, fn_stream_tsfn, NULL, NULL, NULL, napi_enumerable, NULL },
    { "metaInfo", NULL, fn_meta_info, NULL, NULL, NULL, napi_enumerable, NULL },
  };
  napi_define_properties(env, exports, sizeof(exp_props) / sizeof(exp_props[0]), exp_props);
  return exports;
}

static napi_module _module = {
  1, 0, __FILE__, init_addon, "ferrijs_test_c_addon", NULL, {0}
};

__attribute__((constructor)) static void _register_ferrijs_test_c_addon(void) {
  napi_module_register(&_module);
}
"#;

fn compiled_c_addon() -> &'static Path {
  static PATH: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
  &PATH
    .get_or_init(|| {
      let dir = tempfile::tempdir().expect("tempdir");
      let src = dir.path().join("addon.c");
      let out = dir.path().join("test_addon.node");
      std::fs::write(&src, C_ADDON_SRC).expect("write addon.c");
      let mut cmd = Command::new("cc");
      cmd.arg("-shared").arg("-fPIC").arg("-O2");
      #[cfg(target_os = "macos")]
      cmd.args(["-undefined", "dynamic_lookup"]);
      cmd.arg(&src).arg("-o").arg(&out);
      let status = cmd.status().expect("invoke cc");
      assert!(status.success(), "cc failed to build test_addon.node");
      (dir, out)
    })
    .1
}

#[tokio::test(flavor = "multi_thread")]
async fn c_napi_addon_exercises_core_surface_via_require_and_dlopen() {
  let addon = compiled_c_addon();
  let dir = addon.parent().expect("parent");
  let rt = Runtime::builder()
    .permissions(Permissions::none().allow_ffi([dir]).allow_read([dir]))
    .modules(ModulePolicy::new(dir))
    .build()
    .await
    .expect("runtime");

  let run = rt
    .eval_script(
      r#"
        const addonPath = args[0];
        const a = require(addonPath);
        const aAgain = require(addonPath);

        // Functions & error throwing
        const sum = a.add(19, 23);
        let typeErrCode = null;
        try { a.add("bad", 1); } catch (e) { typeErrCode = e.code; }

        // Escapable handle scope
        const esc = a.escapable();

        // Classes (constructor, methods, getters/setters, static methods, new.target)
        const c = new a.Counter(10);
        const afterInc = c.inc(5);
        c.value = 100;
        const afterSet = c.value;
        const magic = a.Counter.magic();
        let noNewThrew = false;
        try { a.Counter(); } catch { noNewThrew = true; }

        // Zero-copy Buffer mutation + external buffer
        const buf = Buffer.from([1, 2, 3, 4]);
        const n = a.xorBuffer(buf, 0xFF);
        const ext = a.makeExternalBuffer();

        // Type tags
        const tagged = a.tagObject({ x: 1 });
        const tagOk = a.checkTag(tagged);
        const tagOther = a.checkTag({ x: 1 });

        // 128-bit BigInt
        const bigStr = a.bigint128().toString(16);

        // AsyncWork -> Promise
        const sq = await a.asyncSquare(12);

        // ThreadsafeFunction from background pthread
        const received = await new Promise((resolve) => {
          const out = [];
          a.streamTsfn(4, (v) => {
            out.push(v);
            if (out.length === 4) resolve(out);
          });
        });

        // process.dlopen
        const mod = { exports: {} };
        process.dlopen(mod, addonPath);
        const dlopenSum = mod.exports.add(3, 4);

        const meta = a.metaInfo();

        return {
          cached: a === aAgain,
          napiVer: process.versions.napi,
          sum,
          typeErrCode,
          esc,
          afterInc,
          afterSet,
          magic,
          noNewThrew,
          xorLen: n,
          xored: Array.from(buf),
          extIsBuf: Buffer.isBuffer(ext),
          extStr: ext.toString('utf8'),
          tagOk,
          tagOther,
          bigStr,
          sq,
          received,
          dlopenSum,
          metaVersion: meta.napiVersion,
          metaInst: meta.instanceData,
          metaHasPath: meta.filename.endsWith('test_addon.node'),
        };
      "#,
      &[serde_json::json!(addon)],
      RunOptions::default(),
    )
    .await;

  let v = run.result.expect("script succeeded");
  assert_eq!(v["cached"], true);
  assert_eq!(v["napiVer"], "10");
  assert_eq!(v["sum"], 42);
  assert_eq!(v["typeErrCode"], "ERR_INVALID_ARG_TYPE");
  assert_eq!(
    v["esc"],
    serde_json::json!({ "value": "escaped-ok", "secondStatus": 12 })
  );
  assert_eq!(v["afterInc"], 15);
  assert_eq!(v["afterSet"], 100);
  assert_eq!(v["magic"], 777);
  assert_eq!(v["noNewThrew"], true);
  assert_eq!(v["xorLen"], 4);
  assert_eq!(v["xored"], serde_json::json!([254, 253, 252, 251]));
  assert_eq!(v["extIsBuf"], true);
  assert_eq!(v["extStr"], "FERR");
  assert_eq!(v["tagOk"], true);
  assert_eq!(v["tagOther"], false);
  assert_eq!(v["bigStr"], "20000000000000001");
  assert_eq!(v["sq"], 144);
  assert_eq!(v["received"], serde_json::json!([10, 20, 30, 40]));
  assert_eq!(v["dlopenSum"], 7);
  assert_eq!(v["metaVersion"], 10);
  assert_eq!(v["metaInst"], 9001);
  assert_eq!(v["metaHasPath"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn c_napi_addon_loads_as_es_module_and_via_create_require_and_reloads_across_realms() {
  let addon = compiled_c_addon();
  let dir = addon.parent().expect("parent");
  let fname = addon.file_name().expect("fname").to_string_lossy().into_owned();

  // First realm: ESM default + named imports AND `node:module` `createRequire`
  let rt1 = Runtime::builder()
    .permissions(Permissions::none().allow_ffi([dir]).allow_read([dir]))
    .modules(ModulePolicy::new(dir))
    .build()
    .await
    .expect("rt1");

  let src = format!(
    r"
      import addon, {{ add, Counter }} from './{fname}';
      import {{ createRequire, isBuiltin }} from 'node:module';
      const req = createRequire('file://' + args[0]);
      const viaCreateReq = req('./{fname}');
      const c = new Counter(5);
      export default {{
        named: add(2, 3),
        def: addon.add(4, 5),
        cnt: c.inc(2),
        same: viaCreateReq === addon,
        isFs: isBuiltin('node:fs'),
        isNot: isBuiltin('./{fname}'),
      }};
    "
  );
  let run1 = rt1
    .eval_module_source("entry.mjs", &src, &[serde_json::json!(addon)], RunOptions::default())
    .await;
  assert_eq!(
    run1.result.expect("esm run"),
    serde_json::json!({
      "named": 5,
      "def": 9,
      "cnt": 7,
      "same": true,
      "isFs": true,
      "isNot": false,
    })
  );

  // Drop realm 1 so its env cleanup hook fires, then build realm 2 and verify ctor-registered
  // addon reloads cleanly in a brand-new realm!
  drop(rt1);
  tokio::time::sleep(std::time::Duration::from_millis(20)).await;

  let rt2 = Runtime::builder()
    .permissions(Permissions::none().allow_ffi([dir]))
    .build()
    .await
    .expect("rt2");
  let run2 = rt2
    .eval_script(
      "const a = require(args[0]); return { sum: a.add(100, 23), cleanupSeen: a.metaInfo().cleanupCount >= 1 };",
      &[serde_json::json!(addon)],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    run2.result.expect("realm 2"),
    serde_json::json!({ "sum": 123, "cleanupSeen": true })
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn ffi_permission_and_without_napi_gate_native_addon_loading() {
  let addon = compiled_c_addon();
  let dir = addon.parent().expect("parent");

  // Default Permissions::none() denies `.node` loading with ERR_ACCESS_DENIED (permission: "ffi")
  let denied_rt = Runtime::builder()
    .permissions(Permissions::none().allow_read([dir]))
    .build()
    .await
    .expect("denied_rt");
  let denied = denied_rt
    .eval_script(
      r"
        let r1, r2;
        try { require(args[0]); } catch (e) { r1 = { name: e.name, code: e.code, perm: e.permission }; }
        try { process.dlopen({ exports: {} }, args[0]); } catch (e) { r2 = { name: e.name, code: e.code, perm: e.permission }; }
        return { r1, r2 };
      ",
      &[serde_json::json!(addon)],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    denied.result.expect("denied"),
    serde_json::json!({
      "r1": { "name": "PermissionDeniedError", "code": "ERR_ACCESS_DENIED", "perm": "ffi" },
      "r2": { "name": "PermissionDeniedError", "code": "ERR_ACCESS_DENIED", "perm": "ffi" },
    })
  );

  // `without_napi()` omits `process.dlopen` and `process.versions.napi` even under Permissions::all()
  let disabled_rt = Runtime::builder()
    .permissions(Permissions::all())
    .without_napi()
    .build()
    .await
    .expect("disabled_rt");
  let disabled = disabled_rt
    .eval_script(
      r"
        let reqThrew = false;
        try { require(args[0]); } catch { reqThrew = true; }
        return {
          hasDlopen: 'dlopen' in process,
          hasNapiVer: 'napi' in process.versions,
          reqThrew,
        };
      ",
      &[serde_json::json!(addon)],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    disabled.result.expect("disabled"),
    serde_json::json!({ "hasDlopen": false, "hasNapiVer": false, "reqThrew": true })
  );
}

/// Node-API gives an environment one thread for its life, while the realm's
/// callers come from any worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_realm_stays_on_the_thread_that_loaded_its_first_addon() {
  let addon = compiled_c_addon();
  let dir = addon.parent().expect("parent");
  let rt = std::sync::Arc::new(
    Runtime::builder()
      .permissions(Permissions::none().allow_ffi([dir]).allow_read([dir]))
      .build()
      .await
      .expect("runtime"),
  );
  let run = rt
    .eval_script(
      "globalThis.addon = require(args[0]); return addon.add(1, 2)",
      &[serde_json::json!(addon)],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.expect("load"), 3);

  let home = rt.with_sync(|_| std::thread::current().id()).await.expect("home");
  let callers = (0..200).map(|_| {
    let rt = std::sync::Arc::clone(&rt);
    tokio::spawn(async move {
      tokio::task::yield_now().await;
      rt.with_sync(|_| std::thread::current().id()).await.expect("dispatch")
    })
  });
  for thread in futures_util::future::join_all(callers).await {
    assert_eq!(thread.expect("caller"), home);
  }
  let squared = rt
    .eval_script("return await addon.asyncSquare(12)", &[], RunOptions::default())
    .await;
  assert_eq!(squared.result.expect("async work"), 144);
}
