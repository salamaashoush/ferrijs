//! Directories: `readdir`, `Dirent` and `Dir`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use rquickjs::object::Property;
use rquickjs::{Array, Class, Ctx, Object, Result, Value};

use super::args::{Encoding, Given, answer_name};
use super::work::{Failure, Outcome, Work, value};
use crate::node::{check, coded};
use crate::permissions::check_read;
use crate::utils::native::caught;

/// What an entry is, as `UV_DIRENT_*` numbers it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
  Unknown = 0,
  File = 1,
  Dir = 2,
  Link = 3,
  Fifo = 4,
  Socket = 5,
  Char = 6,
  Block = 7,
}

impl Kind {
  pub fn of(kind: std::fs::FileType) -> Self {
    #[cfg(unix)]
    {
      use std::os::unix::fs::FileTypeExt as _;
      if kind.is_fifo() {
        return Self::Fifo;
      } else if kind.is_socket() {
        return Self::Socket;
      } else if kind.is_char_device() {
        return Self::Char;
      } else if kind.is_block_device() {
        return Self::Block;
      }
    }
    if kind.is_symlink() {
      Self::Link
    } else if kind.is_dir() {
      Self::Dir
    } else if kind.is_file() {
      Self::File
    } else {
      Self::Unknown
    }
  }
}

#[derive(rquickjs::class::Trace, rquickjs::JsLifetime)]
#[rquickjs::class]
pub struct Dirent {
  #[qjs(skip_trace)]
  kind: i32,
}

#[rquickjs::methods(rename_all = "camelCase")]
impl Dirent {
  /// `new Dirent(name, type, path)`, which some libraries make their own with.
  #[qjs(constructor)]
  pub fn construct<'js>(
    ctx: Ctx<'js>,
    name: rquickjs::function::Opt<Value<'js>>,
    kind: rquickjs::function::Opt<i32>,
    path: rquickjs::function::Opt<Value<'js>>,
  ) -> Result<Class<'js, Self>> {
    let made = Class::instance(
      ctx,
      Self {
        kind: kind.0.unwrap_or(0),
      },
    )?;
    made.set("name", name.0)?;
    made.set("parentPath", path.0)?;
    Ok(made)
  }

  pub fn is_file(&self) -> bool {
    self.kind == Kind::File as i32
  }

  pub fn is_directory(&self) -> bool {
    self.kind == Kind::Dir as i32
  }

  pub fn is_symbolic_link(&self) -> bool {
    self.kind == Kind::Link as i32
  }

  #[qjs(rename = "isFIFO")]
  pub fn is_fifo(&self) -> bool {
    self.kind == Kind::Fifo as i32
  }

  pub fn is_socket(&self) -> bool {
    self.kind == Kind::Socket as i32
  }

  pub fn is_character_device(&self) -> bool {
    self.kind == Kind::Char as i32
  }

  pub fn is_block_device(&self) -> bool {
    self.kind == Kind::Block as i32
  }
}

impl Dirent {
  pub(super) fn of(kind: Kind) -> Self {
    Self { kind: kind as i32 }
  }
}

/// An entry: its name, the directory it is in below the one that was asked for,
/// and what it is.
pub(super) struct Entry {
  name: OsString,
  inside: PathBuf,
  kind: Kind,
}

/// The entries of a directory in the order of their names, with those of the
/// directories in it after them where that is asked for.
pub(super) fn list(root: &Path, recursive: bool, syscall: &'static str) -> Outcome<Vec<Entry>> {
  let mut all = Vec::new();
  let mut waiting = VecDeque::from([PathBuf::new()]);
  while let Some(inside) = waiting.pop_front() {
    let path = if inside.as_os_str().is_empty() {
      root.to_owned()
    } else {
      root.join(&inside)
    };
    let failed = |error| Failure::on(error, syscall, &path);
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&path).map_err(failed)? {
      let entry = entry.map_err(failed)?;
      found.push(Entry {
        name: entry.file_name(),
        inside: inside.clone(),
        kind: entry.file_type().map_or(Kind::Unknown, Kind::of),
      });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    if recursive {
      waiting.extend(
        found
          .iter()
          .filter(|entry| {
            // A link to a directory is gone into as well.
            entry.kind == Kind::Dir || (entry.kind == Kind::Link && path.join(&entry.name).is_dir())
          })
          .map(|entry| inside.join(&entry.name)),
      );
    }
    all.append(&mut found);
  }
  Ok(all)
}

/// The directory that was asked for, and how: an entry of it has that again.
struct Root<'js> {
  path: PathBuf,
  given: Value<'js>,
}

impl<'js> Root<'js> {
  fn of(ctx: &Ctx<'js>, given: Value<'js>, path: &Path) -> Result<Self> {
    let given = if given.is_string() || crate::utils::raw::Ref::of(&given).bytes().is_some() {
      given
    } else {
      answer_name(ctx, path.as_os_str(), None)?
    };
    Ok(Self {
      path: path.to_owned(),
      given,
    })
  }
}

fn dirent<'js>(ctx: &Ctx<'js>, root: &Root<'js>, entry: &Entry, encoding: Option<&Encoding>) -> Result<Value<'js>> {
  let made = Class::instance(
    ctx.clone(),
    Dirent {
      kind: entry.kind as i32,
    },
  )?;
  let own = |name: &str, value: Value<'js>| {
    let value = Property::from(value).configurable().writable().enumerable();
    made.as_inner().prop(name, value)
  };
  let parent = if entry.inside.as_os_str().is_empty() {
    root.given.clone()
  } else {
    let is_buffer = crate::utils::raw::Ref::of(&root.given).bytes().is_some();
    let encoding = if is_buffer { Some(&Encoding::Buffer) } else { encoding };
    answer_name(ctx, root.path.join(&entry.inside).as_os_str(), encoding)?
  };
  own("name", answer_name(ctx, &entry.name, encoding)?)?;
  own("parentPath", parent)?;
  Ok(made.into_value())
}

pub(super) fn readdir<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let options = given.options(1)?;
  let path = given.path(0)?;
  let recursive = options.flag("recursive")?;
  let with_types = options.truthy("withFileTypes")?;
  check_read(&given.ctx, &path)?;
  let encoding = options.encoding;
  let root = Root::of(&given.ctx, given.at(0), &path)?;
  Ok(value(
    move || list(&path, recursive, "scandir"),
    move |ctx, entries| {
      let all = Array::new(ctx.clone())?;
      for (at, entry) in entries.iter().enumerate() {
        let shown = if with_types {
          dirent(ctx, &root, entry, encoding.as_ref())?
        } else {
          let name = entry.inside.join(&entry.name);
          answer_name(ctx, name.as_os_str(), encoding.as_ref())?
        };
        all.set(at, shown)?;
      }
      Ok(all.into_value())
    },
  ))
}

/// `fs.Dir`. The entries are read as it is opened.
#[derive(rquickjs::class::Trace, rquickjs::JsLifetime)]
#[rquickjs::class]
pub struct Dir {
  #[qjs(skip_trace)]
  root: PathBuf,
  #[qjs(skip_trace)]
  entries: RefCell<VecDeque<Entry>>,
  #[qjs(skip_trace)]
  encoding: Option<Encoding>,
  #[qjs(skip_trace)]
  closed: Cell<bool>,
  /// Reads and closings that have not been answered.
  #[qjs(skip_trace)]
  busy: Cell<usize>,
}

fn closed(ctx: &Ctx<'_>) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_DIR_CLOSED", "Directory handle was closed")
}

impl Dir {
  fn next<'js>(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    match self.entries.borrow_mut().pop_front() {
      Some(entry) => {
        let given = answer_name(ctx, self.root.as_os_str(), None)?;
        let root = Root::of(ctx, given, &self.root)?;
        dirent(ctx, &root, &entry, self.encoding.as_ref())
      },
      None => Ok(Value::new_null(ctx.clone())),
    }
  }

  fn idle(&self, ctx: &Ctx<'_>) -> Result<()> {
    if self.closed.get() {
      return Err(closed(ctx));
    }
    if self.busy.get() > 0 {
      let message = "Cannot do synchronous work on directory handle with concurrent asynchronous operations";
      return Err(coded(ctx, "Error", "ERR_DIR_CONCURRENT_OPERATION", message));
    }
    Ok(())
  }
}

/// Answer in a microtask, through a callback if there is one and a promise if not.
fn answer<'js>(
  ctx: &Ctx<'js>,
  dir: &Class<'js, Dir>,
  callback: Option<Value<'js>>,
  result: Result<Value<'js>>,
) -> Result<Value<'js>> {
  let done = crate::utils::native::native(ctx, "", 0, &[dir.clone().into_value()], |call| {
    let dir: Class<'_, Dir> = call.held_as(0)?;
    let dir = dir.borrow();
    dir.busy.set(dir.busy.get().saturating_sub(1));
    call.undefined()
  })?;
  {
    let dir = dir.borrow();
    dir.busy.set(dir.busy.get() + 1);
  }
  crate::uncaught::queue(ctx, &done, &[])?;
  if let Some(callback) = callback {
    check::function(ctx, &callback, "callback")?;
    let args = match result {
      Ok(value) if value.is_undefined() => vec![Value::new_null(ctx.clone())],
      Ok(value) => vec![Value::new_null(ctx.clone()), value],
      Err(error) => vec![caught(ctx, error)?],
    };
    crate::uncaught::queue(ctx, &callback.get()?, &args)?;
    return Ok(Value::new_undefined(ctx.clone()));
  }
  let (promise, keep, fail) = rquickjs::Promise::new(ctx)?;
  match result {
    Ok(value) => keep.call::<_, ()>((value,))?,
    Err(error) => fail.call::<_, ()>((caught(ctx, error)?,))?,
  }
  Ok(promise.into_value())
}

#[rquickjs::methods(rename_all = "camelCase")]
impl Dir {
  #[qjs(constructor)]
  pub fn construct(ctx: Ctx<'_>) -> Result<Self> {
    Err(check::missing(&ctx, &["handle"]))
  }

  fn read_sync<'js>(&self, ctx: Ctx<'js>) -> Result<Value<'js>> {
    self.idle(&ctx)?;
    self.next(&ctx)
  }

  fn close_sync(&self, ctx: Ctx<'_>) -> Result<()> {
    self.idle(&ctx)?;
    self.closed.set(true);
    Ok(())
  }

  fn read<'js>(
    this: rquickjs::function::This<Class<'js, Self>>,
    ctx: Ctx<'js>,
    callback: rquickjs::function::Opt<Value<'js>>,
  ) -> Result<Value<'js>> {
    let result = if this.borrow().closed.get() {
      Err(closed(&ctx))
    } else {
      this.borrow().next(&ctx)
    };
    answer(
      &ctx,
      &this.0,
      callback.0.filter(|callback| !callback.is_undefined()),
      result,
    )
  }

  fn close<'js>(
    this: rquickjs::function::This<Class<'js, Self>>,
    ctx: Ctx<'js>,
    callback: rquickjs::function::Opt<Value<'js>>,
  ) -> Result<Value<'js>> {
    let result = if this.borrow().closed.replace(true) {
      Err(closed(&ctx))
    } else {
      Ok(Value::new_undefined(ctx.clone()))
    };
    answer(
      &ctx,
      &this.0,
      callback.0.filter(|callback| !callback.is_undefined()),
      result,
    )
  }

  /// What `for await` goes over: every entry, and the directory is closed.
  fn entries<'js>(this: rquickjs::function::This<Class<'js, Self>>, ctx: Ctx<'js>) -> Result<Value<'js>> {
    let dir = this.0;
    crate::utils::routine::generator(&ctx.clone(), move |to| async move {
      loop {
        if dir.borrow().closed.get() {
          return Err(closed(&ctx));
        }
        let next = dir.borrow().next(&ctx)?;
        if next.is_null() || to.give(&ctx, next).await.is_err() {
          break;
        }
      }
      dir.borrow().closed.set(true);
      Ok(())
    })
  }
}

pub(super) fn opendir<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let ctx = &given.ctx;
  let path = given.path(0)?;
  let options = given.options(1)?;
  let told = options.object.as_ref();
  if told.map_or(Ok(false), |options| options.contains_key("bufferSize"))? {
    let size = options.get("bufferSize")?;
    check::between(ctx, &size, "options.bufferSize", 1.0, f64::from(u32::MAX))?;
  }
  let recursive = options.truthy("recursive")?;
  check_read(ctx, &path)?;
  let encoding = options.encoding;
  let root = path.clone();
  Ok(value(
    move || list(&path, recursive, "opendir"),
    move |ctx, entries| {
      let dir = Dir {
        root,
        entries: RefCell::new(entries.into()),
        encoding,
        closed: Cell::new(false),
        busy: Cell::new(0),
      };
      Ok(Class::instance(ctx.clone(), dir)?.into_value())
    },
  ))
}

/// The parts of `Dir` that have a symbol for a name.
pub(super) fn define(fs: &Object<'_>) -> Result<()> {
  let ctx = fs.ctx();
  Class::<Dirent>::define(fs)?;
  Class::<Dir>::define(fs)?;
  let Some(prototype) = Class::<Dir>::prototype(ctx)? else {
    return Ok(());
  };
  crate::utils::native::getter(&prototype, true, "path", |call| {
    let this = call.this();
    let dir = this.as_object().and_then(Class::<Dir>::from_object);
    let Some(dir) = dir else {
      let message = "Value of \"this\" must be of type Dir";
      return Err(coded(call.ctx(), "TypeError", "ERR_INVALID_THIS", message));
    };
    let root = dir.borrow().root.clone();
    answer_name(call.ctx(), root.as_os_str(), None)
  })?;
  let symbols: Object<'_> = ctx.globals().get("Symbol")?;
  let entries: Value<'_> = prototype.get("entries")?;
  prototype.prop(
    rquickjs::atom::PredefinedAtom::SymbolAsyncIterator,
    Property::from(entries).configurable().writable(),
  )?;
  for (name, body) in [
    ("dispose", DISPOSE as crate::utils::native::Native),
    ("asyncDispose", ASYNC_DISPOSE),
  ] {
    let symbol: Value<'_> = symbols.get(name)?;
    if symbol.is_symbol() {
      let function = crate::utils::native::native(ctx, &format!("[Symbol.{name}]"), 0, &[], body)?;
      prototype.prop(symbol, Property::from(function).configurable().writable())?;
    }
  }
  Ok(())
}

const DISPOSE: crate::utils::native::Native = |call| {
  let dir: Class<'_, Dir> = call.this().get()?;
  dir.borrow().closed.set(true);
  call.undefined()
};

const ASYNC_DISPOSE: crate::utils::native::Native = |call| {
  let dir: Class<'_, Dir> = call.this().get()?;
  dir.borrow().closed.set(true);
  let nothing = Value::new_undefined(call.ctx().clone());
  answer(call.ctx(), &dir, None, Ok(nothing))
};
