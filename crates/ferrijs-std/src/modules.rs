//! The Node / web modules this crate serves, and the one table a host
//! registers them from.
//!
//! Each entry carries its specifiers, the `ModuleDef` the ES loader
//! declares, and the object `require()` hands back — so a host cannot
//! wire up the import form and forget the `CommonJS` one, and cannot serve
//! a module this crate does not know about.

use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Ctx, Module, Object, Value};

/// Declare `names` on a module.
fn declare_all(decl: &Declarations<'_>, names: &[&str]) -> rquickjs::Result<()> {
  for name in names {
    decl.declare(*name)?;
  }
  Ok(())
}

/// Copy `names` from a namespace object into the module's ES exports.
fn export_from<'js>(exports: &Exports<'js>, ns: &Object<'js>, names: &[&str]) -> rquickjs::Result<()> {
  for name in names {
    exports.export(*name, ns.get::<_, Value<'js>>(*name)?)?;
  }
  Ok(())
}

/// `import path from 'node:path'`: the host's flavour of Node's `path`.
pub struct PathModule;
/// `import posix from 'node:path/posix'`.
pub struct PathPosixModule;
/// `import win32 from 'node:path/win32'`.
pub struct PathWin32Module;

const PATH_MEMBERS: &[&str] = &[
  "join",
  "resolve",
  "dirname",
  "basename",
  "extname",
  "normalize",
  "relative",
  "isAbsolute",
  "parse",
  "format",
  "toNamespacedPath",
  "_makeLong",
  "posix",
  "win32",
  "sep",
  "delimiter",
];

/// `require('path')`, `require('path/posix')` or `require('path/win32')`:
/// the flavour object itself, as Node hands it out.
fn path_flavour<'js>(ctx: &Ctx<'js>, flavour: Option<&str>) -> rquickjs::Result<Object<'js>> {
  let path = crate::node::path::path_object(ctx)?;
  match flavour {
    Some(name) => path.get(name),
    None => Ok(path),
  }
}

fn declare_path(decl: &Declarations<'_>) -> rquickjs::Result<()> {
  decl.declare("default")?;
  declare_all(decl, PATH_MEMBERS)
}

fn export_path<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>, flavour: Option<&str>) -> rquickjs::Result<()> {
  let path = path_flavour(ctx, flavour)?;
  exports.export("default", path.clone())?;
  export_from(exports, &path, PATH_MEMBERS)
}

impl ModuleDef for PathModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    declare_path(decl)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    export_path(ctx, exports, None)
  }
}

impl ModuleDef for PathPosixModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    declare_path(decl)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    export_path(ctx, exports, Some("posix"))
  }
}

impl ModuleDef for PathWin32Module {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    declare_path(decl)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    export_path(ctx, exports, Some("win32"))
  }
}

/// `import { createHash } from 'node:crypto'` — the crypto
/// module. `require('crypto')` reads the same members off the `crypto`
/// global the runtime installs.
#[cfg(feature = "crypto")]
pub use crate::node::crypto::CryptoModule;

/// `import { Buffer } from 'node:buffer'` — the `Buffer`,
/// which subclasses `Uint8Array`.
pub use crate::buffer::BufferModule;

/// `require('buffer')`: the same members the ES module exports, read off
/// the globals the runtime installed.
pub(crate) fn buffer_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  let ns = Object::new(ctx.clone())?;
  for name in ["Buffer", "atob", "btoa"] {
    if let Ok(value) = ctx.globals().get::<_, Value<'js>>(name)
      && !value.is_undefined()
    {
      ns.set(name, value)?;
    }
  }
  let constants = Object::new(ctx.clone())?;
  constants.set("MAX_LENGTH", u32::MAX)?;
  constants.set("MAX_STRING_LENGTH", (1_u32 << 30) - 1)?;
  ns.set("constants", constants)?;
  Ok(ns)
}

/// `import os from 'node:os'` — host introspection.
pub struct OsModule;

const OS_MEMBERS: &[&str] = &[
  "arch",
  "availableParallelism",
  "constants",
  "cpus",
  "devNull",
  "endianness",
  "EOL",
  "freemem",
  "getPriority",
  "homedir",
  "hostname",
  "loadavg",
  "machine",
  "networkInterfaces",
  "platform",
  "release",
  "setPriority",
  "tmpdir",
  "totalmem",
  "type",
  "uptime",
  "userInfo",
  "version",
];

fn os_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  crate::os::os_object(ctx)
}

impl ModuleDef for OsModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    declare_all(decl, OS_MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    let object = os_namespace(ctx)?;
    export_node_module(ctx, exports, &object, OS_MEMBERS)
  }
}

/// Export a node module: `default` is the module object, and every member
/// it actually carries is a named export. Members are read off the object
/// rather than assumed, because some depend on globals a given host does
/// not install.
fn export_node_module<'js>(
  ctx: &Ctx<'js>,
  exports: &Exports<'js>,
  object: &Object<'js>,
  members: &[&str],
) -> rquickjs::Result<()> {
  exports.export("default", object.clone())?;
  for name in members {
    let value = object
      .get::<_, Value<'js>>(*name)
      .unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
    exports.export(*name, value)?;
  }
  Ok(())
}

/// `import util from 'node:util'` — formatting, the promise/callback
/// wrappers and `util.types`.
pub struct UtilModule;

impl ModuleDef for UtilModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    declare_all(decl, crate::node::util::UTIL_MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    let object = crate::node::util::util_object(ctx)?;
    export_node_module(ctx, exports, &object, crate::node::util::UTIL_MEMBERS)
  }
}

/// `import { isDate } from 'node:util/types'`: `util.types` on its own.
pub struct UtilTypesModule;

fn util_types_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  crate::node::util::util_object(ctx)?.get("types")
}

impl ModuleDef for UtilTypesModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    declare_all(decl, crate::node::util::TYPES_MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    export_node_module(
      ctx,
      exports,
      &util_types_namespace(ctx)?,
      crate::node::util::TYPES_MEMBERS,
    )
  }
}

/// `import console from 'node:console'`: the global one.
pub struct ConsoleModule;

const CONSOLE_MEMBERS: &[&str] = &[
  "assert",
  "clear",
  "count",
  "countReset",
  "debug",
  "dir",
  "dirxml",
  "error",
  "group",
  "groupCollapsed",
  "groupEnd",
  "info",
  "log",
  "profile",
  "profileEnd",
  "table",
  "time",
  "timeEnd",
  "timeLog",
  "timeStamp",
  "trace",
  "warn",
];

fn console_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  ctx.globals().get("console")
}

impl ModuleDef for ConsoleModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    declare_all(decl, CONSOLE_MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    export_node_module(ctx, exports, &console_namespace(ctx)?, CONSOLE_MEMBERS)
  }
}

/// `require('constants')`: the constants of `os` and `fs` on one object, as
/// Node merges them. Which names exist is the platform's, so the ES form has
/// only a default export.
pub struct ConstantsModule;

fn constants_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  let out = Object::new(ctx.clone())?;
  let os: Object<'js> = os_namespace(ctx)?.get("constants")?;
  let mut groups = Vec::new();
  for name in ["dlopen", "errno", "priority", "signals"] {
    groups.extend(os.get::<_, Option<Object<'js>>>(name)?);
  }
  groups.push(crate::fs::fs_object(ctx)?.get("constants")?);
  for group in groups {
    for entry in group.props::<String, Value<'js>>() {
      let (name, value) = entry?;
      out.set(name, value)?;
    }
  }
  Ok(out)
}

impl ModuleDef for ConstantsModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    exports.export("default", constants_namespace(ctx)?)?;
    Ok(())
  }
}

/// `import assert from 'node:assert'`, and its always-strict twin.
pub struct AssertModule;
/// `import assert from 'node:assert/strict'`.
pub struct AssertStrictModule;

impl ModuleDef for AssertModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    declare_all(decl, crate::node::assert::ASSERT_MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    let object = crate::node::assert::assert_object(ctx, false)?;
    export_node_module(ctx, exports, &object, crate::node::assert::ASSERT_MEMBERS)
  }
}

impl ModuleDef for AssertStrictModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    declare_all(decl, crate::node::assert::ASSERT_MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    let object = crate::node::assert::assert_object(ctx, true)?;
    export_node_module(ctx, exports, &object, crate::node::assert::ASSERT_MEMBERS)
  }
}

/// `import { fileURLToPath } from 'node:url'` — [`crate::url`],
/// whose `URL` and `URLSearchParams` are the runtime's globals.
pub use crate::url::UrlModule;

/// `require('url')`: the module's members over the same functions the ES
/// module exports, with the classes read off the globals so both forms
/// hand back one constructor.
fn url_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  use rquickjs::function::Func;

  let ns = Object::new(ctx.clone())?;
  for name in ["URL", "URLSearchParams"] {
    ns.set(name, ctx.globals().get::<_, Value<'js>>(name)?)?;
  }
  ns.set(
    "domainToASCII",
    Func::from(|domain: String| crate::url::domain_to_ascii(&domain)),
  )?;
  ns.set(
    "domainToUnicode",
    Func::from(|domain: String| crate::url::domain_to_unicode(&domain)),
  )?;
  ns.set("fileURLToPath", Func::from(crate::url::file_url_to_path))?;
  ns.set("pathToFileURL", Func::from(crate::url::path_to_file_url))?;
  ns.set("format", Func::from(crate::url::url_format))?;
  ns.set(
    "urlToHttpOptions",
    Func::from(crate::url::url_class::url_to_http_options),
  )?;
  Ok(ns)
}

/// `import process from 'node:process'` — the module form of the global.
pub struct ProcessModule;

impl ModuleDef for ProcessModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    declare_all(decl, crate::node::process::PROCESS_MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    let object = crate::node::process::process_object(ctx)?;
    export_node_module(ctx, exports, &object, crate::node::process::PROCESS_MEMBERS)
  }
}

/// `import { setTimeout } from 'node:timers'`, and the promise twin.
pub struct TimersModule;
/// `import { setTimeout } from 'node:timers/promises'`.
pub struct TimersPromisesModule;

impl ModuleDef for TimersModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    declare_all(decl, crate::node::timers::TIMERS_MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    let object = crate::node::timers::timers_object(ctx)?;
    export_node_module(ctx, exports, &object, crate::node::timers::TIMERS_MEMBERS)
  }
}

impl ModuleDef for TimersPromisesModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    declare_all(decl, crate::node::timers::TIMERS_PROMISES_MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    let object = crate::node::timers::timers_promises_object(ctx)?;
    export_node_module(ctx, exports, &object, crate::node::timers::TIMERS_PROMISES_MEMBERS)
  }
}

/// `import { EventEmitter } from 'node:events'` — the
/// emitter, which the `EventTarget` globals already share.
pub struct EventsModule;

/// Key under which the per-context `EventEmitter` constructor is
/// remembered. A symbol on `globalThis`, so it stays out of
/// `Object.keys` and cannot collide with a suite's own globals.
const EVENT_EMITTER_KEY: &str = "ferrijs.node.events.EventEmitter";

pub(crate) fn events_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  use crate::events::{Emitter as _, EventEmitter};

  let symbol: Object<'js> = ctx.globals().get("Symbol")?;
  let symbol_for: rquickjs::Function<'js> = symbol.get("for")?;
  let key: Value<'js> = symbol_for.call((EVENT_EMITTER_KEY,))?;

  // One constructor per context, whichever path asks first: a second
  // `create_constructor` hands back a different function object, and
  // `require('events') === (await import('events')).EventEmitter` — plus
  // every `instanceof` across the two — would be false.
  if let Ok(existing) = ctx.globals().get::<_, Object<'js>>(key.clone()) {
    return Ok(existing);
  }

  let ctor = rquickjs::Class::<EventEmitter<'js>>::create_constructor(ctx)?
    .ok_or_else(|| rquickjs::Error::new_loading("events"))?;
  EventEmitter::add_event_emitter_prototype(ctx)?;
  let ctor = ctor
    .as_object()
    .cloned()
    .ok_or_else(|| rquickjs::Error::new_loading("events"))?;

  // Node's `module.exports` for this module IS the class, with the named
  // export hanging off it — so `require('events')` can be extended.
  ctor.set("EventEmitter", ctor.clone())?;
  crate::node::events::install(ctx, &ctor)?;
  ctx.globals().set(key, ctor.clone())?;
  Ok(ctor)
}

impl ModuleDef for EventsModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    decl.declare("default")?;
    decl.declare("EventEmitter")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    let object = events_namespace(ctx)?;
    export_node_module(ctx, exports, &object, &["EventEmitter"])
  }
}

/// How a host declares one of these modules to the ES loader.
pub type DeclareFn = for<'js> fn(Ctx<'js>, Vec<u8>) -> rquickjs::Result<Module<'js>>;

/// How a host builds the object `require('<specifier>')` returns.
pub type NamespaceFn = for<'js> fn(&Ctx<'js>) -> rquickjs::Result<Object<'js>>;

/// One module, under every specifier it answers to.
pub struct NodeModule {
  pub specifiers: &'static [&'static str],
  pub declare: DeclareFn,
  pub namespace: NamespaceFn,
}

fn declare_fn<D: ModuleDef>() -> DeclareFn {
  |ctx, name| Module::declare_def::<D, _>(ctx, name)
}

/// Every module this crate serves. A host registers all of them or none:
/// the ES loader, the `require` table and the bundler's external list all
/// read this one place.
#[must_use]
pub fn modules() -> Vec<NodeModule> {
  #[cfg_attr(not(feature = "crypto"), allow(unused_mut))] // The only push is behind the feature.
  let mut modules = vec![
    NodeModule {
      specifiers: &["path", "node:path"],
      declare: declare_fn::<PathModule>(),
      namespace: |ctx| path_flavour(ctx, None),
    },
    NodeModule {
      specifiers: &["path/posix", "node:path/posix"],
      declare: declare_fn::<PathPosixModule>(),
      namespace: |ctx| path_flavour(ctx, Some("posix")),
    },
    NodeModule {
      specifiers: &["path/win32", "node:path/win32"],
      declare: declare_fn::<PathWin32Module>(),
      namespace: |ctx| path_flavour(ctx, Some("win32")),
    },
    NodeModule {
      specifiers: &["buffer", "node:buffer"],
      declare: declare_fn::<crate::buffer::BufferModule>(),
      namespace: buffer_namespace,
    },
    NodeModule {
      specifiers: &["fs", "node:fs"],
      declare: declare_fn::<crate::fs::FsModule>(),
      namespace: |ctx| crate::fs::fs_object(ctx),
    },
    NodeModule {
      specifiers: &["fs/promises", "node:fs/promises"],
      declare: declare_fn::<crate::fs::FsPromisesModule>(),
      namespace: |ctx| crate::fs::fs_promises_object(ctx),
    },
    NodeModule {
      specifiers: &["child_process", "node:child_process"],
      declare: declare_fn::<crate::node::child_process::ChildProcessModule>(),
      namespace: crate::node::child_process::namespace,
    },
    NodeModule {
      specifiers: &["os", "node:os"],
      declare: declare_fn::<OsModule>(),
      namespace: os_namespace,
    },
    NodeModule {
      specifiers: &["util", "node:util"],
      declare: declare_fn::<UtilModule>(),
      namespace: |ctx| crate::node::util::util_object(ctx),
    },
    NodeModule {
      specifiers: &["util/types", "node:util/types"],
      declare: declare_fn::<UtilTypesModule>(),
      namespace: util_types_namespace,
    },
    NodeModule {
      specifiers: &["console", "node:console"],
      declare: declare_fn::<ConsoleModule>(),
      namespace: console_namespace,
    },
    NodeModule {
      specifiers: &["constants", "node:constants"],
      declare: declare_fn::<ConstantsModule>(),
      namespace: constants_namespace,
    },
    NodeModule {
      specifiers: &["querystring", "node:querystring"],
      declare: declare_fn::<crate::node::querystring::QuerystringModule>(),
      namespace: crate::node::querystring::namespace,
    },
    NodeModule {
      specifiers: &["stream/consumers", "node:stream/consumers"],
      declare: declare_fn::<crate::node::stream_consumers::StreamConsumersModule>(),
      namespace: crate::node::stream_consumers::namespace,
    },
    NodeModule {
      specifiers: &["events", "node:events"],
      declare: declare_fn::<EventsModule>(),
      namespace: events_namespace,
    },
    NodeModule {
      specifiers: &["assert", "node:assert"],
      declare: declare_fn::<AssertModule>(),
      namespace: |ctx| crate::node::assert::assert_object(ctx, false),
    },
    NodeModule {
      specifiers: &["assert/strict", "node:assert/strict"],
      declare: declare_fn::<AssertStrictModule>(),
      namespace: |ctx| crate::node::assert::assert_object(ctx, true),
    },
    NodeModule {
      specifiers: &["url", "node:url"],
      declare: declare_fn::<UrlModule>(),
      namespace: url_namespace,
    },
    NodeModule {
      specifiers: &["process", "node:process"],
      declare: declare_fn::<ProcessModule>(),
      namespace: |ctx| crate::node::process::process_object(ctx),
    },
    NodeModule {
      specifiers: &["timers", "node:timers"],
      declare: declare_fn::<TimersModule>(),
      namespace: |ctx| crate::node::timers::timers_object(ctx),
    },
    NodeModule {
      specifiers: &["timers/promises", "node:timers/promises"],
      declare: declare_fn::<TimersPromisesModule>(),
      namespace: |ctx| crate::node::timers::timers_promises_object(ctx),
    },
    NodeModule {
      specifiers: &["zlib", "node:zlib"],
      declare: declare_fn::<crate::zlib::ZlibModule>(),
      namespace: zlib_namespace,
    },
    NodeModule {
      specifiers: &["string_decoder", "node:string_decoder"],
      declare: declare_fn::<crate::string_decoder::StringDecoderModule>(),
      namespace: string_decoder_namespace,
    },
    NodeModule {
      specifiers: &["stream", "node:stream"],
      declare: declare_fn::<crate::node::stream::StreamModule>(),
      namespace: crate::node::stream::stream_namespace,
    },
    NodeModule {
      specifiers: &["stream/promises", "node:stream/promises"],
      declare: declare_fn::<crate::node::stream::StreamPromisesModule>(),
      namespace: crate::node::stream::promises_namespace,
    },
    NodeModule {
      specifiers: &["diagnostics_channel", "node:diagnostics_channel"],
      declare: declare_fn::<crate::node::diagnostics_channel::DiagnosticsChannelModule>(),
      namespace: crate::node::diagnostics_channel::namespace,
    },
    NodeModule {
      specifiers: &["perf_hooks", "node:perf_hooks"],
      declare: declare_fn::<crate::perf_hooks::PerfHooksModule>(),
      namespace: perf_hooks_namespace,
    },
    NodeModule {
      specifiers: &["tty", "node:tty"],
      declare: declare_fn::<crate::tty::TtyModule>(),
      namespace: tty_namespace,
    },
    // The implementation was already here as globals; without a
    // specifier `import { ReadableStream } from 'node:stream/web'` --
    // which is how Node names it and how a library reaches it without
    // assuming a browser -- resolved to nothing.
    NodeModule {
      specifiers: &["stream/web", "node:stream/web"],
      declare: declare_fn::<StreamWebModule>(),
      namespace: stream_web_namespace,
    },
  ];
  #[cfg(feature = "crypto")]
  modules.push(NodeModule {
    specifiers: &["crypto", "node:crypto"],
    declare: declare_fn::<crate::node::crypto::CryptoModule>(),
    namespace: crate::node::crypto::namespace,
  });
  modules
}

/// `zlib`'s members, read back off the module's own default export so
/// the ES and `require()` forms cannot list different sets.
const ZLIB_MEMBERS: &[&str] = &[
  "deflate",
  "deflateSync",
  "deflateRaw",
  "deflateRawSync",
  "gzip",
  "gzipSync",
  "inflate",
  "inflateSync",
  "inflateRaw",
  "inflateRawSync",
  "gunzip",
  "gunzipSync",
  #[cfg(feature = "brotli")]
  "brotliCompress",
  #[cfg(feature = "brotli")]
  "brotliCompressSync",
  #[cfg(feature = "brotli")]
  "brotliDecompress",
  #[cfg(feature = "brotli")]
  "brotliDecompressSync",
  #[cfg(feature = "zstd")]
  "zstdCompress",
  #[cfg(feature = "zstd")]
  "zstdCompressSync",
  #[cfg(feature = "zstd")]
  "zstdDecompress",
  #[cfg(feature = "zstd")]
  "zstdDecompressSync",
];

fn zlib_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  module_default_object::<crate::zlib::ZlibModule>(ctx, "zlib", ZLIB_MEMBERS)
}

pub(crate) fn string_decoder_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  module_default_object::<crate::string_decoder::StringDecoderModule>(ctx, "string_decoder", &["StringDecoder"])
}

fn perf_hooks_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  module_default_object::<crate::perf_hooks::PerfHooksModule>(ctx, "perf_hooks", &["performance"])
}

fn tty_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  module_default_object::<crate::tty::TtyModule>(ctx, "tty", &["isatty"])
}

/// The Streams surface under its Node module name. Every class is
/// already a global (`jsstd::init`), so the module only has to name
/// them.
const STREAM_WEB_MEMBERS: &[&str] = &[
  "ReadableStream",
  "ReadableStreamDefaultReader",
  "ReadableStreamBYOBReader",
  "ReadableStreamDefaultController",
  "ReadableByteStreamController",
  "ReadableStreamBYOBRequest",
  "WritableStream",
  "WritableStreamDefaultWriter",
  "WritableStreamDefaultController",
  "TransformStream",
  "TransformStreamDefaultController",
  "ByteLengthQueuingStrategy",
  "CountQueuingStrategy",
];

pub struct StreamWebModule;

impl ModuleDef for StreamWebModule {
  fn declare(decl: &Declarations<'_>) -> rquickjs::Result<()> {
    declare_all(decl, STREAM_WEB_MEMBERS)?;
    decl.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
    let ns = stream_web_namespace(ctx)?;
    export_from(exports, &ns, STREAM_WEB_MEMBERS)?;
    exports.export("default", ns)?;
    Ok(())
  }
}

fn stream_web_namespace<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
  let globals = ctx.globals();
  let ns = Object::new(ctx.clone())?;
  for name in STREAM_WEB_MEMBERS {
    if let Ok(value) = globals.get::<_, Value<'js>>(*name)
      && !value.is_undefined()
    {
      ns.set(*name, value)?;
    }
  }
  Ok(ns)
}

/// Evaluate a module and hand back its `default` export as the
/// `require()` namespace.
///
/// Some modules build their exports inside `evaluate` through
/// `export_default`, so there is no Rust-side object to
/// borrow the way `crypto` and `events` do. Reading the default export
/// back is what keeps the two forms one implementation instead of two
/// lists that drift.
fn module_default_object<'js, D: ModuleDef>(
  ctx: &Ctx<'js>,
  name: &str,
  members: &[&str],
) -> rquickjs::Result<Object<'js>> {
  // `evaluate_def` hands back the module and the promise its evaluation
  // returns. Every module here is synchronous, so the promise is already
  // settled and the namespace is readable straight away.
  let (module, _promise) = Module::evaluate_def::<D, _>(ctx.clone(), name)?;
  let namespace = module.namespace()?;
  if let Ok(default) = namespace.get::<_, Object<'js>>("default") {
    return Ok(default);
  }
  let ns = Object::new(ctx.clone())?;
  for member in members {
    if let Ok(value) = namespace.get::<_, Value<'js>>(*member) {
      ns.set(*member, value)?;
    }
  }
  Ok(ns)
}
