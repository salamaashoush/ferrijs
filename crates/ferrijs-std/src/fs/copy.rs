//! `cp`: a file, a link or a whole tree.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ferrijs_permissions::Container;
use rquickjs::{Ctx, Function, Result, Value};

use super::args::{Given, answer_name, path};
use super::ops::{copy, create_dir, make_link};
use super::work::{Failure, Outcome, Work, plain};
use crate::node::{check, coded};

#[allow(clippy::struct_excessive_bools)] // One for each of Node's options.
#[derive(Clone)]
struct How {
  dereference: bool,
  error_on_exist: bool,
  force: bool,
  preserve: bool,
  recursive: bool,
  verbatim: bool,
  exclusive: bool,
  may: Option<Arc<Container>>,
}

struct Copying<'js> {
  from: PathBuf,
  to: PathBuf,
  how: How,
  filter: Option<Function<'js>>,
}

fn parse<'js>(given: &Given<'js>) -> Result<Copying<'js>> {
  let ctx = &given.ctx;
  let options = check::options(ctx, &given.at(2), "options")?;
  let member = |name: &str| -> Result<Value<'js>> {
    match &options {
      Some(options) => options.get(name),
      None => Ok(Value::new_undefined(ctx.clone())),
    }
  };
  let flag = |name: &str, default: bool| -> Result<bool> {
    let value = member(name)?;
    if value.is_undefined() {
      return Ok(default);
    }
    check::boolean(ctx, &value, &format!("options.{name}"))
  };
  let mut how = How {
    dereference: flag("dereference", false)?,
    error_on_exist: flag("errorOnExist", false)?,
    force: flag("force", true)?,
    preserve: flag("preserveTimestamps", false)?,
    recursive: flag("recursive", false)?,
    verbatim: flag("verbatimSymlinks", false)?,
    exclusive: false,
    may: crate::permissions::container(ctx),
  };
  let mode = member("mode")?;
  if !super::args::is_absent(&mode) {
    let mode = check::between(ctx, &mode, "mode", 0.0, 7.0)?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within 0 to 7.
    let mode = mode as u32;
    how.exclusive = mode & super::CONSTANT_COPYFILE_EXCL != 0;
  }
  if how.dereference && how.verbatim {
    let message = "Option \"dereference\" cannot be used in combination with option \"verbatimSymlinks\"";
    return Err(coded(ctx, "TypeError", "ERR_INCOMPATIBLE_OPTION_PAIR", message));
  }
  let filter = member("filter")?;
  if !filter.is_undefined() {
    check::function(ctx, &filter, "options.filter")?;
  }
  Ok(Copying {
    from: path(ctx, &given.at(0), "src")?,
    to: path(ctx, &given.at(1), "dest")?,
    how,
    filter: filter.into_function(),
  })
}

fn refuse<T>(code: &'static str, message: String, path: &Path) -> Outcome<T> {
  Err(Failure::refused(code, message, "cp", path))
}

/// What a path comes to with its `.` and `..` folded, without looking.
fn folded(path: &Path) -> PathBuf {
  let mut out = PathBuf::new();
  for part in std::path::absolute(path)
    .unwrap_or_else(|_| path.to_owned())
    .components()
  {
    match part {
      Component::ParentDir => {
        out.pop();
      },
      Component::CurDir => {},
      part => out.push(part),
    }
  }
  out
}

#[cfg(unix)]
fn is_same(one: &std::fs::Metadata, other: &std::fs::Metadata) -> bool {
  use std::os::unix::fs::MetadataExt as _;
  one.ino() == other.ino() && one.dev() == other.dev()
}
#[cfg(not(unix))]
fn is_same(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
  false
}

/// Copy what `from` is, and answer the names to go on with when it is a
/// directory.
fn one(from: &Path, to: &Path, how: &How) -> Outcome<Vec<std::ffi::OsString>> {
  if let Some(may) = &how.may {
    may.check_read(from).map_err(Failure::Denied)?;
    may.check_write(to).map_err(Failure::Denied)?;
  }
  let look = |path: &Path| {
    if how.dereference {
      std::fs::metadata(path)
    } else {
      std::fs::symlink_metadata(path)
    }
  };
  let (shown, target) = (from.display(), to.display());
  let source = look(from).map_err(|error| Failure::on(error, "lstat", from))?;
  let there = look(to).ok();
  if let Some(there) = &there {
    if is_same(&source, there) {
      return refuse(
        "ERR_FS_CP_EINVAL",
        format!("Invalid src or dest: cp returned EINVAL (src and dest cannot be the same) {target}"),
        to,
      );
    }
    if source.is_dir() && !there.is_dir() && !there.is_symlink() {
      return refuse(
        "ERR_FS_CP_DIR_TO_NON_DIR",
        format!(
          "Cannot overwrite non-directory with directory: cp returned EISDIR (cannot overwrite non-directory {target} with directory {shown}) {target}"
        ),
        to,
      );
    }
    if !source.is_dir() && there.is_dir() {
      return refuse(
        "ERR_FS_CP_NON_DIR_TO_DIR",
        format!(
          "Cannot overwrite directory with non-directory: cp returned ENOTDIR (cannot overwrite directory {target} with non-directory {shown}) {target}"
        ),
        to,
      );
    }
  }
  if source.is_dir() {
    if !how.recursive {
      return refuse(
        "ERR_FS_EISDIR",
        format!(
          "Recursive option not enabled, cannot copy a directory: cp returned EISDIR ({shown} is a directory (not copied)) {shown}"
        ),
        from,
      );
    }
    let inside = std::fs::canonicalize(from).unwrap_or_else(|_| folded(from));
    let parent = folded(to);
    let into = parent
      .ancestors()
      .find_map(|path| std::fs::canonicalize(path).ok().map(|real| (path, real)))
      .map_or_else(
        || parent.clone(),
        |(path, real)| real.join(parent.strip_prefix(path).unwrap_or(path)),
      );
    if into.starts_with(&inside) {
      return refuse(
        "ERR_FS_CP_EINVAL",
        format!(
          "Invalid src or dest: cp returned EINVAL (cannot copy {shown} to a subdirectory of self {target}) {target}"
        ),
        to,
      );
    }
    if there.is_none() {
      create_dir(to, true, 0o777).map_err(|error| Failure::on(error, "mkdir", to))?;
      std::fs::set_permissions(to, source.permissions()).map_err(|error| Failure::on(error, "chmod", to))?;
    }
    let failed = |error| Failure::on(error, "opendir", from);
    let mut names = Vec::new();
    for entry in std::fs::read_dir(from).map_err(failed)? {
      names.push(entry.map_err(failed)?.file_name());
    }
    names.sort();
    return Ok(names);
  }
  if let Some(parent) = to
    .parent()
    .filter(|parent| !parent.as_os_str().is_empty() && !parent.exists())
  {
    create_dir(parent, true, 0o777).map_err(|error| Failure::on(error, "mkdir", parent))?;
  }
  if source.is_symlink() {
    return link(from, to, there.as_ref(), how).map(|()| Vec::new());
  }
  if !source.is_file() {
    let (code, what) = special(&source);
    return refuse(
      code,
      format!("Cannot copy {what}: cp returned EINVAL (cannot copy {what}: {target}) {target}"),
      to,
    );
  }
  if there.is_some() {
    if how.force {
      std::fs::remove_file(to).map_err(|error| Failure::on(error, "unlink", to))?;
    } else if how.error_on_exist {
      return refuse(
        "ERR_FS_CP_EEXIST",
        format!("Target already exists: cp returned EEXIST ({target} already exists) {target}"),
        to,
      );
    } else {
      return Ok(Vec::new());
    }
  }
  copy(from, to, how.exclusive).map_err(|error| Failure::between(error, "copyfile", from, to))?;
  if how.preserve {
    let kept = std::fs::FileTimes::new();
    let kept = source.accessed().map_or(kept, |at| kept.set_accessed(at));
    let kept = source.modified().map_or(kept, |at| kept.set_modified(at));
    std::fs::File::options()
      .write(true)
      .open(to)
      .and_then(|file| file.set_times(kept))
      .map_err(|error| Failure::on(error, "utime", to))?;
  }
  Ok(Vec::new())
}

fn special(source: &std::fs::Metadata) -> (&'static str, &'static str) {
  #[cfg(unix)]
  {
    use std::os::unix::fs::FileTypeExt as _;
    if source.file_type().is_socket() {
      return ("ERR_FS_CP_SOCKET", "a socket file");
    }
    if source.file_type().is_fifo() {
      return ("ERR_FS_CP_FIFO_PIPE", "a FIFO pipe");
    }
  }
  let _ = source;
  ("ERR_FS_CP_UNKNOWN", "an unknown file type")
}

fn link(from: &Path, to: &Path, there: Option<&std::fs::Metadata>, how: &How) -> Outcome<()> {
  let read = |path: &Path| std::fs::read_link(path).map_err(|error| Failure::on(error, "readlink", path));
  let mut target = read(from)?;
  if !how.verbatim && target.is_relative() {
    target = folded(&from.parent().unwrap_or(Path::new("")).join(target));
  }
  if there.is_some() {
    if let Ok(mut old) = std::fs::read_link(to) {
      if old.is_relative() {
        old = folded(&to.parent().unwrap_or(Path::new("")).join(old));
      }
      let (new, old_shown) = (target.display(), old.display());
      let is_dir = std::fs::metadata(from).is_ok_and(|found| found.is_dir());
      if is_dir && old != target && old.starts_with(&target) {
        return refuse(
          "ERR_FS_CP_EINVAL",
          format!(
            "Invalid src or dest: cp returned EINVAL (cannot copy {new} to a subdirectory of self {old_shown}) {}",
            to.display()
          ),
          to,
        );
      }
      if is_dir && target != old && target.starts_with(&old) {
        return refuse(
          "ERR_FS_CP_SYMLINK_TO_SUBDIRECTORY",
          format!(
            "Cannot overwrite symlink in subdirectory of self: cp returned EINVAL (cannot overwrite {old_shown} with {new}) {}",
            to.display()
          ),
          to,
        );
      }
    }
    std::fs::remove_file(to).map_err(|error| Failure::on(error, "unlink", to))?;
  }
  make_link(&target, to, None).map_err(|error| Failure::between(error, "symlink", &target, to))
}

fn tree(from: &Path, to: &Path, how: &How) -> Outcome<()> {
  for name in one(from, to, how)? {
    tree(&from.join(&name), &to.join(&name), how)?;
  }
  Ok(())
}

fn ask<'js>(ctx: &Ctx<'js>, filter: &Function<'js>, from: &Path, to: &Path) -> Result<Value<'js>> {
  let shown = |path: &Path| answer_name(ctx, path.as_os_str(), None);
  filter.call((shown(from)?, shown(to)?))
}

fn tree_asking<'js>(ctx: &Ctx<'js>, from: &Path, to: &Path, how: &How, filter: &Function<'js>) -> Result<()> {
  let answer = ask(ctx, filter, from, to)?;
  if answer.is_promise() {
    let expected = "of type boolean";
    return Err(crate::node::coded(
      ctx,
      "TypeError",
      "ERR_INVALID_RETURN_VALUE",
      &format!("Expected {expected} to be returned from the \"filter\" function but got an instance of Promise."),
    ));
  }
  if !check::truthy(&answer)? {
    return Ok(());
  }
  for name in one(from, to, how).map_err(|failure| failure.throw(ctx))? {
    tree_asking(ctx, &from.join(&name), &to.join(&name), how, filter)?;
  }
  Ok(())
}

pub(super) fn cp_sync<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let Copying { from, to, how, filter } = parse(given)?;
  let Some(filter) = filter else {
    return Ok(plain(move || tree(&from, &to, &how)));
  };
  tree_asking(&given.ctx, &from, &to, &how, &filter)?;
  Ok(super::work::done(Vec::new()))
}

/// With a filter, which may answer with a promise, it is asked for each and the
/// rest is done between its answers.
pub(super) fn cp<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  struct Asking<'js>(Copying<'js>, Function<'js>);
  impl<'js> super::work::Doing<'js> for Asking<'js> {
    fn now(self: Box<Self>, ctx: &Ctx<'js>) -> Result<Vec<Value<'js>>> {
      tree_asking(ctx, &self.0.from, &self.0.to, &self.0.how, &self.1)?;
      Ok(Vec::new())
    }

    fn elsewhere(
      self: Box<Self>,
      ctx: Ctx<'js>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<Value<'js>>>> + 'js>> {
      Box::pin(async move {
        let Copying { from, to, how, .. } = self.0;
        let mut waiting = vec![(from, to)];
        while let Some((from, to)) = waiting.pop() {
          let answer = ask(&ctx, &self.1, &from, &to)?;
          let answer = match answer.into_promise_or_value() {
            Ok(promise) => promise.into_future::<Value<'js>>().await?,
            Err(value) => value,
          };
          if !check::truthy(&answer)? {
            continue;
          }
          let (source, target, rules) = (from.clone(), to.clone(), how.clone());
          let names = tokio::task::spawn_blocking(move || one(&source, &target, &rules))
            .await
            .map_err(|error| rquickjs::Exception::throw_internal(&ctx, &error.to_string()))?
            .map_err(|failure| failure.throw(&ctx))?;
          waiting.extend(names.iter().rev().map(|name| (from.join(name), to.join(name))));
        }
        Ok(Vec::new())
      })
    }
  }
  let mut copying = parse(given)?;
  if let Some(filter) = copying.filter.take() {
    Ok(Box::new(Asking(copying, filter)))
  } else {
    let Copying { from, to, how, .. } = copying;
    Ok(plain(move || tree(&from, &to, &how)))
  }
}

/// A promise, or what is none.
trait PromiseOr<'js> {
  fn into_promise_or_value(self) -> std::result::Result<rquickjs::Promise<'js>, Value<'js>>;
}

impl<'js> PromiseOr<'js> for Value<'js> {
  fn into_promise_or_value(self) -> std::result::Result<rquickjs::Promise<'js>, Value<'js>> {
    self.clone().into_promise().ok_or(self)
  }
}
