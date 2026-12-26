//! `ferrijs run <file>`, `ferrijs batch <files>`, `ferrijs eval <source>` and
//! `ferrijs test`: realms from the command line, granting exactly what the
//! flags say.

mod test_command;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use ferrijs::js::{self, Coerced, Ctx, Function, Object, This};
use ferrijs::{
  ConsoleEntry, ConsoleLevel, ConsoleSink, Limits, ModulePolicy, Permissions, RealmOptions, RunOptions, Runtime,
};
use ferrijs_bundle::{Bundler, BundlerOptions, BytecodeCache};

/// The engine already runs on mimalloc; putting the host side on it too
/// means the bundler, the source maps and every binding's `String` come
/// off the same heap, with no second allocator's arenas alongside it.
#[global_allocator]
static GLOBAL: ferrijs::alloc::MiGlobal = ferrijs::alloc::MiGlobal;

#[derive(Parser)]
#[command(name = "ferrijs", version, about = "An embeddable JavaScript runtime on QuickJS", long_about = None)]
struct Cli {
  #[command(subcommand)]
  command: Command,
}

#[derive(Subcommand)]
enum Command {
  /// Run a file. `.ts` / `.mjs` / `.js` with imports are bundled first;
  /// a plain script runs as is, with `args` bound.
  Run {
    file: PathBuf,
    /// Values bound as the `args` global, parsed as JSON when they parse
    /// and taken as strings otherwise.
    args: Vec<String>,
    #[command(flatten)]
    realm: Realm,
  },
  /// Run many files in one process, each in a realm of its own, several
  /// at once. Prints one JSON line per file, in the order given, with its
  /// value or error and what it logged; fails if any file failed.
  Batch {
    #[arg(required = true)]
    files: Vec<PathBuf>,
    /// How many files run at once. Defaults to the number of cores.
    #[arg(long, short = 'j')]
    jobs: Option<usize>,
    #[command(flatten)]
    realm: Realm,
  },
  /// Run tests written against Playwright's `test` and `expect`, imported from
  /// `ferrijs/test` or `@playwright/test`.
  Test(test_command::TestArgs),
  /// Evaluate source from the command line, printing the `return` value
  /// as JSON.
  Eval {
    source: String,
    #[command(flatten)]
    realm: Realm,
  },
}

/// What the realm may reach. Nothing, unless a flag says otherwise.
// A command line is a bag of switches; splitting them into structs would
// only move the booleans around.
#[allow(clippy::struct_excessive_bools)]
#[derive(Args, Clone)]
struct Realm {
  /// Grant every kind.
  #[arg(long, short = 'A')]
  allow_all: bool,
  /// Directories or files the program may read (repeatable). Bare
  /// `--allow-read` grants everything.
  #[arg(long, num_args = 0.., value_delimiter = ',')]
  allow_read: Option<Vec<PathBuf>>,
  /// Directories or files the program may write (repeatable).
  #[arg(long, num_args = 0.., value_delimiter = ',')]
  allow_write: Option<Vec<PathBuf>>,
  /// Hosts the program may reach, `host`, `host:port` or `*.suffix`.
  #[arg(long, num_args = 0.., value_delimiter = ',')]
  allow_net: Option<Vec<String>>,
  /// Environment variables the program may read.
  #[arg(long, num_args = 0.., value_delimiter = ',')]
  allow_env: Option<Vec<String>>,
  /// Facts about the host the program may learn (`hostname`, `cpus`, ...).
  #[arg(long, num_args = 0.., value_delimiter = ',')]
  allow_sys: Option<Vec<String>>,
  /// Programs the program may start as child processes, by name or path.
  /// A child runs outside the sandbox with this process's authority.
  #[arg(long, num_args = 0.., value_delimiter = ',')]
  allow_run: Option<Vec<String>>,
  /// Directories or files the program may load as native `.node` addons.
  /// Native code runs in-process with no sandbox isolation.
  #[arg(long, num_args = 0.., value_delimiter = ',')]
  allow_ffi: Option<Vec<PathBuf>>,
  /// Deny a path for reading even when granted (repeatable).
  #[arg(long, value_delimiter = ',')]
  deny_read: Vec<PathBuf>,
  /// Deny a path for writing even when granted (repeatable).
  #[arg(long, value_delimiter = ',')]
  deny_write: Vec<PathBuf>,
  /// Deny a host even when granted (repeatable).
  #[arg(long, value_delimiter = ',')]
  deny_net: Vec<String>,
  /// Deny a native addon path even when granted (repeatable).
  #[arg(long, value_delimiter = ',')]
  deny_ffi: Vec<PathBuf>,
  /// Wall-clock budget for the run, in seconds.
  #[arg(long, default_value_t = 300)]
  timeout: u64,
  /// Heap ceiling, in MiB.
  #[arg(long, default_value_t = 256)]
  memory_mb: usize,
  /// Processor time for the run, in seconds. Unlike `--timeout`, waiting and a busy
  /// machine do not use it up.
  #[arg(long)]
  cpu: Option<u64>,
  /// Run a script that is not trusted: no modules, no `process`, `require` or `fetch`, no
  /// `eval`, frozen intrinsics and coarse clocks.
  #[arg(long, conflicts_with_all = [
    "allow_all", "allow_read", "allow_write", "allow_net", "allow_env", "allow_sys", "allow_run", "allow_ffi",
  ])]
  strict: bool,
  /// Refuse `eval` and `new Function`.
  #[arg(long)]
  no_eval: bool,
  /// Freeze the standard intrinsics.
  #[arg(long)]
  freeze_intrinsics: bool,
  /// Coarsen every clock to this many milliseconds.
  #[arg(long)]
  clock_ms: Option<u64>,
  /// Keep `node:fs`, `node:os` and the rest of the standard modules
  /// unserved, so nothing can be imported but files.
  #[arg(long)]
  no_builtins: bool,
  /// Print console output as JSON lines instead of plain text.
  #[arg(long)]
  json: bool,
}

impl Realm {
  fn permissions(&self) -> Result<Permissions, String> {
    if self.allow_all {
      return Ok(Permissions::all());
    }
    let mut p = Permissions::none();
    match &self.allow_read {
      Some(list) if list.is_empty() => p = p.allow_all_read(),
      Some(list) => p = p.allow_read(list),
      None => {},
    }
    match &self.allow_write {
      Some(list) if list.is_empty() => p = p.allow_all_write(),
      Some(list) => p = p.allow_write(list),
      None => {},
    }
    match &self.allow_net {
      Some(list) if list.is_empty() => p = p.allow_all_net(),
      Some(list) => p = p.allow_net(list)?,
      None => {},
    }
    match &self.allow_env {
      Some(list) if list.is_empty() => p = p.allow_all_env(),
      Some(list) => p = p.allow_env(list.clone()),
      None => {},
    }
    match &self.allow_sys {
      Some(list) if list.is_empty() => p = p.allow_all_sys(),
      Some(list) => {
        let items = list
          .iter()
          .map(|s| s.parse::<ferrijs::SysInfo>())
          .collect::<Result<Vec<_>, _>>()?;
        p = p.allow_sys(items);
      },
      None => {},
    }
    match &self.allow_run {
      Some(list) if list.is_empty() => p = p.allow_all_run(),
      Some(list) => p = p.allow_run(list.clone()),
      None => {},
    }
    match &self.allow_ffi {
      Some(list) if list.is_empty() => p = p.allow_all_ffi(),
      Some(list) => p = p.allow_ffi(list),
      None => {},
    }
    p = p
      .deny_read(&self.deny_read)
      .deny_write(&self.deny_write)
      .deny_net(&self.deny_net)?
      .deny_ffi(&self.deny_ffi);
    Ok(p)
  }

  /// `builder` with the limits and the policy of the flags.
  fn apply(&self, builder: ferrijs::Builder, permissions: Permissions, root: PathBuf) -> ferrijs::Builder {
    let builder = builder.limits(Limits {
      timeout: Some(Duration::from_secs(self.timeout)),
      cpu: self.cpu.map(Duration::from_secs),
      memory: self.memory_mb * 1024 * 1024,
      ..Limits::default()
    });
    if self.strict {
      let mut realm = RealmOptions::strict();
      realm.clock_resolution = self.clock_ms.map(Duration::from_millis).or(realm.clock_resolution);
      return builder.strict().realm(realm);
    }
    let mut modules = ModulePolicy::new(root);
    if self.no_builtins {
      modules = modules.no_builtins();
    }
    builder.permissions(permissions).modules(modules).realm(RealmOptions {
      eval: !self.no_eval,
      freeze_intrinsics: self.freeze_intrinsics,
      clock_resolution: self.clock_ms.map(Duration::from_millis),
      ..RealmOptions::default()
    })
  }

  async fn runtime(&self, root: PathBuf) -> Result<Runtime, String> {
    self.runtime_with(root, Vec::new(), true).await
  }

  /// A realm whose console streams to the terminal, or, for a batch whose
  /// files would interleave their output, keeps it with the run.
  async fn runtime_with(&self, root: PathBuf, argv: Vec<String>, stream: bool) -> Result<Runtime, String> {
    let mut builder = Runtime::builder().fail_on_unhandled_rejection(true);
    if stream {
      // One program and the process it runs as, so ending it is the script's
      // call to make. A batch is several.
      builder = builder.on_exit(|code| std::process::exit(code));
    }
    let rt = self
      .apply(builder, self.permissions()?, root)
      .process(ferrijs::ProcessOptions {
        exec_path: std::env::current_exe()
          .ok()
          .map(|path| path.to_string_lossy().into_owned()),
        exec_argv: before_script(&argv),
        // A batch is of files that have nothing to do with where it is started.
        cwd: std::env::current_dir()
          .ok()
          .filter(|_| stream)
          .map(|cwd| cwd.to_string_lossy().into_owned()),
        stdin: stream,
        signals: stream,
        output: (stream && !self.json).then(own_output),
        channel: stream.then(ferrijs::Channel::from_env).flatten(),
        argv,
        ..ferrijs::ProcessOptions::default()
      })
      .console(ferrijs::ConsoleOptions {
        sink: stream.then(|| Arc::new(Stdio { json: self.json }) as Arc<dyn ConsoleSink>),
        ..ferrijs::ConsoleOptions::default()
      })
      .build()
      .await
      .map_err(|e| e.to_string())?;
    Ok(rt)
  }
}

/// Console output straight to the terminal, `log` and below to stdout,
/// `warn` and `error` to stderr, as Node does.
#[derive(Debug)]
struct Stdio {
  json: bool,
}

impl ConsoleSink for Stdio {
  fn emit(&self, entry: &ConsoleEntry) {
    use std::io::Write as _;
    if self.json {
      let line = serde_json::to_string(entry).unwrap_or_default();
      let _ = writeln!(std::io::stdout(), "{line}");
      return;
    }
    match entry.level {
      ConsoleLevel::Warn | ConsoleLevel::Error | ConsoleLevel::Trace => {
        let _ = writeln!(std::io::stderr(), "{}", entry.message);
      },
      _ => {
        let _ = writeln!(std::io::stdout(), "{}", entry.message);
      },
    }
  }

  fn styled_for(&self, level: ConsoleLevel) -> bool {
    use std::io::IsTerminal as _;
    !self.json
      && match level {
        ConsoleLevel::Warn | ConsoleLevel::Error | ConsoleLevel::Trace => std::io::stderr().is_terminal(),
        _ => std::io::stdout().is_terminal(),
      }
  }
}

fn parse_args(raw: &[String]) -> Vec<serde_json::Value> {
  raw
    .iter()
    .map(|a| serde_json::from_str(a).unwrap_or_else(|_| serde_json::Value::String(a.clone())))
    .collect()
}

/// A run that is over, with the realm it ran in.
type Finished = (Runtime, ferrijs::Run<serde_json::Value>);

/// What a `CommonJS` file finds in its scope. The script runs in one of its own,
/// so these are globals that it may put others in the place of.
fn name_script(ctx: &ferrijs::js::Ctx<'_>, file: &std::path::Path) -> ferrijs::js::Result<()> {
  use ferrijs::js::Object;

  let (name, dir) = (
    file.to_string_lossy(),
    file
      .parent()
      .map_or_else(Default::default, std::path::Path::to_string_lossy),
  );
  let globals = ctx.globals();
  let (module, exports) = (Object::new(ctx.clone())?, Object::new(ctx.clone())?);
  module.set("id", ".")?;
  module.set("path", &*dir)?;
  module.set("filename", &*name)?;
  module.set("loaded", false)?;
  module.set("children", ferrijs::js::Array::new(ctx.clone())?)?;
  module.set("exports", exports.clone())?;
  let require: Object<'_> = globals.get("require")?;
  require.set("main", module.clone())?;
  module.set("require", require)?;
  globals.set("module", module)?;
  globals.set("exports", exports)?;
  globals.set("__filename", &*name)?;
  globals.set("__dirname", &*dir)
}

async fn run_file(file: PathBuf, args: Vec<String>, realm: Realm) -> Result<Finished, String> {
  run_file_with(file, args, &realm, true).await
}

async fn run_file_with(file: PathBuf, args: Vec<String>, realm: &Realm, stream: bool) -> Result<Finished, String> {
  let file = std::fs::canonicalize(&file).map_err(|e| format!("{}: {e}", file.display()))?;
  let root = file.parent().map_or_default(PathBuf::from);
  let command_line = std::iter::once(file.to_string_lossy().into_owned())
    .chain(args.iter().cloned())
    .collect();
  let rt = realm.runtime_with(root.clone(), command_line, stream).await?;
  let source = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
  let args = parse_args(&args);
  let needs_bundle = ferrijs_bundle::is_typescript_path(&file) || ferrijs_bundle::source_is_es_module(&source);
  let run = if needs_bundle {
    let bundler = Bundler::new(
      BundlerOptions::default(),
      Arc::clone(rt.registry()),
      BytecodeCache::for_app("ferrijs"),
    );
    let name = file
      .file_name()
      .map_or_else(|| "entry.js".to_string(), |n| n.to_string_lossy().into_owned());
    let module = bundler
      .compile(std::slice::from_ref(&file), &root, &name)
      .await
      .map_err(|e| e.to_string())?;
    // The bundler reads files with this process's authority, so what it found beside the
    // script is no more served than a file at run time.
    let found = module.graph.as_ref().and_then(|graph| graph.modules.first());
    if let Some(other) = found.filter(|_| realm.strict) {
      return Err(format!(
        "{}: `--strict` serves no other file: {}",
        file.display(),
        other.id
      ));
    }
    rt.eval_module(&module, &args, RunOptions::default().until_idle()).await
  } else {
    if !realm.strict {
      rt.with_sync(move |ctx| name_script(ctx, &file))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    }
    rt.eval_script(&source, &args, RunOptions::default().until_idle()).await
  };
  Ok((rt, run))
}

/// End a program that ran to its end as Node does: its `exit` listeners hear
/// about it, and `process.exitCode` is what the process answers.
async fn leave(rt: &Runtime, run: &ferrijs::Run<serde_json::Value>) {
  if run.result.is_ok() {
    while let Some(more) = before_exit(rt).await {
      if let Err(error) = more {
        complain(&error);
        std::process::exit(1);
      }
    }
    let left = rt.with_sync(|ctx| {
      // `process.exit` does not come back, so what does is a listener's throw.
      exit_if_heard(ctx).map_err(|error| js::CaughtError::from_error(ctx, error).to_string())
    });
    if let Ok(Err(thrown)) = left.await {
      eprintln!("{thrown}");
      std::process::exit(1);
    }
  }
}

/// Ask the `beforeExit` listeners whether there is more to do, and do it. `None`
/// when there is not.
async fn before_exit(rt: &Runtime) -> Option<Result<(), ferrijs::ScriptError>> {
  let asked = rt
    .run(
      RunOptions::default(),
      Box::new(|ctx| {
        Box::pin(async move {
          tell_before_exit(&ctx).map_err(|error| {
            let caught = js::CaughtError::from_error(&ctx, error);
            ferrijs::ScriptError::from_caught(&ctx, caught, "")
          })
        })
      }),
    )
    .await;
  match asked.result {
    Ok(false) => None,
    Ok(true) if rt.is_idle().await => None,
    Ok(true) => {
      let done = rt
        .run(
          RunOptions::default().until_idle(),
          Box::new(|_| Box::pin(std::future::ready(Ok(())))),
        )
        .await;
      Some(done.result)
    },
    Err(error) => Some(Err(error)),
  }
}

/// Whether anybody was there to hear it.
fn tell_before_exit(ctx: &Ctx<'_>) -> js::Result<bool> {
  let Some(process) = ctx.globals().get::<_, Option<Object<'_>>>("process")? else {
    return Ok(false);
  };
  let count: Function<'_> = process.get("listenerCount")?;
  if count.call::<_, u32>((This(process.clone()), "beforeExit"))? == 0 {
    return Ok(false);
  }
  let code = process.get::<_, Coerced<i32>>("exitCode").map_or(0, |code| code.0);
  let emit: Function<'_> = process.get("emit")?;
  emit.call::<_, ()>((This(process), "beforeExit", code))?;
  Ok(true)
}

fn exit_if_heard(ctx: &Ctx<'_>) -> js::Result<()> {
  let Some(process) = ctx.globals().get::<_, Option<Object<'_>>>("process")? else {
    return Ok(());
  };
  let code = process.get::<_, Coerced<bool>>("exitCode")?.0;
  let count: Function<'_> = process.get("listenerCount")?;
  if code || count.call::<_, u32>((This(process.clone()), "exit"))? > 0 {
    let exit: Function<'_> = process.get("exit")?;
    exit.call::<_, ()>((This(process),))?;
  }
  Ok(())
}

/// Every file in a realm of its own, at most `jobs` at a time, reported
/// in the order given once all have finished.
async fn batch(files: Vec<PathBuf>, jobs: Option<usize>, realm: Realm) -> ExitCode {
  let jobs = jobs
    .or_else(|| std::thread::available_parallelism().ok().map(std::num::NonZero::get))
    .unwrap_or(1)
    .max(1);
  let realm = Arc::new(realm);
  let slots = Arc::new(tokio::sync::Semaphore::new(jobs));
  let mut running = tokio::task::JoinSet::new();
  for (index, file) in files.iter().cloned().enumerate() {
    let realm = Arc::clone(&realm);
    let slots = Arc::clone(&slots);
    running.spawn(async move {
      let _slot = slots.acquire_owned().await;
      let finished = run_file_with(file, Vec::new(), &realm, false).await;
      (index, finished.map(|(_, run)| run))
    });
  }
  let mut outcomes: Vec<Option<Result<ferrijs::Run<serde_json::Value>, String>>> = files.iter().map(|_| None).collect();
  while let Some(done) = running.join_next().await {
    match done {
      Ok((index, outcome)) => outcomes[index] = Some(outcome),
      Err(e) => eprintln!("a batch task failed: {e}"),
    }
  }
  let mut failed = false;
  for (file, outcome) in files.iter().zip(outcomes) {
    let mut line = match outcome {
      Some(Ok(run)) => {
        failed |= run.result.is_err();
        serde_json::to_value(run.into_result()).unwrap_or_default()
      },
      Some(Err(message)) => {
        failed = true;
        serde_json::json!({ "status": "error", "error": { "message": message } })
      },
      None => {
        failed = true;
        serde_json::json!({ "status": "error", "error": { "message": "the file's task did not finish" } })
      },
    };
    if let Some(fields) = line.as_object_mut() {
      fields.insert(
        "file".to_string(),
        serde_json::Value::String(file.display().to_string()),
      );
    }
    println!("{line}");
  }
  if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

fn report(run: &ferrijs::Run<serde_json::Value>) -> ExitCode {
  match &run.result {
    Ok(value) => {
      if !value.is_null() {
        println!("{}", serde_json::to_string_pretty(value).unwrap_or_default());
      }
      ExitCode::SUCCESS
    },
    Err(e) => {
      complain(e);
      ExitCode::FAILURE
    },
  }
}

fn complain(e: &ferrijs::ScriptError) {
  eprintln!("{e}");
  if let Some(snippet) = &e.source_snippet {
    eprint!("{snippet}");
  }
  if let Some(stack) = &e.stack {
    eprintln!("{}", stack.trim_end());
  }
}

/// `FERRIJS_STARTUP_TRACE=1` prints how long each startup phase took.
///
/// Worth knowing before reading them: on a typical macOS box most of a
/// `ferrijs eval` is spent before `main` is reached at all -- process
/// spawn, dyld and, where an endpoint-security agent is installed, its
/// inspection of the exec. These stamps measure only what happens after
/// that, which is the part this binary can do anything about.
/// What a script writes to its output is written to this program's, as it is.
fn own_output() -> ferrijs::Output {
  use std::io::{IsTerminal as _, Write as _};

  ferrijs::Output {
    write: Arc::new(|to, bytes| {
      // Whoever read it may have gone, which is no reason to end.
      let _ = if to == 2 {
        std::io::stderr().write_all(bytes)
      } else {
        let mut out = std::io::stdout().lock();
        out.write_all(bytes).and_then(|()| out.flush())
      };
    }),
    terminals: [std::io::stdout().is_terminal(), std::io::stderr().is_terminal()],
  }
}

/// How this program was asked to run its script, for another to be run the same
/// way: every argument before that script.
fn before_script(argv: &[String]) -> Vec<String> {
  let Some(script) = argv.first() else {
    return Vec::new();
  };
  let is_script =
    |arg: &String| arg == script || std::fs::canonicalize(arg).is_ok_and(|path| path == std::path::Path::new(script));
  let all: Vec<String> = std::env::args().skip(1).collect();
  match all.iter().position(is_script) {
    Some(at) => all[..at].to_vec(),
    None => Vec::new(),
  }
}

fn main() -> ExitCode {
  let t = std::time::Instant::now();
  let trace = std::env::var_os("FERRIJS_STARTUP_TRACE").is_some();
  let stamp = move |what: &str| {
    if trace {
      eprintln!("  {:>8.3} ms  {what}", t.elapsed().as_secs_f64() * 1000.0);
    }
  };
  stamp("main entered");
  let cli = Cli::parse();
  stamp("args parsed");
  // Nothing to fall back to: without an executor there is no realm to
  // run anything in, and reporting it as a script failure would be a
  // lie about whose fault it was.
  #[allow(clippy::expect_used)]
  let rt = if matches!(cli.command, Command::Batch { .. } | Command::Test(_)) {
    tokio::runtime::Runtime::new()
  } else {
    // One realm runs on one thread. Were another to watch its sockets and timers, each
    // that is due would have to wake this one first.
    tokio::runtime::Builder::new_current_thread().enable_all().build()
  }
  .expect("tokio runtime");
  stamp("tokio runtime built");
  let code = rt.block_on(async_main(cli, &stamp));
  stamp("work done");
  // Whatever still reads the input would be waited for until it has some.
  rt.shutdown_background();
  code
}

async fn async_main(cli: Cli, stamp: &dyn Fn(&str)) -> ExitCode {
  tracing_subscriber::fmt()
    // A certificate that is refused is an error of the script's, which hears of
    // it, and not one of ours.
    .with_env_filter(
      tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("error,rustls_platform_verifier=off")),
    )
    .with_writer(std::io::stderr)
    .init();
  stamp("tracing installed");
  let outcome = match cli.command {
    Command::Test(args) => return test_command::test(args).await,
    Command::Batch { files, jobs, realm } => return batch(files, jobs, realm).await,
    Command::Run { file, args, realm } => run_file(file, args, realm).await,
    Command::Eval { source, realm } => match realm.runtime(std::env::current_dir().unwrap_or_default()).await {
      Ok(rt) => {
        stamp("realm built");
        let r = rt.eval_script(&source, &[], RunOptions::default().until_idle()).await;
        stamp("script evaluated");
        Ok((rt, r))
      },
      Err(e) => Err(e),
    },
  };
  match outcome {
    Ok((rt, run)) => {
      let code = report(&run);
      leave(&rt, &run).await;
      code
    },
    Err(message) => {
      eprintln!("{message}");
      ExitCode::FAILURE
    },
  }
}
