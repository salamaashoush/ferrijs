//! `process.on('SIGINT')`, where the process is the script's own.
//!
//! The system's handler is there while a script listens. Once one has been put in
//! place it stays, so for a signal that nobody listens to any more what the system
//! would have done is done here.

#![allow(unsafe_code)] // The calls of the system themselves.

use std::cell::RefCell;

use rquickjs::{Ctx, Function, JsLifetime, Object, Result, Value};
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::node::child_process::signal::number;
use crate::node::net::args::invoke;
use crate::node::render::text_of;
use crate::node::system_error;
use crate::utils::native::native;

/// The signals that this realm waits for.
#[derive(Default)]
struct Watched(RefCell<Vec<i32>>);

// SAFETY: holds no JS value.
unsafe impl JsLifetime<'_> for Watched {
  type Changed<'to> = Watched;
}

pub(super) fn install<'js>(ctx: &Ctx<'js>, process: &Object<'js>) -> Result<()> {
  crate::utils::userdata::keep(ctx, Watched::default());
  let started = native(ctx, "startListeningIfSignal", 1, &[], |call| {
    let kind = call.arg(0);
    if kind.is_string() {
      let name = text_of(&kind)?;
      if let Some(number) = number(&name) {
        watch(call.ctx(), &name, number)?;
      }
    }
    call.undefined()
  })?;
  let on: Function<'js> = process.get("on")?;
  on.call::<_, Value<'js>>((rquickjs::function::This(process.clone()), "newListener", started))?;
  Ok(())
}

fn watch(ctx: &Ctx<'_>, name: &str, number: i32) -> Result<()> {
  let is_new = ctx.userdata::<Watched>().is_some_and(|watched| {
    let mut watched = watched.0.borrow_mut();
    let is_new = !watched.contains(&number);
    if is_new {
      watched.push(number);
    }
    is_new
  });
  if !is_new {
    return Ok(());
  }
  match signal(SignalKind::from_raw(number)) {
    Ok(signal) => {
      crate::background::spawn(ctx, hear(ctx.clone(), signal, name.to_owned(), number));
      Ok(())
    },
    Err(error) => {
      if let Some(watched) = ctx.userdata::<Watched>() {
        watched.0.borrow_mut().retain(|known| *known != number);
      }
      // Of `SIGKILL` and `SIGSTOP` it is not the system that says so.
      let error = match error.raw_os_error() {
        Some(_) => error,
        None => std::io::Error::from_raw_os_error(libc::EINVAL),
      };
      Err(ctx.throw(system_error::call(ctx, &error, "uv_signal_start")?))
    },
  }
}

async fn hear(ctx: Ctx<'_>, mut signal: Signal, name: String, number: i32) {
  while signal.recv().await.is_some() {
    crate::background::turn(&ctx).await;
    if crate::ending::is_over(&ctx) {
      return;
    }
    if let Err(error) = tell(&ctx, &name, number) {
      crate::uncaught::report_error(&ctx, &error);
    }
  }
}

fn tell(ctx: &Ctx<'_>, name: &str, number: i32) -> Result<()> {
  let process = super::process_object(ctx)?;
  let kind = rquickjs::String::from_str(ctx.clone(), name)?.into_value();
  let count = invoke(&process, "listenerCount", std::slice::from_ref(&kind))?;
  if count.as_number() == Some(0.0) {
    as_without(number);
    return Ok(());
  }
  let number = Value::new_int(ctx.clone(), number);
  invoke(&process, "emit", &[kind.clone(), kind, number]).map(drop)
}

/// Do as the system does with a signal that nothing handles.
fn as_without(number: i32) {
  // SAFETY: puts back the handler that was there. Most often there is no after.
  unsafe {
    let mut own: libc::sigaction = std::mem::zeroed();
    let mut plain: libc::sigaction = std::mem::zeroed();
    plain.sa_sigaction = libc::SIG_DFL;
    if libc::sigaction(number, &raw const plain, &raw mut own) == 0 {
      libc::raise(number);
      libc::sigaction(number, &raw const own, std::ptr::null_mut());
    }
  }
}
