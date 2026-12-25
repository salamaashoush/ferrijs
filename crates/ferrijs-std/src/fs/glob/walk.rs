//! `fs.glob`: what there is that a pattern matches.
//!
//! A directory is read once for all that is looked for in it. What it has is looked
//! at in the order of the names, and the directories in it are gone into after that,
//! the last one first. Links to directories are gone into only where a pattern names
//! them, unless `followSymlinks` is set.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{MAIN_SEPARATOR_STR, Path};
use std::rc::Rc;

use rquickjs::{Array, Class, Ctx, Object, Result, Value};
use rustc_hash::FxBuildHasher;

use super::{Part, Parts, Pattern, Separators, names};
use crate::fs::args::{self, Given};
use crate::fs::entries::{Dirent, Kind};
use crate::fs::work::{Doing, Work, promised, value};
use crate::node::{check, path as node_path};
use crate::permissions::container;
use crate::utils::native::{Native, apply};
use crate::utils::routine;

/// How many are handed over at once, of those found on another thread.
const BATCH: usize = 256;

type Known<T> = HashSet<T, FxBuildHasher>;
/// How far a pattern has been followed: which it is, and the part that comes next.
type State = (usize, usize);

pub(in crate::fs) struct Found {
  path: String,
  kind: Kind,
}

/// A place that is still to be looked at.
struct Place {
  path: String,
  kind: Kind,
  states: Vec<State>,
}

pub(in crate::fs) struct Walk {
  /// As it was given, to say where something is.
  shown_root: String,
  root: String,
  patterns: Vec<Parts>,
  excluded: Vec<Parts>,
  follows: bool,
  deepest: Option<usize>,
  with_types: bool,
  waiting: Vec<Place>,
  followed: Known<(String, State)>,
  found: Known<String>,
  /// Whether a directory may be read.
  may_read: Box<dyn Fn(&Path) -> bool + Send>,
}

/// What a function that a script gave is asked about: a name, of what is found in a
/// directory, and a path, of what is gone into.
struct Asked<'a> {
  text: &'a str,
  path: &'a str,
  kind: Kind,
}

type Ask<'a> = &'a mut dyn FnMut(&Asked<'_>) -> Result<bool>;

fn joined(base: &str, name: &str) -> String {
  if base.is_empty() || base == "." {
    return name.to_owned();
  }
  if base.ends_with(['/', std::path::MAIN_SEPARATOR]) {
    return format!("{base}{name}");
  }
  format!("{base}{MAIN_SEPARATOR_STR}{name}")
}

/// The directory that `path` is in, by its name alone.
fn parent(path: &str) -> String {
  let is_up = |path: &str| path == ".." || path.ends_with("/..") || path.ends_with("\\..");
  if path.is_empty() || is_up(path) {
    return joined(path, "..");
  }
  match path.rfind(['/', std::path::MAIN_SEPARATOR]) {
    Some(0) => path[..1].to_owned(),
    Some(at) => path[..at].to_owned(),
    None => String::new(),
  }
}

fn kind_of(path: &Path) -> Option<Kind> {
  std::fs::symlink_metadata(path)
    .ok()
    .map(|about| Kind::of(about.file_type()))
}

/// The names in a directory and what they are of, in order. One that cannot be read
/// has none.
fn read(path: &Path) -> Vec<(String, Kind)> {
  let Ok(entries) = std::fs::read_dir(path) else {
    return Vec::new();
  };
  let mut all: Vec<_> = entries
    .flatten()
    .map(|entry| {
      let kind = entry.file_type().map_or(Kind::Unknown, Kind::of);
      (entry.file_name().to_string_lossy().into_owned(), kind)
    })
    .collect();
  all.sort_by(|(one, _), (other, _)| one.cmp(other));
  all
}

type Exclude<'js> = Option<Value<'js>>;

impl Walk {
  /// What a script asked for, and the function that says what to leave out if it is
  /// one that does.
  fn new<'js>(given: &Given<'js>) -> Result<(Self, Exclude<'js>)> {
    let ctx = &given.ctx;
    let options = match given.at(1) {
      options if options.is_undefined() => Object::new(ctx.clone())?,
      options => check::object(ctx, &options, "options")?,
    };
    let get = |name: &str| options.get::<_, Value<'js>>(name);
    let is_given = |value: &Value<'js>| !value.is_undefined() && !value.is_null();
    let cwd = get("cwd")?;
    let shown_root = match cwd.as_object() {
      Some(_) => args::path(ctx, &cwd, "options.cwd")?.to_string_lossy().into_owned(),
      None if is_given(&cwd) => {
        check::string(ctx, &cwd, "options.cwd")?;
        crate::node::render::text_of(&cwd)?
      },
      None => ".".to_owned(),
    };
    // As the rest of `fs` has it, which is where the process is.
    let base = std::env::current_dir().map_or_else(|_| "/".to_owned(), |base| base.to_string_lossy().into_owned());
    let root = node_path::resolved(&base, &shown_root);
    let follows = get("followSymlinks")?;
    let follows = is_given(&follows) && check::boolean(ctx, &follows, "options.followSymlinks")?;
    let deepest = get("maxDepth")?;
    let deepest = if is_given(&deepest) && deepest.as_number() != Some(f64::INFINITY) {
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It was checked.
      Some(check::integer(ctx, &deepest, "options.maxDepth", 0.0)? as usize)
    } else {
      None
    };
    let exclude = get("exclude")?;
    let mut excluded = Vec::new();
    if exclude.is_array() {
      for text in texts(ctx, &exclude, "options.exclude")? {
        excluded.extend(compiled(ctx, &node_path::resolved(&root, &text))?);
      }
    } else if is_given(&exclude) && !exclude.is_function() {
      let expected = "of type function or string[]";
      return Err(check::invalid_type(ctx, "options.exclude", expected, &exclude));
    }
    let pattern = given.at(0);
    let patterns = if pattern.is_null() || (pattern.is_object() && !pattern.is_function()) {
      texts(ctx, &pattern, "patterns")?
    } else {
      check::string(ctx, &pattern, "patterns")?;
      vec![crate::node::render::text_of(&pattern)?]
    };
    let mut all = Vec::new();
    for pattern in patterns {
      all.extend(compiled(ctx, &pattern)?);
    }
    let policy = container(ctx);
    let mut walk = Self {
      shown_root,
      root,
      patterns: all,
      excluded,
      follows,
      deepest,
      with_types: check::truthy(&get("withFileTypes")?)?,
      waiting: Vec::new(),
      followed: Known::default(),
      found: Known::default(),
      may_read: Box::new(move |path| policy.as_ref().is_none_or(|policy| policy.check_read(path).is_ok())),
    };
    for (at, pattern) in walk.patterns.iter().enumerate() {
      let is_none = match &pattern.parts[..] {
        [Part::Named(name)] => name.plain().is_some_and(|name| matches!(name.as_str(), "" | ".")),
        parts => parts.iter().all(|part| matches!(part, Part::Up)),
      };
      if is_none && !pattern.absolute {
        continue;
      }
      let path = if pattern.absolute { "/" } else { "" };
      push(&mut walk.waiting, path, Kind::Dir, (at, 0));
    }
    Ok((walk, Some(exclude).filter(Value::is_function)))
  }

  fn full(&self, path: &str) -> std::path::PathBuf {
    Path::new(&node_path::resolved(&self.root, "")).join(path)
  }

  /// How deep a path is: by its own names, or from the root if it is a whole path.
  /// `None` for one of those that is not below it.
  fn depth(&self, path: &str) -> Option<usize> {
    let count = |path: &Path| path.components().count();
    let path = Path::new(path);
    if path.is_absolute() {
      return path.strip_prefix(&self.root).ok().map(count);
    }
    Some(count(path))
  }

  fn is_too_deep(&self, path: &str, is_found: bool) -> bool {
    let Some(deepest) = self.deepest else {
      return false;
    };
    match self.depth(path) {
      Some(depth) => depth > deepest,
      // What is above it may still lead there.
      None => is_found || !self.root.starts_with(&node_path::resolved(&self.root, path)),
    }
  }

  fn is_excluded(&self, asked: &Asked<'_>, ask: Option<Ask<'_>>) -> Result<bool> {
    if !self.excluded.is_empty() {
      let names = names(&node_path::resolved(&self.root, asked.path), Separators::HERE);
      if self.excluded.iter().any(|pattern| pattern.matches(&names, true, true)) {
        return Ok(true);
      }
    }
    ask.map_or(Ok(false), |ask| ask(asked))
  }

  /// Look at one more place, and put what is found in `all`. `false` when there is
  /// none.
  fn step(&mut self, all: &mut Vec<Found>, ask: Ask<'_>) -> Result<bool> {
    let Some(place) = self.waiting.pop() else {
      return Ok(false);
    };
    let mut entries = None;
    let mut states = place.states.clone();
    let mut at = 0;
    while let Some(state) = states.get(at).copied() {
      at += 1;
      if self.followed.insert((place.path.clone(), state)) {
        self.follow(&place, state, &mut entries, &mut states, all, ask)?;
      }
    }
    Ok(true)
  }

  fn follow(
    &mut self,
    place: &Place,
    (pattern, at): State,
    entries: &mut Option<Vec<(String, Kind)>>,
    states: &mut Vec<State>,
    all: &mut Vec<Found>,
    ask: Ask<'_>,
  ) -> Result<()> {
    let parts = &self.patterns[pattern].parts;
    let count = parts.len();
    let directory = self.patterns[pattern].directory;
    let next = (pattern, at + 1);
    let is_any = match parts.get(at) {
      None => return self.keep(&place.path, place.kind, all),
      Some(Part::Up) => {
        if place.kind != Kind::Dir {
          return Ok(());
        }
        let up = parent(&place.path);
        return if at + 1 == count {
          self.keep(&up, Kind::Dir, all)
        } else {
          self.leave_for(&up, Kind::Dir, &[next], ask)
        };
      },
      Some(Part::Named(name)) => {
        if let Some(name) = name.plain() {
          // It is there or not, without a look at what else is.
          let path = joined(&place.path, &name);
          let full = self.full(&path);
          let Some(kind) = Some(&full)
            .filter(|full| (self.may_read)(full))
            .and_then(|full| kind_of(full))
          else {
            return Ok(());
          };
          return match at + 1 == count {
            true if directory && !matches!(kind, Kind::Dir | Kind::Link) => Ok(()),
            true => self.keep(&path, kind, all),
            false => self.leave_for(&path, kind, &[next], ask),
          };
        }
        false
      },
      Some(Part::Any) => true,
    };
    if is_any {
      if at + 1 == count {
        if !directory || place.kind == Kind::Dir {
          self.keep(&place.path, place.kind, all)?;
        }
      } else if matches!(parts[at + 1], Part::Up) {
        states.push(next);
      }
    }
    if entries.is_none() {
      let full = self.full(&place.path);
      *entries = Some(if (self.may_read)(&full) {
        read(&full)
      } else {
        Vec::new()
      });
    }
    let Some(entries) = entries.as_deref() else {
      return Ok(());
    };
    for (name, kind) in entries {
      let chars: Vec<char> = name.chars().collect();
      // Which part this is one of, and whether `**` goes on in it.
      let named = if is_any { at + 1 } else { at };
      let parts = &self.patterns[pattern].parts;
      let is_named = matches!(parts.get(named), Some(Part::Named(segment)) if segment.matches(&chars, false));
      let goes_on = is_any && chars.first() != Some(&'.');
      if !is_named && !goes_on {
        continue;
      }
      let path = joined(&place.path, name);
      let asked = Asked {
        text: name,
        path: &path,
        kind: *kind,
      };
      // A function hears of names only where every directory is gone through.
      let excluded = if is_any {
        self.is_excluded(&asked, Some(ask))?
      } else {
        self.is_excluded(&asked, None)?
      };
      if excluded {
        continue;
      }
      let is_directory = match kind {
        Kind::Dir => true,
        Kind::Link => self.follows && self.full(&path).is_dir(),
        _ => false,
      };
      // All that the directory is gone into for, so that it is asked about once.
      let mut wanted = Vec::new();
      if goes_on {
        if is_directory {
          wanted.push((pattern, at));
        } else if at + 1 == count && !directory {
          self.keep(&path, *kind, all)?;
        }
      }
      if is_named {
        if named + 1 == count {
          if !directory {
            self.keep(&path, *kind, all)?;
          } else if is_directory {
            wanted.push((pattern, count));
          }
        } else if is_directory {
          wanted.push((pattern, named + 1));
        }
      }
      self.leave_for(&path, *kind, &wanted, ask)?;
    }
    Ok(())
  }

  fn asks(&self, path: &str, kind: Kind, ask: Option<Ask<'_>>) -> Result<bool> {
    let shown = if path.is_empty() { "." } else { path };
    let asked = Asked {
      text: shown,
      path,
      kind,
    };
    self.is_excluded(&asked, ask)
  }

  /// Take `path` for one that was found. Where the walk begins is not left out.
  fn keep(&mut self, path: &str, kind: Kind, all: &mut Vec<Found>) -> Result<()> {
    if self.is_too_deep(path, true) || self.found.contains(path) || (!path.is_empty() && self.asks(path, kind, None)?) {
      return Ok(());
    }
    self.found.insert(path.to_owned());
    let path = if path.is_empty() { "." } else { path };
    all.push(Found {
      path: path.to_owned(),
      kind,
    });
    Ok(())
  }

  /// Look at `path` later on.
  fn leave_for(&mut self, path: &str, kind: Kind, states: &[State], ask: Ask<'_>) -> Result<()> {
    if !states.is_empty() && !self.is_too_deep(path, false) && !self.asks(path, kind, Some(ask))? {
      for state in states {
        push(&mut self.waiting, path, kind, *state);
      }
    }
    Ok(())
  }

  fn answer<'js>(&self, ctx: &Ctx<'js>, found: &Found) -> Result<Value<'js>> {
    if self.with_types {
      entry(ctx, &self.shown_root, &found.path, found.kind)
    } else {
      Ok(rquickjs::String::from_str(ctx.clone(), &found.path)?.into_value())
    }
  }

  fn answers<'js>(&self, ctx: &Ctx<'js>, all: &[Found]) -> Result<Value<'js>> {
    let list = Array::new(ctx.clone())?;
    for (at, found) in all.iter().enumerate() {
      list.set(at, self.answer(ctx, found)?)?;
    }
    Ok(list.into_value())
  }

  /// The rest of it, where no script has a say.
  fn finish(&mut self, all: &mut Vec<Found>) {
    // Only a script's function can fail.
    while matches!(self.step(all, &mut |_| Ok(false)), Ok(true)) {}
  }

  fn asker<'js>(&self, ctx: &Ctx<'js>, exclude: &Value<'js>) -> impl FnMut(&Asked<'_>) -> Result<bool> + use<'js> {
    let (ctx, exclude) = (ctx.clone(), exclude.clone());
    let (with_types, root) = (self.with_types, self.shown_root.clone());
    move |asked| {
      let given = if with_types {
        entry(&ctx, &root, asked.path, asked.kind)?
      } else {
        rquickjs::String::from_str(ctx.clone(), asked.text)?.into_value()
      };
      check::truthy(&apply(&exclude, &Value::new_undefined(ctx.clone()), &[given])?)
    }
  }
}

fn push(waiting: &mut Vec<Place>, path: &str, kind: Kind, state: State) {
  if let Some(place) = waiting.iter_mut().rev().find(|place| place.path == path) {
    place.states.push(state);
    return;
  }
  waiting.push(Place {
    path: path.to_owned(),
    kind,
    states: vec![state],
  });
}

fn compiled(ctx: &Ctx<'_>, text: &str) -> Result<Vec<Parts>> {
  match Pattern::new(text) {
    Ok(pattern) => Ok(pattern.0),
    Err(wrong) => Err(rquickjs::Exception::throw_type(ctx, wrong.message())),
  }
}

fn texts(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> Result<Vec<String>> {
  let Some(list) = value.as_array() else {
    return Err(check::invalid_type(ctx, name, "an instance of Array", value));
  };
  let one = |(at, value): (usize, Result<Value<'_>>)| {
    let value = value?;
    check::string(ctx, &value, &format!("{name}[{at}]"))?;
    crate::node::render::text_of(&value)
  };
  list.iter().enumerate().map(one).collect()
}

fn entry<'js>(ctx: &Ctx<'js>, root: &str, path: &str, kind: Kind) -> Result<Value<'js>> {
  let full = if Path::new(path).is_absolute() {
    path.to_owned()
  } else {
    joined(root, path)
  };
  let shown = if full.is_empty() { "." } else { &full };
  let (dir, name) = match shown.rfind(['/', std::path::MAIN_SEPARATOR]) {
    Some(0) if shown.len() > 1 => (&shown[..1], &shown[1..]),
    Some(at) if at > 0 => (&shown[..at], &shown[at + 1..]),
    _ => (".", shown),
  };
  let made = Class::instance(ctx.clone(), Dirent::of(kind))?;
  made.set("name", name)?;
  made.set("parentPath", dir)?;
  Ok(made.into_value())
}

/// A [`Walk`] as `fs` does its work.
struct Globbing<'js> {
  walk: Walk,
  exclude: Exclude<'js>,
}

impl<'js> Doing<'js> for Globbing<'js> {
  fn now(self: Box<Self>, ctx: &Ctx<'js>) -> Result<Vec<Value<'js>>> {
    let Self { mut walk, exclude } = *self;
    let mut all = Vec::new();
    if let Some(exclude) = exclude {
      let mut ask = walk.asker(ctx, &exclude);
      while walk.step(&mut all, &mut ask)? {}
    } else {
      walk.finish(&mut all);
    }
    Ok(vec![walk.answers(ctx, &all)?])
  }

  fn elsewhere(
    self: Box<Self>,
    ctx: Ctx<'js>,
  ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<Value<'js>>>> + 'js>> {
    Box::pin(async move {
      let Self { mut walk, exclude } = *self;
      let mut all = Vec::new();
      if let Some(exclude) = exclude {
        let mut ask = walk.asker(&ctx, &exclude);
        while walk.step(&mut all, &mut ask)? {
          tokio::task::yield_now().await;
        }
      } else {
        let done = tokio::task::spawn_blocking(move || {
          walk.finish(&mut all);
          (walk, all)
        });
        (walk, all) = done
          .await
          .map_err(|error| rquickjs::Exception::throw_internal(&ctx, &error.to_string()))?;
      }
      crate::background::turn(&ctx).await;
      Ok(vec![walk.answers(&ctx, &all)?])
    })
  }
}

/// `fs.glob` and `fs.globSync`.
pub(in crate::fs) fn glob<'js>(given: &Given<'js>) -> Result<Work<'js>> {
  let (walk, exclude) = Walk::new(given)?;
  Ok(Box::new(Globbing { walk, exclude }))
}

/// `fsPromises.glob`, which is an asynchronous generator.
pub(in crate::fs) const ITERATE: Native = |call| {
  let given = Given::new(call.ctx(), call.args(0));
  let ctx = call.ctx().clone();
  routine::generator(call.ctx(), move |to| async move {
    let (mut walk, exclude) = Walk::new(&given)?;
    let mut ask = exclude.map(|exclude| walk.asker(&ctx, &exclude));
    loop {
      let mut all = Vec::new();
      let mut has_more = true;
      if let Some(ask) = &mut ask {
        while has_more && all.is_empty() {
          has_more = walk.step(&mut all, ask)?;
        }
      } else {
        // Waited for as a promise: a routine is resumed by nothing else.
        let done = Rc::new(RefCell::new(None));
        let told = Rc::clone(&done);
        let work = value(
          move || {
            while has_more && all.len() < BATCH {
              has_more = matches!(walk.step(&mut all, &mut |_| Ok(false)), Ok(true));
            }
            Ok((walk, all, has_more))
          },
          move |ctx, outcome| {
            told.replace(Some(outcome));
            Ok(Value::new_undefined(ctx.clone()))
          },
        );
        routine::settle(promised(&ctx, Ok(work))?).await?;
        let Some(outcome) = done.take() else {
          return Ok(());
        };
        (walk, all, has_more) = outcome;
      }
      for found in &all {
        if to.give(&ctx, walk.answer(&ctx, found)?).await.is_err() {
          return Ok(());
        }
      }
      if !has_more {
        return Ok(());
      }
    }
  })
};
