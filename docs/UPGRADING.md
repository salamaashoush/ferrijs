# Upgrading

## 0.16 to 0.17

### Tests

- **A host has details of its own** for `test()`, `describe()` and, for a file,
  `describe.configure()`. `RealmFactory::details` names them and `read_detail` makes
  annotations of what a test file gives, or refuses it, and the error then names the line.
  A test has those of its file and of the blocks around it, and its own.
- **`TestHost::unable`** says why a host cannot run a test, such as one that needs what its
  browser has not got. The test is skipped before any hook or fixture of it, its result has
  the reasons, and `--ignored` counts it with the others that are skipped.

## 0.15 to 0.16

- **The Node modules are a feature, `node`**, which is on by default, and `net`, `tls` and
  `watch` bring it along. With `default-features = false`, name it if your scripts import
  `node:fs` or any other. Without it there is no module of Node's, no `ferrijs::node` and
  no `process.stdin`, and the program is 3.8 MB smaller.
- **`fetch-classes` has `Headers`, `Request` and `Response` without the HTTP client.** A
  host that had `fetch` for those alone, and called `without_fetch`, can take it instead.
- **`WebAssembly`**, with the feature `webassembly`: version 2.0 without SIMD, interpreted.
  Its memory counts against the realm's, and its loops end with the deadline.
  `Builder::without_webassembly` and `strict` leave it out of a realm.
- **Node-API is the engine's own.** `ferrijs-napi` has the loader of addons, their threads
  and Node's `Buffer`, and no longer the other functions as Rust items.
- **Cached bytecode of 0.15 is not read.** The cache tells by its tag and compiles again.

## 0.14 to 0.15

ferrijs brings an engine of its own, `ferrijs-engine`, in place of `rquickjs`. A host that
goes by `ferrijs::js` sees nothing of that. One that still depends on `rquickjs` itself has
two engines in its binary, whose C symbols clash: drop that dependency.

### Hosts

- **`error.stack` begins with the name and the message**, as in Node. Code that took the
  first line for the first frame has to skip one. `Called`, as a parameter, is the name of
  the method and the stack that led to it without an `Error` being made.
- **`Runtime::run_to_end`** runs a body to its end even when the caller drops the future,
  which took a task of the host's. It needs the `Runtime` in an `Arc`.
- **A received request may have no body**: `web::Request::body` is an `Option`.
- **The timers have no callback policy.** `CallbackPolicy` and `NoPolicy` are gone.
- **Cached bytecode of 0.14 is not read.** The cache tells by its tag and compiles again.

### Classes of a host

- **A class throws when a script calls it without `new`**, as one of its own does.
- **A `String` parameter has U+FFFD for each half of a character** that stands alone. Such
  a call threw. `ferrijs::js::String` keeps the text as it is.
- **Accessors are configurable**, so that a script can replace one, as in a class of its own.

### Scripts

- **Process ticks run before promises**, as in Node.
- **`new AbortSignal()` throws** and `signal.reason` cannot be assigned.
- **A module goes by what the runtime made.** A test that puts its own `setTimeout` or
  `Buffer` on `globalThis` no longer changes what `node:stream` or `timers/promises` do.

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
- **Rust 1.101 is needed** to build it.
- **mimalloc is 3.7.** Cargo links one copy of it, so a host that depends on
  `mimalloc` or `libmimalloc-sys` itself has to ask for `3.7` as well.
- **A plan can have tests that something else runs**, such as a harness binary:
  `TestPlan::add_remote` puts them in, and they are selected, listed, sharded and counted
  as the others are. They run after those of this process, in the same worker slots.
  `TestSuite` has the field `remote` for it, which is `None` for all others.
- **`reporter::stream::LineEncoder` and `reporter::blob::decode_line`** (feature `shards`)
  turn a reporter's event into a line of JSON and back.
- **`StepTracer::open` is told of every step**, assertions and other steps that run no body
  among them. `TracedStep::nests` tells those apart, and `subtitle` has the locator, for a
  host that records them itself to leave them out.
- **A negated assertion that fails says `Expected: not ...`.**
- **`JsFrontend::with_load_report`** times each module as test files are loaded, and
  `load_report` has the result by file, package and module.
- **Workers are off** until `Builder::workers` says how many there may be. See
  [Workers](EMBEDDING.md#workers).
- **`weight::buffer` and `weight::view`** ask for bytes that are `Send`, since a buffer may
  leave with a message.
- **Children end with their realm** unless the script detached or `unref`'d them.
- **Features.** With `default-features = false`, name what you use: `crypto`,
  `brotli`, `zstd`, `net`, `tls`, `fetch`, `napi`, `urlpattern` and `watch` are each
  optional. `net` and `tls` are new and on by default, which makes a default build
  larger. See [What to link](EMBEDDING.md#what-to-link).
- **`Limits` and `RunOptions` have a `cpu` field**, a budget of processor time. Code that
  names every field has one more to name.
- **`Builder::strict`** is a realm for a script that is not trusted. See `SANDBOX.md`.

### Classes of a host

- **An argument that does not fit is named.** A method of `#[ferrijs::methods]` throws
  `TypeError: value: expected string, got number`, where it said "Error converting from js
  'int' into type 'string'". The name is the parameter's in `camelCase`, or what
  `#[js(name = "...")]` on it says.
- **So is a member of its options.** `ferrijs-serde` says `proxy.server: expected string, got
  number` and `waitUntil: expected one of (load|commit)`, where it had serde's wording and no
  place. `Error::path` answers with the place alone.
- **What a script leaves out is `undefined`.** An `Option` or a `Value` is then given, where
  the call was refused for having too few arguments.
- **An `async` method always answers with a promise.** It is rejected when an argument does
  not fit, where that was thrown at the call.

### Test runners

- **Two crates have new names.** `ferrijs-test` is now `ferrijs-test-runner`: workers,
  fixtures, retries and reporters, without JavaScript. `ferrijs-testjs` is now
  `ferrijs-test`: `test` and `expect` for TypeScript. Change `ferrijs_test::` to
  `ferrijs_test_runner::` first, then `ferrijs_testjs::` to `ferrijs_test::`.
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
- **The order of things is Playwright's.** `beforeAll` and `afterAll` run around the tests
  of their `describe`, nested ones inside those around them. The tests of a file run in
  the order they are written and on one worker, unless `fullyParallel` or a parallel
  `describe` says otherwise. A worker ends with the first test that fails, and another
  goes on. A serial `describe` is tried again as a whole.
- **What used to pass may fail.** A failing `beforeAll` hook fails a test, where all of
  them were skipped and the run passed. So does an exception that nothing catches, and a
  promise that is rejected with nobody listening. After a timeout, `afterEach` hooks and
  the teardown of fixtures still run.
- **`TestHost`, `WorkerHost` and `AttemptHost`** are where a host adds to a run: options
  that need a worker of their own, fixtures, and work before, after and at the end of each
  attempt. `TestRunner::with_host` takes one, in place of `with_attempt_hook`.
- **`WarmWorker`** keeps a worker ready and runs one test at a time on it.
- **`TestSuite` has a `scope`** with its hooks, its mode and the scope around it.
  `SuiteDef` names a `parent` and a `label`. `TestCase::new(id, body)` makes a test.
- **`retries` is `Retries`**, a number or rules by what the failure was. `5.into()` makes
  one of a number.
- **`TestInfo::attach`** is no longer `async`, and `attachments` is behind a plain mutex.
- **`RunStop::interrupt`** cuts short the tests that are running, as `globalTimeout` does
  now. Both still clean up, and report what there is.
- **`Reporter::reads_assertions`** says whether a reporter looks at the assertions among
  the steps of an attempt. It answers yes unless it is overridden, and where nobody does
  they are not recorded. The terminal reporters, `json` and `junit` do not.
- **Terminal output is gathered** and written when the reporters have nothing left to do.
  Whoever writes to stdout beside them calls `reporter::base::flush_stdout` first.
- **`Reporter::reads_preamble`** says whether a reporter looks at the tree of tests that
  `RunStarted` carries. It answers yes unless it is overridden.
- **`ConfigDocument::made_by`** is for a host with a config of its own.
- **`testInfo.errors`** has objects with a `message` and a `stack`, where it had texts, and
  what was thrown as well as what soft assertions found.
- **Reporters.** `list`, `line`, `dot`, `github`, `json` and `junit` say what Playwright's
  say. `terminal` is now `list`. New are `failures`, `teamcity`, and, behind the `reports`
  feature, `allure`, `ctrf`, `markdown` and `perfetto`. The `shards` feature has `blob` and
  `stream` and merges the reports of shards. `set_product` gives them the name, the version
  and the environment prefix of the runner that is built on this one.
- **`TestFailure`** has a `snippet`, the source around the failure, and a `screenshot` for a
  host that has one. `TestFailure::headline` is the message with the class of the error
  before it, which reports now show.
- **`ExpectedStatus::Skip`** is a test that was told not to run. One that another kept from
  running is counted as "did not run".
- **`record_soft_error`** of `TestHostBridge` and `ExpectHost` takes a `TestFailure`, which
  says where the assertion is.
- **`TestId::column`** is known for tests in JavaScript. It is where the call starts, where
  Playwright names its parenthesis.
- **`ReporterEvent`**: `TestStarted` has the test's `tags`, `RunError` the worker it came
  from. `TestPlan::documents` goes to reporters as it is.
- **A host's own config** can hold a `TestConfig` with `#[serde(flatten)]`. Keys of a project
  that only the host knows are in `ProjectConfig::other`, and sections of `expect` in
  `ExpectConfig::other`. `testMatch` and `testIgnore` are `FilePattern`s, globs or regular
  expressions. New are `respectGitIgnore`, `shard` and `tag`; `captureGitInfo` takes
  `{ commit, diff }`, and says what Playwright's does.
- **`TestHost::configure`** settles a config once, for the run and for each project, and may
  leave a value of its own in `TestConfig::host`. `TestConfig::project` is the entry a config
  was merged from. `TestRunner::project_runs` may fail.
- **`TestHost::start_run`, `end_run`, `start_project` and `end_project`** are asked around a
  run and its projects.
- **Global setup and teardown run once** for all projects. Each project ran its own.
- **A run without tests fails**, unless `passWithNoTests` is set or another shard has them.
- **`--shard` comes after** `--grep`, `.only` and `--last-failed`, and a project that others
  depend on runs whole on every shard.
- **A failure in Rust names its line.** `TestFailure::msg`, `?`, `context` and
  `with_context` keep where they were called, unless that is in a library's own sources.
  `Product::is_own_source` says which files are a host's own, and `Product::describe_error`
  makes the failure of its errors. Build a `Product` with `..Product::default()`.
- **`IntoTestResult`** is what a test in Rust may return: `()`, or a `Result` with any error
  that can be shown.
- **`RealmFactory`** has hooks for a host: `install_test` adds to the test API, with
  `HostFixture`s made in Rust and options, `test_exports` and `test_specifiers` name more
  exports and more modules. `TestExtension::new` takes the factory.
  `JsFrontend::plan_files` takes the files as they are.
- **`HostFixture::takes`** names the fixtures of `test` that one made in Rust is made from,
  as a suite has overridden them. With `each_test`, one of a worker is made again for each
  test, and fixtures of the worker may take it.
- **`RealmFactory::settle_use`** changes what `test.use` gives before anything reads it.
  `complete_use` fills in the options of all layers together, as `contextOptions` does.
- **`RealmFactory::realm`** may say with `Realm::on_close` what to end when a realm is done
  with. An error of it fails the run.
- **Plain scripts are tests** where a host asks for it: `TestFiles::scripts`, with the
  fixtures of `RealmFactory::script_globals` as globals. `run_script_test` is gone.
  `SessionPool::is_current` tells whether the files of a plan have changed.
- **`RealmTest`** is a test without a body, whose steps a host calls one by one.
  `current_test` finds the test that a realm is in, and `fixture_set_of` the fixtures of a
  `test` object. A host that builds the realm itself adds the test API with
  `TestExtension::add_to`, or `without_tests` where only scripts run. It ends with
  `teardown_worker_fixtures`, and `TestConsole` gives a test what its realm prints.
- **`TestApi::of`** is the test API for an extension that is installed after `ferrijs-test`.
  `test` itself takes no more fixtures once test files run: `defineFixtures` threw nothing
  there and reached some suites only.
- **`JsFrontend::with_cache`** takes the bytecode cache of a host.
- **`WarmWorker`** goes on under another config with `set_config`, and leaves a scope when
  told to with `finish_scope`.
- **A test that never yields** (`for (;;);`) is cleaned up after: its `afterEach` and
  `afterAll` hooks run and its fixtures are torn down, in the realm that was halted, each
  under a limit of its own. A host does so with `Deadline::resume`.
- **`retryStrategy: 'isolated'`** and other late retries no longer get lost. A worker that had
  left could take one, and the run ended without it.
- **`TestPlan::keeps_order`** starts tests in the order of the plan, not the longest first.
- **`TestHost::snapshot_template`** says where screenshots or aria snapshots go by the config.
- **`testInfo.project`** is the whole project, and a failure tells what caused it.
- **The error of an `expect`** has the name `Error`, as Playwright's has. It was
  `AssertionError`, though not for `expect.soft`.
- **An `import` gets a package's `import` build** where its `exports` list `require` first, as
  those of `date-fns` do, and a `require` the other. Either got whichever came first, and
  names of the package were missing.
- **`ferrijs test --only-changed [ref]`** runs the test files that a change reaches, through
  any import: `JsFrontend::reached_by` and `changed::files_changed_since`. A host tells the
  runner with `CliOverrides::affected_files`.
- **Naming a file runs no other.** Every test file was compiled and evaluated first.
  `JsFrontend::select` picks them before that, for `plan_files`.
- **A `tsconfig.json` that is new** counts for a bundle that is cached.
- **`RealmFactory::keeps_collection`** lets the first worker go on in the realm that the
  tests were collected in, so that a test file is evaluated once. It is off unless a host
  says so, since such a realm was built before the run began.
- **`TestInfo::running_step`** is what `attach_to_step` takes for the step that runs.
- **`testInfo.locks`** and `TestInfo::locks` name the locks that a test declares.
- **`TestRunner::with_global_values`** gives a run fixtures that are there already.
- **`IgnoredTests`**, `--ignored` and `--include-ignored`, picks tests that are skipped
  otherwise.
- **A worker's fixtures are set up before the time of its first test begins**, for the ones
  that `TestCase::fixture_requests` names.
- **`pause`** holds every limit while a debugger or a person holds a test: `pause::park`.
  A realm's own limit does so with `Builder::pause_clock(Arc::new(ParkedClock))`.
- **`TestHost::describe_config`** adds to the config that reporters and `testInfo.config`
  show, and `TestHost::condition` answers conditions of a `skip` that the runner does not
  know. `worker::unknown_condition` finds one that nobody knows.
- **`AttemptHost::scope`** is around the code of a test. `step::step` and
  `step::current_test` find the test of the task they run in.
- **The lock `-exclusive-`** keeps every other test from running. Under `cargo nextest`,
  locks hold between processes. `locks::acquire` takes the root of the config.
- **`--repeat-each`** leaves out the projects that others depend on.
- **`WarmWorker::new`** takes its host in an `Arc`.
- **Runs that share an output directory**, as under `cargo nextest`, no longer delete each
  other's files: the last to leave cleans up, and `preserveOutput: 'never'` is for a run
  that is alone.
- **A panic in a test** is in its report and no longer on stderr, with the frames of the suite
  alone. `panics::catch_panic` does the same for a host.
- **`ReporterFactory::create`** is told the `ReporterMode`.
- **`Fixture::on_teardown_result`** may fail. `FixturePool::requests_any` tells whether a
  test takes a fixture, and `WarmWorker::with_expected_tests` lets its host work ahead.
- **`ArcValue`** keeps the name of its type, which the error for a wrong request gives.
  `Arc::new(value) as ArcValue` makes one as before; take the value out with
  `fixture::downcast`.
- **`--grep`** also matches a test's tags, its titles joined with spaces, and the names of the
  terse listing, so nextest can start what it was told of.
- **A listing** has the tests in the order they are declared, by file. `print_terse` writes
  one name a line, for a tool that runs them one by one.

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
- **`ferrijs run` and `ferrijs eval`** run a script that is no module in sloppy mode, as
  Node does, unless it says `'use strict'` or `--strict` is given. `Runtime::eval_program`
  is the same for a host. `eval_script` is as strict as it was.
- **`require` loads ES modules** from disk, and packages that have nothing else, as Node
  does: the answer is the module's namespace, with `__esModule` where it has a default
  export. What such a module imports is found in `node_modules`, `CommonJS` files
  included. One with a top-level `await` is refused with `ERR_REQUIRE_ASYNC_MODULE`, but
  only once it has begun to run. A module that is both imported from disk by the program
  and required has two instances.
- **The conditions of a package's `exports`** count in the order the package has them in,
  `module-sync` among them, and its `imports` (`#name`) are followed.
- **`http2` and `v8`** can be imported, for the libraries that only ask them something. See
  the gaps in `crates/ferrijs-std/README.md`.
- **`worker_threads`** has real workers, where the host allows them. Ports can be
  transferred, `BroadcastChannel` and `Atomics.waitAsync` are there, and a transferred
  `ArrayBuffer` of 16 KB or more is moved and not copied. A port that is sent over its own
  channel closes that channel; it used to be refused.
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
