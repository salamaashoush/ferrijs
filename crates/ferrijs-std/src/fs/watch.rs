//! `watchFile`, which looks for changes, and what it shares with `watch`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use rquickjs::{Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::args::{is_absent, path};
use super::stats;
use crate::node::events::emitter::emitters;
use crate::node::{check, coded};
use crate::permissions::check_read;
use crate::utils::native::{Native, apply, class, methods, native};
use crate::utils::raw::Ref;

/// What a watcher is told from outside.
enum Told {
  /// Whether it is to keep the realm going.
  Keep(bool),
  Stop,
}

#[cfg(feature = "watch")]
mod system;
#[cfg(feature = "watch")]
pub(super) use system::{WATCH, WATCH_PROMISE};

#[cfg(not(feature = "watch"))]
pub(super) const WATCH: Native = |call| {
  let message = "The feature watch is unavailable on the current platform, which is being used to run Node.js";
  Err(coded(
    call.ctx(),
    "TypeError",
    "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
    message,
  ))
};
#[cfg(not(feature = "watch"))]
pub(super) const WATCH_PROMISE: Native = WATCH;

struct Watching {
  tell: UnboundedSender<Told>,
  over: Cell<bool>,
  /// What the system's watch ends with.
  #[cfg(feature = "watch")]
  _system: RefCell<Option<notify::RecommendedWatcher>>,
}

/// The watchers that are not over, by the objects a script has, and the files
/// `watchFile` looks at.
#[derive(Default)]
struct Watchers<'js> {
  all: RefCell<Vec<(Value<'js>, Rc<Watching>)>>,
  files: RefCell<HashMap<PathBuf, Value<'js>>>,
  prototypes: RefCell<HashMap<&'static str, Object<'js>>>,
}

#[derive(Clone)]
struct Loaded<'js>(Rc<Watchers<'js>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

fn watchers<'js>(ctx: &Ctx<'js>) -> Rc<Watchers<'js>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Rc::clone(&loaded.0);
  }
  let made = Rc::new(Watchers::default());
  crate::utils::userdata::keep(ctx, Loaded(Rc::clone(&made)));
  made
}

fn of<'js>(ctx: &Ctx<'js>, watcher: &Value<'js>) -> Option<Rc<Watching>> {
  let all = watchers(ctx);
  let all = all.all.borrow();
  let found = all.iter().find(|(one, _)| Ref::of(one).is_same(Ref::of(watcher)))?;
  Some(Rc::clone(&found.1))
}

/// Stop, whether or not it was told to before.
fn stop<'js>(ctx: &Ctx<'js>, watcher: &Value<'js>) -> bool {
  let Some(watching) = of(ctx, watcher) else {
    return false;
  };
  if watching.over.replace(true) {
    return false;
  }
  let _ = watching.tell.send(Told::Stop);
  let gone = {
    let all = watchers(ctx);
    let mut all = all.all.borrow_mut();
    let at = all.iter().position(|(one, _)| Ref::of(one).is_same(Ref::of(watcher)));
    at.map(|at| all.swap_remove(at))
  };
  drop(gone);
  true
}

const KEEP: Native = |call| {
  if let Some(watching) = of(call.ctx(), &call.this()) {
    let _ = watching.tell.send(Told::Keep(true));
  }
  Ok(call.this())
};

const LET_GO: Native = |call| {
  if let Some(watching) = of(call.ctx(), &call.this()) {
    let _ = watching.tell.send(Told::Keep(false));
  }
  Ok(call.this())
};

fn emit_later<'js>(ctx: &Ctx<'js>, watcher: &Value<'js>, name: &str) -> Result<()> {
  let emit = native(ctx, "", 0, &[watcher.clone(), name.into_js(ctx)?], |call| {
    let object: Object<'_> = call.held_as(0)?;
    apply(&object.get("emit")?, object.as_value(), &[call.held(1)])
  })?;
  crate::uncaught::queue(ctx, &emit, &[])
}

/// An instance of one of the two classes, neither of which a script can make.
fn instance<'js>(ctx: &Ctx<'js>, name: &'static str, own: &[(&str, i32, Native)]) -> Result<Value<'js>> {
  let known = watchers(ctx).prototypes.borrow().get(name).cloned();
  crate::modules::events_namespace(ctx)?;
  let emitters = emitters(ctx)?;
  let prototype = if let Some(prototype) = known {
    prototype
  } else {
    let prototype = Object::new_proto(ctx.clone(), Some(&emitters.prototype))?;
    methods(&prototype, true, &[("ref", 0, KEEP), ("unref", 0, LET_GO)])?;
    methods(&prototype, true, own)?;
    class(ctx, name, 0, &prototype, &[], |call| {
      let message = "Illegal constructor";
      Err(coded(call.ctx(), "TypeError", "ERR_ILLEGAL_CONSTRUCTOR", message))
    })?;
    watchers(ctx).prototypes.borrow_mut().insert(name, prototype.clone());
    prototype
  };
  let made = Object::new_proto(ctx.clone(), Some(&prototype))?;
  emitters.init_fresh(Ref::of(made.as_value()))?;
  Ok(made.into_value())
}

/// Run `turn` for whatever comes from `news` until told to stop, among the futures
/// that keep the realm going or beside them.
fn run<'js, T: 'static>(
  ctx: &Ctx<'js>,
  mut told: UnboundedReceiver<Told>,
  mut news: UnboundedReceiver<T>,
  keeps: bool,
  turn: Rc<dyn Fn(T) -> Result<()> + 'js>,
) {
  let own = ctx.clone();
  let work = async move {
    loop {
      tokio::select! {
        biased;
        said = told.recv() => match said {
          Some(Told::Keep(keep)) if keep != keeps => return run(&own, told, news, keep, turn),
          Some(Told::Keep(_)) => {},
          Some(Told::Stop) | None => return,
        },
        one = news.recv() => {
          let Some(one) = one else { return };
          if let Err(error) = turn(one) {
            crate::uncaught::report_error(&own, &error);
          }
        },
      }
    }
  };
  if keeps {
    crate::background::start(ctx, work);
  } else {
    crate::background::spawn(ctx, work);
  }
}

/// What a file is now; `None` for one that is not there.
fn look(path: &Path) -> Option<std::fs::Metadata> {
  std::fs::metadata(path).ok()
}

fn differs(one: Option<&std::fs::Metadata>, other: Option<&std::fs::Metadata>) -> bool {
  match (one, other) {
    (None, None) => false,
    (Some(one), Some(other)) => {
      #[cfg(unix)]
      {
        use std::os::unix::fs::MetadataExt as _;
        if (one.ctime(), one.ctime_nsec(), one.ino(), one.mode())
          != (other.ctime(), other.ctime_nsec(), other.ino(), other.mode())
        {
          return true;
        }
      }
      one.modified().ok() != other.modified().ok() || one.len() != other.len()
    },
    _ => true,
  }
}

const STOP: Native = |call| {
  if stop(call.ctx(), &call.this()) {
    emit_later(call.ctx(), &call.this(), "stop")?;
  }
  call.undefined()
};

type Look = (Option<std::fs::Metadata>, Option<std::fs::Metadata>);

pub(super) const WATCH_FILE: Native = |call| {
  let ctx = call.ctx();
  let file = path(ctx, &call.arg(0), "path")?;
  let file = std::path::absolute(&file).unwrap_or(file);
  let mut listener = call.arg(1);
  let options = listener.as_object().filter(|_| !listener.is_function()).cloned();
  if options.is_some() || (is_absent(&listener) && call.count() > 2) {
    listener = call.arg(2);
  }
  check::function(ctx, &listener, "listener")?;
  check_read(ctx, &file)?;
  let all = watchers(ctx);
  let known = all.files.borrow().get(&file).cloned();
  let watcher = if let Some(watcher) = known {
    watcher
  } else {
    let member = |name: &str| -> Result<Value<'_>> {
      match &options {
        Some(options) => options.get(name),
        None => Ok(Value::new_undefined(ctx.clone())),
      }
    };
    let given = member("interval")?;
    let interval = if given.is_undefined() {
      5007.0
    } else {
      check::between(ctx, &given, "interval", 0.0, f64::from(u32::MAX))?
    };
    let bigint = check::truthy(&member("bigint")?)?;
    let given = member("persistent")?;
    let persistent = given.is_undefined() || check::truthy(&given)?;
    let watcher = instance(
      ctx,
      "StatWatcher",
      &[("stop", 0, STOP), ("start", 0, |call| call.undefined())],
    )?;
    let (tell, told) = unbounded_channel();
    let (send, news) = unbounded_channel::<Look>();
    let watching = Rc::new(Watching {
      tell,
      over: Cell::new(false),
      #[cfg(feature = "watch")]
      _system: RefCell::new(None),
    });
    let looked = file.clone();
    // Of the process's and not of the realm's: it only looks, and ends with the
    // watcher, who listens.
    tokio::spawn(async move {
      let every = Duration::from_secs_f64((interval / 1000.0).max(0.001));
      let mut last: Option<Option<std::fs::Metadata>> = None;
      loop {
        let path = looked.clone();
        let Ok(now) = tokio::task::spawn_blocking(move || look(&path)).await else {
          return;
        };
        let news = match &last {
          // A file that is not there is told of once.
          None => now.is_none().then_some((None, None)),
          Some(before) => differs(before.as_ref(), now.as_ref()).then(|| (now.clone(), before.clone())),
        };
        let sent = match news {
          Some(news) => send.send(news).is_ok(),
          None => !send.is_closed(),
        };
        if !sent {
          return;
        }
        last = Some(now);
        tokio::time::sleep(every).await;
      }
    });
    let whose = watcher.clone();
    let heard = move |(now, before): Look| -> Result<()> {
      let ctx = whose.ctx();
      let object: Object<'_> = whose.get()?;
      let show = |of: Option<std::fs::Metadata>| match of {
        Some(metadata) => stats::stats(ctx, &metadata, bigint),
        None => stats::nothing(ctx, bigint),
      };
      let args = ["change".into_js(ctx)?, show(now)?, show(before)?];
      apply(&object.get("emit")?, &whose, &args).map(drop)
    };
    all.all.borrow_mut().push((watcher.clone(), watching));
    run(ctx, told, news, persistent, Rc::new(heard));
    all.files.borrow_mut().insert(file, watcher.clone());
    watcher
  };
  let object: Object<'_> = watcher.get()?;
  let on: Function<'_> = object.get("addListener")?;
  on.call::<_, Value<'_>>((rquickjs::function::This(object), "change", listener))?;
  Ok(watcher)
};

pub(super) const UNWATCH_FILE: Native = |call| {
  let ctx = call.ctx();
  let file = path(ctx, &call.arg(0), "path")?;
  let file = std::path::absolute(&file).unwrap_or(file);
  let all = watchers(ctx);
  let Some(watcher) = all.files.borrow().get(&file).cloned() else {
    return call.undefined();
  };
  let object: Object<'_> = watcher.get()?;
  let change = "change".into_js(ctx)?;
  if call.arg(1).is_function() {
    invoke(&object, "removeListener", &[change.clone(), call.arg(1)])?;
  } else {
    invoke(&object, "removeAllListeners", std::slice::from_ref(&change))?;
  }
  if invoke(&object, "listenerCount", &[change])?.as_int() == Some(0) {
    invoke(&object, "stop", &[])?;
    all.files.borrow_mut().remove(&file);
  }
  call.undefined()
};

fn invoke<'js>(object: &Object<'js>, name: &str, args: &[Value<'js>]) -> Result<Value<'js>> {
  apply(&object.get(name)?, object.as_value(), args)
}
