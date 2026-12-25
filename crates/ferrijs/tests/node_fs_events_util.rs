#![allow(clippy::expect_used, clippy::panic)]
//! `node:fs` beyond its promises, `node:events`, `node:util` and the rest of
//! `process`. The expected values are what Node 27 answers.

use ferrijs::{ModulePolicy, Permissions, RunOptions, Runtime};
use serde_json::json;

async fn realm(root: &std::path::Path, permissions: Permissions) -> Runtime {
  Runtime::builder()
    .permissions(permissions)
    .modules(ModulePolicy::new(root))
    .build()
    .await
    .expect("realm")
}

async fn eval(source: &str) -> serde_json::Value {
  let root = tempfile::tempdir().expect("tempdir");
  let rt = realm(root.path(), Permissions::all()).await;
  let args = [json!(root.path())];
  let run = rt.eval_script(source, &args, RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

const FS: &str = "const fs = require('fs'); const at = (name) => args[0] + '/' + name; ";

#[tokio::test]
async fn failed_calls_carry_the_fields_nodes_do() {
  let out = eval(&format!(
    "{FS} const seen = (f) => {{ try {{ f(); return 'no error' }} catch (e) {{
       return [e.code, e.syscall, e.errno < 0, e.message.replaceAll(args[0], '')] }} }};
     fs.mkdirSync(at('d/e'), {{ recursive: true }});
     return [seen(() => fs.unlinkSync(at('q'))), seen(() => fs.rmdirSync(at('d'))), seen(() => fs.mkdirSync(at('d'))),
       seen(() => fs.renameSync(at('q'), at('r'))), seen(() => fs.readdirSync(at('q'))), seen(() => fs.writeFileSync(at('q/x'), '')),
       seen(() => fs.rmSync(at('q'), {{ force: true }})), seen(() => fs.rmSync(at('d'), {{ force: true }}))[0]]"
  ))
  .await;
  assert_eq!(
    out,
    json!([
      [
        "ENOENT",
        "unlink",
        true,
        "ENOENT: no such file or directory, unlink '/q'"
      ],
      ["ENOTEMPTY", "rmdir", true, "ENOTEMPTY: directory not empty, rmdir '/d'"],
      ["EEXIST", "mkdir", true, "EEXIST: file already exists, mkdir '/d'"],
      [
        "ENOENT",
        "rename",
        true,
        "ENOENT: no such file or directory, rename '/q' -> '/r'"
      ],
      [
        "ENOENT",
        "scandir",
        true,
        "ENOENT: no such file or directory, scandir '/q'"
      ],
      ["ENOENT", "open", true, "ENOENT: no such file or directory, open '/q/x'"],
      "no error",
      "ERR_FS_EISDIR"
    ])
  );
}

#[cfg(unix)]
#[tokio::test]
async fn a_directory_is_made_under_the_umask_and_a_temporary_one_is_private() {
  let out = eval(&format!(
    "{FS} fs.mkdirSync(at('open')); await fs.promises.mkdir(at('later')); const made = fs.mkdtempSync(at('t-'));
     return [fs.statSync(at('open')).mode & 0o022, fs.statSync(at('later')).mode & 0o022, fs.statSync(made).mode & 0o777,
       /t-[A-Za-z0-9]{{6}}$/.test(made)]"
  ))
  .await;
  assert_eq!(out, json!([0, 0, 0o700, true]));
}

#[tokio::test]
async fn descriptors_read_and_write_where_they_are_told() {
  let out = eval(&format!(
    "{FS} const fd = fs.openSync(at('f'), 'w+'); fs.writeSync(fd, 'abcdef'); const into = Buffer.alloc(4);
     const count = fs.readSync(fd, into, 0, 4, 1); const {{ size }} = fs.fstatSync(fd); fs.ftruncateSync(fd, 2); fs.closeSync(fd);
     const code = (f) => {{ try {{ f() }} catch (e) {{ return e.code }} }};
     return [count, into.toString(), size, fs.readFileSync(at('f'), 'utf8'), code(() => fs.closeSync(fd)),
       code(() => fs.openSync(at('f'), 'wx')), code(() => fs.openSync(at('f'), 'zz')), code(() => fs.fstatSync(1))]"
  ))
  .await;
  assert_eq!(
    out,
    json!([4, "bcde", 6, "ab", "EBADF", "EEXIST", "ERR_INVALID_ARG_VALUE", "EBADF"])
  );
}

#[tokio::test]
async fn a_descriptor_needs_the_grant_its_flags_ask_for() {
  let root = tempfile::tempdir().expect("tempdir");
  std::fs::write(root.path().join("f"), "kept").expect("write");
  let rt = realm(root.path(), Permissions::none().allow_read([root.path()])).await;
  let source = format!(
    "{FS} const code = async (f) => {{ try {{ await f(); return 'allowed' }} catch (e) {{ return e.code }} }};
     const done = (f) => new Promise((ok, no) => f((e) => (e ? no(e) : ok())));
     return [await code(() => fs.closeSync(fs.openSync(at('f'), 'r'))), await code(() => fs.openSync(at('f'), 'r+')),
       await code(() => fs.openSync(at('f'), fs.constants.O_WRONLY | fs.constants.O_TRUNC)), await code(() => fs.truncateSync(at('f'))),
       await code(() => fs.linkSync(at('f'), at('g'))), await code(() => fs.utimesSync(at('f'), 1, 1)),
       await code(() => fs.appendFileSync(at('f'), 'x')), await code(() => done((cb) => fs.writeFile(at('f'), 'x', cb))),
       await code(() => done((cb) => fs.createWriteStream(at('f')).on('error', cb).on('close', cb))),
       await code(() => fs.cpSync(at('f'), at('g'))), await code(() => fs.openSync('/etc/hosts', 'r'))]"
  );
  let run = rt
    .eval_script(&source, &[json!(root.path())], RunOptions::default())
    .await;
  let denied = "ERR_ACCESS_DENIED";
  assert_eq!(
    run.result.expect("run"),
    json!([
      "allowed", denied, denied, denied, denied, denied, denied, denied, denied, denied, denied
    ])
  );
  assert_eq!(std::fs::read_to_string(root.path().join("f")).expect("read"), "kept");
}

#[tokio::test]
async fn every_operation_has_its_callback_form() {
  let out = eval(&format!(
    "{FS} const call = (f, ...rest) => new Promise((resolve) => f(...rest, (...answer) => resolve(answer)));
     const [failed] = await call(fs.readFile, at('q'));
     await call(fs.writeFile, at('f'), 'text');
     const [, fd] = await call(fs.open, at('f'), 'r');
     const [, count, into] = await call(fs.read, fd, Buffer.alloc(4), 0, 4, 0);
     let unpassed; try {{ fs.stat(at('f')) }} catch (e) {{ unpassed = e.code }}
     return [failed.code, await call(fs.readFile, at('f'), 'utf8'), count, into.toString(), (await call(fs.close, fd))[0],
       (await call(fs.stat, at('f')))[1].size, await call(fs.readdir, args[0]), unpassed]"
  ))
  .await;
  assert_eq!(
    out,
    json!([
      "ENOENT",
      [null, "text"],
      4,
      "text",
      null,
      4,
      [null, ["f"]],
      "ERR_INVALID_ARG_TYPE"
    ])
  );
}

#[tokio::test]
async fn file_streams_open_move_and_close() {
  let out = eval(&format!(
    "{FS} fs.writeFileSync(at('big'), Buffer.alloc(300000, 7));
     await new Promise((ok, no) => fs.createReadStream(at('big')).on('error', no)
       .pipe(fs.createWriteStream(at('copy'))).on('error', no).on('close', ok));
     let part = ''; fs.writeFileSync(at('t'), 'abcdef');
     for await (const chunk of fs.createReadStream(at('t'), {{ encoding: 'utf8', start: 1, end: 3 }})) part += chunk;
     const failed = await new Promise((ok) => fs.createReadStream(at('q')).on('error', ok));
     const stream = fs.createReadStream(at('t')); stream.destroy();
     return [fs.readFileSync(at('big')).equals(fs.readFileSync(at('copy'))), part, failed.code,
       stream instanceof fs.ReadStream, stream instanceof require('stream').Readable]"
  ))
  .await;
  assert_eq!(out, json!([true, "bcd", "ENOENT", true, true]));
}

#[tokio::test]
async fn an_emitter_behaves_as_nodes_does() {
  let out = eval(
    "const { EventEmitter, once, on } = require('events'); const log = [];
     const e = new EventEmitter(); e.on('x', () => log.push(1)); e.prependListener('x', () => log.push(0)); e.once('x', () => log.push(2));
     e.emit('x'); e.emit('x');
     let thrown; try { new EventEmitter().emit('error', new RangeError('nobody listens')) } catch (error) { thrown = error.message }
     const f = () => {}; const wrapped = new EventEmitter(); wrapped.once('a', f);
     queueMicrotask(() => e.emit('ready', 1, 2)); const ready = await once(e, 'ready');
     queueMicrotask(() => { e.emit('n', 1); e.emit('n', 2); e.emit('end') });
     const heard = []; for await (const [n] of on(e, 'n', { close: ['end'] })) heard.push(n);
     function Old() { EventEmitter.call(this) } require('util').inherits(Old, EventEmitter);
     return [log, thrown, wrapped.listeners('a')[0] === f, wrapped.rawListeners('a')[0] === f, ready, heard,
       new Old().on('a', f).listenerCount('a'), process instanceof EventEmitter]",
  )
  .await;
  assert_eq!(
    out,
    json!([[0, 1, 2, 0, 1], "nobody listens", true, false, [1, 2], [1, 2], 1, true])
  );
}

#[tokio::test]
async fn util_parses_arguments_and_wraps_callbacks() {
  let out = eval(
    r"const util = require('util');
     const options = { foo: { type: 'string', short: 'f' }, bar: { type: 'boolean', short: 'b' } };
     const { values, positionals } = util.parseArgs({ args: ['-bfx', 'pos'], options, allowPositionals: true });
     let unknown; try { util.parseArgs({ args: ['--zip'], options }) } catch (e) { unknown = [e.code, e.message] }
     class Old { constructor(x) { this.x = x } } const Deprecated = util.deprecate(Old, 'old');
     const doubled = await new Promise((ok) => util.callbackify(async (n) => n * 2)(4, (_, value) => ok(value)));
     return [{ ...values }, positionals, unknown, util.stripVTControlCharacters('[31mred[39m'),
       new Deprecated(4) instanceof Old, util.promisify(function named(done) {}).name, doubled,
       await util.promisify(setTimeout)(1, 'late'), util.types.isProxy(new Proxy({}, {})), util.getSystemErrorName(-2)]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      { "foo": "x", "bar": true },
      ["pos"],
      ["ERR_PARSE_ARGS_UNKNOWN_OPTION", "Unknown option '--zip'"],
      "red",
      true,
      "named",
      8,
      "late",
      true,
      "ENOENT"
    ])
  );
}

#[tokio::test]
async fn process_warns_reports_and_finds_builtins() {
  let out = eval(
    "const warned = new Promise((ok) => process.once('warning', ok)); process.emitWarning('careful', { type: 'Odd', code: 'C1' });
     const { name, message, code } = await warned; let typed = ''; for await (const chunk of process.stdin) typed += chunk;
     return [name, message, code, typed, process.uptime() > 0, process.memoryUsage().heapUsed > 0,
       process.getBuiltinModule('fs') === require('fs'), process.getBuiltinModule('nope') === undefined,
       process.stdout.write(Buffer.from('bytes')), process.exitCode === undefined]",
  )
  .await;
  assert_eq!(
    out,
    json!(["Odd", "careful", "C1", "", true, true, true, true, true, true])
  );
}

#[tokio::test]
async fn call_sites_answer_what_libraries_ask_them() {
  let out = eval(
    "const { prepareStackTrace } = Error; Error.prepareStackTrace = (_, sites) => sites;
     function here() { return new Error('x').stack } const [site] = here(); Error.prepareStackTrace = prepareStackTrace;
     return [site.getFunctionName(), site.isEval(), site.isToplevel(), site.getEvalOrigin() === undefined,
       String(site).startsWith('here ('), typeof new Error('y').stack]",
  )
  .await;
  assert_eq!(out, json!(["here", false, true, true, true, "string"]));
}

#[tokio::test]
async fn a_callback_comes_after_the_ticks_and_microtasks_before_it() {
  let out = eval(&format!(
    "{FS} const seen = []; fs.writeFileSync(at('f'), 'x');
     await new Promise((resolve) => {{
       fs.stat(at('f'), () => {{
         seen.push('stat');
         process.nextTick(() => seen.push('tick of stat'));
         Promise.resolve().then(() => seen.push('microtask of stat'));
       }});
       // Long enough for the call to be done before this script is.
       for (const end = Date.now() + 30; Date.now() < end;);
       fs.stat(at('f'), () => {{ seen.push('second'); resolve(); }});
       for (const end = Date.now() + 30; Date.now() < end;);
       process.nextTick(() => seen.push('tick'));
       Promise.resolve().then(() => seen.push('microtask'));
     }});
     return seen"
  ))
  .await;
  assert_eq!(
    out,
    json!([
      "tick",
      "microtask",
      "stat",
      "tick of stat",
      "microtask of stat",
      "second"
    ])
  );
}

#[tokio::test]
async fn every_function_has_the_forms_it_has_in_node() {
  let out = eval(&format!(
    "{FS} fs.mkdirSync(at('d')); fs.writeFileSync(at('d/a'), 'one'); fs.symlinkSync(at('d/a'), at('d/l'));
     await fs.promises.cp(at('d'), at('e'), {{ recursive: true, filter: async (from) => !from.endsWith('l') }});
     const handle = await fs.promises.open(at('e/a'), 'r+'); const closes = []; handle.on('close', () => closes.push('close'));
     const {{ bytesRead, buffer }} = await handle.read(Buffer.alloc(3), 0, 3, 0); await handle.writeFile('two'); await handle.close();
     const names = []; for await (const entry of await fs.promises.opendir(at('d'))) names.push([entry.name, entry.isSymbolicLink()]);
     const big = fs.statSync(at('d/a'), {{ bigint: true }}); const stats = fs.statSync(at('d/a'));
     return [fs.readdirSync(at('e')), bytesRead, buffer.toString(), handle.fd, closes, names, typeof big.mtimeNs, Object.keys(stats).length,
       stats.mtime instanceof Date, fs.statSync(at('no'), {{ throwIfNoEntry: false }}) === undefined, typeof fs.statfsSync(at('.')).bavail]"
  ))
  .await;
  assert_eq!(
    out,
    json!([
      ["a"],
      3,
      "one",
      -1,
      ["close"],
      [["a", false], ["l", true]],
      "bigint",
      14,
      true,
      true,
      "number"
    ])
  );
}

#[tokio::test]
async fn watching_tells_of_a_change_and_ends_with_its_signal() {
  let out = eval(&format!(
    "{FS} const root = fs.realpathSync(at('.')); const ending = new AbortController(); const seen = [];
     const writing = setInterval(() => fs.writeFileSync(root + '/w', String(Math.random())), 20);
     try {{
       for await (const {{ filename }} of fs.promises.watch(root, {{ signal: ending.signal }})) {{ seen.push(filename); ending.abort(); }}
     }} catch (error) {{ seen.push(error.name) }}
     clearInterval(writing);
     return [seen[0], seen.at(-1)]"
  ))
  .await;
  assert_eq!(out, json!(["w", "AbortError"]));
}
