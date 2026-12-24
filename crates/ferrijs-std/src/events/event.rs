// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use std::rc::Rc;

use rquickjs::atom::PredefinedAtom;
use rquickjs::class::{Trace, Tracer};
use rquickjs::prelude::{Opt, This};
use rquickjs::{Class, Ctx, JsLifetime, Result, Value};

use crate::node::check;
use crate::node::render::text_of;

/// <https://dom.spec.whatwg.org/#interface-event>, for targets that have no
/// parents: an event is only ever at its target.
#[allow(clippy::struct_excessive_bools)] // Each is a flag of the specification.
#[rquickjs::class]
#[derive(JsLifetime)]
pub struct Event<'js> {
  kind: String,
  bubbles: bool,
  cancelable: bool,
  composed: bool,
  trusted: bool,
  stamp: f64,
  target: Option<Value<'js>>,
  prevented: bool,
  stopped: bool,
  pub(super) stopped_now: bool,
  pub(super) dispatching: bool,
  /// Whether the listener running now said it would not prevent anything.
  pub(super) passive: bool,
}

impl<'js> Trace<'js> for Event<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    self.target.trace(tracer);
  }
}

impl<'js> Event<'js> {
  /// One this runtime makes, not a script.
  #[must_use]
  pub fn trusted(kind: &str) -> Self {
    Self {
      kind: kind.to_owned(),
      bubbles: false,
      cancelable: false,
      composed: false,
      trusted: true,
      stamp: crate::web::performance::now_ms(),
      target: None,
      prevented: false,
      stopped: false,
      stopped_now: false,
      dispatching: false,
      passive: false,
    }
  }

  pub(super) fn begin(&mut self, target: Value<'js>) -> Rc<str> {
    self.target = Some(target);
    self.dispatching = true;
    self.kind.as_str().into()
  }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> Event<'js> {
  #[qjs(constructor)]
  fn new(ctx: Ctx<'js>, given: rquickjs::prelude::Rest<Value<'js>>) -> Result<Self> {
    let Some(kind) = given.0.first() else {
      return Err(check::missing(&ctx, &["type"]));
    };
    let mut event = Self::trusted(&text_of(kind)?);
    event.trusted = false;
    if let Some(options) = given.0.get(1).filter(|options| !options.is_null())
      && let Some(options) = check::options(&ctx, options, "options")?
    {
      event.bubbles = check::truthy(&options.get("bubbles")?)?;
      event.cancelable = check::truthy(&options.get("cancelable")?)?;
      event.composed = check::truthy(&options.get("composed")?)?;
    }
    Ok(event)
  }

  #[qjs(get, rename = "type", enumerable)]
  pub(super) fn kind(&self) -> &str {
    &self.kind
  }

  #[qjs(get, enumerable)]
  fn bubbles(&self) -> bool {
    self.bubbles
  }

  #[qjs(get, enumerable)]
  fn cancelable(&self) -> bool {
    self.cancelable
  }

  #[qjs(get, enumerable)]
  fn composed(&self) -> bool {
    self.composed
  }

  #[qjs(get, enumerable)]
  fn is_trusted(&self) -> bool {
    self.trusted
  }

  #[qjs(get, enumerable)]
  fn time_stamp(&self) -> f64 {
    self.stamp
  }

  #[qjs(get, enumerable)]
  pub(super) fn default_prevented(&self) -> bool {
    self.prevented
  }

  #[qjs(get, enumerable)]
  fn target(&self, ctx: Ctx<'js>) -> Value<'js> {
    self.target.clone().unwrap_or_else(|| Value::new_null(ctx))
  }

  #[qjs(get, enumerable)]
  fn src_element(&self, ctx: Ctx<'js>) -> Value<'js> {
    self.target(ctx)
  }

  #[qjs(get, enumerable)]
  fn current_target(&self, ctx: Ctx<'js>) -> Value<'js> {
    if self.dispatching {
      self.target(ctx)
    } else {
      Value::new_null(ctx)
    }
  }

  #[qjs(get, enumerable)]
  fn event_phase(&self) -> u8 {
    if self.dispatching { 2 } else { 0 }
  }

  fn composed_path(&self) -> Vec<Value<'js>> {
    self.target.iter().filter(|_| self.dispatching).cloned().collect()
  }

  fn prevent_default(&mut self) {
    self.prevented |= self.cancelable && !self.passive;
  }

  fn stop_propagation(&mut self) {
    self.stopped = true;
  }

  fn stop_immediate_propagation(&mut self) {
    self.stopped = true;
    self.stopped_now = true;
  }

  #[qjs(get, rename = "returnValue", enumerable)]
  fn return_value(&self) -> bool {
    !self.prevented
  }

  #[qjs(set, rename = "returnValue")]
  fn set_return_value(&mut self, value: Value<'js>) -> Result<()> {
    if !check::truthy(&value)? {
      self.prevent_default();
    }
    Ok(())
  }

  #[qjs(get, rename = "cancelBubble", enumerable)]
  fn cancel_bubble(&self) -> bool {
    self.stopped
  }

  #[qjs(set, rename = "cancelBubble")]
  fn set_cancel_bubble(&mut self, value: Value<'js>) -> Result<()> {
    self.stopped |= check::truthy(&value)?;
    Ok(())
  }

  fn init_event(
    this: This<Class<'js, Self>>,
    ctx: Ctx<'js>,
    kind: Opt<Value<'js>>,
    bubbles: Opt<Value<'js>>,
    cancelable: Opt<Value<'js>>,
  ) -> Result<()> {
    let Some(kind) = kind.0 else {
      return Err(check::missing(&ctx, &["type"]));
    };
    let flag = |given: Opt<Value<'js>>| given.0.map_or(Ok(false), |value| check::truthy(&value));
    let (kind, bubbles, cancelable) = (text_of(&kind)?, flag(bubbles)?, flag(cancelable)?);
    let mut event = this.0.borrow_mut();
    if !event.dispatching {
      event.kind = kind;
      event.bubbles = bubbles;
      event.cancelable = cancelable;
    }
    Ok(())
  }

  #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
  fn to_string_tag() -> &'static str {
    "Event"
  }
}
