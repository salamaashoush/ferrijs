// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use std::sync::Arc;

use crate::events::{Event, Listeners, Wanted};
use crate::exceptions::{DOMException, DOMExceptionName};
use crate::utils::mc_oneshot;
use rquickjs::{
  Array, Class, Ctx, Error, Exception, Function, JsLifetime, Result, Undefined, Value,
  atom::PredefinedAtom,
  class::{Trace, Tracer},
  function::OnceFn,
  prelude::{Opt, This},
};

#[derive(Clone)]
#[rquickjs::class]
pub struct AbortSignal<'js> {
  listeners: Listeners<'js>,
  pub aborted: bool,
  reason: Option<Value<'js>>,
  pub sender: mc_oneshot::Sender<Value<'js>>,
  /// Rust-side abort notification holding NO JS values, so host
  /// futures can await abort without attaching a JS listener that captures a
  /// `Persistent<Object>` of the signal (which would form an uncollectable GC cycle).
  native_tx: Option<Arc<tokio::sync::watch::Sender<bool>>>,
}

unsafe impl<'js> JsLifetime<'js> for AbortSignal<'js> {
  type Changed<'to> = AbortSignal<'to>;
}

impl<'js> Trace<'js> for AbortSignal<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    if let Some(reason) = &self.reason {
      tracer.mark(reason);
    }
    self.listeners.trace(tracer);
    self.sender.trace(tracer);
  }
}

impl<'js> AbortSignal<'js> {
  #[must_use]
  pub fn listeners(&self) -> Listeners<'js> {
    self.listeners.clone()
  }

  /// Have `callback` called, once, when it aborts.
  pub fn on_abort(&self, callback: Function<'js>) {
    let once = Wanted {
      once: true,
      always: true,
      ..Wanted::default()
    };
    self.listeners.add("abort", callback.into_value(), once);
  }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> AbortSignal<'js> {
  #[qjs(constructor)]
  #[must_use]
  pub fn new() -> Self {
    let (sender, _) = mc_oneshot::channel::<Value<'js>>();
    Self {
      listeners: Listeners::default(),
      aborted: false,
      reason: None,
      sender,
      native_tx: None,
    }
  }

  /// Subscribe to this signal from Rust (`Send + Sync + 'static`)
  /// without retaining any JS value or creating a GC cycle. The receiver
  /// transitions `false -> true` when the signal aborts (or starts `true` if
  /// already aborted).
  #[qjs(skip)]
  pub fn subscribe(&mut self) -> tokio::sync::watch::Receiver<bool> {
    if let Some(tx) = &self.native_tx {
      return tx.subscribe();
    }
    let (tx, rx) = tokio::sync::watch::channel(self.aborted);
    self.native_tx = Some(Arc::new(tx));
    rx
  }

  #[qjs(get, rename = "onabort", enumerable)]
  #[must_use]
  pub fn get_on_abort(&self, ctx: Ctx<'js>) -> Value<'js> {
    self.listeners.handler("abort").unwrap_or_else(|| Value::new_null(ctx))
  }

  #[qjs(set, rename = "onabort")]
  pub fn set_on_abort(&self, listener: Value<'js>) {
    self.listeners.set_handler("abort", listener);
  }

  pub fn throw_if_aborted(&self, ctx: Ctx<'js>) -> Result<()> {
    if self.aborted {
      return Err(ctx.throw(self.reason.clone().unwrap_or_else(|| Undefined.into_value(ctx.clone()))));
    }
    Ok(())
  }

  #[qjs(static)]
  pub fn any(ctx: Ctx<'js>, signals: Array<'js>) -> Result<Class<'js, Self>> {
    let mut new_signal = AbortSignal::new();

    let mut signal_instances = Vec::with_capacity(signals.len());

    for signal in signals.iter() {
      let signal: Value<'_> = signal?;
      let signal: Class<'_, AbortSignal<'_>> =
        Class::from_value(&signal).map_err(|_| Exception::throw_type(&ctx, "Value is not an AbortSignal instance"))?;
      let signal_borrow = signal.borrow();
      if signal_borrow.aborted {
        new_signal.aborted = true;
        new_signal.reason.clone_from(&signal_borrow.reason);
        let new_signal = Class::instance(ctx, new_signal)?;
        return Ok(new_signal);
      }
      drop(signal_borrow);
      signal_instances.push(signal);
    }

    let new_signal_instance = Class::instance(ctx.clone(), new_signal)?;
    for signal in signal_instances {
      let signal_instance_2 = new_signal_instance.clone();
      let held = [signal_instance_2.into_value()];
      let follow = crate::utils::native::native(&ctx, "", 1, &held, |call| {
        let source: This<Class<'_, AbortSignal<'_>>> = This(Class::from_value(&call.this())?);
        let follower: Class<'_, AbortSignal<'_>> = Class::from_value(&call.held(0))?;
        if !follower.borrow().aborted {
          let reason = source.borrow().reason();
          follower.borrow_mut().reason = reason;
          AbortSignal::send_aborted(This(follower), call.ctx().clone())?;
        }
        call.undefined()
      })?;
      signal.borrow().on_abort(follow);
    }

    Ok(new_signal_instance)
  }

  #[qjs(get)]
  #[must_use]
  pub fn aborted(&self) -> bool {
    self.aborted
  }

  #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
  #[must_use]
  pub fn to_string_tag() -> &'static str {
    stringify!(AbortSignal)
  }

  #[qjs(get)]
  #[must_use]
  pub fn reason(&self) -> Option<Value<'js>> {
    self.reason.clone()
  }

  #[qjs(set, rename = "reason")]
  pub fn set_reason(&mut self, reason: Opt<Value<'js>>) {
    match reason.0 {
      Some(new_reason) if !new_reason.is_undefined() => self.reason.replace(new_reason),
      _ => self.reason.take(),
    };
  }

  #[qjs(skip)]
  pub fn send_aborted(this: This<Class<'js, Self>>, ctx: Ctx<'js>) -> Result<()> {
    let mut borrow = this.borrow_mut();
    borrow.aborted = true;
    let reason = get_reason_or_dom_exception(&ctx, borrow.reason.as_ref(), DOMExceptionName::AbortError)?;
    borrow.reason = Some(reason.clone());
    borrow.sender.send(reason);
    if let Some(tx) = &borrow.native_tx {
      let _ = tx.send(true);
    }
    drop(borrow);
    let event = Class::instance(ctx.clone(), Event::trusted("abort"))?;
    let listeners = this.borrow().listeners();
    listeners.dispatch(&ctx, this.0.as_value(), &event)
  }

  #[qjs(static)]
  pub fn abort(ctx: Ctx<'js>, reason: Opt<Value<'js>>) -> Result<Class<'js, Self>> {
    let mut signal = Self::new();
    signal.set_reason(reason);
    let instance = Class::instance(ctx.clone(), signal)?;
    Self::send_aborted(This(instance.clone()), ctx)?;
    Ok(instance)
  }

  #[qjs(static)]
  pub fn timeout(ctx: Ctx<'js>, milliseconds: u64) -> Result<Class<'js, Self>> {
    let timeout_error = get_reason_or_dom_exception(&ctx, None, DOMExceptionName::TimeoutError)?;

    let signal = Self::new();
    let signal_instance = Class::instance(ctx.clone(), signal)?;
    let signal_instance2 = signal_instance.clone();

    let cb = Function::new(
      ctx.clone(),
      OnceFn::from(move |ctx| {
        let mut borrow = signal_instance.borrow_mut();
        borrow.set_reason(Opt(Some(timeout_error)));
        drop(borrow);
        Self::send_aborted(This(signal_instance), ctx)?;
        Ok::<_, Error>(())
      }),
    )?;

    crate::background::spawn(&ctx, async move {
      tokio::time::sleep(std::time::Duration::from_millis(milliseconds)).await;
      if let Err(error) = cb.call::<_, ()>(()) {
        crate::uncaught::report_error(cb.ctx(), &error);
      }
    });

    Ok(signal_instance2)
  }
}

fn get_reason_or_dom_exception<'js>(
  ctx: &Ctx<'js>,
  reason: Option<&Value<'js>>,
  name: DOMExceptionName,
) -> Result<Value<'js>> {
  let reason = if let Some(reason) = reason {
    reason.clone()
  } else {
    let ex = DOMException::new_with_name(ctx, name, String::new())?;
    Class::instance(ctx.clone(), ex)?.into_value()
  };
  Ok(reason)
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use crate::test::test_async_with;

  use super::*;

  #[tokio::test]
  async fn test_abort_signal() {
    test_async_with(|ctx| {
      crate::abort::init(&ctx).unwrap();
      Box::pin(async move {
        let signal = AbortSignal::timeout(ctx, 5).unwrap();

        assert!(!signal.borrow().aborted());

        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(signal.borrow().aborted());
        let reason = signal.borrow().reason().unwrap();
        let reason = Class::<DOMException>::from_value(&reason).unwrap();
        assert_eq!(reason.borrow().name(), "TimeoutError");
      })
    })
    .await;
  }
}
