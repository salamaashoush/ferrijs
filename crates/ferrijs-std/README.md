# ferrijs-std

Node's modules and the web platform's globals for the
[ferrijs](https://github.com/salamaashoush/ferrijs) runtime.

## What a host installs

- `ferrijs_std::init(ctx)` installs every global: `DOMException`, `Event`,
  `EventTarget`, `AbortController`, `AbortSignal`, the Streams classes,
  `Buffer`, `Blob`, `File`, `FormData`, `crypto`, `TextEncoder`, `TextDecoder`
  and their stream forms, `CompressionStream`, `DecompressionStream`, `URL`,
  `URLSearchParams`, `atob`, `btoa`, `structuredClone` and `performance`.
  `init_lazy` does the same with the heavier groups behind accessors that
  install them on first read.
- `ferrijs_std::modules::modules()` lists every module: its specifiers, the
  `ModuleDef` the ES loader declares, and the object `require()` returns. A
  host merges that one list into its loader, its `require` table and its
  bundler's external list, so the three cannot drift apart.
- `web::timers` is installed by the host, which supplies the `CallbackPolicy`
  that decides how a callback runs.

`ferrijs` does all of this. Depend on this crate directly only to build a
different runtime.

## Where things are

| path | what |
| ---- | ---- |
| `node/` | `path`, `util`, `assert`, `process`, `timers`, `child_process`, `diagnostics_channel`, `node:crypto` over the WebCrypto provider, `util.inspect` (which `console.log` renders through) |
| `web/` | `FormData`, the compression streams, timers, `performance`, `structuredClone`, `atob`, `btoa` |
| `stream_web/` | the web's streams; `stream_web/source.rs` is how Rust gives and reads them |
| `events/`, `abort/`, `exceptions/`, `url/`, `text/` | the WHATWG classes |
| `buffer/`, `encoding/`, `string_decoder/` | `Buffer`, `Blob`, `File` and the codecs they share |
| `crypto/` | WebCrypto; `crypto/provider` is the cryptography underneath |
| `fs/` | `fs` and `fs/promises`: each function is one operation in Rust, which checks its own permission and is called at once, with a callback or for a promise |
| `permissions.rs` | the checks every capability calls at its entry |
| `node/streams/`, `node/events/` | `node:stream` and `node:events`, after Node's own `lib`, with their state in Rust |
| `utils/native.rs`, `utils/raw.rs`, `utils/routine.rs` | what built-ins are written with: functions the collector can follow, borrowed values, and `async` blocks on the engine's microtasks |

## Decisions worth knowing

**One crypto library.** WebCrypto and `node:crypto` are AWS-LC's, through
`aws-lc-rs` alone, which a host whose TLS is rustls links already. `aws-lc-sys`
is no dependency here: its version moves on its own, and cargo would then link a
second copy beside the host's. RustCrypto's `rsa` is no alternative: it carries
RUSTSEC-2023-0071, a timing side channel with no patched release. MD5, BLAKE2,
SHAKE and the like, GCM with an IV of an unusual length, and ML-KEM's keys from
seeds are what that crate has no interface for; they are in `crypto/own` and
`crypto/cipher.rs`, held to Node's own output. The `crypto` feature adds one
direct dependency and about half a megabyte.

What it cannot do is refused rather than answered wrongly: an RSA-PSS salt whose
length is not the digest's, an RSA key of a size AWS-LC does not generate or an
exponent other than 65537, ECDSA under a hash its curve is not paired with, a
context for ML-DSA, and private keys that are encrypted.

**Primordials can be reserved.** rquickjs refuses to store userdata while any is
borrowed, and the stream code holds some across calls that need more. A lazy
realm reserves those slots when it is built and fills them in place;
`utils/primordials.rs` has the details.

**An algorithm that fails its checks throws.** Lengths a script chooses are
bounded before they are allocated (`utils/alloc.rs`): an allocation Rust cannot
make aborts the process, which no script may do to its host.

## Gaps

- `networkInterfaces()` marks link-local and multicast addresses internal too,
  where Node marks only loopback.
- `async_hooks` carries stores and nothing else: a hook made by `createHook` is never
  called. Where the intrinsics are frozen, a store does not last past an `await`.
- `process.on('uncaughtException')` hears what a timer, a tick or a listener
  throws. What the script's own body throws goes to the host as the run's
  result.
- `child_process.fork` speaks Node's JSON channel with either runtime at the
  other end, or V8's format with `serialization: 'advanced'`, and passes no sockets
  over it. A host says what `process.execPath` is, whether `process.stdin` is
  its own, and whether the realm has a channel to whoever forked the process.
- `worker_threads` starts workers where the host allows any (`Builder::workers`), and
  otherwise `new Worker` throws `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`. `SHARE_ENV` gives a
  worker a copy. `resourceLimits` can only lower what the realm has. A `SharedArrayBuffer`
  that grows in one realm keeps its old length in the others. The inspector, heap
  snapshots and `moveMessagePortToContext` are missing.
- `http2` and `v8` are there for the libraries that load them, not for what they are
  named after. `http2` has its constants, `v8` its format for values and the numbers of
  the heap. `http2.connect`, `v8.writeHeapSnapshot` and the like throw
  `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`. A `tls` client that offers `http/1.1` does not
  offer `h2` beside it, as nothing here could go on in that.
- `tls` speaks TLS 1.2 and 1.3 with PEM keys, not PFX. A certificate from
  before X.509 version 3 is never `authorized`, though a socket with
  `rejectUnauthorized: false` still talks to whoever has its key.
- `PerformanceObserver`, the resource and navigation entries, and Node's
  `eventLoopUtilization` and `nodeTiming` are missing. Nothing evicts marks: a
  program that marks in a loop has to call `clearMarks`.
- `Intl` is `ferrijs-intl`, behind the runtime's `intl` feature.

## Origin

WebCrypto, `Buffer`, `Blob`, the text codecs, `URL`,
`AbortController`, `DOMException`, the `zlib` codecs, parts of `os`,
`tty`, `perf_hooks` and `navigator` were taken from
[awslabs/llrt](https://github.com/awslabs/llrt) (Apache-2.0) at `0a10758` and
have been modified here since. `node:events`, `node:stream`, `node:path` and
`node:util` follow [Node.js](https://github.com/nodejs/node)'s own `lib` (MIT).
The rest was written here. `LICENSE` and `NOTICE` cover both.
