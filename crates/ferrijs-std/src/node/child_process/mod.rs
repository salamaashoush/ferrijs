//! `node:child_process`, after Node 27's `lib/child_process.js`.
//!
//! What a child has for its standard streams are sockets of
//! [`node:net`](super::net), as in Node, over a pair that is connected within
//! this process.
//!
//! Every start asks the realm's `run` grant for the program it will execute (the
//! shell, when `shell` is set), as Deno's `--allow-run` does. A child runs outside
//! the sandbox with the host's authority; the grant is the whole of the control.

mod child;
mod exec;
pub(crate) mod ipc;
pub(in crate::node) mod signal;
mod spec;
mod stdio;
mod sync;

pub(crate) use stdio::Descriptor;

use std::rc::Rc;

use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

use crate::utils::native::{Native, methods};

pub(crate) const EXPORTS: &[&str] = &[
  "ChildProcess",
  "exec",
  "execFile",
  "execFileSync",
  "execSync",
  "fork",
  "spawn",
  "spawnSync",
];

/// What a realm that loaded the module keeps: the prototype of `ChildProcess`,
/// and what it extends.
struct Loaded<'js> {
  child: Object<'js>,
  emitter: Value<'js>,
}

struct Instance<'js> {
  loaded: Rc<Loaded<'js>>,
  exports: Object<'js>,
}

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Instance<'js> {
  type Changed<'to> = Instance<'to>;
}

fn loaded<'js>(ctx: &Ctx<'js>) -> Result<Rc<Loaded<'js>>> {
  if let Some(instance) = ctx.userdata::<Instance<'js>>() {
    return Ok(Rc::clone(&instance.loaded));
  }
  Err(rquickjs::Exception::throw_internal(
    ctx,
    "node:child_process is not loaded",
  ))
}

const FUNCTIONS: &[(&str, i32, Native)] = &[
  ("execFileSync", 3, sync::exec_file_sync),
  ("execSync", 2, sync::exec_sync),
  ("spawn", 3, |call| {
    child::spawn(call.ctx(), &call.arg(0), &call.arg(1), &call.arg(2)).map(Object::into_value)
  }),
  ("spawnSync", 3, |call| {
    sync::run(call.ctx(), &call.arg(0), &call.arg(1), &call.arg(2)).map(Object::into_value)
  }),
];

/// `require('child_process')`: one instance per realm.
pub(crate) fn namespace<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  if let Some(instance) = ctx.userdata::<Instance<'js>>() {
    return Ok(instance.exports.clone());
  }
  crate::lazy::ensure(ctx, "Buffer")?;
  super::net::namespace(ctx)?;
  let emitter: Object<'js> = crate::modules::events_namespace(ctx)?.get("EventEmitter")?;
  let loaded = Rc::new(Loaded {
    child: Object::new_proto(ctx.clone(), Some(&emitter.get("prototype")?))?,
    emitter: emitter.into_value(),
  });
  let exports = Object::new(ctx.clone())?;
  exports.set("ChildProcess", child::define(ctx, &loaded)?)?;
  exec::define(ctx, &exports)?;
  methods(&exports, true, FUNCTIONS)?;
  crate::utils::userdata::keep(
    ctx,
    Instance {
      loaded,
      exports: exports.clone(),
    },
  );
  Ok(exports)
}

pub struct ChildProcessModule;

impl ModuleDef for ChildProcessModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare("default")?;
    for name in EXPORTS {
      declare.declare(*name)?;
    }
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    let namespace = namespace(ctx)?;
    for name in EXPORTS {
      exports.export(*name, namespace.get::<_, Value<'js>>(*name)?)?;
    }
    exports.export("default", namespace)?;
    Ok(())
  }
}
