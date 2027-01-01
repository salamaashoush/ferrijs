# Embedding ferrijs

How a host puts ferrijs to work: build a realm, give it an API, call
into it and back out, and run code shipped as a bundle. Every item here
is public API; the examples use `acme` as the host.

A host depends on `ferrijs` and names nothing else. `ferrijs::js` has what
a script has (values, functions, objects, errors), and three attributes
make classes of the host's own types.

## A realm

```rust
# use std::time::Duration;
# use ferrijs::RunOptions;
# async fn start() -> Result<(), ferrijs::ScriptError> {
let realm = ferrijs::Runtime::builder()
  .permissions(ferrijs::Permissions::none())
  .limits(ferrijs::Limits { timeout: Some(Duration::from_secs(5)), ..Default::default() })
  .on_uncaught(|error| eprintln!("uncaught: {}", error.message))
  .build()
  .await?;

let run = realm.eval_script("return args[0] * 2", &[21.into()], RunOptions::default()).await;
assert_eq!(run.result?, 42);
# Ok(())
# }
```

A `Runtime` is one realm: engine, context, event loop and policy. Two
trust levels are two realms. A realm that must start fast takes one from
a `RealmPool`, which keeps built realms ready.

Every run is bracketed: a deadline, a heap ceiling, its own console
capture. `Limits::timeout` is five minutes by default; `None` arms no
deadline, for a host whose runs wait as long as a person does (a
console), and `RunOptions::timeout` still bounds a single run of it. A run fails on the first exception nothing caught, whether
thrown by the body or by a timer, `queueMicrotask`, `process.nextTick`
or `setImmediate` callback while it runs, as Node exits on one. Outside
a run, `on_uncaught` hears them. A timeout or an allocation fault
poisons the realm (`Runtime::poisoned`); build a new one.

A run ends when its body has answered, and what it left behind goes on
with the realm. `RunOptions::until_idle` makes it wait for that too, as
Node does before a program ends: timers fire and promises nobody awaited
settle, within the same budget. `unref`'d timers are not waited for.
`ferrijs run` runs a file this way.

`process.argv` is Node's layout: `argv[0]` names the runtime (the
`Identity` name, or `ProcessOptions::argv0`) and `ProcessOptions::argv`
follows it, script first when there is one. `process.exit` throws by
default, since an embedded realm must not end its host. A host that is
the process the script runs as passes `Builder::on_exit(|code| ...)`:
the hook hears the code, and the script then stops with an error no
`try` catches.

Drop the `Runtime` and all that its scripts began ends: timers, requests,
connections, servers and child processes. A child that the script detached or
`unref`ed goes on, as in Node.

## The Tokio runtime under it

A dispatch into a realm is a message to the task that owns it, so what a
short call costs is mostly how that task is woken:

- On a multi-thread runtime a caller that is itself a task usually has the
  realm run on its own worker, a fraction of a microsecond. A caller inside
  `block_on` parks an OS thread instead, some microseconds a call: `spawn`
  the work rather than driving it from `main`.
- A realm that loads a native addon keeps to one OS thread from then on,
  as Node-API requires, and each call into it crosses threads both ways.
  Allowing `ffi` costs nothing until an addon loads. Calls that belong
  together belong in one `Runtime::with`.
- A current-thread runtime polls the OS for I/O every 61 task polls. If
  profiles show `kevent` or `epoll_wait` under short calls, raise it with
  `tokio::runtime::Builder::event_interval`, at the price of noticing I/O
  later while the thread is busy.

A builder given no `ModulePolicy` checks the working directory on every
build. Naming the root (`.modules(ModulePolicy::new(root))`) skips that.

## What to link

`default-features = false` builds a realm without the parts below, and each
is absent from it rather than present and refusing. The sizes are of a stripped
program built with LTO on macOS (arm64), each feature on its own over the 6.4 MB
of a realm without any. Together they share much, the TLS stack above all: with
all the default ones it is 19.5 MB.

| Feature | Adds | Size |
| --- | --- | ---: |
| `node` | `node:fs`, `node:stream`, `node:child_process` and the other modules, and `process.stdin` | 3.8 MB |
| `net` | `node:net`, `node:http` and `node:dns`, under the `net` grant, with `node` | 5.0 MB |
| `tls` | `node:tls` and `node:https`, with `net` | 7.9 MB |
| `watch` | `fs.watch`, with `node` | 3.9 MB |
| `fetch` | `fetch` and `WebSocket`, with `fetch-classes` | 4.1 MB |
| `fetch-classes` | `Headers`, `Request`, `Response` and `ferrijs::web` | what is used of it |
| `crypto` | `crypto`, `CryptoKey`, `SubtleCrypto`, and `node:crypto` with `node` | 2.6 MB |
| `urlpattern` | `URLPattern` | 1.3 MB |
| `brotli` | that codec in `node:zlib`; gzip and deflate are always there | 1.1 MB |
| `zstd` | that codec in `node:zlib` | 0.5 MB |
| `napi` | native addons, still under the `ffi` grant | 0.2 MB |
| `webassembly` | `WebAssembly` 2.0 without SIMD, interpreted; not on by default | 0.1 MB |
| `intl` | `Intl`, with the locale data in the binary; not on by default | |

What a realm is refused while it runs is in the program all the same:
`ModulePolicy::no_builtins` and `without_fetch` make nothing smaller. A host whose
realms never serve a Node module or send a request leaves `node` and `fetch` out.
One whose scripts answer requests takes `fetch-classes` and puts the classes on
`globalThis` with `ferrijs::web::define_classes`.

## An extension

An extension is one unit of host API. It declares its globals, and each is
made when a script first reads it, so a realm pays for what its script uses.

```rust
use ferrijs::js::{Ctx, Function, IntoJs, Object, Result};

struct Acme;

impl ferrijs::Extension for Acme {
  fn name(&self) -> &str { "acme" }

  fn globals(&self, globals: &mut ferrijs::Globals) {
    globals.add("greet", |ctx| Function::new(ctx.clone(), greet)?.into_js(ctx));
  }

  fn modules(&self, registry: &mut ferrijs::ModuleRegistry) -> std::result::Result<(), String> {
    registry.register(ferrijs::NativeModule::from_object::<AcmeModule>(["acme"]))
  }
}

fn greet(name: String) -> String { format!("hello {name}") }

struct AcmeModule;

impl ferrijs::ObjectModule for AcmeModule {
  const EXPORTS: &'static [&'static str] = &["greet"];

  fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let module = Object::new(ctx.clone())?;
    module.set("greet", Function::new(ctx.clone(), greet)?)?;
    Ok(module)
  }
}
```

A module whose exports are one object is an `ObjectModule`, as above:
`import` and `require` see the same values, built once per realm.

`requires` names the extensions that must be there first. The runtime puts
them in order, and does not build a realm that lacks one. `install` is for
what must run as the realm is made.

`RealmOptions::only_globals` lists every global a realm has beside those of
the language. A global that a later version of ferrijs adds is then absent
until the host names it.

## A class

```rust
use std::sync::Arc;
use ferrijs::js::{Bytes, Function, Options, Result};

# struct Page;
# impl Page {
#   async fn click(&self, _: u32) {}
#   fn screenshot(&self) -> Vec<u8> { Vec::new() }
# }
#[ferrijs::class]
pub struct PageJs<'js> {
  page: Arc<Page>,
  on_close: Option<Function<'js>>,
}

#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClickOptions { click_count: u32 }

#[ferrijs::methods(with(Closing))]
impl<'js> PageJs<'js> {
  /// `await page.click({ clickCount: 2, signal })`
  pub async fn click(&self, options: Options<'js, ClickOptions>) -> Result<()> {
    let click = async { Ok(self.page.click(options.value.click_count).await) };
    options.signal.race(click).await
  }

  /// `page.screenshot()` is a `Uint8Array`, which takes the bytes over.
  pub fn screenshot(&self) -> Bytes { Bytes(self.page.screenshot()) }

  #[js(get)]
  pub fn is_watched(&self) -> bool { self.on_close.is_some() }
}

/// Methods that several classes have.
#[ferrijs::mixin]
impl Closing {
  pub fn close(&mut self) -> Result<()> {
    match self.on_close.take() {
      Some(listener) => listener.call(()),
      None => Ok(()),
    }
  }
}
# fn main() {}
```

- The class is `Page` in a script: the type's name without `Js`. Methods and
  accessors are in `camelCase`. `#[js(rename = "...")]` names one otherwise.
- A field with `'js` in its type holds something of a script and is found by
  the collector. Any other field may be whatever the host has. Nothing is
  derived and nothing is `unsafe`.
- `async` methods answer with a promise.
- A `String` parameter has U+FFFD for each half of a character that stands alone, as in
  a browser's `USVString`. `ferrijs::js::String` keeps the text as it is.
- A class is written at the level of a module, not within a function.
- `Options<T>` reads the last argument into a type of the host's.
  `options.signal.race(...)` stops when the script aborts its `signal`, with
  the `AbortError` that Node has.
- `Bytes` goes out without a copy, and comes in from any buffer or view.
- `CallSite` and `CallStack`, taken as parameters, are where the script called
  from, in its original source.
- `Called` is the name of the method and the stack that led to it, for an error
  that is thrown once neither runs anymore. It costs a third of an `Error`.

`globals.class::<T>()` lets scripts construct one. `Class::instance` makes one
to hand out, and `host::object_for(ctx, key, make)` hands out the same object
for the same key for as long as the script holds it, so that
`page.mainFrame() === page.mainFrame()`.

A closure cannot say that what it returns is of the realm it was called in. A
function that answers with a `Value`, an `Object` or a class is written as a
`fn` with `'js` in its signature.

## Workers

`new Worker` of `node:worker_threads` is refused until the host says how many there may be:

```rust,no_run
# async fn start() -> Result<(), ferrijs::ScriptError> {
use ferrijs::{Runtime, Workers};

let workers = Workers::up_to(8);
let rt = Runtime::builder().workers(workers.clone()).build().await?;
assert_eq!(workers.live(), 0);
# Ok(())
# }
```

- Each is a realm on a thread of its own, built from the same configuration: extensions,
  modules, limits, and the policy as it is at that moment. It ends with the realm that
  started it.
- A clone of `Workers` counts with the one it is of. Give the same one to every realm to
  set one limit for the process.
- `loading` has the host make a module of a worker's file, for TypeScript say.
  `configured` changes the builder of each, to leave out an extension that is for one
  realm alone.
- An `ArrayBuffer` in the transfer list is moved, whoever allocated it, and what plain data
  costs is about what making the objects does. `SharedArrayBuffer` costs nothing.

## Host state

`ferrijs::host` keeps any `'static` value in the realm, found by its
type from any binding, with no `unsafe` on the host's side:

- `host::set(ctx, value)` stores, replacing the value of that type.
- `host::with(ctx, |value: &mut T| ...)` and `with_or_default` borrow it.
- `host::get::<T>(ctx)` clones it out, the way to reach an `Arc` or a
  channel from code that then runs script. `with` must not run script,
  since a binding the script calls may borrow the same value.
- `host::take::<T>(ctx)` removes it.

`host::Saved` keeps a script value of any other kind.

## Calling back into script

`host::Callback::save(ctx, function)` keeps a script function past the
call that handed it over. `call` invokes it; `call_async` also awaits
the promise it returns, the way script awaits an async listener.

A host task reaches the realm two ways, and only these two:

- **A job.** `vm_with!(realm.handle() => |ctx| { ... })` runs a body on
  the realm's loop and answers its value. `vm_try!` does the same for a
  body that returns `Result<T, ScriptError>` and flattens the result.
  Jobs interleave with each other and with a run parked on an await.
- **A pump.** `host::Pump::start(ctx, capacity, handler)` starts a
  handler on the loop and answers a cloneable, `Send` sender. Events a
  host raises on its own threads (a page event, a socket frame) go in
  with `try_send` or `send` and are handled in order, during a run and
  between runs. A handler's error is reported as uncaught.

Never create an `async_with` against a realm, and never touch its
context from another thread: the loop owns the scheduler's single wake
slot, and a second poller loses every later wake.

A `Callback` is not `Send`: cloning or dropping one changes the engine's
reference count, which only the realm's thread may do. Where the
function has to be held by something `Send + Sync` (a trait object a
library keeps), `host::SendCallback::save(ctx, function)` is the handle.
Its clones and drops never touch the engine off the loop. `call` and
`restore` take a `Ctx` of its realm; `dispatch(|ctx, function| ...)`
runs on the realm's loop from any thread.

Host code that runs synchronously inside a host call and has no `Ctx`
(a library interpreter calling a trait method from the future a binding
drives) finds the realm's context with `host::with_current(|ctx| ...)`.
The binding wraps that future in `host::scoped(ctx, future)`, or a
synchronous call in `host::enter(ctx, || ...)`; the context is current
for each poll or that call only. Calling straight in matters here:
dispatching to the loop from inside a poll of that loop waits on
itself.

```rust
# use ferrijs::host;
# trait Oracle { fn ask(&self, n: i32) -> i32; }
# struct ScriptOracle(host::SendCallback);
impl Oracle for ScriptOracle {
  fn ask(&self, n: i32) -> i32 {
    host::with_current(|ctx| self.0.call::<_, i32>(ctx, (n,))).expect("inside a host call").unwrap_or(0)
  }
}
```

## Errors

`OrThrow` throws a failure of the host's own: `parse(text).or_throw(&ctx)?`, or
`or_type_error` and `or_range_error`. An error that a script threw passes
through as it is.

For one made on the spot, these carry the whole message: `value::error`,
`value::type_error`, `value::range_error`, `value::throw_error` (any
built-in class, with an optional Node-style `code`) and
`value::throw_named`.

Going the other way, `JsResultExt::or_script_error(ctx)` turns any
failure of the engine into a `ScriptError`: a thrown value keeps its name,
message and stack (mapped through a registered bundle), anything else
is internal. In a job body that is one `?`:

```rust
# use ferrijs::{JsResultExt, ScriptError, VmHandle, vm_try, js::Function};
# async fn total(vm: VmHandle) -> Result<i32, ScriptError> {
let total = vm_try!(vm => |ctx| {
  let add: Function = ctx.globals().get("add").or_script_error(&ctx)?;
  add.call::<_, i32>((2, 3)).or_script_error(&ctx)
}).await?;
# Ok(total)
# }
```

## Values

- `value::serde_to_js` and `value::serde_from_js` convert any serde type
  directly, with no JSON in between; `value::parse_opt_bag` reads an
  optional options object. An integer of any width is a `number` while
  its magnitude is at most `Number.MAX_SAFE_INTEGER` and a `BigInt` past
  it, so no value is rounded; a `BigInt` converts back into any integer
  type that holds it. Bytes (`serialize_bytes`, as `serde_bytes` writes
  them) are a `Uint8Array`, and a `Uint8Array`, `Buffer` or
  `ArrayBuffer` reads back as bytes. What a getter of the script threw
  goes on as it was thrown, and a value that does not fit into the realm
  is `InternalError: out of memory`; `value::serde_from_js_as` names what
  was read in the error of a wrong type.
- `value::json_to_js` and `value::value_to_json` convert
  `serde_json::Value`, and stay correct when a dependency turns on
  `serde_json/arbitrary_precision`.
- `value::buffer_source_bytes` and `value::value_to_bytes` copy the bytes
  out of any byte-shaped value, so script may run while the host holds
  them.
- `value::settle(ctx, value)` awaits a value that may be a promise.
- `value::Null<T>` answers `null` rather than `undefined` for a missing
  value.

## Requests, responses and bodies

`ferrijs::web` is the Rust side of the Fetch classes, so a host that answers
requests with a script needs no `Request` or `Headers` of its own. It works in
a realm without `fetch` too.

```rust,no_run
use ferrijs::js::{Ctx, Function, Result, Value};
use ferrijs::web::{Content, Request, Response};

async fn answer<'js>(ctx: Ctx<'js>, handler: Function<'js>) -> Result<Vec<u8>> {
  let request = Request {
    method: "GET".into(),
    url: "http://acme.example/things".into(),
    ..Request::default()
  };
  let answer: Value<'js> = handler.call((request,))?;
  match Response::take(&ctx, &answer)?.and_then(|response| response.content) {
    None => Ok(Vec::new()),
    Some(Content::Bytes(bytes)) => Ok(bytes.into()),
    // No more than this is read, however much the script sends.
    Some(Content::Stream(stream)) => stream.read_to_end(1 << 20).await,
  }
}
```

`Body::of` reads anything `fetch` takes for a body, `header_pairs` anything it
takes for headers, and `form_fields` and `form` go between a `FormData` and its
parts. A function that makes answers returns a `Response`, and `extend_response`
makes a class of the host's own that is one, as `class Name extends Response` does.
`event` makes a `MessageEvent` or any other for a script's listeners, and
`is_prevented` tells whether one of them called `preventDefault()`.

## Asking the policy

A function that reads a file, connects or starts a program for a script asks
`ferrijs::access` first and passes the error on:

```rust,no_run
use ferrijs::js::{Ctx, Result};

fn screenshot(ctx: Ctx<'_>, path: String) -> Result<()> {
  ferrijs::access::check_write(&ctx, std::path::Path::new(&path))?;
  // write it
  Ok(())
}
```

## Bundles

`ferrijs_bundle::Bundler` compiles TypeScript or JavaScript entries to
bytecode over the realm's own module table, so what stays external at
bundle time is what the realm serves. `BytecodeCache::from_env("acme")`
keeps the bytecode between processes, under `$ACME_CACHE_DIR` when set
and off when `ACME_NO_BYTECODE_CACHE` is.

`Runtime::eval_module(&compiled, args, options)` is a whole run. A host
body that does more in the same run calls `compiled.evaluate(&ctx)`,
which registers the source map and answers the evaluated module, then
reads its namespace. `compiled.remap_error(error)` names an error's
position in the original source.
