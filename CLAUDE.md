# CLAUDE.md

Guidance for working in this repository.

## What this is

ferrijs is an embeddable JavaScript runtime on QuickJS. A host builds a
`Runtime` (one realm: engine, context, the single event loop that owns
them, and the policy they run under), adds its own API as `Extension`s,
and runs scripts, compiled modules, or bodies of its own under the same
bracket. Two hosts consume it: ferridriver (browser automation, sibling
checkout `../ferridriver`) and ferrimock (a mock server, `../ferrimock`),
both by VERSION from crates.io. Nothing that only works inside this
workspace reaches them: a `[patch.crates-io]` or a `.cargo/config.toml`
`paths` override is local to whoever builds it, so a fix to a dependency
has to go upstream or be published to land for them.

## Crates

```
ferrijs              the runtime: Runtime/Builder, vm loop, limits, modules, console, fetch glue
ferrijs-std          the standard library (partly from llrt, ours to change) and its permission checks
ferrijs-permissions  the policy: Permissions, Allow, Deny, Container, PathRule, NetRule
ferrijs-fetch        WHATWG fetch model + reqwest send loop + NetGuard (SSRF)
ferrijs-bundle       oxc + oxc_resolver -> bytecode, BytecodeCache
ferrijs-cli          `ferrijs run` / `ferrijs eval`
ferrijs-macros       the attributes that make a Rust type a script's class
ferrijs-intl         ECMA-402 `Intl` on ICU4X, behind the `intl` feature
ferrijs-napi         Node-API engine for native addons
ferrijs-serde        serde over a script's values
ferrijs-test         test and expect for JS; ferrijs-test-runner runs them (no JS), ferrijs-expect the matchers
```

Dependency flow: cli -> bundle -> ferrijs -> std -> permissions; ferrijs
-> fetch -> permissions.

## Rules that exist because they were broken once

- **One policy per realm, narrowing only.** No dynamic scope, no
  "narrow around this call", no policy carried through a timer. Two
  trust levels are two realms. `docs/SANDBOX.md` has the research; read
  it before touching anything that grants or checks authority.
- **Absent beats refusing.** A module the policy withholds is not
  served; `fetch` is not installed rather than installed-and-refusing.
- **Every check is the runtime's.** `ferrijs_std::permissions::check_*`
  at the entry point of the capability, throwing the
  `PermissionDeniedError` with Node's `ERR_ACCESS_DENIED` shape. A host
  extension calls the same functions; it never re-implements a check.
- **Never a transient `async_with` against a runtime.** The scheduler
  has one wake slot; exactly one future (the VM loop) polls it. Use
  `Runtime::with` / `vm_with!`. See `crates/ferrijs/src/vm.rs`.
- **A script never picks the size of a Rust allocation.** A failed one
  aborts the process, and the engine's memory limit does not see it.
  Bound the length first; `ferrijs_std::utils::alloc` does it.
- **Built-ins are Rust.** JavaScript is for the scripts a host runs. A
  built-in stays JavaScript only where the engine leaves no other way,
  with the proof beside it. `utils::native` makes functions and classes
  the collector can follow; `utils::raw` is for what runs per event or
  per chunk; `utils::routine` runs an `async` block on the engine's own
  microtasks. Code that came from llrt or rquickjs-serde keeps its license and is
  otherwise held to these rules.
- **The bundler reads the runtime's module table.** A `Bundler` is
  built over the same `ModuleRegistry` the realm is, so what stays
  external at bundle time is what the realm serves at link time.
- **Bytecode is loaded only under a matching ABI tag.** `Module::load`
  is unsafe; the cache keys every record by QuickJS version, arch,
  endianness and pointer width, and validates every transitive input.

## Gate

`just ready`: `cargo fmt --all -- --check`, `cargo clippy --workspace
--all-targets --all-features -- -D warnings`, `cargo doc` with warnings
denied, `cargo test --workspace --all-features`. Never commit with any
of the four red. CI also spell-checks (`typos`), which the gate does
not run. No `#[allow]` without a comment saying why the lint is wrong
here, and only where it is.

## Style

Stable Rust (pinned), edition 2024, 2-space indent, 120 columns.
Pedantic clippy is on. Comments carry the why the code cannot; no
narration, no planning metadata, no emoji anywhere. Commit messages:
conventional prefix, a body that names the mechanism and what stops it
coming back, no AI attribution.
