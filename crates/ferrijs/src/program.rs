//! A script that is run as a program is: what a `CommonJS` file finds in its scope, and
//! what `process` tells its listeners at the end.

use std::path::Path;

use rquickjs::function::This;
use rquickjs::{Coerced, Ctx, Function, Object, Result};

use crate::error::ScriptError;
use crate::limits::RunOptions;
use crate::runtime::Runtime;

/// Put `module`, `exports`, `__filename` and `__dirname` among the globals for the script
/// `file`, which runs in a scope of its own and may put others in the place of them.
///
/// # Errors
///
/// When there is no `require`, or a global cannot be set.
pub fn name_script(ctx: &Ctx<'_>, file: &Path) -> Result<()> {
  let (name, dir) = (
    file.to_string_lossy(),
    file.parent().map_or_else(Default::default, Path::to_string_lossy),
  );
  let globals = ctx.globals();
  let (module, exports) = (Object::new(ctx.clone())?, Object::new(ctx.clone())?);
  module.set("id", ".")?;
  module.set("path", &*dir)?;
  module.set("filename", &*name)?;
  module.set("loaded", false)?;
  module.set("children", rquickjs::Array::new(ctx.clone())?)?;
  module.set("exports", exports.clone())?;
  let require: Object<'_> = globals.get("require")?;
  require.set("main", module.clone())?;
  module.set("require", require)?;
  globals.set("module", module)?;
  globals.set("exports", exports)?;
  globals.set("__filename", &*name)?;
  globals.set("__dirname", &*dir)
}

impl Runtime {
  /// End a program that ran to its end as Node does: its `beforeExit` listeners are
  /// asked whether there is more to do, and it is done, and its `exit` listeners hear of
  /// the end. The answer is `process.exitCode`.
  ///
  /// Where anybody is there to hear it, [`Builder::on_exit`](crate::runtime::Builder::on_exit)
  /// has its hook called.
  ///
  /// # Errors
  ///
  /// What a listener threw, or what was still to be done.
  pub async fn leave(&self) -> std::result::Result<i32, ScriptError> {
    while self.before_exit().await? {}
    let ended = self.run(
      RunOptions::default(),
      Box::new(|ctx| {
        Box::pin(async move {
          exit(&ctx).map_err(|error| {
            let caught = rquickjs::CaughtError::from_error(&ctx, error);
            ScriptError::from_caught(&ctx, caught, "")
          })
        })
      }),
    );
    ended.await.result
  }

  /// Whether there was more to do, which is done then.
  async fn before_exit(&self) -> std::result::Result<bool, ScriptError> {
    let asked = self
      .run(
        RunOptions::default(),
        Box::new(|ctx| {
          Box::pin(async move {
            tell_before_exit(&ctx).map_err(|error| {
              let caught = rquickjs::CaughtError::from_error(&ctx, error);
              ScriptError::from_caught(&ctx, caught, "")
            })
          })
        }),
      )
      .await;
    if !asked.result? || self.is_idle().await {
      return Ok(false);
    }
    let done = self.run(
      RunOptions::default().until_idle(),
      Box::new(|_| Box::pin(std::future::ready(Ok(())))),
    );
    done.await.result.map(|()| true)
  }
}

/// Whether anybody was there to hear it.
fn tell_before_exit(ctx: &Ctx<'_>) -> Result<bool> {
  let Some(process) = ctx.globals().get::<_, Option<Object<'_>>>("process")? else {
    return Ok(false);
  };
  let count: Function<'_> = process.get("listenerCount")?;
  if count.call::<_, u32>((This(process.clone()), "beforeExit"))? == 0 {
    return Ok(false);
  }
  let code = process.get::<_, Coerced<i32>>("exitCode").map_or(0, |code| code.0);
  let emit: Function<'_> = process.get("emit")?;
  emit.call::<_, ()>((This(process), "beforeExit", code))?;
  Ok(true)
}

fn exit(ctx: &Ctx<'_>) -> Result<i32> {
  let Some(process) = ctx.globals().get::<_, Option<Object<'_>>>("process")? else {
    return Ok(0);
  };
  let has_code = process.get::<_, Coerced<bool>>("exitCode")?.0;
  let count: Function<'_> = process.get("listenerCount")?;
  if has_code || count.call::<_, u32>((This(process.clone()), "exit"))? > 0 {
    let exit: Function<'_> = process.get("exit")?;
    exit.call::<_, ()>((This(process.clone()),))?;
  }
  Ok(process.get::<_, Coerced<i32>>("exitCode").map_or(0, |code| code.0))
}
