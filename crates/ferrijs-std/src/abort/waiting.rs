//! An `AbortSignal` as Rust waits with it.

use rquickjs::function::{Opt, This};
use rquickjs::{Class, Ctx, FromJs, IntoJs, Result, Value};

use super::AbortSignal;
use crate::exceptions::{DOMException, DOMExceptionName};
use crate::node::check;

/// The signal a script passed to say when it no longer wants an answer, or none.
#[derive(Clone, Default)]
pub struct Signal<'js>(Option<Class<'js, AbortSignal<'js>>>);

impl<'js> From<Class<'js, AbortSignal<'js>>> for Signal<'js> {
  fn from(signal: Class<'js, AbortSignal<'js>>) -> Self {
    Self(Some(signal))
  }
}

impl<'js> Signal<'js> {
  /// Of `options.signal`, if the script passed one there.
  ///
  /// # Errors
  ///
  /// A `TypeError` for something that is no signal.
  pub fn of_options(options: &rquickjs::Object<'js>) -> Result<Self> {
    let given: Value<'js> = options.get("signal")?;
    Self::read(options.ctx(), &given, "options.signal")
  }

  fn read(ctx: &Ctx<'js>, given: &Value<'js>, name: &str) -> Result<Self> {
    if given.is_undefined() || given.is_null() {
      return Ok(Self(None));
    }
    match crate::utils::instance::instance(given) {
      Some(signal) => Ok(Self(Some(signal))),
      None => Err(check::invalid_type(ctx, name, "an instance of AbortSignal", given)),
    }
  }

  /// The realm of it, if there is one.
  #[must_use]
  pub fn ctx(&self) -> Option<&Ctx<'js>> {
    self.0.as_ref().map(|signal| signal.ctx())
  }

  /// Whether there is one and it has aborted.
  #[must_use]
  pub fn is_aborted(&self) -> bool {
    self.0.as_ref().is_some_and(|signal| signal.borrow().aborted())
  }

  /// Wait for `future`, or until the signal aborts, which drops it. The error then
  /// is an `AbortError` with the signal's reason for its `cause`.
  ///
  /// # Errors
  ///
  /// That, or what the future fails with.
  pub async fn race<T>(&self, future: impl Future<Output = Result<T>>) -> Result<T> {
    let Some(signal) = &self.0 else {
      return future.await;
    };
    let ctx = signal.ctx().clone();
    let aborted = || match check::abort_error(&ctx, signal.as_object()) {
      Ok(error) => ctx.throw(error),
      Err(error) => error,
    };
    if self.is_aborted() {
      return Err(aborted());
    }
    let mut heard = signal.borrow_mut().subscribe();
    tokio::select! {
      biased;
      done = future => done,
      // It ends without having aborted only with the signal, which is held here.
      Ok(_) = heard.wait_for(|aborted| *aborted) => Err(aborted()),
    }
  }
}

impl<'js> Signal<'js> {
  /// One of the host's own, for it to pass to a script and [`abort`](Self::abort).
  ///
  /// # Errors
  ///
  /// When the engine is out of memory.
  pub fn new(ctx: &Ctx<'js>) -> Result<Self> {
    Ok(Self(Some(Class::instance(ctx.clone(), AbortSignal::new())?)))
  }

  /// Abort it, as `AbortController.abort` does, for a `DOMException` with this name,
  /// such as `AbortError` or `TimeoutError`, and this message.
  ///
  /// # Errors
  ///
  /// When the engine is out of memory.
  pub fn abort(&self, name: DOMExceptionName, message: &str) -> Result<()> {
    let Some(signal) = &self.0 else {
      return Ok(());
    };
    let ctx = signal.ctx();
    let reason = DOMException::new_with_name(ctx, name, message.to_owned())?;
    let reason = Class::instance(ctx.clone(), reason)?;
    signal.borrow_mut().set_reason(Opt(Some(reason.into_value())));
    AbortSignal::send_aborted(This(signal.clone()), ctx.clone())
  }
}

impl<'js> IntoJs<'js> for Signal<'js> {
  fn into_js(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    self.0.into_js(ctx)
  }
}

impl<'js> FromJs<'js> for Signal<'js> {
  fn from_js(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Self> {
    Self::read(ctx, &value, "signal")
  }
}
