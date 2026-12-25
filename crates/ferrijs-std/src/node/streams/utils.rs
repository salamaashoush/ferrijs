//! Node's `internal/streams/utils`: what can be said of a stream from outside,
//! whoever made it. These look at properties, not at our own state, since old
//! copies of the `readable-stream` package have a state of their own.

use rquickjs::{Object, Result};

use super::state::MARKS;
use super::{K, finished, with};
use crate::node::check;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, methods, native_raw};
use crate::utils::raw::{Id, Own, Ref};

/// A few looks at an object that may be none.
#[derive(Clone, Copy)]
pub(super) struct Look<'x, 'a>(pub Ref<'x, 'a>);

impl<'a> Look<'_, 'a> {
  pub fn get(self, name: Id) -> Result<Own<'a>> {
    if self.0.is_nullish() {
      return Ok(self.0.engine().undefined());
    }
    self.0.get(name)
  }

  pub fn can(self, name: Id) -> Result<bool> {
    Ok(self.get(name)?.by_ref().is_function())
  }

  pub fn is(self, name: Id) -> Result<bool> {
    Ok(self.get(name)?.by_ref().is_true())
  }

  /// The value where it is a boolean.
  pub fn flag(self, name: Id) -> Result<Option<bool>> {
    let value = self.get(name)?;
    Ok(value.by_ref().is_bool().then(|| value.by_ref().is_true()))
  }
}

pub(super) fn look<'x, 'a>(k: K<'a, '_>, value: Ref<'x, '_>) -> Look<'x, 'a> {
  Look(k.here(value))
}

pub(super) fn is_readable_node(k: K<'_, '_>, stream: Ref<'_, '_>, strict: bool) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  if !of.can(n.pipe.id())? || !of.can(n.on.id())? || (strict && !(of.can(n.pause.id())? && of.can(n.resume.id())?)) {
    return Ok(false);
  }
  // A writable has a `pipe` too, which only says that it cannot.
  let (w, r) = (of.get(n.w.id())?, of.get(n.r.id())?);
  if !w.by_ref().is_true() {
    return Ok(true);
  }
  Ok(r.by_ref().is_true() && Look(r.by_ref()).flag(n.readable.id())? != Some(false))
}

pub(super) fn is_writable_node(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  if !of.can(n.write.id())? || !of.can(n.on.id())? {
    return Ok(false);
  }
  let (w, r) = (of.get(n.w.id())?, of.get(n.r.id())?);
  Ok(!r.by_ref().is_true() || Look(w.by_ref()).flag(n.writable.id())? != Some(false))
}

pub(super) fn is_duplex_node(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  Ok(of.can(n.pipe.id())? && of.is(n.r.id())? && of.can(n.on.id())? && of.can(n.write.id())?)
}

pub(super) fn is_node(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  if !stream.is_true() {
    return Ok(false);
  }
  Ok(of.is(n.r.id())? || of.is(n.w.id())? || (of.can(n.on.id())? && (of.can(n.write.id())? || of.can(n.pipe.id())?)))
}

pub(super) fn is_readable_web(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  Ok(
    stream.is_object()
      && of.can(n.pipe_through.id())?
      && of.can(n.get_reader.id())?
      && of.can(n.cancel.id())?
      && !is_node(k, stream)?,
  )
}

pub(super) fn is_writable_web(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  Ok(stream.is_object() && of.can(n.get_writer.id())? && of.can(n.abort.id())? && !is_node(k, stream)?)
}

pub(super) fn is_transform_web(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  Ok(
    stream.is_object()
      && of.get(n.readable.id())?.by_ref().is_object()
      && of.get(n.writable.id())?.by_ref().is_object()
      && !is_node(k, stream)?,
  )
}

pub(super) fn is_web(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  Ok(is_readable_web(k, stream)? || is_writable_web(k, stream)? || is_transform_web(k, stream)?)
}

pub(super) fn is_iterable(k: K<'_, '_>, value: Ref<'_, '_>, only_async: bool) -> Result<bool> {
  let (of, symbols) = (look(k, value), &k.s.symbols);
  Ok(of.can(symbols.async_iterator.id())? || (!only_async && of.can(symbols.iterator.id())?))
}

/// `None` in these is what Node answers with `null`: it cannot be said.
pub(super) fn is_destroyed(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<Option<bool>> {
  if !is_node(k, stream)? {
    return Ok(None);
  }
  let (n, of) = (&k.s.n, look(k, stream));
  let mut state = of.get(n.w.id())?;
  if !state.by_ref().is_true() {
    state = of.get(n.r.id())?;
  }
  Ok(Some(
    of.is(n.destroyed.id())?
      || of.is(k.s.symbols.destroyed.id())?
      || (state.by_ref().is_true() && Look(state.by_ref()).is(n.destroyed.id())?),
  ))
}

fn is_writable_ended(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<Option<bool>> {
  if !is_writable_node(k, stream)? {
    return Ok(None);
  }
  let (n, of) = (&k.s.n, look(k, stream));
  if of.flag(n.writable_ended.id())? == Some(true) {
    return Ok(Some(true));
  }
  let state = of.get(n.w.id())?;
  let state = Look(state.by_ref());
  if state.is(n.errored.id())? {
    return Ok(Some(false));
  }
  state.flag(n.ended.id())
}

/// `loosely` takes one that has ended with nothing left for finished.
pub(super) fn is_writable_finished(k: K<'_, '_>, stream: Ref<'_, '_>, loosely: bool) -> Result<Option<bool>> {
  if !is_writable_node(k, stream)? {
    return Ok(None);
  }
  let (n, of) = (&k.s.n, look(k, stream));
  if of.flag(n.writable_finished.id())? == Some(true) {
    return Ok(Some(true));
  }
  let state = of.get(n.w.id())?;
  over(k, Look(state.by_ref()), n.finished.id(), loosely)
}

pub(super) fn is_readable_finished(k: K<'_, '_>, stream: Ref<'_, '_>, loosely: bool) -> Result<Option<bool>> {
  if !is_readable_node(k, stream, false)? {
    return Ok(None);
  }
  let (n, of) = (&k.s.n, look(k, stream));
  let state = of.get(n.r.id())?;
  over(k, Look(state.by_ref()), n.end_emitted.id(), loosely)
}

fn over(k: K<'_, '_>, state: Look<'_, '_>, name: Id, loosely: bool) -> Result<Option<bool>> {
  let n = &k.s.n;
  if state.is(n.errored.id())? {
    return Ok(Some(false));
  }
  let Some(over) = state.flag(name)? else {
    return Ok(None);
  };
  Ok(Some(
    over
      || (loosely
        && state.flag(n.ended.id())? == Some(true)
        && state.get(n.length.id())?.by_ref().as_number() == Some(0.0)),
  ))
}

pub(super) fn is_readable(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<Option<bool>> {
  let (n, of) = (&k.s.n, look(k, stream));
  let told = of.get(k.s.symbols.readable.id())?;
  if stream.is_true() && !told.by_ref().is_nullish() {
    return Ok(Some(told.by_ref().is_true()));
  }
  let Some(readable) = of.flag(n.readable.id())? else {
    return Ok(None);
  };
  if is_destroyed(k, stream)? == Some(true) {
    return Ok(Some(false));
  }
  Ok(Some(
    readable && is_readable_node(k, stream, false)? && is_readable_finished(k, stream, false)? != Some(true),
  ))
}

pub(super) fn is_writable(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<Option<bool>> {
  let (n, of) = (&k.s.n, look(k, stream));
  let told = of.get(k.s.symbols.writable.id())?;
  if stream.is_true() && !told.by_ref().is_nullish() {
    return Ok(Some(told.by_ref().is_true()));
  }
  let Some(writable) = of.flag(n.writable.id())? else {
    return Ok(None);
  };
  if is_destroyed(k, stream)? == Some(true) {
    return Ok(Some(false));
  }
  Ok(Some(
    writable && is_writable_node(k, stream)? && is_writable_ended(k, stream)? != Some(true),
  ))
}

/// Whether it is over, of the sides that are asked about.
pub(super) fn is_finished(k: K<'_, '_>, stream: Ref<'_, '_>, readable: bool, writable: bool) -> Result<Option<bool>> {
  if !is_node(k, stream)? {
    return Ok(None);
  }
  if is_destroyed(k, stream)? == Some(true) {
    return Ok(Some(true));
  }
  let open = (readable && is_readable(k, stream)? == Some(true)) || (writable && is_writable(k, stream)? == Some(true));
  Ok(Some(!open))
}

/// The error a stream has, by either of its sides.
pub(super) fn errored<'a>(k: K<'a, '_>, stream: Ref<'_, '_>) -> Result<Own<'a>> {
  let (n, of) = (&k.s.n, look(k, stream));
  if is_node(k, stream)? {
    for (own, state) in [(&n.writable_errored, &n.w), (&n.readable_errored, &n.r)] {
      let error = of.get(own.id())?;
      if error.by_ref().is_true() {
        return Ok(error);
      }
      let state = of.get(state.id())?;
      let error = Look(state.by_ref()).get(n.errored.id())?;
      if error.by_ref().is_true() {
        return Ok(error);
      }
    }
  }
  Ok(k.engine().null())
}

fn is_outgoing(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let object = stream.to_value(k.ctx);
  let Some(object) = object.as_object() else {
    return Ok(false);
  };
  for name in ["_closed", "_defaultKeepAlive", "_removedConnection", "_removedContLen"] {
    if !object.get::<_, rquickjs::Value<'_>>(name)?.is_bool() {
      return Ok(false);
    }
  }
  Ok(true)
}

fn is_server_response(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let object = stream.to_value(k.ctx);
  let sent = object.as_object().map_or(Ok(false), |object| {
    object
      .read::<rquickjs::Value<'_>>("_sent100")
      .map(|sent| sent.is_bool())
  })?;
  Ok(sent && is_outgoing(k, stream)?)
}

pub(super) fn is_server_request(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let object = stream.to_value(k.ctx);
  let Some(object) = object.as_object() else {
    return Ok(false);
  };
  let is = |name: &str| Ok::<_, rquickjs::Error>(object.get::<_, rquickjs::Value<'_>>(name)?.is_bool());
  if !is("_consuming")? || !is("_dumped")? {
    return Ok(false);
  }
  let request: rquickjs::Value<'_> = object.read("req")?;
  Ok(match request.as_object() {
    Some(request) => request.read::<rquickjs::Value<'_>>("upgradeOrConnect")?.is_undefined(),
    None => true,
  })
}

pub(super) fn is_closed(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<Option<bool>> {
  if !is_node(k, stream)? {
    return Ok(None);
  }
  let (n, of) = (&k.s.n, look(k, stream));
  if let Some(closed) = of.flag(n.closed.id())? {
    return Ok(Some(closed));
  }
  let (w, r) = (of.get(n.w.id())?, of.get(n.r.id())?);
  let (w, r) = (
    Look(w.by_ref()).flag(n.closed.id())?,
    Look(r.by_ref()).flag(n.closed.id())?,
  );
  if w.is_some() || r.is_some() {
    return Ok(Some(w == Some(true) || r == Some(true)));
  }
  if is_outgoing(k, stream)? {
    return of.flag(n.closed_.id());
  }
  Ok(None)
}

pub(super) fn will_emit_close(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  let mut state = of.get(n.w.id())?;
  if !state.by_ref().is_true() {
    state = of.get(n.r.id())?;
  }
  if !state.by_ref().is_true() {
    return is_server_response(k, stream);
  }
  let state = Look(state.by_ref());
  Ok(state.is(n.auto_destroy.id())? && state.is(n.emit_close.id())? && state.flag(n.closed.id())? == Some(false))
}

fn is_disturbed(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  let told = of.get(k.s.symbols.disturbed.id())?;
  if !told.by_ref().is_nullish() {
    return Ok(told.by_ref().is_true());
  }
  // A web stream of this runtime keeps it under a name of its own.
  if is_readable_web(k, stream)? {
    let object = stream.to_value(k.ctx);
    return object
      .as_object()
      .map_or(Ok(false), |object| check::truthy(&object.read("disturbed")?));
  }
  Ok(of.is(n.readable_did_read.id())? || of.is(n.readable_aborted.id())?)
}

fn is_errored(k: K<'_, '_>, stream: Ref<'_, '_>) -> Result<bool> {
  let (n, of) = (&k.s.n, look(k, stream));
  for name in [&k.s.symbols.errored, &n.readable_errored, &n.writable_errored] {
    let told = of.get(name.id())?;
    if !told.by_ref().is_nullish() {
      return Ok(told.by_ref().is_true());
    }
  }
  let (r, w) = (of.get(n.r.id())?, of.get(n.w.id())?);
  for (state, name) in [
    (&r, &n.error_emitted),
    (&w, &n.error_emitted),
    (&r, &n.errored),
    (&w, &n.errored),
  ] {
    let told = Look(state.by_ref()).get(name.id())?;
    if !told.by_ref().is_nullish() {
      return Ok(told.by_ref().is_true());
    }
  }
  Ok(false)
}

/// Destroy the stream when the signal aborts.
pub(super) fn add_abort_signal(k: K<'_, '_>, signal: Ref<'_, '_>, stream: Ref<'_, '_>) -> Result<()> {
  let given = signal.to_value(k.ctx);
  let Some(source) = check::abort_signal(k.ctx, &given, "signal")? else {
    return Err(check::invalid_type(
      k.ctx,
      "signal",
      "an instance of AbortSignal",
      &given,
    ));
  };
  let node = is_node(k, stream)?;
  if !node && !is_web(k, stream)? {
    return Err(check::invalid_type(
      k.ctx,
      "stream",
      "an instance of ReadableStream, WritableStream, or Stream",
      &stream.to_value(k.ctx),
    ));
  }
  let abort = native_raw(k.engine(), c"", 0, &[stream, signal], |call| {
    with!(call, k, {
      let stream = k.here(call.held_ref(0));
      let error = k.abort_error(Some(call.held_ref(1)))?;
      if is_node(k, stream)? {
        stream.invoke(k.s.n.destroy.id(), &[error.by_ref()])?;
      } else {
        super::web::fail(k, stream, error.by_ref())?;
      }
    });
    call.undefined()
  })?;
  if check::is_aborted(Some(&source))? {
    k.call(abort.by_ref(), &[])?;
    return Ok(());
  }
  let abort = abort.into_value(k.ctx);
  crate::events::event_target::follow_abort(&source, &abort, true)?;
  if node {
    let done = native_raw(k.engine(), c"", 0, &[signal, Ref::of(&abort)], |call| {
      crate::events::event_target::follow_abort(&call.held_as(0)?, &call.held(1), false)?;
      call.undefined()
    })?;
    finished::eos(k, stream, None, done.by_ref())?;
  }
  Ok(())
}

fn said<'js>(
  call: &Call<'_, 'js>,
  ask: fn(K<'_, 'js>, Ref<'_, '_>) -> Result<Option<bool>>,
) -> Result<rquickjs::Value<'js>> {
  with!(
    call,
    k,
    match ask(k, call.arg_ref(0))? {
      Some(is) => call.answer(is),
      None => call.answer(rquickjs::Null),
    }
  )
}

const EXPORTS: &[(&str, i32, Native)] = &[
  ("isDestroyed", 1, |call| {
    said(&call, |k, stream| is_destroyed(k, stream))
  }),
  ("isDisturbed", 1, |call| {
    said(&call, |k, stream| is_disturbed(k, stream).map(Some))
  }),
  ("isErrored", 1, |call| {
    said(&call, |k, stream| is_errored(k, stream).map(Some))
  }),
  ("isReadable", 1, |call| said(&call, |k, stream| is_readable(k, stream))),
  ("isWritable", 1, |call| said(&call, |k, stream| is_writable(k, stream))),
  ("addAbortSignal", 2, |call| {
    with!(call, k, add_abort_signal(k, call.arg_ref(0), call.arg_ref(1))?);
    Ok(call.arg(1))
  }),
  ("destroy", 2, |call| {
    with!(call, k, super::destroy::destroyer(k, call.arg_ref(0), call.arg_ref(1))?);
    call.undefined()
  }),
];

pub(super) fn define(exports: &Object<'_>) -> Result<()> {
  methods(exports, true, EXPORTS)?;
  methods(exports, true, MARKS)
}
