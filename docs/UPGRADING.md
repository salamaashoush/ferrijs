# Upgrading

## 0.13 to 0.14

### Hosts

- **`ferrijs::rquickjs` is gone.** `ferrijs::js` has the values, functions and
  errors of a script, and `#[ferrijs::class]`, `#[ferrijs::methods]` and
  `#[ferrijs::mixin]` make classes. Drop the direct dependency on `rquickjs`: with
  another version of it in the graph its types are not ours.
- **`fetch::abort` is gone.** `fetch` waits on the signal itself. `ferrijs::web`
  makes and reads `Request`, `Response`, `Headers` and bodies.
- **`Vec<u8>` in a method's signature no longer compiles.** A script got an array of
  numbers for it. Use `Bytes` or `Buffer`.
- **`url_format`, `url_to_http_options`, `file_url_to_path` and `path_to_file_url`**
  are gone from the Rust side. A script still has them in `node:url`.
- **A run can be asked to stop.** `RunOptions::cancel` and `grace` abort the script's
  `AbortSignal` before the interpreter is halted. `Run::ended` says which it was, and
  `ScriptErrorKind::Cancelled` is new: a `match` on the kind needs an arm for it.
- **The memory limit covers native buffers.** What Rust holds for a script counts, so
  a limit that was just enough may be too small now. Running out ends the run as
  `MemoryLimit` at once, wherever it happens; within a chain of promises it used to
  wait for the deadline and end as `Timeout`.
- **mimalloc is 3.7.** Cargo links one copy of it, so a host that depends on
  `mimalloc` or `libmimalloc-sys` itself has to ask for `3.7` as well.
- **Children end with their realm** unless the script detached or `unref`'d them.
- **Features.** With `default-features = false`, name what you use: `crypto`,
  `brotli`, `zstd`, `net`, `tls`, `fetch`, `napi`, `urlpattern` and `watch` are each
  optional. `net` and `tls` are new and on by default, which makes a default build
  larger. See [What to link](EMBEDDING.md#what-to-link).

### Test runners

- **`ferrijs-expect` compares a host's own values.** `LiveValue` has a `Key` type and
  asks for `get_prop` and `get_key`. `enter` may refuse what is nested too deep for the
  stack. `Asymmetric`, `CustomAsymmetric` and `Evaluator` are generic over the value and
  mean JSON where they name none.
- **`Reporter::follows_steps`** says whether a reporter wants `StepStarted` and
  `StepFinished`. It answers yes unless it is overridden. Subscribe with
  `EventBusBuilder::subscribe_reporters`, and where nobody follows them they are not made.
- **`StepParams`** is what `StepOptions::params` and `TestStep::params` hold. It comes
  from a `serde_json::Value`, and `to_value` makes one.
- **`BudgetStart`** is passed by reference and is no longer `Copy`.
- **A `timeout` of 0 in the config** is no limit, where it ended a test at once.

### Scripts

- **`Headers`, `Request` and `Response`** follow Node 27. A bad header or a body chunk
  that is neither text nor bytes is a `TypeError`, where it was dropped.
  `request.headers` is one object, so a change to it lasts.
- **`URLSearchParams.set`** no longer drops equal pairs of other names.
- **`Buffer`** has Node 27's errors, codes and `Buffer(...)` semantics.
  `TextDecoder` refuses `hex`, `base64` and `buffer`, which are no encodings of text.
- **Errors of the system** no longer list `message` among their own members, so
  `Object.keys(error)`, a spread and `JSON.stringify(error)` are without it, as in Node.
- **`atob` and `btoa`** throw an `InvalidCharacterError` `DOMException`, where it was a
  `TypeError`.
- **TLS errors are told apart.** What was always `UNABLE_TO_VERIFY_LEAF_SIGNATURE` may
  be `SELF_SIGNED_CERT_IN_CHAIN`, `UNABLE_TO_GET_ISSUER_CERT_LOCALLY` or
  `INVALID_PURPOSE`.
- **`createRequire`** takes a file URL or an absolute path and nothing else.
- **`AsyncLocalStorage`** keeps its store past an `await`.
- **`console`** writes through `process.stdout.write` where a script put a function of
  its own there. The host's sink does not see those lines.
- **`expect` compares what a script has**, not a JSON copy of it: functions, `undefined`,
  `Infinity`, bigints, symbols and class instances are told apart. An assertion that
  only passed because the copy had lost the difference fails now.
- **`toThrow`** answers at once, and with a promise only for an async function. One that
  was not waited for used to pass whatever happened.
- **Decorators and `accessor`** can be used in every module that is bundled. They follow
  the standard, not TypeScript's `experimentalDecorators`.
