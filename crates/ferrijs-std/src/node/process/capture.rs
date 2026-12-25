//! What a script sets to be given every exception that nothing caught, before any
//! listener is.

use std::cell::RefCell;

use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

use crate::node::{check, coded};
use crate::utils::native::{apply, methods};

#[derive(Default)]
struct Captures<'js> {
  only: RefCell<Option<Value<'js>>>,
  /// Asked after it, the last to come first, until one says it took it.
  others: RefCell<Vec<Value<'js>>>,
}

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Captures<'js> {
  type Changed<'to> = Captures<'to>;
}

fn with<'js, T>(ctx: &Ctx<'js>, body: impl FnOnce(&Captures<'js>) -> T) -> T {
  if ctx.userdata::<Captures<'js>>().is_none() {
    crate::utils::userdata::keep(ctx, Captures::default());
  }
  match ctx.userdata::<Captures<'js>>() {
    Some(captures) => body(&captures),
    None => body(&Captures::default()),
  }
}

pub(super) fn install(process: &Object<'_>) -> Result<()> {
  methods(
    process,
    true,
    &[
      ("setUncaughtExceptionCaptureCallback", 1, |call| {
        let (ctx, given) = (call.ctx(), call.arg(0));
        if given.is_null() {
          with(ctx, |captures| captures.only.take());
          return call.undefined();
        }
        if !given.is_function() {
          return Err(check::invalid_type(ctx, "fn", "of type function or null", &given));
        }
        if with(ctx, |captures| captures.only.borrow().is_some()) {
          let message =
            "`process.setupUncaughtExceptionCapture()` was called while a capture callback was already active";
          let code = "ERR_UNCAUGHT_EXCEPTION_CAPTURE_ALREADY_SET";
          return Err(coded(ctx, "Error", code, message));
        }
        with(ctx, |captures| captures.only.replace(Some(given)));
        call.undefined()
      }),
      ("hasUncaughtExceptionCaptureCallback", 0, |call| {
        call.answer(with(call.ctx(), |captures| captures.only.borrow().is_some()))
      }),
      ("addUncaughtExceptionCaptureCallback", 1, |call| {
        let given = call.arg(0);
        check::function(call.ctx(), &given, "fn")?;
        with(call.ctx(), |captures| captures.others.borrow_mut().push(given));
        call.undefined()
      }),
    ],
  )
}

/// Whether a script took an exception that way.
pub(crate) fn is_captured<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<bool> {
  let Some((only, others)) = ctx
    .userdata::<Captures<'js>>()
    .map(|captures| (captures.only.borrow().clone(), captures.others.borrow().clone()))
  else {
    return Ok(false);
  };
  let ask = |callback: &Value<'js>| {
    let this = Value::new_undefined(ctx.clone());
    apply(callback, &this, std::slice::from_ref(value))
  };
  if let Some(only) = only {
    ask(&only)?;
    return Ok(true);
  }
  for other in others.iter().rev() {
    if ask(other)?.as_bool() == Some(true) {
      return Ok(true);
    }
  }
  Ok(false)
}
