//! What a function of `fs` does, apart from how it is called.
//!
//! Node has each in three forms. Here one [`Op`] checks its arguments and the
//! permissions and answers with the [`Work`]: a part that can run on any thread,
//! and what makes a value of the outcome. The forms differ in where the first part
//! runs and who is told, so they cannot differ in anything else.

use std::io;
use std::path::{Path, PathBuf};

use rquickjs::{Ctx, Function, IntoJs as _, Result, Value};

use super::args::Given;
use crate::node::{async_context, check, coded, system_error};
use crate::utils::native::{Call, caught};

/// Why something failed.
pub(super) enum Failure {
  Io {
    error: io::Error,
    syscall: &'static str,
    path: Option<PathBuf>,
    dest: Option<PathBuf>,
  },
  Coded {
    kind: &'static str,
    code: &'static str,
    message: String,
    /// The call it stands for and the path, as a system's error has them.
    of: Option<(&'static str, PathBuf)>,
  },
  Denied(ferrijs_permissions::Denied),
}

impl Failure {
  /// Of a call that names no path.
  pub fn call(error: io::Error, syscall: &'static str) -> Self {
    Self::Io {
      error,
      syscall,
      path: None,
      dest: None,
    }
  }

  pub fn on(error: io::Error, syscall: &'static str, path: &Path) -> Self {
    Self::Io {
      error,
      syscall,
      path: Some(path.to_owned()),
      dest: None,
    }
  }

  /// Something Node will not do, in an error like the system's.
  pub fn refused(code: &'static str, message: String, syscall: &'static str, path: &Path) -> Self {
    Self::Coded {
      kind: "Error",
      code,
      message,
      of: Some((syscall, path.to_owned())),
    }
  }

  pub fn between(error: io::Error, syscall: &'static str, path: &Path, dest: &Path) -> Self {
    Self::Io {
      error,
      syscall,
      path: Some(path.to_owned()),
      dest: Some(dest.to_owned()),
    }
  }

  pub fn throw(&self, ctx: &Ctx<'_>) -> rquickjs::Error {
    let shown = |path: &Path| path.to_string_lossy().into_owned();
    match self {
      Self::Io {
        error,
        syscall,
        path: Some(path),
        dest: Some(dest),
      } => system_error::throw_between(ctx, error, syscall, &shown(path), &shown(dest)),
      Self::Io {
        error,
        syscall,
        path: Some(path),
        ..
      } => system_error::throw(ctx, error, syscall, &shown(path)),
      Self::Io { error, syscall, .. } => system_error::throw_call(ctx, error, syscall),
      Self::Coded {
        kind,
        code,
        message,
        of,
      } => {
        let thrown = coded(ctx, kind, code, message);
        let Some((syscall, path)) = of else {
          return thrown;
        };
        let described = caught(ctx, thrown).and_then(|error| {
          if let Some(object) = error.as_object() {
            object.set("name", "SystemError")?;
            object.set("syscall", *syscall)?;
            object.set("path", shown(path))?;
          }
          Ok(error)
        });
        match described {
          Ok(error) => ctx.throw(error),
          Err(error) => error,
        }
      },
      Self::Denied(denied) => crate::permissions::throw_denied(ctx, denied),
    }
  }
}

pub(super) type Outcome<T> = std::result::Result<T, Failure>;

type Finish<'js, T> = Box<dyn FnOnce(&Ctx<'js>, T) -> Result<Vec<Value<'js>>> + 'js>;

/// A [`Work`] of any outcome.
pub(super) trait Doing<'js> {
  /// Do it here.
  fn now(self: Box<Self>, ctx: &Ctx<'js>) -> Result<Vec<Value<'js>>>;

  /// Do it on a thread that may wait.
  fn elsewhere(
    self: Box<Self>,
    ctx: Ctx<'js>,
  ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<Value<'js>>>> + 'js>>;
}

struct Doable<'js, T> {
  run: Box<dyn FnOnce() -> Outcome<T> + Send>,
  finish: Finish<'js, T>,
}

impl<'js, T: Send + 'static> Doing<'js> for Doable<'js, T> {
  fn now(self: Box<Self>, ctx: &Ctx<'js>) -> Result<Vec<Value<'js>>> {
    let done = (self.run)().map_err(|failure| failure.throw(ctx))?;
    (self.finish)(ctx, done)
  }

  fn elsewhere(
    self: Box<Self>,
    ctx: Ctx<'js>,
  ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<Value<'js>>>> + 'js>> {
    let Self { run, finish } = *self;
    let running = tokio::task::spawn_blocking(run);
    Box::pin(async move {
      let done = running.await;
      crate::background::turn(&ctx).await;
      let done = done
        .map_err(|error| rquickjs::Exception::throw_internal(&ctx, &error.to_string()))?
        .map_err(|failure| failure.throw(&ctx))?;
      finish(&ctx, done)
    })
  }
}

pub(super) type Work<'js> = Box<dyn Doing<'js> + 'js>;

/// Work whose outcome `finish` makes the callback's values of, after its error.
pub(super) fn values<'js, T: Send + 'static>(
  run: impl FnOnce() -> Outcome<T> + Send + 'static,
  finish: impl FnOnce(&Ctx<'js>, T) -> Result<Vec<Value<'js>>> + 'js,
) -> Work<'js> {
  Box::new(Doable {
    run: Box::new(run),
    finish: Box::new(finish),
  })
}

/// Work with one value for an answer.
pub(super) fn value<'js, T: Send + 'static>(
  run: impl FnOnce() -> Outcome<T> + Send + 'static,
  finish: impl FnOnce(&Ctx<'js>, T) -> Result<Value<'js>> + 'js,
) -> Work<'js> {
  values(run, |ctx, done| finish(ctx, done).map(|value| vec![value]))
}

/// Work that answers with nothing.
pub(super) fn plain<'js>(run: impl FnOnce() -> Outcome<()> + Send + 'static) -> Work<'js> {
  values(run, |_, ()| Ok(Vec::new()))
}

/// Work that is done already.
pub(super) fn done(values_: Vec<Value<'_>>) -> Work<'_> {
  struct Done<'js>(Vec<Value<'js>>);
  impl<'js> Doing<'js> for Done<'js> {
    fn now(self: Box<Self>, _: &Ctx<'js>) -> Result<Vec<Value<'js>>> {
      Ok(self.0)
    }

    fn elsewhere(
      self: Box<Self>,
      ctx: Ctx<'js>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<Value<'js>>>> + 'js>> {
      Box::pin(async move {
        crate::background::turn(&ctx).await;
        Ok(self.0)
      })
    }
  }
  Box::new(Done(values_))
}

/// Checks what it is given and says what is to be done.
pub(super) type Op = for<'js> fn(&Given<'js>) -> Result<Work<'js>>;

fn first<'js>(ctx: &Ctx<'js>, values: Vec<Value<'js>>) -> Value<'js> {
  values
    .into_iter()
    .next()
    .unwrap_or_else(|| Value::new_undefined(ctx.clone()))
}

/// The form that ends in `Sync`.
pub(super) fn sync<'js>(call: &Call<'_, 'js>, op: Op) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let work = op(&Given::new(ctx, call.args(0)))?;
  Ok(first(ctx, work.now(ctx)?))
}

/// The form of `fs/promises`.
pub(super) fn promise<'js>(ctx: &Ctx<'js>, args: Vec<Value<'js>>, op: Op) -> Result<Value<'js>> {
  let work = op(&Given::new(ctx, args));
  promised(ctx, work)
}

/// A promise for some work, or for what kept it from being done.
pub(super) fn promised<'js>(ctx: &Ctx<'js>, work: Result<Work<'js>>) -> Result<Value<'js>> {
  promised_as(ctx, work, |ctx, values| Ok(first(ctx, values)))
}

pub(super) fn promised_as<'js>(
  ctx: &Ctx<'js>,
  work: Result<Work<'js>>,
  answer: impl FnOnce(&Ctx<'js>, Vec<Value<'js>>) -> Result<Value<'js>> + 'js,
) -> Result<Value<'js>> {
  let (promise, keep, fail) = rquickjs::Promise::new(ctx)?;
  match work {
    Err(error) => fail.call::<_, ()>((caught(ctx, error)?,))?,
    Ok(work) => {
      let running = work.elsewhere(ctx.clone());
      let ctx = ctx.clone();
      ctx.clone().spawn(async move {
        let done = running.await.and_then(|values| answer(&ctx, values));
        let told = match done {
          Ok(value) => keep.call::<_, ()>((value,)),
          Err(error) => caught(&ctx, error).and_then(|error| fail.call::<_, ()>((error,))),
        };
        if let Err(error) = told {
          crate::uncaught::report_error(&ctx, &error);
        }
      });
    },
  }
  Ok(promise.into_value())
}

/// The form with a callback, the last of the arguments.
pub(super) fn callback<'js>(call: &Call<'_, 'js>, op: Op, checks_first: bool) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let mut args = call.args(0);
  if !checks_first && !args.last().is_some_and(Value::is_function) {
    // What is wrong with the rest is told first, as it is mostly checked first.
    op(&Given::new(ctx, args.clone()))?;
  }
  let callback = take_callback(ctx, &mut args)?;
  match op(&Given::new(ctx, args)) {
    Ok(work) => tell_when_done(ctx, work, callback),
    // What a script got wrong is thrown at it. What it may not do is an answer.
    Err(error) => {
      let error = caught(ctx, error)?;
      let code: Option<Value<'js>> = error.as_object().and_then(|error| error.get("code").ok());
      let denied = code
        .and_then(|code| code.get::<String>().ok())
        .is_some_and(|code| code == "ERR_ACCESS_DENIED");
      if !denied {
        return Err(ctx.throw(error));
      }
      crate::uncaught::queue(ctx, &callback, &[error])?;
    },
  }
  call.undefined()
}

pub(super) fn take_callback<'js>(ctx: &Ctx<'js>, args: &mut Vec<Value<'js>>) -> Result<Function<'js>> {
  let last = args.pop().unwrap_or_else(|| Value::new_undefined(ctx.clone()));
  check::function(ctx, &last, "cb")?;
  last.get()
}

/// Call `callback` with `null` and the outcome, or with the error.
pub(super) fn tell_when_done<'js>(ctx: &Ctx<'js>, work: Work<'js>, callback: Function<'js>) {
  let running = work.elsewhere(ctx.clone());
  let frame = async_context::frame(ctx);
  let ctx = ctx.clone();
  ctx.clone().spawn(async move {
    let args = match running.await {
      Ok(mut values) => {
        values.insert(0, Value::new_null(ctx.clone()));
        Ok(values)
      },
      Err(error) => caught(&ctx, error).map(|error| vec![error]),
    };
    let nothing = Value::new_undefined(ctx.clone());
    let told = args.and_then(|args| {
      async_context::within(&ctx, frame, || {
        crate::utils::native::apply(callback.as_value(), &nothing, &args)
      })
    });
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
}

pub(super) fn number<'js>(ctx: &Ctx<'js>, number: usize) -> Result<Value<'js>> {
  #[allow(clippy::cast_precision_loss)] // No file is that large.
  (number as f64).into_js(ctx)
}
