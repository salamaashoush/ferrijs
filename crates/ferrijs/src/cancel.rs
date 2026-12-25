//! Asking a run to stop, before it is made to.

use std::fmt;

use ferrijs_std::abort::Signal;
use ferrijs_std::exceptions::DOMExceptionName;
use rquickjs::Ctx;
use tokio::sync::watch;

/// Why a run is asked to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
  /// The host called [`Cancel::cancel`].
  Cancelled,
  /// Its time was up.
  Expired,
}

/// Stops a run from any thread. Give it to the run with
/// [`RunOptions::cancel`](crate::RunOptions::cancel), and pass the script
/// [its signal](Self::signal), which also aborts when the run's time is up. What the
/// script then does within the [grace](crate::RunOptions::grace) is its own affair.
///
/// ```
/// # use std::time::Duration;
/// use ferrijs::{Cancel, Ended, RunOptions, Runtime, js::Function, value::settle};
///
/// # #[tokio::main]
/// # async fn main() {
/// let realm = Runtime::builder().build().await.expect("a realm");
/// let cancel = Cancel::new();
/// let options = RunOptions {
///   timeout: Some(Duration::from_millis(20)),
///   grace: Some(Duration::from_secs(1)),
///   cancel: Some(cancel.clone()),
///   ..RunOptions::default()
/// };
/// let run = realm.run(options, Box::new(move |ctx| Box::pin(async move {
///   use ferrijs::JsResultExt as _;
///   let wait: Function<'_> = ctx
///     .eval("(signal) => new Promise((resolve) => signal.addEventListener('abort', resolve))")
///     .or_script_error(&ctx)?;
///   let signal = cancel.signal(&ctx).or_script_error(&ctx)?;
///   let waiting = wait.call((signal,)).or_script_error(&ctx)?;
///   settle(&ctx, waiting).await.map(|_| ())
/// }))).await;
/// assert_eq!(run.ended, Ended::Stopped);
/// assert!(!realm.poisoned());
/// # }
/// ```
#[derive(Clone)]
pub struct Cancel(watch::Sender<Option<Asked>>);

impl Default for Cancel {
  fn default() -> Self {
    Self(watch::Sender::new(None))
  }
}

impl fmt::Debug for Cancel {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_tuple("Cancel").field(&*self.0.borrow()).finish()
  }
}

impl Cancel {
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// Ask the run to stop. Once is enough, also before it began.
  pub fn cancel(&self) {
    self.ask(Asked::Cancelled);
  }

  /// Whether the run was asked to stop, by the host or by its deadline.
  #[must_use]
  pub fn is_asked(&self) -> bool {
    self.why().is_some()
  }

  pub(crate) fn why(&self) -> Option<Asked> {
    *self.0.borrow()
  }

  pub(crate) fn ask(&self, why: Asked) {
    self.0.send_if_modified(|asked| {
      let is_first = asked.is_none();
      if is_first {
        *asked = Some(why);
      }
      is_first
    });
  }

  /// Wait until the host asks.
  pub(crate) async fn asked(&self) {
    // It never ends without: this holds a sender.
    let _ = self.0.subscribe().wait_for(Option::is_some).await;
  }

  /// An `AbortSignal` for the script, which aborts with a `TimeoutError` or an
  /// `AbortError` when the run is asked to stop.
  ///
  /// # Errors
  ///
  /// When the engine is out of memory.
  pub fn signal<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Signal<'js>> {
    let signal = Signal::new(ctx)?;
    let mut heard = self.0.subscribe();
    let known = *heard.borrow_and_update();
    if let Some(why) = known {
      abort(&signal, why)?;
      return Ok(signal);
    }
    let told = signal.clone();
    // It ends with the last `Cancel` at the latest, and keeps no run waiting.
    ferrijs_std::background::spawn(ctx, async move {
      let Ok(Some(why)) = heard.wait_for(Option::is_some).await.map(|why| *why) else {
        return;
      };
      let ctx = told.ctx().cloned();
      if let (Err(error), Some(ctx)) = (abort(&told, why), ctx) {
        ferrijs_std::uncaught::report_error(&ctx, &error);
      }
    });
    Ok(signal)
  }
}

fn abort(signal: &Signal<'_>, why: Asked) -> rquickjs::Result<()> {
  match why {
    Asked::Cancelled => signal.abort(DOMExceptionName::AbortError, "The run was cancelled"),
    Asked::Expired => signal.abort(DOMExceptionName::TimeoutError, "The run is out of time"),
  }
}
