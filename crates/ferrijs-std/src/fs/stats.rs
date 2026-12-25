//! `Stats`, `BigIntStats` and `StatFs`.

use std::fs::Metadata;
use std::time::SystemTime;

use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{BigInt, Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use crate::node::coded;
use crate::utils::native::{Call, Native, accessor, class, methods};
use crate::utils::raw::{Engine, Name, Ref};

/// What a file is, in the bits of its mode.
const S_IFMT: u32 = 0o170_000;
const FIELDS: [&str; 14] = [
  "dev",
  "mode",
  "nlink",
  "uid",
  "gid",
  "rdev",
  "blksize",
  "ino",
  "size",
  "blocks",
  "atimeMs",
  "mtimeMs",
  "ctimeMs",
  "birthtimeMs",
];

/// The realm's classes, and the names of what an instance has.
struct Classes<'js> {
  stats: Object<'js>,
  big: Object<'js>,
  statfs: Object<'js>,
  names: Vec<Name<'js>>,
}

#[derive(Clone)]
struct Loaded<'js>(std::rc::Rc<Classes<'js>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

const ILLEGAL: Native = |call| {
  let message = "Illegal constructor";
  Err(coded(call.ctx(), "TypeError", "ERR_ILLEGAL_CONSTRUCTOR", message))
};

/// `new Stats(dev, mode, ...)`, which some libraries make their own with.
const STATS: Native = |call| {
  let Some(made) = call.made(&call.held_as(0)?)? else {
    return Err(rquickjs::Exception::throw_type(
      call.ctx(),
      "Class constructor Stats cannot be invoked without 'new'",
    ));
  };
  for (at, name) in FIELDS.iter().enumerate() {
    made.set(*name, call.arg(at))?;
  }
  call.answer(made)
};

fn is(call: &Call<'_, '_>, kind: u32) -> Result<bool> {
  let this = call.this();
  let mode: Value<'_> = match this.as_object() {
    Some(this) => this.get("mode")?,
    None => return Ok(false),
  };
  let mode: rquickjs::Coerced<f64> = if mode.type_of() == rquickjs::Type::BigInt {
    let number: rquickjs::Function<'_> = call.ctx().globals().get("Number")?;
    rquickjs::Coerced(number.call((mode,))?)
  } else {
    mode.get()?
  };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // The bits of a mode.
  Ok(mode.0 as u32 & S_IFMT == kind)
}

const METHODS: &[(&str, i32, Native)] = &[
  ("isDirectory", 0, |call| call.answer(is(&call, 0o040_000)?)),
  ("isFile", 0, |call| call.answer(is(&call, 0o100_000)?)),
  ("isBlockDevice", 0, |call| call.answer(is(&call, 0o060_000)?)),
  ("isCharacterDevice", 0, |call| call.answer(is(&call, 0o020_000)?)),
  ("isSymbolicLink", 0, |call| call.answer(is(&call, 0o120_000)?)),
  ("isFIFO", 0, |call| call.answer(is(&call, 0o010_000)?)),
  ("isSocket", 0, |call| call.answer(is(&call, 0o140_000)?)),
];

/// `atime` and the rest are made of the milliseconds when they are read, and
/// from then on are the object's own.
fn dates(prototype: &Object<'_>) -> Result<()> {
  for (name, from) in [
    ("atime", "atimeMs"),
    ("mtime", "mtimeMs"),
    ("ctime", "ctimeMs"),
    ("birthtime", "birthtimeMs"),
  ] {
    let ctx = prototype.ctx();
    let held = [name.into_js(ctx)?, from.into_js(ctx)?];
    accessor(
      prototype,
      true,
      name,
      &held,
      |call| {
        let this: Object<'_> = call.this().get()?;
        let ctx = call.ctx();
        let number: rquickjs::Function<'_> = ctx.globals().get("Number")?;
        let ms: f64 = number.call((this.get::<_, Value<'_>>(call.held(1))?,))?;
        let class: Constructor<'_> = ctx.globals().get("Date")?;
        let date: Value<'_> = class.construct(((ms + 0.5).floor(),))?;
        own(&this, call.held(0), date.clone())?;
        Ok(date)
      },
      Some(|call| {
        own(&call.this().get()?, call.held(0), call.arg(0))?;
        call.undefined()
      }),
    )?;
  }
  Ok(())
}

fn own<'js>(object: &Object<'js>, name: Value<'js>, value: Value<'js>) -> Result<()> {
  object.prop(name, Property::from(value).configurable().writable().enumerable())
}

fn classes<'js>(ctx: &Ctx<'js>) -> Result<std::rc::Rc<Classes<'js>>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(std::rc::Rc::clone(&loaded.0));
  }
  let object = || Object::new(ctx.clone());
  // Both share what they can do, as in Node.
  let base = object()?;
  methods(&base, true, METHODS)?;
  let (stats, big, statfs) = (
    Object::new_proto(ctx.clone(), Some(&base))?,
    Object::new_proto(ctx.clone(), Some(&base))?,
    object()?,
  );
  dates(&stats)?;
  dates(&big)?;
  class(ctx, "BigIntStats", 14, &big, &[], ILLEGAL)?;
  class(ctx, "StatFs", 7, &statfs, &[], ILLEGAL)?;
  class(ctx, "Stats", 18, &stats, &[], STATS)?;
  let names = FIELDS
    .iter()
    .chain(&["atimeNs", "mtimeNs", "ctimeNs", "birthtimeNs"])
    .map(|name| Name::new(ctx, name))
    .collect::<Result<_>>()?;
  let made = std::rc::Rc::new(Classes {
    stats,
    big,
    statfs,
    names,
  });
  crate::utils::userdata::keep(ctx, Loaded(std::rc::Rc::clone(&made)));
  Ok(made)
}

/// The class, for `fs.Stats`.
pub(super) fn constructor<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  classes(ctx)?.stats.get("constructor")
}

/// The four times in nanoseconds since the epoch, and the ten numbers.
struct Fields {
  numbers: [u64; 10],
  times: [i128; 4],
}

fn nanos(time: std::io::Result<SystemTime>) -> i128 {
  let Ok(time) = time else {
    return 0;
  };
  let signed = |span: std::time::Duration| i128::try_from(span.as_nanos()).unwrap_or(0);
  match time.duration_since(SystemTime::UNIX_EPOCH) {
    Ok(after) => signed(after),
    Err(before) => -signed(before.duration()),
  }
}

#[cfg(unix)]
fn fields(of: &Metadata) -> Fields {
  use std::os::unix::fs::MetadataExt as _;
  Fields {
    numbers: [
      of.dev(),
      of.mode().into(),
      of.nlink(),
      of.uid().into(),
      of.gid().into(),
      of.rdev(),
      of.blksize(),
      of.ino(),
      of.size(),
      of.blocks(),
    ],
    times: [
      nanos(of.accessed()),
      nanos(of.modified()),
      i128::from(of.ctime()) * 1_000_000_000 + i128::from(of.ctime_nsec()),
      // Where the file system keeps none, libuv answers with the change.
      of.created().map_or_else(
        |_| i128::from(of.ctime()) * 1_000_000_000 + i128::from(of.ctime_nsec()),
        |time| nanos(Ok(time)),
      ),
    ],
  }
}

#[cfg(not(unix))]
fn fields(of: &Metadata) -> Fields {
  let kind = if of.is_dir() {
    0o040_000
  } else if of.is_symlink() {
    0o120_000
  } else {
    0o100_000
  };
  let access = if of.permissions().readonly() { 0o444 } else { 0o666 };
  let size = if of.is_dir() { 0 } else { of.len() };
  let modified = nanos(of.modified());
  Fields {
    numbers: [0, kind | access, 1, 0, 0, 0, 4096, 0, size, size.div_ceil(512)],
    times: [nanos(of.accessed()), modified, modified, nanos(of.created())],
  }
}

#[allow(clippy::cast_precision_loss)] // What Node does too without `bigint`.
pub(super) fn stats<'js>(ctx: &Ctx<'js>, metadata: &Metadata, bigint: bool) -> Result<Value<'js>> {
  let classes = classes(ctx)?;
  let fields = fields(metadata);
  let engine = Engine::new(ctx);
  if bigint {
    let made = engine.object(Ref::of(classes.big.as_value()))?;
    let made = made.into_value(ctx);
    let object = Ref::of(&made);
    let mut names = classes.names.iter();
    let mut put = |number: i64| -> Result<()> {
      let Some(name) = names.next() else {
        return Ok(());
      };
      let big = BigInt::from_i64(ctx.clone(), number)?.into_value();
      object.define(name.id(), Ref::of(&big).to_own())
    };
    for number in fields.numbers {
      put(number.cast_signed())?;
    }
    for time in fields.times {
      put(i64::try_from(time.div_euclid(1_000_000)).unwrap_or(i64::MAX))?;
    }
    for time in fields.times {
      put(i64::try_from(time).unwrap_or(i64::MAX))?;
    }
    return Ok(made);
  }
  let made = engine.object(Ref::of(classes.stats.as_value()))?;
  let numbers = fields.numbers.iter().map(|number| *number as f64);
  let times = fields.times.iter().map(|time| {
    let (seconds, rest) = (time.div_euclid(1_000_000_000), time.rem_euclid(1_000_000_000));
    seconds as f64 * 1e3 + rest as f64 / 1e6
  });
  for (name, number) in classes.names.iter().zip(numbers.chain(times)) {
    made.by_ref().define(name.id(), engine.number(number))?;
  }
  Ok(made.into_value(ctx))
}

/// What `statfs` says of a file system.
pub(super) struct Space([(&'static str, u64); 8]);

#[cfg(unix)]
pub(super) fn space(path: &std::path::Path) -> std::io::Result<Space> {
  use std::os::unix::ffi::OsStrExt as _;
  let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
  let mut found = std::mem::MaybeUninit::<libc::statfs>::uninit();
  // SAFETY: a path that ends in a zero, and room for the answer.
  #[allow(unsafe_code)]
  let found = unsafe {
    if libc::statfs(path.as_ptr(), found.as_mut_ptr()) != 0 {
      return Err(std::io::Error::last_os_error());
    }
    found.assume_init()
  };
  // Of other widths and signs on other systems.
  #[allow(
    clippy::cast_lossless,
    clippy::cast_sign_loss,
    clippy::unnecessary_cast,
    trivial_numeric_casts
  )]
  Ok(Space([
    ("type", found.f_type as u64),
    ("bsize", found.f_bsize as u64),
    ("frsize", found.f_bsize as u64),
    ("blocks", found.f_blocks as u64),
    ("bfree", found.f_bfree as u64),
    ("bavail", found.f_bavail as u64),
    ("files", found.f_files as u64),
    ("ffree", found.f_ffree as u64),
  ]))
}

#[cfg(windows)]
pub(super) fn space(path: &std::path::Path) -> std::io::Result<Space> {
  use std::os::windows::ffi::OsStrExt as _;
  use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceW;

  // It is asked of a directory, and Node answers for a file too.
  let directory = if std::fs::metadata(path)?.is_dir() {
    path
  } else {
    path.parent().unwrap_or(path)
  };
  let mut name: Vec<u16> = directory.as_os_str().encode_wide().collect();
  if !name.ends_with(&[u16::from(b'\\')]) {
    name.push(u16::from(b'\\'));
  }
  name.push(0);
  let (mut sectors, mut bytes, mut free, mut all) = (0, 0, 0, 0);
  // SAFETY: a path that ends in a zero, and room for each of the answers.
  #[allow(unsafe_code)]
  let is_known = unsafe {
    GetDiskFreeSpaceW(
      name.as_ptr(),
      &raw mut sectors,
      &raw mut bytes,
      &raw mut free,
      &raw mut all,
    )
  };
  if is_known == 0 {
    return Err(std::io::Error::last_os_error());
  }
  let block = u64::from(sectors) * u64::from(bytes);
  Ok(Space([
    ("type", 0),
    ("bsize", block),
    ("frsize", block),
    ("blocks", all.into()),
    ("bfree", free.into()),
    ("bavail", free.into()),
    ("files", 0),
    ("ffree", 0),
  ]))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn space(_: &std::path::Path) -> std::io::Result<Space> {
  Err(std::io::ErrorKind::Unsupported.into())
}

#[allow(clippy::cast_precision_loss)] // What Node does too without `bigint`.
pub(super) fn statfs<'js>(ctx: &Ctx<'js>, space: &Space, bigint: bool) -> Result<Value<'js>> {
  let made = Object::new_proto(ctx.clone(), Some(&classes(ctx)?.statfs))?;
  for (name, number) in space.0 {
    if bigint {
      made.set(name, BigInt::from_i64(ctx.clone(), number.cast_signed())?)?;
    } else {
      made.set(name, number as f64)?;
    }
  }
  Ok(made.into_value())
}

/// The stats of a file that is not there: `watchFile` answers with zeros.
pub(super) fn nothing<'js>(ctx: &Ctx<'js>, bigint: bool) -> Result<Value<'js>> {
  let classes = classes(ctx)?;
  let prototype = if bigint { &classes.big } else { &classes.stats };
  let made = Object::new_proto(ctx.clone(), Some(prototype))?;
  let count = if bigint { classes.names.len() } else { FIELDS.len() };
  for name in &classes.names[..count] {
    if bigint {
      made.set(name.atom(), BigInt::from_i64(ctx.clone(), 0)?)?;
    } else {
      made.set(name.atom(), 0)?;
    }
  }
  Ok(made.into_value())
}
