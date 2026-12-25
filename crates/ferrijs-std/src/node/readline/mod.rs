//! `node:readline` and `node:readline/promises`, after Node 27's `lib/readline.js`, for
//! input that comes in lines.
//!
//! There is no line editor. A realm cannot put a terminal in raw mode, so the terminal
//! itself lets the user edit the line and shows it, and what needs keys is absent:
//! `terminal` is always `false`, `completer` and `history` are kept but not used, and
//! `emitKeypressEvents` is not there.

mod cursor;
mod interface;

use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

#[derive(JsLifetime)]
struct Loaded<'js> {
  module: Object<'js>,
  promises: Object<'js>,
}

const MEMBERS: &[&str] = &[
  "Interface",
  "clearLine",
  "clearScreenDown",
  "createInterface",
  "cursorTo",
  "moveCursor",
  "promises",
];

const PROMISES_MEMBERS: &[&str] = &["Interface", "Readline", "createInterface"];

fn loaded<'js>(ctx: &Ctx<'js>) -> Result<(Object<'js>, Object<'js>)> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok((loaded.module.clone(), loaded.promises.clone()));
  }
  let (module, promises) = (Object::new(ctx.clone())?, Object::new(ctx.clone())?);
  interface::define(ctx, &module, &promises)?;
  cursor::define(&module, &promises)?;
  module.set("promises", promises.clone())?;
  crate::utils::userdata::keep(
    ctx,
    Loaded {
      module: module.clone(),
      promises: promises.clone(),
    },
  );
  Ok((module, promises))
}

/// `require('readline')`
pub(crate) fn namespace<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  Ok(loaded(ctx)?.0)
}

/// `require('readline/promises')`
pub(crate) fn promises_namespace<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  Ok(loaded(ctx)?.1)
}

fn declare(declarations: &Declarations<'_>, names: &[&str]) -> Result<()> {
  declarations.declare("default")?;
  names.iter().try_for_each(|name| declarations.declare(*name).map(drop))
}

fn export<'js>(exports: &Exports<'js>, from: &Object<'js>, names: &[&str]) -> Result<()> {
  exports.export("default", from.clone())?;
  for name in names {
    exports.export(*name, from.get::<_, Value<'js>>(*name)?)?;
  }
  Ok(())
}

pub struct ReadlineModule;

impl ModuleDef for ReadlineModule {
  fn declare(declarations: &Declarations<'_>) -> Result<()> {
    declare(declarations, MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export(exports, &namespace(ctx)?, MEMBERS)
  }
}

pub struct ReadlinePromisesModule;

impl ModuleDef for ReadlinePromisesModule {
  fn declare(declarations: &Declarations<'_>) -> Result<()> {
    declare(declarations, PROMISES_MEMBERS)
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export(exports, &promises_namespace(ctx)?, PROMISES_MEMBERS)
  }
}
