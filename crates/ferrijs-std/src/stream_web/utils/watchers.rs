use rquickjs::class::{Trace, Tracer};
use rquickjs::{Function, JsLifetime, Value};

/// Who wants to know when a stream is closed or has failed, without holding a
/// lock on it.
#[derive(Default, JsLifetime)]
pub(crate) struct Watchers<'js>(Vec<Function<'js>>);

impl<'js> Trace<'js> for Watchers<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    for watcher in &self.0 {
      watcher.trace(tracer);
    }
  }
}

impl<'js> Watchers<'js> {
  pub(crate) fn add(&mut self, watcher: Function<'js>) {
    self.0.push(watcher);
  }

  /// Call each once, on a microtask: a stream is borrowed as its state changes.
  pub(crate) fn tell(&mut self, error: Option<&Value<'js>>) {
    for watcher in std::mem::take(&mut self.0) {
      let args: Vec<_> = error.into_iter().cloned().collect();
      if let Err(error) = crate::uncaught::queue(watcher.ctx(), &watcher, &args) {
        crate::uncaught::report_error(watcher.ctx(), &error);
      }
    }
  }
}
