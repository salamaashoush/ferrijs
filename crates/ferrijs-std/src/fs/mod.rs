//! `node:fs` and `node:fs/promises`.
//!
//! Every function is an `work::Op`; `FUNCTIONS` says which forms it has. The
//! permission checks are the operations' own, so there is no way to one without
//! them. An open file is checked for the access its flags ask for, and holding the
//! descriptor or the `FileHandle` is the capability from then on.

mod args;
mod copy;
mod data;
mod entries;
mod files;
pub(crate) mod glob;
mod handle;
mod ops;
mod stats;
mod streams;
mod watch;
mod work;

/// A path as every function here takes one, for what is no function of these.
pub(crate) fn path_of(
  ctx: &rquickjs::Ctx<'_>,
  value: &rquickjs::Value<'_>,
  name: &str,
) -> rquickjs::Result<std::path::PathBuf> {
  args::path(ctx, value, name)
}

/// The file behind one of the realm's descriptors.
pub(crate) fn file_of(ctx: &rquickjs::Ctx<'_>, fd: i32) -> Option<std::sync::Arc<std::fs::File>> {
  files::get(ctx, fd)
}

use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::object::Property;
use rquickjs::{Ctx, Function, IntoJs as _, Object, Result, Value};

use self::args::{Encoding, Given};
use self::work::{Op, Work};
use crate::node::check;
use crate::utils::native::{Call, Native, native};
use crate::utils::routine;

pub const CONSTANT_F_OK: u32 = 0;
pub const CONSTANT_R_OK: u32 = 4;
pub const CONSTANT_W_OK: u32 = 2;
pub const CONSTANT_X_OK: u32 = 1;
pub const CONSTANT_COPYFILE_EXCL: u32 = 1;
pub const CONSTANT_COPYFILE_FICLONE: u32 = 2;
pub const CONSTANT_COPYFILE_FICLONE_FORCE: u32 = 4;

/// The forms a function has.
const SYNC: u8 = 1;
const CALLBACK: u8 = 2;
const PROMISE: u8 = 4;
const ALL: u8 = SYNC | CALLBACK | PROMISE;
const ON_FD: u8 = SYNC | CALLBACK;
/// It looks at its callback before anything else.
const CALLBACK_FIRST: u8 = 8;

struct Offered {
  name: &'static str,
  forms: u8,
  op: Op,
  /// Where the other forms take what the synchronous one does not.
  later: Option<Op>,
}

const fn offered(name: &'static str, forms: u8, op: Op) -> Offered {
  Offered {
    name,
    forms,
    op,
    later: None,
  }
}

const fn offered_later(name: &'static str, forms: u8, op: Op, later: Op) -> Offered {
  Offered {
    name,
    forms,
    op,
    later: Some(later),
  }
}

const FUNCTIONS: &[Offered] = &[
  offered("access", ALL, ops::access),
  offered("chmod", ALL, ops::chmod),
  offered("chown", ALL, ops::chown),
  offered("close", ON_FD | CALLBACK_FIRST, ops::close),
  offered("copyFile", ALL, ops::copy_file),
  offered_later("cp", ALL, copy::cp_sync, copy::cp),
  offered("fchmod", ON_FD, ops::fchmod),
  offered("fchown", ON_FD, ops::fchown),
  offered("fdatasync", ON_FD, ops::fdatasync),
  offered("fstat", ON_FD | CALLBACK_FIRST, ops::fstat),
  offered("fsync", ON_FD, ops::fsync),
  offered("ftruncate", ON_FD, ops::ftruncate),
  offered("futimes", ON_FD, ops::futimes),
  #[cfg(target_os = "macos")]
  offered("lchmod", ALL, ops::lchmod),
  offered("glob", CALLBACK | SYNC, glob::walk::glob),
  offered("lchown", ALL, ops::lchown),
  offered("link", ALL, ops::link),
  offered("lstat", ALL | CALLBACK_FIRST, ops::lstat),
  offered("lutimes", ALL, ops::lutimes),
  offered("mkdir", ALL, ops::mkdir),
  offered("mkdtemp", ALL, ops::mkdtemp),
  offered_later(
    "mkdtempDisposable",
    SYNC | PROMISE,
    ops::mkdtemp_disposable,
    ops::mkdtemp_disposable_async,
  ),
  offered("mkstemp", ON_FD, ops::mkstemp),
  offered("open", ON_FD, ops::open),
  offered("openAsBlob", SYNC, data::open_as_blob),
  offered("opendir", ALL, entries::opendir),
  offered_later("read", ON_FD, data::read_sync, data::read),
  offered("readdir", ALL, entries::readdir),
  offered("readFile", ON_FD, data::read_file),
  offered("readlink", ALL, ops::readlink),
  offered("readv", ON_FD, data::readv),
  offered("realpath", ON_FD, ops::realpath),
  offered("rename", ALL, ops::rename),
  offered("rm", ALL, ops::rm),
  offered("rmdir", ALL, ops::rmdir),
  offered("stat", ALL | CALLBACK_FIRST, ops::stat),
  offered("statfs", ALL | CALLBACK_FIRST, ops::statfs),
  offered("symlink", ALL, ops::symlink),
  offered("truncate", ALL, ops::truncate),
  offered("unlink", ALL, ops::unlink),
  offered("utimes", ALL, ops::utimes),
  offered("write", ON_FD, data::write),
  offered("writeFile", ON_FD, data::write_file),
  offered("appendFile", ON_FD, data::append_file),
  offered("writev", ON_FD, data::writev),
];

/// What `fs` has beside them.
const OTHERS: &[&str] = &[
  "Dir",
  "Dirent",
  "FileReadStream",
  "FileWriteStream",
  "ReadStream",
  "Stats",
  "WriteStream",
  "constants",
  "createReadStream",
  "createWriteStream",
  "exists",
  "existsSync",
  "openAsBlob",
  "promises",
  "unwatchFile",
  "watch",
  "watchFile",
  "_toUnixTimestamp",
];

/// What `fs/promises` has beside them.
const OTHER_PROMISES: &[&str] = &[
  "appendFile",
  "constants",
  "glob",
  "mkstemp",
  "open",
  "readFile",
  "realpath",
  "watch",
  "writeFile",
];

pub struct FsPromisesModule;

impl ModuleDef for FsPromisesModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    for offered in FUNCTIONS.iter().filter(|offered| offered.forms & PROMISE != 0) {
      declare.declare(offered.name)?;
    }
    for name in OTHER_PROMISES {
      declare.declare(*name)?;
    }
    declare.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    // The VM's ONE `fs/promises` namespace, not a second copy: Node
    // answers the same object for `fs.promises` and for an import of
    // this specifier.
    export_object(exports, &fs_promises_object(ctx)?)
  }
}

pub struct FsModule;

impl ModuleDef for FsModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    for offered in FUNCTIONS {
      if offered.forms & CALLBACK != 0 {
        declare.declare(offered.name)?;
      }
      if offered.forms & SYNC != 0 {
        declare.declare(format!("{}Sync", offered.name))?;
      }
    }
    for name in OTHERS {
      declare.declare(*name)?;
    }
    declare.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export_object(exports, &fs_object(ctx)?)
  }
}

/// The VM's one `fs` namespace object.
///
/// Built once per context and remembered, because Node answers the same
/// object for every spelling: `require("fs") === require("node:fs")`, and
/// the global is that object too. Handing back a fresh one each time
/// would make those comparisons false and give a caller who patched a
/// method a copy nobody else sees.
pub fn fs_object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  cached(ctx, false)
}

/// The VM's one `fs/promises` namespace object.
pub fn fs_promises_object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  cached(ctx, true)
}

struct Namespaces<'js> {
  fs: Object<'js>,
  promises: Object<'js>,
  /// The functions the streams call unless a script put others in their place.
  originals: Vec<(&'static str, Value<'js>)>,
}

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> rquickjs::JsLifetime<'js> for Namespaces<'js> {
  type Changed<'to> = Namespaces<'to>;
}

fn cached<'js>(ctx: &Ctx<'js>, promises: bool) -> Result<Object<'js>> {
  if let Some(made) = ctx.userdata::<Namespaces<'js>>() {
    return Ok(if promises {
      made.promises.clone()
    } else {
      made.fs.clone()
    });
  }
  let (fs, promised) = build(ctx)?;
  let originals = ["open", "close", "read", "write", "writev", "fsync"]
    .into_iter()
    .map(|name| Ok((name, fs.get(name)?)))
    .collect::<Result<_>>()?;
  let answer = if promises { promised.clone() } else { fs.clone() };
  crate::utils::userdata::keep(
    ctx,
    Namespaces {
      fs,
      promises: promised,
      originals,
    },
  );
  Ok(answer)
}

/// Whether `function` is the `fs[name]` that was there to begin with.
fn is_original<'js>(ctx: &Ctx<'js>, name: &str, function: &Value<'js>) -> Result<bool> {
  let Some(made) = ctx.userdata::<Namespaces<'js>>() else {
    return Ok(false);
  };
  Ok(
    made
      .originals
      .iter()
      .any(|(known, original)| *known == name && original == function),
  )
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<(Object<'js>, Object<'js>)> {
  let fs = Object::new(ctx.clone())?;
  let promises = Object::new(ctx.clone())?;
  let constants = constants(ctx)?;
  entries::define(&fs)?;
  fs.set("Stats", stats::constructor(ctx)?)?;

  for (at, offered) in FUNCTIONS.iter().enumerate() {
    let held = [i32::try_from(at).unwrap_or(0).into_js(ctx)?];
    if offered.forms & CALLBACK != 0 {
      fs.set(offered.name, native(ctx, offered.name, 3, &held, WITH_CALLBACK)?)?;
    }
    if offered.forms & SYNC != 0 {
      let name = format!("{}Sync", offered.name);
      fs.set(name.as_str(), native(ctx, &name, 2, &held, AT_ONCE)?)?;
    }
    if offered.forms & PROMISE != 0 {
      promises.set(offered.name, native(ctx, offered.name, 2, &held, PROMISED)?)?;
    }
  }
  for (on, name, length, body) in [
    (&fs, "existsSync", 1, EXISTS_SYNC as Native),
    (&fs, "exists", 2, EXISTS),
    (&fs, "openAsBlob", 1, |call| {
      let ctx = call.ctx();
      // What is wrong with its arguments is thrown and not a rejection.
      let work = data::open_as_blob(&Given::new(ctx, call.args(0)))?;
      work::promised(ctx, Ok(work))
    }),
    (&fs, "_toUnixTimestamp", 1, |call| {
      let time = args::time(call.ctx(), &call.arg(0), "time")?;
      call.answer(match time {
        args::Time::At(seconds) => seconds,
        _ => std::time::SystemTime::UNIX_EPOCH
          .elapsed()
          .map_or(0.0, |now| now.as_secs_f64()),
      })
    }),
    (&promises, "realpath", 2, |call| {
      work::promise(call.ctx(), call.args(0), ops::realpath_native)
    }),
    (&promises, "mkstemp", 2, |call| {
      work::promise(call.ctx(), call.args(0), handle::mkstemp)
    }),
    (&fs, "watch", 3, watch::WATCH),
    (&fs, "watchFile", 3, watch::WATCH_FILE),
    (&fs, "unwatchFile", 2, watch::UNWATCH_FILE),
    (&promises, "glob", 2, glob::walk::ITERATE),
    (&promises, "open", 3, |call| {
      work::promise(call.ctx(), call.args(0), handle::open)
    }),
    (&promises, "readFile", 2, |call| {
      let ctx = call.ctx();
      let mut args = call.args(0);
      let file = match handle::as_fd(ctx, &call.arg(0), "readFile") {
        Ok(file) => file,
        Err(error) => return work::promised(ctx, Err(error)),
      };
      if let (Some(fd), Some(first)) = (file, args.first_mut()) {
        *first = fd;
      }
      work::promise(ctx, args, data::read_file)
    }),
    (&promises, "writeFile", 3, |call| {
      whole(&call, Ok(call.args(0)), data::write_file)
    }),
    (&promises, "appendFile", 3, |call| {
      whole(&call, Ok(call.args(0)), data::append_file)
    }),
    (&promises, "watch", 2, watch::WATCH_PROMISE),
  ] {
    on.set(name, native(ctx, name, length, &[], body)?)?;
  }

  let real: Object<'js> = fs.get("realpath")?;
  real.set(
    "native",
    native(ctx, "native", 3, &[], |call| {
      work::callback(&call, ops::realpath_native, false)
    })?,
  )?;
  let real: Object<'js> = fs.get("realpathSync")?;
  real.set(
    "native",
    native(ctx, "native", 2, &[], |call| work::sync(&call, ops::realpath_native))?,
  )?;
  promisify(ctx, &fs)?;
  streams::define(&fs)?;
  // The three share one object, and nobody may put another in its place.
  for on in [&fs, &promises] {
    on.prop("constants", Property::from(constants.clone()).enumerable())?;
  }
  fs.prop("promises", Property::from(promises.clone()).enumerable().configurable())?;
  Ok((fs, promises))
}

fn at<'a>(call: &Call<'_, '_>) -> &'a Offered {
  let at = usize::try_from(call.held_ref(0).int()).unwrap_or(0);
  &FUNCTIONS[at.min(FUNCTIONS.len() - 1)]
}

const AT_ONCE: Native = |call| work::sync(&call, at(&call).op);

const PROMISED: Native = |call| {
  let offered = at(&call);
  work::promise(call.ctx(), call.args(0), offered.later.unwrap_or(offered.op))
};

const WITH_CALLBACK: Native = |call| {
  let offered = at(&call);
  let op = offered.later.unwrap_or(offered.op);
  if offered.name == "close" && call.count() < 2 {
    // Without one an error is nobody's, and so everybody's.
    let ctx = call.ctx();
    let throws = native(ctx, "", 1, &[], |call| {
      if check::truthy(&call.arg(0))? {
        return Err(call.ctx().throw(call.arg(0)));
      }
      call.undefined()
    })?;
    work::tell_when_done(ctx, op(&Given::new(ctx, call.args(0)))?, throws);
    return call.undefined();
  }
  work::callback(&call, op, offered.forms & CALLBACK_FIRST != 0)
};

/// Do some work and tell `callback`, also of what kept it from being done.
fn work_or_tell<'js>(ctx: &Ctx<'js>, work: Result<Work<'js>>, callback: Function<'js>) -> Result<()> {
  match work {
    Ok(work) => work::tell_when_done(ctx, work, callback),
    Err(error) => {
      let error = crate::utils::native::caught(ctx, error)?;
      crate::uncaught::queue(ctx, &callback, &[error])?;
    },
  }
  Ok(())
}

const EXISTS_SYNC: Native = |call| work::sync(&call, ops::exists);

/// The one callback that is not told of an error first.
const EXISTS: Native = |call| {
  let ctx = call.ctx();
  let mut args = call.args(0);
  let callback = work::take_callback(ctx, &mut args)?;
  let told = native(ctx, "", 2, &[callback.into_value()], |call| {
    crate::utils::native::apply(&call.held(0), &call.undefined()?, &[call.arg(1)])
  })?;
  work::tell_when_done(ctx, ops::exists(&Given::new(ctx, args))?, told);
  call.undefined()
};

/// What `util.promisify` makes of those whose callbacks are told more than one
/// thing, or not of an error.
fn promisify<'js>(ctx: &Ctx<'js>, fs: &Object<'js>) -> Result<()> {
  let symbol: Object<'js> = ctx.globals().get("Symbol")?;
  let shared: Function<'js> = symbol.get("for")?;
  let custom: Value<'js> = shared.call(("nodejs.util.promisify.custom",))?;
  let put = |name: &str, body: Native| -> Result<()> {
    let function: Object<'js> = fs.get(name)?;
    let promised = native(ctx, name, 2, &[], body)?;
    function.prop(custom.clone(), Property::from(promised).configurable())
  };
  put("exists", |call| work::promise(call.ctx(), call.args(0), ops::exists))?;
  put("read", |call| counted(&call, data::read, "bytesRead", "buffer"))?;
  put("write", |call| counted(&call, data::write, "bytesWritten", "buffer"))?;
  put("readv", |call| counted(&call, data::readv, "bytesRead", "buffers"))?;
  put("writev", |call| counted(&call, data::writev, "bytesWritten", "buffers"))
}

fn counted<'js>(call: &Call<'_, 'js>, op: Op, count: &'static str, of: &'static str) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let work = op(&Given::new(ctx, call.args(0)));
  work::promised_as(ctx, work, move |ctx, values| handle::counts(ctx, values, count, of))
}

/// `writeFile` and `appendFile` as promises, whose data may come in parts and
/// whose file may be a `FileHandle`.
fn whole<'js>(call: &Call<'_, 'js>, args: Result<Vec<Value<'js>>>, op: Op) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let prepared = args.and_then(|mut args| {
    if let Some(first) = args.first_mut()
      && let Some(fd) = handle::as_fd(ctx, first, "writeFile")?
    {
      *first = fd;
    }
    let data = args.get(1).cloned();
    let parts = match data {
      Some(data) if data.is_object() && !args::is_view(&data) => iterable(&data)?.then_some(data),
      _ => None,
    };
    Ok((args, parts))
  });
  let (args, parts) = match prepared {
    Ok(prepared) => prepared,
    Err(error) => return work::promised(ctx, Err(error)),
  };
  let Some(parts) = parts else {
    return work::promise(ctx, args, op);
  };
  let own = ctx.clone();
  routine::promise(ctx, async move {
    let given = Given::new(&own, args.clone());
    let options = given.options(2)?;
    let signal = options.signal()?;
    data::refuse_aborted(&own, signal.as_ref())?;
    let encoding: Option<Encoding> = options.encoding.clone();
    let mut all = Vec::new();
    let mut from = crate::utils::iterate::Iterated::of(&own, &parts)?;
    while let Some(part) = from.next().await? {
      data::refuse_aborted(&own, signal.as_ref())?;
      all.extend(args::data(&own, &part, encoding.as_ref(), "data")?);
    }
    let mut args = args;
    if let Some(place) = args.get_mut(1) {
      *place = crate::buffer::Buffer(all).into_js(&own)?;
    }
    routine::settle(work::promise(&own, args, op)?).await
  })
}

fn iterable(value: &Value<'_>) -> Result<bool> {
  let Some(object) = value.as_object() else {
    return Ok(false);
  };
  use rquickjs::atom::PredefinedAtom::{SymbolAsyncIterator, SymbolIterator};
  Ok(
    object.get::<_, Value<'_>>(SymbolAsyncIterator)?.is_function()
      || object.get::<_, Value<'_>>(SymbolIterator)?.is_function(),
  )
}

/// The constants, frozen, on an object that inherits nothing.
fn constants<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let constants = Object::new_proto(ctx.clone(), None)?;
  let put = |name: &str, value: Value<'js>| constants.prop(name, Property::from(value).enumerable());
  let symbol: Function<'js> = ctx.globals().get("Symbol")?;
  for (name, value) in CONSTANTS {
    put(name, (*value).into_js(ctx)?)?;
  }
  for name in ["UTIME_NOW", "UTIME_OMIT"] {
    put(name, symbol.call((name,))?)?;
  }
  Ok(constants)
}

/// The `O_*` and `S_IF*` constants of the platform, and Node's own.
#[allow(clippy::cast_possible_wrap)] // Small ones.
const CONSTANTS: &[(&str, i32)] = &[
  ("UV_FS_SYMLINK_DIR", 1),
  ("UV_FS_SYMLINK_JUNCTION", 2),
  ("O_RDONLY", libc::O_RDONLY),
  ("O_WRONLY", libc::O_WRONLY),
  ("O_RDWR", libc::O_RDWR),
  ("UV_DIRENT_UNKNOWN", 0),
  ("UV_DIRENT_FILE", 1),
  ("UV_DIRENT_DIR", 2),
  ("UV_DIRENT_LINK", 3),
  ("UV_DIRENT_FIFO", 4),
  ("UV_DIRENT_SOCKET", 5),
  ("UV_DIRENT_CHAR", 6),
  ("UV_DIRENT_BLOCK", 7),
  ("S_IFMT", 0o170_000),
  ("S_IFREG", 0o100_000),
  ("S_IFDIR", 0o040_000),
  ("S_IFCHR", 0o020_000),
  ("S_IFBLK", 0o060_000),
  ("S_IFIFO", 0o010_000),
  ("S_IFLNK", 0o120_000),
  ("S_IFSOCK", 0o140_000),
  ("O_CREAT", libc::O_CREAT),
  ("O_EXCL", libc::O_EXCL),
  ("UV_FS_O_FILEMAP", 0),
  #[cfg(unix)]
  ("O_NOCTTY", libc::O_NOCTTY),
  ("O_TRUNC", libc::O_TRUNC),
  ("O_APPEND", libc::O_APPEND),
  #[cfg(unix)]
  ("O_DIRECTORY", libc::O_DIRECTORY),
  #[cfg(unix)]
  ("O_NOFOLLOW", libc::O_NOFOLLOW),
  #[cfg(unix)]
  ("O_SYNC", libc::O_SYNC),
  #[cfg(unix)]
  ("O_DSYNC", libc::O_DSYNC),
  #[cfg(target_vendor = "apple")]
  ("O_SYMLINK", libc::O_SYMLINK),
  #[cfg(unix)]
  ("O_NONBLOCK", libc::O_NONBLOCK),
  ("S_IRWXU", 0o700),
  ("S_IRUSR", 0o400),
  ("S_IWUSR", 0o200),
  ("S_IXUSR", 0o100),
  ("S_IRWXG", 0o070),
  ("S_IRGRP", 0o040),
  ("S_IWGRP", 0o020),
  ("S_IXGRP", 0o010),
  ("S_IRWXO", 0o007),
  ("S_IROTH", 0o004),
  ("S_IWOTH", 0o002),
  ("S_IXOTH", 0o001),
  ("F_OK", CONSTANT_F_OK as i32),
  ("R_OK", CONSTANT_R_OK as i32),
  ("W_OK", CONSTANT_W_OK as i32),
  ("X_OK", CONSTANT_X_OK as i32),
  ("UV_FS_COPYFILE_EXCL", CONSTANT_COPYFILE_EXCL as i32),
  ("COPYFILE_EXCL", CONSTANT_COPYFILE_EXCL as i32),
  ("UV_FS_COPYFILE_FICLONE", CONSTANT_COPYFILE_FICLONE as i32),
  ("COPYFILE_FICLONE", CONSTANT_COPYFILE_FICLONE as i32),
  ("UV_FS_COPYFILE_FICLONE_FORCE", CONSTANT_COPYFILE_FICLONE_FORCE as i32),
  ("COPYFILE_FICLONE_FORCE", CONSTANT_COPYFILE_FICLONE_FORCE as i32),
];

/// Install `fs` as a global.
///
/// Node has no global `fs`. A host that wants one (a scripting surface
/// where `fs.readFileSync` with no import is the expected ergonomics)
/// opts in here; what it names is this module's own surface — the same
/// object an `import` of `node:fs` answers with, so the two cannot drift.
///
/// # Errors
///
/// Returns an error if the global cannot be defined.
pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  ctx.globals().set("fs", fs_object(ctx)?)
}

/// Export every member of `namespace`, plus `namespace` itself as
/// `default`.
///
/// Unlike `export_default`, the object handed out IS the one passed in,
/// so an import and the global stay the same object.
fn export_object<'js>(exports: &Exports<'js>, namespace: &Object<'js>) -> Result<()> {
  for name in namespace.keys::<String>() {
    let name = name?;
    let value: Value<'js> = namespace.get(&name)?;
    exports.export(name, value)?;
  }
  exports.export("default", namespace.clone())?;
  Ok(())
}
