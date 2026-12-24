//! What a stream does once something it asked for is done.
//!
//! The standard has a script's answer made a promise and reacts to it. When that
//! promise would be settled already, which it is for `undefined` and for the
//! promise of an `async` function that never waited, the reaction is one
//! microtask. It is queued as one, at the point where the promise's own would be.

use rquickjs::Result;

use super::{W, bytes, from, pipe, readable, tee, transform, web, writable};
use crate::node::async_context;
use crate::uncaught::tick;
use crate::utils::native::{Call, native_raw};
use crate::utils::raw::{Own, Ref};

/// What a source, sink or transformer answers with.
pub(super) enum Answer<'a> {
  /// Whatever a script returned, which may be a promise.
  Value(Own<'a>),
  /// Nothing yet: [`later`] will be told.
  Later,
}

pub(super) type Settled<'a> = std::result::Result<Own<'a>, Own<'a>>;

macro_rules! steps {
  ($($step:ident => $body:path),* $(,)?) => {
    /// What to go on with.
    #[derive(Clone, Copy)]
    pub(super) enum Step { $($step),* }

    const STEPS: &[Step] = &[$(Step::$step),*];

    fn go_on(w: W<'_, '_>, step: Step, on: Ref<'_, '_>, settled: Settled<'_>) -> Result<()> {
      match step { $(Step::$step => $body(w, on, settled)),* }
    }
  };
}

steps! {
  Started => readable::started,
  Pulled => readable::pulled,
  SinkStarted => writable::started,
  Wrote => writable::wrote,
  SinkClosed => writable::sink_closed,
  SinkAborted => writable::sink_aborted,
  TransformStarted => transform::started,
  TransformReady => transform::ready,
  Transformed => transform::transformed,
  TransformResumed => transform::resumed,
  Flushed => transform::flushed,
  AbortedTransform => transform::aborted,
  CanceledTransform => transform::canceled,
  TeeChunk => tee::chunk,
  TeeFailed => tee::failed,
  TeeBytes => bytes::tee_chunk,
  TeeInto1 => bytes::tee_into_1,
  TeeInto2 => bytes::tee_into_2,
  TeeBytesFailed => bytes::tee_failed,
  PipeOn => pipe::go_on,
  PipeEnded => pipe::ended,
  FromNext => from::stepped,
  FromValue => from::valued,
}

/// Go on with `step` in a microtask.
pub(super) fn later(w: W<'_, '_>, on: Ref<'_, '_>, step: Step, settled: Settled<'_>) -> Result<()> {
  let (kept, value) = match settled {
    Ok(value) => (true, value),
    Err(reason) => (false, reason),
  };
  let engine = w.engine();
  let (step, kept) = (engine.int(step as i32), engine.bool(kept));
  tick(
    w.ctx,
    |ctx, args| {
      let web = web(ctx)?;
      let w = W { ctx, s: &web };
      let value = args[3].to_own();
      let settled = if args[2].is_true() { Ok(value) } else { Err(value) };
      go_on(w, step_of(args[1]), args[0], settled)
    },
    &[w.here(on), step.by_ref(), kept.by_ref(), w.here(value.by_ref())],
  )
}

fn step_of(number: Ref<'_, '_>) -> Step {
  usize::try_from(number.int())
    .ok()
    .and_then(|at| STEPS.get(at).copied())
    .unwrap_or(Step::Started)
}

/// Go on with `step` once `answer` is settled.
pub(super) fn react(w: W<'_, '_>, answer: Result<Answer<'_>>, on: Ref<'_, '_>, step: Step) -> Result<()> {
  let value = match answer {
    Ok(Answer::Later) => return Ok(()),
    Ok(Answer::Value(value)) => value,
    Err(error) => return later(w, on, step, Err(w.caught(error)?)),
  };
  if !value.by_ref().is_object() {
    return later(w, on, step, Ok(value));
  }
  // Making it a promise runs the script's `constructor` and `then`.
  let promise = match w.engine().settled(value.by_ref(), true) {
    Ok(promise) => promise,
    Err(error) => return later(w, on, step, Err(w.caught(error)?)),
  };
  let promise = promise.by_ref();
  if let Some(settled) = promise.outcome() {
    promise.mark_handled();
    return later(w, on, step, settled);
  }
  let frame = async_context::frame(w.ctx);
  let step = w.engine().int(step as i32);
  let held = [w.here(on), step.by_ref(), Ref::of(&frame)];
  let kept = native_raw(w.engine(), c"", 1, &held, |call| resume(&call, true))?;
  let broken = native_raw(w.engine(), c"", 1, &held, |call| resume(&call, false))?;
  promise.then(kept.by_ref(), broken.by_ref())?;
  Ok(())
}

fn resume<'js>(call: &Call<'_, 'js>, kept: bool) -> Result<rquickjs::Value<'js>> {
  let web = web(call.ctx())?;
  let w = W {
    ctx: call.ctx(),
    s: &web,
  };
  let value = call.arg_ref(0).to_own();
  let settled = if kept { Ok(value) } else { Err(value) };
  let run = || go_on(w, step_of(call.held_ref(1)), call.held_ref(0), settled);
  let frame = call.held(2);
  if frame.is_undefined() {
    run()?;
  } else {
    async_context::within(w.ctx, frame, run)?;
  }
  call.undefined()
}

/// `promise.then(() => undefined)`
pub(super) fn emptied<'a>(w: W<'a, '_>, value: &Own<'a>) -> Result<Own<'a>> {
  let promise = w.engine().settled(value.by_ref(), true)?;
  let empty = native_raw(w.engine(), c"", 0, &[], |call| call.undefined())?;
  promise.by_ref().then(empty.by_ref(), w.undefined().by_ref())
}
