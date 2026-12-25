//! The end of a realm.
//!
//! What still waits is let go of while everything it holds is there. Left to the
//! engine, it would go when the realm's own records do, one after another, and
//! whatever then asked for one that is gone would read freed memory. No script runs
//! any more either: a `finally` of its could keep the realm from ending.

use rquickjs::{Ctx, JsLifetime};

struct Ended;

// SAFETY: holds nothing.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Ended {
  type Changed<'to> = Ended;
}

/// Whether the realm is over, so that nothing may be told to its script.
pub(crate) fn is_over(ctx: &Ctx<'_>) -> bool {
  ctx.userdata::<Ended>().is_some()
}

/// Ends the realm when it is dropped, whichever way its loop comes to that.
pub struct Ending<'js>(Ctx<'js>);

impl<'js> Ending<'js> {
  #[must_use]
  pub fn new(ctx: &Ctx<'js>) -> Self {
    Self(ctx.clone())
  }
}

impl Drop for Ending<'_> {
  fn drop(&mut self) {
    let ctx = &self.0;
    crate::utils::userdata::keep(ctx, Ended);
    crate::uncaught::rejections::stop(ctx);
    crate::utils::routine::stop(ctx);
    crate::background::stop(ctx);
  }
}
