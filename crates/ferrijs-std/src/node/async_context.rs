//! `node:async_hooks` (`async_hooks.js`), and the context it carries from a
//! callback's registration to its call.
//!
//! The engine reports nothing when an `await` resumes, so a store does not
//! last past one: it reads as unset there, and never as the store of whatever
//! ran before. Timers and microtasks keep it through [`Frame`], and `.then`
//! through `async_hooks.js`.

use std::cell::RefCell;

use rquickjs::function::Func;
use rquickjs::{Ctx, Function, JsLifetime, Object, Persistent, Result, Value};

use super::bundled::{Bundled, bundled_module};
use crate::web::timers::CallbackPolicy;

static HOOKS: Bundled = Bundled::new("ferrijs:async_hooks", include_str!("async_hooks.js"));

/// The frame in force. Only a realm that loaded the module has one.
struct Current<'js>(RefCell<Value<'js>>);

// SAFETY: the value belongs to the context the userdata is stored on;
// `Changed` only renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Current<'js> {
  type Changed<'to> = Current<'to>;
}

fn swap<'js>(ctx: &Ctx<'js>, frame: Value<'js>) -> Value<'js> {
  match ctx.userdata::<Current<'js>>() {
    Some(current) => current.0.replace(frame),
    None => frame,
  }
}

/// The frame a callback was registered in.
#[derive(Clone)]
pub struct Frame(Persistent<Value<'static>>);

impl CallbackPolicy for Frame {
  #[inline]
  fn capture(ctx: &Ctx<'_>) -> Option<Self> {
    let current = ctx.userdata::<Current<'_>>()?;
    let frame = current.0.borrow();
    (!frame.is_undefined()).then(|| Self(Persistent::save(ctx, frame.clone())))
  }

  fn enter<R>(ctx: &Ctx<'_>, policy: Option<&Self>, f: impl FnOnce() -> R) -> R {
    let Some(frame) = policy.and_then(|frame| frame.0.clone().restore(ctx).ok()) else {
      return f();
    };
    let outer = swap(ctx, frame);
    let answer = f();
    swap(ctx, outer);
    answer
  }
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let _ = ctx.store_userdata(Current(RefCell::new(Value::new_undefined(ctx.clone()))));
  let native = Object::new(ctx.clone())?;
  native.set(
    "get",
    Func::from(|ctx: Ctx<'js>| {
      let current = ctx.userdata::<Current<'js>>().map(|current| current.0.borrow().clone());
      current.unwrap_or_else(|| Value::new_undefined(ctx))
    }),
  )?;
  native.set("set", Func::from(|ctx: Ctx<'js>, frame: Value<'js>| swap(&ctx, frame)))?;
  let load: Function<'js> = HOOKS.evaluate(ctx)?.get()?;
  load.call((native,))
}

bundled_module!(
  /// `import { AsyncLocalStorage } from 'node:async_hooks'`.
  AsyncHooksModule,
  build,
  [
    "AsyncLocalStorage",
    "AsyncResource",
    "asyncWrapProviders",
    "createHook",
    "executionAsyncId",
    "executionAsyncResource",
    "triggerAsyncId"
  ]
);
