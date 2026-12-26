//! How long each module of a graph takes to run, for a host that asks.
//!
//! The engine runs a graph in one go and says nothing in between. Its modules are asked for
//! one at a time here, in the very order it would go in, so each finds what it imports done
//! and takes only its own time. Nothing is different in the modules or their bytecode, and
//! a realm that is not asked does none of this.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use rquickjs::{CatchResultExt, Ctx, JsLifetime, Module, Value, qjs};
use rustc_hash::{FxHashMap, FxHashSet};

use super::cjs::script_path;
use crate::error::ScriptError;

/// A module that ran, or some that could not be told apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleTime {
  /// The file, or whatever the bundler called it.
  pub id: String,
  /// Without what it imports or requires.
  pub own: Duration,
  /// Whoever was the first to import or require it.
  pub imported_by: Option<String>,
  /// The modules whose time is in this one's as well: they import each other, or are only
  /// reached through some that do, and the engine runs them in one go.
  pub with: Vec<String>,
}

#[derive(Default)]
struct Times {
  /// Each import as the engine asked for it: who, and what that is.
  asked: Vec<(String, String)>,
  done: Vec<ModuleTime>,
  /// What runs now, each within the last: since when, and how long others took in it.
  running: Vec<(String, Instant, Duration)>,
}

struct Watch(RefCell<Times>);

// SAFETY: holds no value of a script's.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Watch {
  type Changed<'to> = Watch;
}

fn with<T>(ctx: &Ctx<'_>, change: impl FnOnce(&mut Times) -> T) -> Option<T> {
  ctx.userdata::<Watch>().map(|watch| change(&mut watch.0.borrow_mut()))
}

/// `base` imports `target`, as the engine has just asked.
pub(super) fn asked(ctx: &Ctx<'_>, base: &str, target: &str) {
  with(ctx, |times| times.asked.push((base.to_owned(), target.to_owned())));
}

/// A `CommonJS` file that starts to run. It has until the answer is dropped.
pub(super) fn start<'a, 'js>(ctx: &'a Ctx<'js>, id: &str) -> Option<Running<'a, 'js>> {
  with(ctx, |times| {
    let id = script_path(id).to_owned();
    times.running.push((id, Instant::now(), Duration::ZERO));
  })
  .map(|()| Running(ctx))
}

pub(super) struct Running<'a, 'js>(&'a Ctx<'js>);

impl Drop for Running<'_, '_> {
  fn drop(&mut self) {
    with(self.0, |times| {
      let Some((id, since, others)) = times.running.pop() else {
        return;
      };
      let all = since.elapsed();
      let imported_by = times.running.last_mut().map(|(by, _, others)| {
        *others += all;
        by.clone()
      });
      let own = all.saturating_sub(others);
      // An ES module stands for a script that is imported, and has the same name.
      if imported_by.as_ref() == Some(&id) {
        if let Some((_, _, others)) = times.running.last_mut() {
          *others = others.saturating_sub(own);
        }
        return;
      }
      times.done.push(ModuleTime {
        id,
        own,
        imported_by,
        with: Vec::new(),
      });
    });
  }
}

/// What is to run next, and with whom.
struct Step {
  id: String,
  imported_by: Option<String>,
  with: Vec<String>,
}

/// The modules from `entry` on in the order they run in, but for `entry` itself. Of some
/// that import each other, the first that is come to stands for the rest, and for all that
/// is only reached from there and would run among them.
fn steps(entry: &str, asked: &[(String, String)]) -> Vec<Step> {
  let mut imports: FxHashMap<&str, Vec<&str>> = FxHashMap::default();
  for (base, target) in asked {
    let known = imports.entry(base).or_default();
    if !known.contains(&target.as_str()) {
      known.push(target);
    }
  }
  let none = Vec::new();
  let imports_of = |id: &str| imports.get(id).unwrap_or(&none);

  // Tarjan's walk. What it leaves last is the order that the engine runs modules in.
  let mut numbers: FxHashMap<&str, usize> = FxHashMap::default();
  let mut lowest: FxHashMap<&str, usize> = FxHashMap::default();
  let mut first_by: FxHashMap<&str, &str> = FxHashMap::default();
  let mut root_of: FxHashMap<&str, &str> = FxHashMap::default();
  let mut cyclic: FxHashSet<&str> = FxHashSet::default();
  let mut open: Vec<&str> = Vec::new();
  let mut order: Vec<&str> = Vec::new();
  let mut path: Vec<(&str, usize)> = vec![(entry, 0)];
  numbers.insert(entry, 0);
  lowest.insert(entry, 0);
  open.push(entry);
  while let Some((id, next)) = path.last_mut() {
    let id = *id;
    if let Some(target) = imports_of(id).get(*next).copied() {
      *next += 1;
      if let Some(number) = numbers.get(target).copied() {
        if !root_of.contains_key(target) {
          lowest.entry(id).and_modify(|low| *low = number.min(*low));
        }
      } else {
        let number = numbers.len();
        numbers.insert(target, number);
        lowest.insert(target, number);
        first_by.insert(target, id);
        open.push(target);
        path.push((target, 0));
      }
      continue;
    }
    path.pop();
    order.push(id);
    let low = lowest[id];
    if let Some((by, _)) = path.last() {
      lowest.entry(by).and_modify(|lowest| *lowest = low.min(*lowest));
    }
    if low == numbers[id] {
      let start = open.iter().rposition(|known| *known == id).unwrap_or(0);
      let members = open.split_off(start);
      if members.len() > 1 {
        cyclic.extend(members.iter().copied());
      }
      root_of.extend(members.into_iter().map(|member| (member, id)));
    }
  }

  let mut done: FxHashSet<&str> = FxHashSet::default();
  let mut steps = Vec::with_capacity(order.len());
  for id in order.iter().copied() {
    let id = if cyclic.contains(id) { root_of[id] } else { id };
    // The entry is what all of this is for, and runs last, with whatever it is in a cycle
    // with and what comes after that.
    if id == entry {
      break;
    }
    if done.contains(id) {
      continue;
    }
    done.insert(id);
    let mut with = Vec::new();
    // All that `id` leads to and is not done runs with it, which is nothing where it is in
    // no cycle.
    let mut next = vec![id];
    while let Some(from) = next.pop() {
      for target in imports_of(from) {
        if done.insert(target) {
          with.push((*target).to_owned());
          next.push(target);
        }
      }
    }
    with.sort_unstable();
    steps.push(Step {
      id: id.to_owned(),
      imported_by: first_by.get(id).map(|by| (*by).to_owned()),
      with,
    });
  }
  steps
}

/// [`eval_bytecode`](crate::eval_bytecode), with the time that each module took. A module
/// of the realm's own counts for the first that imports it.
///
/// Where modules wait at their top level, one is waited for before the next begins, even if
/// neither imports the other. The engine would let them wait side by side.
///
/// # Errors
///
/// What a module throws, as `eval_bytecode` has it.
pub async fn eval_timed(ctx: &Ctx<'_>, bytecode: &[u8], label: &str) -> Result<Vec<ModuleTime>, ScriptError> {
  ferrijs_std::utils::userdata::keep(ctx, Watch(RefCell::default()));
  let ran = run(ctx, bytecode, label).await;
  let times = with(ctx, std::mem::take).unwrap_or_default();
  let _ = ctx.remove_userdata::<Watch>();
  ran.map(|()| times.done)
}

async fn run(ctx: &Ctx<'_>, bytecode: &[u8], label: &str) -> Result<(), ScriptError> {
  let failed = |error| ScriptError::from_caught(ctx, error, label);
  let raw = ctx.as_raw().as_ptr();
  // SAFETY: the same promise as `eval_bytecode` is given. The value is one reference to
  // the module, which is given up to `JS_EvalFunction` below. All it imports is found and
  // read here, which would otherwise be done as it runs.
  #[allow(unsafe_code)]
  let entry = unsafe {
    let flags = (qjs::JS_READ_OBJ_BYTECODE | qjs::JS_READ_OBJ_ROM_DATA).cast_signed();
    let entry = qjs::JS_ReadObject(raw, bytecode.as_ptr(), bytecode.len() as _, flags);
    if qjs::JS_IsException(entry) || qjs::JS_ResolveModule(raw, entry) < 0 {
      return Err(rquickjs::Error::Exception).catch(ctx).map_err(failed);
    }
    Value::from_raw(ctx.clone(), entry)
  };
  let asked = with(ctx, |times| std::mem::take(&mut times.asked)).unwrap_or_default();
  for step in steps(label, &asked) {
    let time = Own::start(ctx, &step.id);
    let ran = match Module::import(ctx, step.id.as_str()) {
      Ok(promise) => promise.into_future::<rquickjs::Value<'_>>().await.map(drop),
      Err(error) => Err(error),
    };
    ran.catch(ctx).map_err(failed)?;
    time.end(step);
  }
  let time = Own::start(ctx, label);
  // SAFETY: a module of this context, and a reference of its own for the call to give up.
  #[allow(unsafe_code)]
  let ran = unsafe { qjs::JS_EvalFunction(raw, qjs::JS_DupValue(raw, entry.as_raw())) };
  // SAFETY: what the engine answered with is this one's.
  #[allow(unsafe_code)]
  let ran = unsafe {
    if qjs::JS_IsException(ran) {
      return Err(rquickjs::Error::Exception).catch(ctx).map_err(failed);
    }
    Value::from_raw(ctx.clone(), ran)
  };
  let promise = rquickjs::Promise::from_value(ran).catch(ctx).map_err(failed)?;
  promise.into_future::<Value<'_>>().await.catch(ctx).map_err(failed)?;
  time.end(Step {
    id: label.to_owned(),
    imported_by: None,
    with: Vec::new(),
  });
  Ok(())
}

/// The time of an ES module, without what it requires.
struct Own<'a, 'js>(&'a Ctx<'js>);

impl<'a, 'js> Own<'a, 'js> {
  fn start(ctx: &'a Ctx<'js>, id: &str) -> Self {
    with(ctx, |times| {
      times.running.push((id.to_owned(), Instant::now(), Duration::ZERO));
    });
    Self(ctx)
  }

  fn end(self, step: Step) {
    with(self.0, |times| {
      if let Some((_, since, others)) = times.running.pop() {
        times.done.push(ModuleTime {
          id: step.id,
          own: since.elapsed().saturating_sub(others),
          imported_by: step.imported_by,
          with: step.with,
        });
      }
    });
  }
}

#[cfg(test)]
mod tests {
  use super::steps;

  fn order(asked: &[(&str, &str)]) -> Vec<String> {
    let asked: Vec<_> = asked
      .iter()
      .map(|(base, target)| ((*base).to_owned(), (*target).to_owned()))
      .collect();
    steps("main", &asked)
      .into_iter()
      .map(|step| {
        let with = if step.with.is_empty() {
          String::new()
        } else {
          format!("+{}", step.with.join("+"))
        };
        format!("{}{with}<{}", step.id, step.imported_by.unwrap_or_default())
      })
      .collect()
  }

  #[test]
  fn what_is_imported_runs_first() {
    let asked = [
      ("main", "a"),
      ("main", "b"),
      ("a", "c"),
      ("a", "b"),
      ("b", "d"),
      ("b", "c"),
    ];
    assert_eq!(order(&asked), ["c<a", "d<b", "b<a", "a<main"]);
  }

  /// `d` runs before the cycle is entered. `e` runs after `b`, which is in it, so that it
  /// cannot be asked for on its own.
  #[test]
  fn a_cycle_is_one_step() {
    let asked = [
      ("main", "a"),
      ("main", "f"),
      ("a", "d"),
      ("a", "b"),
      ("a", "e"),
      ("b", "a"),
    ];
    assert_eq!(order(&asked), ["d<a", "a+b+e<main", "f<main"]);
  }

  #[test]
  fn a_cycle_with_the_entry_runs_with_it() {
    assert_eq!(
      order(&[("main", "a"), ("a", "main"), ("main", "b")]),
      Vec::<String>::new()
    );
  }
}
