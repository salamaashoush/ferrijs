//! `TransformStream`: what is written to one side is read, changed, from the
//! other.

use std::cell::RefCell;
use std::rc::Rc;

use rquickjs::{Result, qjs};

use super::promised::Deferred;
use super::react::{Answer, Settled, Step, later, react};
use super::readable::{self, Algorithm as From};
use super::source::{Outlet, Transformer};
use super::strategy::Strategy;
use super::writable::{self, Algorithm as To, Status as Writing, Writes};
use super::{Defined, Flags, ILLEGAL, P, Stream, W, method};
use crate::node::{async_context, check};
use crate::utils::kept::{Held, Kept, Slot};
use crate::utils::raw::{Own, Ref};

/// The readable side has no room.
const BACKPRESSURE: u32 = 1;
/// The readable side asked, and has not been answered.
const PULLED: u32 = 1 << 1;
/// The writable side waits for room.
const WAITING: u32 = 1 << 2;

/// Who changes the chunks.
#[derive(Clone, Default)]
enum By {
  /// Nobody, any more.
  #[default]
  None,
  Script,
  Native(Rc<dyn Transformer>),
}

#[derive(Default)]
pub(super) struct Transform {
  readable: Slot,
  writable: Slot,
  controller: Slot,
  transformer: Slot,
  transform: Slot,
  flush: Slot,
  cancel: Slot,
  by: RefCell<By>,
  flags: Flags,
  /// The chunk that waits for room, and the asynchronous context it was written
  /// in: whoever makes room is in another.
  chunk: Slot,
  frame: Slot,
  /// What ending the stream, whichever way, answers with.
  finish: Deferred,
  /// The reason it was ended for.
  reason: Slot,
}

impl Held for Transform {
  const NAME: &'static std::ffi::CStr = c"TransformStream";

  fn each(&self, visit: &mut dyn FnMut(qjs::JSValue)) {
    for slot in [
      &self.readable,
      &self.writable,
      &self.controller,
      &self.transformer,
      &self.transform,
      &self.flush,
      &self.cancel,
      &self.chunk,
      &self.frame,
      &self.reason,
    ] {
      visit(slot.raw());
    }
    self.finish.each(visit);
  }
}

pub(super) type Transforms<'a> = Kept<'a, Transform>;

impl Transform {
  fn sides<'a>(&self, w: W<'a, '_>) -> Result<(Stream<'a>, Writes<'a>)> {
    let readable = w.readable(self.readable.get(w.engine()).by_ref());
    let writable = w.writable(self.writable.get(w.engine()).by_ref());
    readable
      .zip(writable)
      .ok_or_else(|| w.invalid_state("a TransformStream without its sides"))
  }

  fn forget(&self, w: W<'_, '_>) {
    drop(self.by.take());
    for slot in [&self.transformer, &self.transform, &self.flush, &self.cancel] {
      slot.clear(w.engine());
    }
  }
}

impl<'a> W<'a, '_> {
  fn transform(self, value: Ref<'_, '_>) -> Option<Transforms<'a>> {
    self.s.transforms.of(self.own(value))
  }

  fn this_transform(self, value: Ref<'_, '_>) -> Result<Transforms<'a>> {
    self
      .transform(value)
      .ok_or_else(|| self.invalid_this("TransformStream"))
  }

  fn this_transform_controller(self, this: Ref<'_, '_>) -> Result<Transforms<'a>> {
    self.linked(
      &self.s.transform_controllers,
      &self.s.transforms,
      this,
      "TransformStreamDefaultController",
    )
  }

  /// A transform a step goes on with; there is one, or the step has no point.
  fn going_on(self, on: Ref<'_, '_>) -> Result<Transforms<'a>> {
    self
      .transform(on)
      .ok_or_else(|| self.invalid_state("a step without its TransformStream"))
  }
}

fn create<'a>(
  w: W<'a, '_>,
  prototype: Ref<'_, '_>,
  to: Option<Strategy<'_>>,
  from: Option<Strategy<'_>>,
) -> Result<Transforms<'a>> {
  let writable = writable::create(w, w.prototype(P::Writable), To::Transform)?;
  if let Some(to) = to {
    to.apply(w, &writable.queue, 1.0)?;
  }
  writable::settle_backpressure(w, &writable)?;
  let readable = readable::create(w, w.prototype(P::Readable), From::Transform, 0.0)?;
  if let Some(from) = from {
    from.apply(w, &readable.queue, 0.0)?;
  }
  let made = w.s.transforms.make(w.engine(), prototype, Transform::default())?;
  made.flags.set(BACKPRESSURE);
  readable.origin.put(w.own(made.object()));
  writable.origin.put(w.own(made.object()));
  made.readable.put(readable.into_object());
  made.writable.put(writable.into_object());
  Ok(made)
}

/// A transform whose work is done in Rust.
pub(super) fn native<'a>(w: W<'a, '_>, transformer: Rc<dyn Transformer>) -> Result<(Own<'a>, Own<'a>)> {
  let made = create(w, w.prototype(P::Transform), None, None)?;
  *made.by.borrow_mut() = By::Native(transformer);
  later(w, made.object(), Step::TransformStarted, Ok(w.undefined()))?;
  Ok((made.readable.get(w.engine()), made.writable.get(w.engine())))
}

fn construct<'a>(
  w: W<'a, '_>,
  prototype: Ref<'_, '_>,
  transformer: Ref<'_, '_>,
  to: Ref<'_, '_>,
  from: Ref<'_, '_>,
) -> Result<Own<'a>> {
  let transformer = w.own(transformer);
  let transformer = transformer.by_ref();
  if !transformer.is_undefined() && !transformer.is_object() {
    return Err(check::invalid_type(
      w.ctx,
      "transformer",
      "of type object",
      &transformer.to_value(w.ctx),
    ));
  }
  let to = Strategy::read(w, to, "writableStrategy")?;
  let from = Strategy::read(w, from, "readableStrategy")?;
  let member = |name, text| {
    if transformer.is_undefined() {
      Ok(w.undefined())
    } else {
      w.callback(transformer, name, text)
    }
  };
  let cancel = member(&w.s.n.cancel, "transformer.cancel")?;
  let flush = member(&w.s.n.flush, "transformer.flush")?;
  let refuse = |name, text| {
    if transformer.is_undefined() {
      return Ok(());
    }
    let kind = w.get(transformer, name)?;
    if kind.by_ref().is_undefined() {
      return Ok(());
    }
    Err(w.invalid_value("RangeError", text, kind.by_ref()))
  };
  refuse(&w.s.n.readable_type, "transformer.readableType")?;
  let start = member(&w.s.n.start, "transformer.start")?;
  let transform = member(&w.s.n.transform, "transformer.transform")?;
  refuse(&w.s.n.writable_type, "transformer.writableType")?;

  let made = create(w, prototype, Some(to), Some(from))?;
  *made.by.borrow_mut() = By::Script;
  made.cancel.put(cancel);
  made.flush.put(flush);
  made.transform.put(transform);
  made.transformer.put(w.own(transformer));
  let started = if start.by_ref().is_undefined() {
    start
  } else {
    let controller = controller(w, &made)?;
    start.by_ref().call(transformer, &[controller.by_ref()])?
  };
  react(w, Ok(Answer::Value(started)), made.object(), Step::TransformStarted)?;
  Ok(made.into_object())
}

fn controller<'a>(w: W<'a, '_>, on: &Transforms<'_>) -> Result<Own<'a>> {
  if on.controller.is_empty() {
    let made = w.link(&w.s.transform_controllers, P::TransformController, on.object())?;
    on.controller.put(made);
  }
  Ok(on.controller.get(w.engine()))
}

/// The sides wait for a promise of the transform's, which waits for that of
/// `start`: what was asked before then comes first.
pub(super) fn started(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  later(w, on, Step::TransformReady, settled)
}

pub(super) fn ready(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let on = w.going_on(on)?;
  let (readable, writable) = on.sides(w)?;
  let again = match &settled {
    Ok(_) => Ok(w.undefined()),
    Err(reason) => Err(w.own(reason.by_ref())),
  };
  writable::started(w, writable.object(), settled)?;
  readable::started(w, readable.object(), again)
}

/// `TransformStreamSetBackpressure`, which goes on with whoever waited.
fn set_backpressure(w: W<'_, '_>, on: &Transforms<'_>, full: bool) -> Result<()> {
  if full {
    on.flags.set(BACKPRESSURE);
  } else {
    on.flags.unset(BACKPRESSURE);
  }
  if on.flags.take(PULLED) {
    later(w, on.readable.get(w.engine()).by_ref(), Step::Pulled, Ok(w.undefined()))?;
  }
  if on.flags.take(WAITING) {
    later(w, on.object(), Step::TransformResumed, Ok(w.undefined()))?;
  }
  Ok(())
}

/// The readable side has room.
pub(super) fn pull<'a>(w: W<'a, '_>, on: Ref<'_, '_>) -> Result<Answer<'a>> {
  let on = w.going_on(on)?;
  set_backpressure(w, &on, false)?;
  on.flags.set(PULLED);
  Ok(Answer::Later)
}

/// A chunk was written.
pub(super) fn write<'a>(w: W<'a, '_>, on: Ref<'_, '_>, chunk: &Own<'a>) -> Result<Answer<'a>> {
  let on = w.going_on(on)?;
  if on.flags.has(BACKPRESSURE) {
    on.chunk.put(w.own(chunk.by_ref()));
    on.frame.put(w.own(Ref::of(&async_context::frame(w.ctx))));
    on.flags.set(WAITING);
  } else {
    perform(w, &on, chunk)?;
  }
  Ok(Answer::Later)
}

pub(super) fn resumed(w: W<'_, '_>, on: Ref<'_, '_>, _: Settled<'_>) -> Result<()> {
  let on = w.going_on(on)?;
  let chunk = on.chunk.take(w.engine());
  let frame = on.frame.take(w.engine()).into_value(w.ctx);
  let (_, writable) = on.sides(w)?;
  if writable.status.get() == Writing::Erroring {
    let error = writable.error.get(w.engine());
    return writable::wrote(w, writable.object(), Err(error));
  }
  async_context::within(w.ctx, frame, || perform(w, &on, &chunk))
}

/// `PerformTransform`
fn perform(w: W<'_, '_>, on: &Transforms<'_>, chunk: &Own<'_>) -> Result<()> {
  let by = on.by.borrow().clone();
  let answer = match by {
    By::None => Ok(w.undefined()),
    By::Native(transformer) => transformer
      .transform(w.ctx, chunk.by_ref().to_value(w.ctx), &Outlet::new(w.ctx, on.object()))
      .map(|()| w.undefined()),
    By::Script => {
      let transform = on.transform.get(w.engine());
      if transform.by_ref().is_undefined() {
        enqueue(w, on, w.own(chunk.by_ref())).map(|()| w.undefined())
      } else {
        let transformer = on.transformer.get(w.engine());
        controller(w, on).and_then(|controller| {
          transform
            .by_ref()
            .call(transformer.by_ref(), &[w.here(chunk.by_ref()), controller.by_ref()])
        })
      }
    },
  };
  react(w, answer.map(Answer::Value), on.object(), Step::Transformed)
}

pub(super) fn transformed(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let on = w.going_on(on)?;
  if let Err(reason) = &settled {
    fail(w, &on, reason.by_ref())?;
  }
  writable::wrote(w, on.writable.get(w.engine()).by_ref(), settled)
}

/// `TransformStreamDefaultControllerEnqueue`
pub(super) fn enqueue(w: W<'_, '_>, on: &Transforms<'_>, chunk: Own<'_>) -> Result<()> {
  let (readable, writable) = on.sides(w)?;
  if !readable.is_open() {
    return Err(w.invalid_state("Unable to enqueue"));
  }
  if let Err(error) = readable::enqueue(w, &readable, chunk) {
    let error = w.caught(error)?;
    fail_writable(w, on, &writable, error.by_ref())?;
    return Err(w.throw(readable.error.get(w.engine()).by_ref()));
  }
  let full = !readable::should_pull(w, &readable);
  if full != on.flags.has(BACKPRESSURE) {
    set_backpressure(w, on, full)?;
  }
  Ok(())
}

/// `TransformStreamError`
pub(super) fn fail(w: W<'_, '_>, on: &Transforms<'_>, reason: Ref<'_, '_>) -> Result<()> {
  let (readable, writable) = on.sides(w)?;
  readable::fail(w, &readable, reason)?;
  fail_writable(w, on, &writable, reason)
}

/// `ErrorWritableAndUnblockWrite`
fn fail_writable(w: W<'_, '_>, on: &Transforms<'_>, writable: &Writes<'_>, reason: Ref<'_, '_>) -> Result<()> {
  on.forget(w);
  writable::fail(w, writable, reason)?;
  if on.flags.has(BACKPRESSURE) {
    set_backpressure(w, on, false)?;
  }
  Ok(())
}

pub(super) fn terminate(w: W<'_, '_>, on: &Transforms<'_>) -> Result<()> {
  let (readable, writable) = on.sides(w)?;
  if readable.is_open() {
    readable::request_close(w, &readable)?;
  }
  let error = w.state_error("TransformStream has been terminated")?;
  fail_writable(w, on, &writable, error.by_ref())
}

/// Ask the transformer to give up, or answer with what was asked already.
fn give_up<'a>(w: W<'a, '_>, on: Ref<'_, '_>, reason: Ref<'_, '_>, step: Step) -> Result<Own<'a>> {
  let on = w.going_on(on)?;
  if on.finish.is_there() {
    return on.finish.make(w);
  }
  let finish = on.finish.make(w)?;
  on.reason.put(w.own(reason));
  let cancel = on.cancel.get(w.engine());
  let transformer = on.transformer.get(w.engine());
  let answer = if cancel.by_ref().is_function() {
    // A promise of the script's is made one of the standard's, which is settled
    // after it: what the script did meanwhile to either side has got there.
    let answer = cancel.by_ref().call(transformer.by_ref(), &[w.here(reason)]);
    answer.and_then(|answer| {
      if !answer.by_ref().is_object() {
        return Ok(answer);
      }
      let nothing = w.undefined();
      let promise = w.engine().settled(answer.by_ref(), true)?;
      promise.by_ref().then(nothing.by_ref(), nothing.by_ref())
    })
  } else {
    Ok(w.undefined())
  };
  on.forget(w);
  react(w, answer.map(Answer::Value), on.object(), step)?;
  Ok(finish)
}

/// The writable side was aborted.
pub(super) fn abort<'a>(w: W<'a, '_>, on: Ref<'_, '_>, reason: Ref<'_, '_>) -> Result<Own<'a>> {
  give_up(w, on, reason, Step::AbortedTransform)
}

pub(super) fn aborted(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let on = w.going_on(on)?;
  let (readable, _) = on.sides(w)?;
  match settled {
    Ok(_) if readable.status.get() == readable::Status::Errored => {
      on.finish.fail(w, readable.error.get(w.engine()).by_ref())
    },
    Ok(_) => {
      readable::fail(w, &readable, on.reason.get(w.engine()).by_ref())?;
      on.finish.keep(w, w.undefined().by_ref())
    },
    Err(reason) => {
      readable::fail(w, &readable, reason.by_ref())?;
      on.finish.fail(w, reason.by_ref())
    },
  }
}

/// The readable side was canceled.
pub(super) fn cancel<'a>(w: W<'a, '_>, on: Ref<'_, '_>, reason: Ref<'_, '_>) -> Result<Own<'a>> {
  give_up(w, on, reason, Step::CanceledTransform)
}

pub(super) fn canceled(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let on = w.going_on(on)?;
  let (_, writable) = on.sides(w)?;
  let unblock = |reason: Ref<'_, '_>| {
    writable::fail(w, &writable, reason)?;
    if on.flags.has(BACKPRESSURE) {
      set_backpressure(w, &on, false)?;
    }
    Ok::<_, rquickjs::Error>(())
  };
  match settled {
    Ok(_) if writable.status.get() == Writing::Errored => on.finish.fail(w, writable.error.get(w.engine()).by_ref()),
    Ok(_) => {
      unblock(on.reason.get(w.engine()).by_ref())?;
      on.finish.keep(w, w.undefined().by_ref())
    },
    Err(reason) => {
      unblock(reason.by_ref())?;
      on.finish.fail(w, reason.by_ref())
    },
  }
}

/// The writable side was closed.
pub(super) fn close<'a>(w: W<'a, '_>, on: Ref<'_, '_>) -> Result<Own<'a>> {
  let on = w.going_on(on)?;
  if on.finish.is_there() {
    return on.finish.make(w);
  }
  let finish = on.finish.make(w)?;
  let by = on.by.borrow().clone();
  let answer = match by {
    By::None => Ok(w.undefined()),
    By::Native(transformer) => transformer
      .flush(w.ctx, &Outlet::new(w.ctx, on.object()))
      .map(|()| w.undefined()),
    By::Script => {
      let flush = on.flush.get(w.engine());
      if flush.by_ref().is_undefined() {
        Ok(flush)
      } else {
        let transformer = on.transformer.get(w.engine());
        controller(w, &on).and_then(|controller| flush.by_ref().call(transformer.by_ref(), &[controller.by_ref()]))
      }
    },
  };
  on.forget(w);
  react(w, answer.map(Answer::Value), on.object(), Step::Flushed)?;
  Ok(finish)
}

pub(super) fn flushed(w: W<'_, '_>, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
  let on = w.going_on(on)?;
  let (readable, _) = on.sides(w)?;
  match settled {
    Ok(_) if readable.status.get() == readable::Status::Errored => {
      on.finish.fail(w, readable.error.get(w.engine()).by_ref())
    },
    Ok(_) => {
      if readable.is_open() {
        readable::request_close(w, &readable)?;
      }
      on.finish.keep(w, w.undefined().by_ref())
    },
    Err(reason) => {
      readable::fail(w, &readable, reason.by_ref())?;
      on.finish.fail(w, reason.by_ref())
    },
  }
}

pub(super) fn is_full(w: W<'_, '_>, this: Ref<'_, '_>) -> Result<bool> {
  Ok(w.this_transform(this)?.flags.has(BACKPRESSURE))
}

/// The transform of an [`Outlet`].
pub(super) fn of<'a>(w: W<'a, '_>, value: Ref<'_, '_>) -> Result<Transforms<'a>> {
  w.going_on(value)
}

pub(super) const CLASS: Defined = Defined {
  name: "TransformStream",
  length: 0,
  make: method!(|call, w| {
    let prototype = w.asked(call, P::Transform, "TransformStream")?;
    construct(w, prototype.by_ref(), call.arg_ref(0), call.arg_ref(1), call.arg_ref(2))
  }),
  methods: &[],
  getters: &[
    (
      "readable",
      method!(|call, w| Ok(w.this_transform(call.this_ref())?.readable.get(w.engine()))),
    ),
    (
      "writable",
      method!(|call, w| Ok(w.this_transform(call.this_ref())?.writable.get(w.engine()))),
    ),
  ],
};

pub(super) const CONTROLLER: Defined = Defined {
  name: "TransformStreamDefaultController",
  length: 0,
  make: ILLEGAL,
  methods: &[
    (
      "enqueue",
      0,
      method!(|call, w| {
        let on = w.this_transform_controller(call.this_ref())?;
        enqueue(w, &on, w.own(call.arg_ref(0)))?;
        Ok(w.undefined())
      }),
    ),
    (
      "error",
      0,
      method!(|call, w| {
        let on = w.this_transform_controller(call.this_ref())?;
        fail(w, &on, call.arg_ref(0))?;
        Ok(w.undefined())
      }),
    ),
    (
      "terminate",
      0,
      method!(|call, w| {
        terminate(w, &w.this_transform_controller(call.this_ref())?)?;
        Ok(w.undefined())
      }),
    ),
  ],
  getters: &[(
    "desiredSize",
    method!(|call, w| {
      let on = w.this_transform_controller(call.this_ref())?;
      let (readable, _) = on.sides(w)?;
      Ok(readable::room(w, readable.room()))
    }),
  )],
};
