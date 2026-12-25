//! Keeping a value of ours in a realm.

use std::any::Any;

use rquickjs::{Ctx, JsLifetime};

/// Store `value` in the realm, by its type.
///
/// The engine refuses it while anyone holds what [`Ctx::userdata`] answered. What is
/// lost then is made anew each time, which is slow, or is something a script was told
/// is there. So nobody may hold that over a call into script.
///
/// # Panics
///
/// In a debug build, when it was refused.
#[track_caller]
pub fn keep<'js, U>(ctx: &Ctx<'js>, value: U)
where
  U: JsLifetime<'js>,
  U::Changed<'static>: Any,
{
  let is_kept = ctx.store_userdata(value).is_ok();
  debug_assert!(
    is_kept,
    "{} is stored while the store is in use",
    std::any::type_name::<U>()
  );
}
