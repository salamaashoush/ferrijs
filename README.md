# ferrijs

An embeddable JavaScript runtime on QuickJS, written in Rust, for a host
that wants to run scripts it did not write: a plugin system, an
automation tool, a mock server, an agent that executes code. It ships
the Node and web standard library a real program expects, a module
system a host extends with its own API, a bundler that turns TypeScript
and `node_modules` into bytecode, and a sandbox in which nothing is
granted until the host grants it.

```rust
use ferrijs::{Permissions, RunOptions, Runtime};

# async fn start() -> Result<(), Box<dyn std::error::Error>> {
let rt = Runtime::builder()
  .permissions(Permissions::none().allow_read(["./data"]).allow_net(["api.example.com"])?)
  .build()
  .await?;

let run = rt.eval_script(
  "const fs = require('node:fs'); return fs.readdirSync(args[0]).length",
  &["./data".into()],
  RunOptions::default(),
).await;
println!("{:?} in {}ms", run.result, run.duration_ms);
# Ok(())
# }
```

## What a realm has

- **The web platform**: `fetch`, `Headers`, `Request`, `Response`, `WebSocket`, the
  Streams API, `URL`, `URLSearchParams`, `TextEncoder` / `TextDecoder`,
  `crypto` (WebCrypto with ML-DSA, ML-KEM, SHA-3 and the classics),
  `AbortController`, `Event` / `EventTarget`, `MessageChannel`, `BroadcastChannel`,
  `URLPattern`, `Blob`, `File`, `FormData`, `structuredClone`, `atob` /
  `btoa`, `performance`, the compression streams, the timers,
  `queueMicrotask`, `reportError`, `console`.
- **The Node modules**, under the names Node serves them: `node:fs`
  (and `fs/promises`), `path`, `buffer`, `crypto`, `events`, `util`,
  `assert`, `url`, `os`, `zlib`, `net`, `tls`, `http`, `https` and `dns` (under the
  `net` grant), `async_hooks`,
  `child_process` (under the `run`
  grant), `stream` (and `stream/promises`, `stream/consumers`),
  `stream/web`, `querystring`, `util/types`, `constants`, `string_decoder`, `timers`, `perf_hooks`, `tty`,
  `diagnostics_channel`, `readline`, `process`, `worker_threads` (as many as the host
  allows); `require()` for the CommonJS
  spelling; `process` with `env`, `cwd()`, `hrtime`, `nextTick`,
  `permission.has()` and `permission.drop()`.
- **`Intl`**, with the `intl` feature: `Collator`, `NumberFormat`,
  `DateTimeFormat` (IANA time zones, every CLDR calendar ICU4X has),
  `PluralRules`, `RelativeTimeFormat`, `ListFormat`, `DisplayNames`,
  `Segmenter`, `Locale`, `supportedValuesOf`, and `localeCompare`,
  `toLocaleString` and `toLocaleUpperCase` over them. It runs on ICU4X
  with CLDR's data compiled in, installs on first read, and keeps the
  formatters the built-in methods make. `crates/ferrijs-intl/README.md`
  lists where it differs from V8.
- **ES modules** from disk under a policy (a root, optionally a jail,
  optionally none at all), and native modules a host registers.
- **A run bracket**: a wall-clock budget enforced by the interrupt
  handler with a backstop for a run parked on a native await, a heap
  ceiling, a stack ceiling, console capture with size limits, and a
  poison flag when a run must not continue.

Parts of the standard library began as [awslabs/llrt](https://github.com/awslabs/llrt)'s,
and others follow Node.js's own; `crates/ferrijs-std/README.md` says which, and
where Node's behaviour is still missing.

## The sandbox

A realm starts with nothing. Six grants (`read`, `write`, `net`,
`env`, `sys`, `run`), each none, all or a list, with deny lists on top, held
in one container per realm that only ever narrows. A module the policy
withholds is absent, not present and refusing. `eval` can be switched
off, the intrinsics frozen, the clocks coarsened. The model and the
research behind it (Deno, Node, workerd, Hardened JavaScript, and why
Java's stack-inspection model was removed) are in
[docs/SANDBOX.md](docs/SANDBOX.md).

## The crates

| crate                 | what                                                              |
|-----------------------|-------------------------------------------------------------------|
| `ferrijs`             | the runtime: realm, event loop, limits, modules, console, `fetch` |
| `ferrijs-std`         | the standard library and the permission checks it makes           |
| `ferrijs-permissions` | the policy: grants, deny lists, the container, path and host rules |
| `ferrijs-fetch`       | the WHATWG fetch model and reqwest send loop with the SSRF guard   |
| `ferrijs-intl`        | ECMA-402 `Intl` on ICU4X, behind the runtime's `intl` feature      |
| `ferrijs-bundle`      | `oxc` + `oxc_resolver` to bytecode, cached on disk under an ABI tag |
| `ferrijs-cli`         | `ferrijs run file.ts --allow-net api.example.com`                  |
| `ferrijs-macros`      | `#[ferrijs::class]`, `methods` and `mixin`, reached through `ferrijs` |
| `ferrijs-napi`        | the Node-API engine that loads native `.node` addons               |
| `ferrijs-serde`       | serde over a script's values                                       |
| `ferrijs-test`        | Playwright's `test` and `expect` for TypeScript and JavaScript     |
| `ferrijs-test-runner` | what runs them: workers, fixtures, retries, reporters; no JavaScript |
| `ferrijs-expect`      | the matchers of its `expect`                                       |

`ferrijs test` runs tests written against Playwright's `test` and `expect`,
imported from `ferrijs/test`, with the same `--allow-*` flags.

For many scripts, `ferrijs batch a.js b.ts ...` runs each file in a realm
of its own inside one process, as many at once as there are cores (or
`--jobs`), and prints a JSON line per file in the order given. A process
per file costs milliseconds before any script runs; a realm costs tens of
microseconds.

## Extending

```rust
use ferrijs::js::{Function, IntoJs};

struct Acme;

impl ferrijs::Extension for Acme {
  fn name(&self) -> &str { "acme" }

  fn globals(&self, globals: &mut ferrijs::Globals) {
    globals.add("greet", |ctx| {
      Function::new(ctx.clone(), |name: String| format!("hello {name}"))?.into_js(ctx)
    });
  }
}

# async fn start() -> Result<(), ferrijs::ScriptError> {
let rt = ferrijs::Runtime::builder().extension(Acme).build().await?;
# Ok(())
# }
```

A host names no crate but `ferrijs`: `ferrijs::js` has the values and
functions of a script, and `#[ferrijs::class]` makes a class of a type of the
host's. An extension declares globals that are made when they are first read,
registers native modules (served to `import` and `require` from one
definition), chains resolver/loader pairs, and answers `require` ahead of the
table. A host with per-run globals installs them in the body it hands to
`Runtime::run`, which runs under the same bracket as `eval_script`.

[docs/EMBEDDING.md](docs/EMBEDDING.md) covers the rest of the host API:
classes, state kept in the realm, callbacks and event pumps, errors, value
conversions and bundles. [docs/UPGRADING.md](docs/UPGRADING.md) says what a new
version asks of a host, and [docs/ROADMAP.md](docs/ROADMAP.md) what is to come.

## Building

Stable Rust, pinned in `rust-toolchain.toml`. `just ready` is the gate:
format, clippy with warnings denied, docs, every test.

## License

MIT or Apache-2.0, at your option. `crates/ferrijs-std` carries the
Apache-2.0 sources it took from llrt and MIT code that follows Node.js; see its
`LICENSE` and `NOTICE`.
