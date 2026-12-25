//! `watch`, which the system tells of changes.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rquickjs::{Ctx, Function, IntoJs as _, Object, Result, Value};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use super::{Watching, emit_later, instance, run, stop, watchers};
use crate::events::event_target::follow_abort;
use crate::fs::args::{Encoding, answer_name, encoding, is_absent, path};
use crate::fs::glob::Pattern;
use crate::fs::work::Failure;
use crate::node::{check, coded};
use crate::permissions::check_read;
use crate::utils::native::{Native, apply, native};

/// What it says itself.
enum News {
  Change { renamed: bool, name: PathBuf },
  Failed(String),
}

/// Which names are not to be told of.
enum Ignored<'js> {
  Pattern(Pattern),
  /// A regular expression or a function.
  Asked(Value<'js>),
}

/// `validateIgnoreOption`
fn ignored<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Vec<Ignored<'js>>> {
  if is_absent(value) {
    return Ok(Vec::new());
  }
  let one = |value: &Value<'js>, name: &str| -> Result<Ignored<'js>> {
    let is_pattern = value.as_object().is_some_and(|object| {
      let class: Result<Object<'js>> = ctx.globals().get("RegExp");
      class.is_ok_and(|class| object.is_instance_of(&class))
    });
    if let Some(text) = value.as_string() {
      let text = text.to_string()?;
      if text.is_empty() {
        let reason = "must be a non-empty string";
        return Err(check::invalid_value(ctx, "TypeError", name, value, reason));
      }
      match Pattern::new(&text) {
        Ok(pattern) => Ok(Ignored::Pattern(pattern)),
        Err(wrong) => Err(rquickjs::Exception::throw_type(ctx, wrong.message())),
      }
    } else if value.is_function() || is_pattern {
      Ok(Ignored::Asked(value.clone()))
    } else {
      let expected = "of type string or function or an instance of RegExp";
      Err(check::invalid_type(ctx, name, expected, value))
    }
  };
  match value.as_array() {
    Some(list) => list
      .iter()
      .enumerate()
      .map(|(at, value)| one(&value?, &format!("options.ignore[{at}]")))
      .collect(),
    None => Ok(vec![one(value, "options.ignore")?]),
  }
}

fn is_ignored<'js>(ctx: &Ctx<'js>, ignored: &[Ignored<'js>], name: &Path) -> Result<bool> {
  let text = name.to_string_lossy();
  for one in ignored {
    let is = match one {
      Ignored::Pattern(pattern) => pattern.matches_name(&text),
      Ignored::Asked(asked) if asked.is_function() => {
        let answer = apply(
          asked,
          &Value::new_undefined(ctx.clone()),
          &[text.as_ref().into_js(ctx)?],
        )?;
        check::truthy(&answer)?
      },
      Ignored::Asked(pattern) => {
        let object: Object<'js> = pattern.get()?;
        let test: Function<'js> = object.get("exec")?;
        object.set("lastIndex", 0)?;
        let found: Value<'js> = test.call((rquickjs::function::This(object), text.as_ref()))?;
        !found.is_null()
      },
    };
    if is {
      return Ok(true);
    }
  }
  Ok(false)
}

/// What both forms of `watch` are asked for.
struct Asked<'js> {
  path: PathBuf,
  persistent: bool,
  recursive: bool,
  forgiving: bool,
  encoding: Option<Encoding>,
  ignored: Rc<Vec<Ignored<'js>>>,
  signal: Option<Object<'js>>,
}

fn asked<'js>(ctx: &Ctx<'js>, file: &Value<'js>, given: &Value<'js>) -> Result<Asked<'js>> {
  let options = given.as_object().filter(|_| !given.is_function()).cloned();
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
  let path = path(ctx, file, "filename")?;
  let asked = Asked {
    persistent: flag("persistent", true)?,
    recursive: flag("recursive", false)?,
    forgiving: member("throwIfNoEntry")?.as_bool() == Some(false),
    encoding: if given.is_string() {
      encoding(ctx, given)?
    } else {
      encoding(ctx, &member("encoding")?)?
    },
    ignored: Rc::new(ignored(ctx, &member("ignore")?)?),
    signal: check::abort_signal(ctx, &member("signal")?, "options.signal")?,
    path,
  };
  check_read(ctx, &asked.path)?;
  Ok(asked)
}

fn watch_system(
  root: &Path,
  recursive: bool,
  tell: UnboundedSender<News>,
) -> std::io::Result<notify::RecommendedWatcher> {
  use notify::Watcher as _;
  use notify::event::{EventKind, ModifyKind};
  // The system names what changed by the path it has.
  let real = std::fs::canonicalize(root)?;
  let is_dir = real.is_dir();
  let within = real.clone();
  let told = move |event: notify::Result<notify::Event>| {
    let event = match event {
      Ok(event) => event,
      Err(error) => {
        let _ = tell.send(News::Failed(error.to_string()));
        return;
      },
    };
    let renamed = match event.kind {
      EventKind::Access(_) => return,
      // Of a file that was there all along: some systems tell of what was before.
      EventKind::Create(_) if !is_dir => false,
      EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => true,
      _ => false,
    };
    for path in event.paths {
      let name = if is_dir {
        match path.strip_prefix(&within) {
          Ok(name) if !name.as_os_str().is_empty() => name.to_owned(),
          _ => continue,
        }
      } else if path == within {
        path.file_name().map_or_default(PathBuf::from)
      } else {
        continue;
      };
      if !recursive && name.components().count() > 1 {
        continue;
      }
      let _ = tell.send(News::Change { renamed, name });
    }
  };
  let failed = |error: notify::Error| match error.kind {
    notify::ErrorKind::Io(error) => error,
    notify::ErrorKind::PathNotFound => std::io::ErrorKind::NotFound.into(),
    notify::ErrorKind::MaxFilesWatch => std::io::Error::from_raw_os_error(libc::ENOSPC),
    _ => std::io::Error::other(error.to_string()),
  };
  let mut watcher = notify::recommended_watcher(told).map_err(failed)?;
  let mode = if recursive {
    notify::RecursiveMode::Recursive
  } else {
    notify::RecursiveMode::NonRecursive
  };
  watcher.watch(&real, mode).map_err(failed)?;
  Ok(watcher)
}

type Heard<'js> = Rc<dyn Fn(News) -> Result<()> + 'js>;

/// Begin to watch for `watcher`.
fn begin<'js>(ctx: &Ctx<'js>, watcher: &Value<'js>, asked: &Asked<'js>, heard: Heard<'js>) -> Result<()> {
  let (tell, told) = unbounded_channel();
  let (send, news) = unbounded_channel();
  let system = match watch_system(&asked.path, asked.recursive, send) {
    Ok(system) => system,
    Err(error) if asked.forgiving && crate::fs::ops::is_missing(&error) => return Ok(()),
    Err(error) => {
      let error = Failure::on(error, "watch", &asked.path).throw(ctx);
      let error = crate::utils::native::caught(ctx, error)?;
      if let Some(object) = error.as_object() {
        object.set("filename", answer_name(ctx, asked.path.as_os_str(), None)?)?;
      }
      return Err(ctx.throw(error));
    },
  };
  let watching = Rc::new(Watching {
    tell,
    over: Cell::new(false),
    _system: RefCell::new(Some(system)),
  });
  watchers(ctx).all.borrow_mut().push((watcher.clone(), watching));
  run(ctx, told, news, asked.persistent, heard);
  Ok(())
}

const CLOSE: Native = |call| {
  if stop(call.ctx(), &call.this()) {
    emit_later(call.ctx(), &call.this(), "close")?;
  }
  call.undefined()
};

pub(in crate::fs) const WATCH: Native = |call| {
  let ctx = call.ctx();
  let (file, options) = (call.arg(0), call.arg(1));
  let listener = if options.is_function() {
    options.clone()
  } else {
    call.arg(2)
  };
  crate::fs::args::options(ctx, &options)?;
  let asked = asked(ctx, &file, &options)?;
  let watcher = instance(
    ctx,
    "FSWatcher",
    &[("close", 0, CLOSE), ("start", 0, |call| call.undefined())],
  )?;
  let (whose, encoding, ignored) = (watcher.clone(), asked.encoding.clone(), Rc::clone(&asked.ignored));
  let heard = move |news: News| -> Result<()> {
    let ctx = whose.ctx();
    let object: Object<'_> = whose.get()?;
    let emit: Value<'_> = object.get("emit")?;
    let args = match news {
      News::Change { renamed, name } => {
        if is_ignored(ctx, &ignored, &name)? {
          return Ok(());
        }
        let kind = if renamed { "rename" } else { "change" };
        let name = answer_name(ctx, name.as_os_str(), encoding.as_ref())?;
        vec!["change".into_js(ctx)?, kind.into_js(ctx)?, name]
      },
      News::Failed(message) => {
        stop(ctx, &whose);
        let error = crate::node::make_error(ctx, "Error", None, &message)?;
        vec!["error".into_js(ctx)?, error]
      },
    };
    apply(&emit, &whose, &args)?;
    Ok(())
  };
  begin(ctx, &watcher, &asked, Rc::new(heard))?;
  let object: Object<'_> = watcher.get()?;
  if !is_absent(&listener) {
    let on: Function<'_> = object.get("on")?;
    on.call::<_, Value<'_>>((rquickjs::function::This(object.clone()), "change", listener))?;
  }
  if let Some(signal) = &asked.signal {
    let close = native(ctx, "", 0, std::slice::from_ref(&watcher), |call| {
      let object: Object<'_> = call.held_as(0)?;
      apply(&object.get("close")?, object.as_value(), &[])
    })?;
    if check::is_aborted(Some(signal))? {
      crate::uncaught::queue(ctx, &close, &[])?;
    } else {
      follow_abort(signal, close.as_value(), true)?;
      let held = [signal.clone().into_value(), close.into_value()];
      let forget = native(ctx, "", 0, &held, |call| {
        follow_abort(&call.held_as(0)?, &call.held(1), false)?;
        call.undefined()
      })?;
      let once: Function<'_> = object.get("once")?;
      once.call::<_, Value<'_>>((rquickjs::function::This(object), "close", forget))?;
    }
  }
  Ok(watcher)
};

/// The form that is iterated over. Nothing is watched before it is first asked.
pub(in crate::fs) const WATCH_PROMISE: Native = |call| {
  let ctx = call.ctx().clone();
  let (file, given) = (call.arg(0), call.arg(1));
  crate::utils::routine::generator(call.ctx(), move |to| async move {
    let options = check::options(&ctx, &given, "options")?;
    let asked = asked(&ctx, &file, &given)?;
    let (mut most, mut refuses) = (2048, false);
    if let Some(options) = &options {
      let given: Value<'_> = options.get("maxQueue")?;
      if !given.is_undefined() {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and not negative.
        let given = check::integer(&ctx, &given, "options.maxQueue", 0.0)? as usize;
        most = given;
      }
      let given: Value<'_> = options.get("overflow")?;
      if !given.is_undefined() {
        refuses = match given.get::<String>().as_deref() {
          Ok("error") => true,
          Ok("ignore") => false,
          _ => {
            let reason = "must be one of: 'ignore', 'error'";
            return Err(check::invalid_value(
              &ctx,
              "TypeError",
              "options.overflow",
              &given,
              reason,
            ));
          },
        };
      }
    }
    crate::fs::data::refuse_aborted(&ctx, asked.signal.as_ref())?;
    let queue: Rc<RefCell<VecDeque<News>>> = Rc::default();
    let bell = crate::utils::routine::Bell::default();
    let overflowed = Rc::new(Cell::new(false));
    let watcher = instance(&ctx, "FSWatcher", &[("close", 0, CLOSE)])?;
    let heard = {
      let (own, queue, bell, overflowed) = (ctx.clone(), Rc::clone(&queue), bell.clone(), Rc::clone(&overflowed));
      let ignored = Rc::clone(&asked.ignored);
      move |news: News| -> Result<()> {
        if let News::Change { name, .. } = &news
          && is_ignored(&own, &ignored, name)?
        {
          return Ok(());
        }
        if queue.borrow().len() < most {
          queue.borrow_mut().push_back(news);
        } else if refuses {
          overflowed.set(true);
        }
        bell.ring(&own)
      }
    };
    begin(&ctx, &watcher, &asked, Rc::new(heard))?;
    let woken = {
      let own = ctx.clone();
      let bell = bell.clone();
      // Rust that a signal calls: it holds no value of a script's.
      Function::new(ctx.clone(), move || bell.ring(&own))?
    };
    if let Some(signal) = &asked.signal {
      follow_abort(signal, woken.as_value(), true)?;
    }
    let ended = loop {
      if check::is_aborted(asked.signal.as_ref())? {
        break Err(ctx.throw(check::abort_error(&ctx, asked.signal.as_ref())?));
      }
      if overflowed.get() {
        let message = format!("fs.watch() queued more than {most} events");
        break Err(coded(&ctx, "Error", "ERR_FS_WATCH_QUEUE_OVERFLOW", &message));
      }
      let next = queue.borrow_mut().pop_front();
      match next {
        Some(News::Change { renamed, name }) => {
          let event = Object::new_proto(ctx.clone(), None)?;
          event.set("eventType", if renamed { "rename" } else { "change" })?;
          event.set(
            "filename",
            answer_name(&ctx, name.as_os_str(), asked.encoding.as_ref())?,
          )?;
          if to.give(&ctx, event.into_value()).await.is_err() {
            break Ok(());
          }
        },
        Some(News::Failed(message)) => break Err(coded(&ctx, "Error", "UNKNOWN", &message)),
        None => bell.wait(&ctx).await,
      }
    };
    stop(&ctx, &watcher);
    if let Some(signal) = &asked.signal {
      follow_abort(signal, woken.as_value(), false)?;
    }
    ended
  })
};
