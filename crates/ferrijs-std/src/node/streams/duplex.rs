//! `Duplex`, `Transform`, `PassThrough` and `duplexPair`.

use rquickjs::{Ctx, Function, Object, Result, Value};

use super::readable::{call_push, finish_init, made, take_methods};
use super::state::{self, DESTROYED, OBJECT_MODE, make, reading, writing};
use super::{K, compose, from, with, within, writable};
use crate::node::coded;
use crate::utils::literal::Literal as _;
use crate::utils::native::{Native, accessor, class, methods, native_raw};
use crate::utils::raw::{Own, Ref};

const METHODS: &[(&str, &str)] = &[
  ("read", "_read"),
  ("write", "_write"),
  ("writev", "_writev"),
  ("destroy", "_destroy"),
  ("final", "_final"),
  ("construct", "_construct"),
];

pub(super) fn init<'js>(k: K<'_, 'js>, made: &Object<'js>, options: Option<&Object<'js>>) -> Result<()> {
  init_with(k, made, options, None)
}

/// `mark` is that of the readable side where it is not what the options say.
fn init_with<'js>(k: K<'_, 'js>, made: &Object<'js>, options: Option<&Object<'js>>, mark: Option<f64>) -> Result<()> {
  let this = Ref::of(made.as_value());
  let n = &k.s.n;
  let (r, w) = (make(k, options, true, true)?, make(k, options, true, false)?);
  if let Some(mark) = mark {
    r.mark.set(mark);
  }
  let mut half_open = true;
  if let Some(options) = options {
    let off = |name| Ok::<_, rquickjs::Error>(options.get::<_, Value<'js>>(name)?.as_bool() == Some(false));
    half_open = !off(n.allow_half_open.atom())?;
    if off(n.readable.atom())? {
      close_readable(&r);
    }
    if off(n.writable.atom())? {
      close_writable(&w);
    }
  }
  this.define(n.r.id(), r.into_object())?;
  this.define(n.w.id(), w.into_object())?;
  this.set(n.allow_half_open.id(), k.engine().bool(half_open))?;
  if let Some(options) = options {
    take_methods(k, made, options, METHODS)?;
  }
  finish_init(k, made, options)
}

pub(super) fn close_readable(state: &state::State) {
  state.able.set(Some(false));
  state.set(reading::ENDED | reading::END_EMITTED);
}

pub(super) fn close_writable(state: &state::State) {
  state.able.set(Some(false));
  state.set(writing::ENDING | writing::ENDED | writing::FINISHED);
}

/// A new duplex of ours, with options.
pub(super) fn new<'js>(k: K<'_, 'js>, options: Option<&Object<'js>>) -> Result<Object<'js>> {
  let made = Object::new_proto(k.ctx.clone(), Some(&k.s.duplex))?;
  init(k, &made, options)?;
  Ok(made)
}

pub(super) fn define<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>, writable: &Object<'js>) -> Result<Function<'js>> {
  let class = class(ctx, "Duplex", 1, prototype, &[], |call| {
    let made = made(&call)?;
    with!(call, k, init(k, &made, call.arg(0).as_object())?);
    call.answer(made)
  })?;
  // It inherits from `Readable`, and takes from `Writable` what that lacks.
  for name in [
    "write",
    "cork",
    "uncork",
    "setDefaultEncoding",
    "_write",
    "_writev",
    "end",
    "destroy",
  ] {
    prototype.set(name, writable.get::<_, Value<'js>>(name)?)?;
  }
  writable::accessors_but_shared(prototype)?;
  accessor(
    prototype,
    false,
    "destroyed",
    &[],
    |call| {
      with!(call, k, {
        let (r, w) = (k.r(call.this_ref())?, k.w(call.this_ref())?);
        call.answer(matches!((r, w), (Some(r), Some(w)) if r.has(DESTROYED) && w.has(DESTROYED)))
      })
    },
    Some(|call| {
      with!(call, k, {
        if let (Some(r), Some(w)) = (k.r(call.this_ref())?, k.w(call.this_ref())?) {
          let on = call.arg_ref(0).is_true();
          r.put(DESTROYED, on);
          w.put(DESTROYED, on);
        }
      });
      call.undefined()
    }),
  )?;
  methods(
    class.as_object().ok_or(rquickjs::Error::Unknown)?,
    true,
    &[("from", 1, |call| {
      with!(
        call,
        k,
        compose::duplexify(k, call.arg_ref(0), "body").map(|made| call.give(made))
      )
    })],
  )?;
  Ok(class)
}

/// Fill in a transform.
fn init_transform<'js>(k: K<'_, 'js>, made: &Object<'js>, options: Option<&Object<'js>>) -> Result<()> {
  let mut given = options.cloned();
  let mut mark = None;
  // Zero on the readable side alone would have it wait for a read before it
  // transforms anything, so the writable side has none to spare either.
  if let Some(options) = options
    && state::readable_mark(k, options)? == 0.0
  {
    let copy = Object::new(k.ctx.clone())?;
    for entry in options.props::<Value<'js>, Value<'js>>() {
      let (name, value) = entry?;
      copy.set(name, value)?;
    }
    copy.write("highWaterMark", rquickjs::Null)?;
    copy.write("readableHighWaterMark", 0)?;
    let own: Value<'js> = options.read("writableHighWaterMark")?;
    if own.is_undefined() || own.is_null() {
      copy.write("writableHighWaterMark", 0)?;
    }
    given = Some(copy);
    mark = Some(0.0);
  }
  init_with(k, made, given.as_ref(), mark)?;
  let this = Ref::of(made.as_value());
  k.readable_of(this)?.unset(reading::SYNC);
  if let Some(options) = options {
    for (option, method) in [("transform", "_transform"), ("flush", "_flush")] {
      let given: Value<'js> = options.get(option)?;
      if given.is_function() {
        made.set(method, given)?;
      }
    }
  }
  // A subclass with a `_final` of its own still flushes.
  let flush = native_raw(k.engine(), c"prefinish", 0, &[], |call| {
    with!(call, k, {
      let last = k.here(call.this_ref()).get(k.s.n.final_.id())?;
      if !last.by_ref().is_same(Ref::of(&k.s.ours.transform_final)) {
        flush(k, call.this_ref(), None)?;
      }
    });
    call.undefined()
  })?;
  k.on(this, &k.s.n.prefinish, flush.by_ref())
}

/// Give what is left, and end the readable side.
fn flush(k: K<'_, '_>, stream: Ref<'_, '_>, callback: Option<Ref<'_, '_>>) -> Result<()> {
  let stream = k.here(stream);
  let n = &k.s.n;
  let flush = stream.get(n.flush_.id())?;
  if flush.by_ref().is_function() && !stream.get(n.destroyed.id())?.by_ref().is_true() {
    let nothing = k.engine().undefined();
    let callback = callback.map_or_else(|| nothing.by_ref(), |callback| k.here(callback));
    let done = native_raw(k.engine(), c"", 2, &[stream, callback], |call| {
      with!(call, k, {
        let (stream, callback, error) = (k.here(call.held_ref(0)), call.held_ref(1), call.arg_ref(0));
        if error.is_true() {
          if callback.is_function() {
            k.call(callback, &[error])?;
          } else {
            stream.invoke(k.s.n.destroy.id(), &[error])?;
          }
        } else {
          if !call.arg_ref(1).is_nullish() {
            call_push(k, stream, call.arg_ref(1))?;
          }
          call_push(k, stream, k.engine().null().by_ref())?;
          if callback.is_function() {
            k.call(callback, &[])?;
          }
        }
      });
      call.undefined()
    })?;
    flush.by_ref().call(stream, &[done.by_ref()])?;
    return Ok(());
  }
  call_push(k, stream, k.engine().null().by_ref())?;
  if let Some(callback) = callback {
    k.call(callback, &[])?;
  }
  Ok(())
}

/// Transform one chunk. The callback is the stream's own `onwrite`, unless
/// `_write` was called with another.
pub(super) fn transform(
  k: K<'_, '_>,
  stream: Ref<'_, '_>,
  chunk: Ref<'_, '_>,
  encoding: Ref<'_, '_>,
  callback: Option<Ref<'_, '_>>,
) -> Result<()> {
  let (r, w) = (k.readable_of(stream)?, k.writable_of(stream)?);
  w.transform_length.set(r.length.get());
  let callback = callback.map_or_else(|| k.engine().undefined(), crate::utils::raw::Ref::to_own);
  w.transform_callback.put(callback);
  let transform = k.here(stream).get(k.s.n.transform_.id())?;
  if transform.by_ref().is_same(Ref::of(&k.s.ours.pass)) {
    return transformed(k, stream, k.engine().null().by_ref(), chunk);
  }
  if w.on_transform.is_empty() {
    // One for the life of the stream: only one chunk is on its way at a time.
    let made = native_raw(k.engine(), c"", 2, &[stream], |call| {
      with!(
        call,
        k,
        transformed(k, call.held_ref(0), call.arg_ref(0), call.arg_ref(1))?
      );
      call.undefined()
    })?;
    w.on_transform.put(made);
  }
  let done = w.on_transform.get(k.engine());
  transform.by_ref().call(stream, &[chunk, encoding, done.by_ref()])?;
  Ok(())
}

fn transformed(k: K<'_, '_>, stream: Ref<'_, '_>, error: Ref<'_, '_>, value: Ref<'_, '_>) -> Result<()> {
  let (r, w) = (k.readable_of(stream)?, k.writable_of(stream)?);
  let callback = w.transform_callback.take(k.engine());
  let done = |error: Ref<'_, '_>| -> Result<()> {
    if callback.by_ref().is_function() {
      let args: &[Ref<'_, '_>] = if error.is_true() { &[error] } else { &[] };
      return k.call(callback.by_ref(), args).map(|_| ());
    }
    writable::wrote(k, stream, error)
  };
  if error.is_true() {
    return done(error);
  }
  if !value.is_nullish() {
    call_push(k, stream, value)?;
  }
  let nothing = k.engine().undefined();
  if r.has(reading::ENDED) {
    // Nobody will read, so nothing would ask for the next one.
    if callback.by_ref().is_function() {
      return k.tick_call(callback.by_ref(), &[]);
    }
    return k.tick(
      |ctx, args| within!(ctx, k, writable::wrote(k, args[0], k.engine().undefined().by_ref())),
      &[stream],
    );
  }
  if w.has(writing::ENDED) || w.transform_length.get() == r.length.get() || r.is_below() {
    return done(nothing.by_ref());
  }
  let waits = if callback.by_ref().is_function() {
    callback.by_ref().to_own()
  } else {
    writable::on_write(k, stream, &w)?
  };
  w.transform_waits.put(waits);
  Ok(())
}

pub(super) fn define_transform<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>) -> Result<Function<'js>> {
  let class = class(ctx, "Transform", 1, prototype, &[], |call| {
    let made = made(&call)?;
    with!(call, k, init_transform(k, &made, call.arg(0).as_object())?);
    call.answer(made)
  })?;
  methods(
    prototype,
    true,
    &[
      ("_final", 1, |call| {
        with!(call, k, flush(k, call.this_ref(), Some(call.arg_ref(0)))?);
        call.undefined()
      }),
      ("_transform", 3, |call| {
        Err(coded(
          call.ctx(),
          "Error",
          "ERR_METHOD_NOT_IMPLEMENTED",
          "The _transform() method is not implemented",
        ))
      }),
      ("_write", 3, |call| {
        with!(
          call,
          k,
          transform(
            k,
            call.this_ref(),
            call.arg_ref(0),
            call.arg_ref(1),
            Some(call.arg_ref(2))
          )?
        );
        call.undefined()
      }),
      ("_read", 0, |call| {
        with!(call, k, {
          let waits = k.writable_of(call.this_ref())?.transform_waits.take(k.engine());
          if waits.by_ref().is_function() {
            k.call(waits.by_ref(), &[])?;
          }
        });
        call.undefined()
      }),
    ],
  )?;
  Ok(class)
}

/// A new `PassThrough`.
pub(super) fn pass_through<'js>(k: K<'_, 'js>, options: Option<&Object<'js>>) -> Result<Object<'js>> {
  let made = Object::new_proto(k.ctx.clone(), Some(&k.s.pass_through))?;
  init_transform(k, &made, options)?;
  Ok(made)
}

pub(super) fn define_pass_through<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>) -> Result<Function<'js>> {
  let class = class(ctx, "PassThrough", 1, prototype, &[], |call| {
    let made = made(&call)?;
    with!(call, k, init_transform(k, &made, call.arg(0).as_object())?);
    call.answer(made)
  })?;
  methods(
    prototype,
    true,
    &[("_transform", 3, |call| {
      let null = call.engine().null();
      call
        .arg_ref(2)
        .call(call.engine().undefined().by_ref(), &[null.by_ref(), call.arg_ref(0)])?;
      call.undefined()
    })],
  )?;
  Ok(class)
}

/// The methods of one side of a pair. Held: a record with the other side, and
/// what waits for this one to be read.
const OTHER: usize = 0;
const WAITS: usize = 1;

const PAIR: &[(&str, i32, Native)] = &[
  ("_read", 0, |call| {
    with!(call, k, {
      let waits = k.recorded(&call)?.slot(WAITS).take(k.engine());
      if waits.by_ref().is_function() {
        k.call(waits.by_ref(), &[])?;
      }
    });
    call.undefined()
  }),
  ("_write", 3, |call| {
    with!(call, k, {
      let other = k.recorded(&call)?.slot(OTHER).get(k.engine());
      let (other, chunk) = (other.by_ref(), call.arg_ref(0));
      let objects = k.readable_of(other)?.has(OBJECT_MODE);
      if !objects && (chunk.is_undefined() || k.size(chunk)? == 0) {
        k.tick_call(call.arg_ref(2), &[])?;
      } else {
        call_push(k, other, chunk)?;
        // Done once the other side is read again.
        let theirs = other.get(k.s.n.read_.id())?;
        let theirs = theirs
          .into_value(k.ctx)
          .get::<Object<'_>>()?
          .read::<Value<'_>>("record")?;
        if let Some(theirs) = k.s.records.of(Own::from_value(theirs, k.engine())) {
          theirs.slot(WAITS).put(call.arg_ref(2).to_own());
        }
      }
    });
    call.undefined()
  }),
  ("_final", 1, |call| {
    with!(call, k, {
      let other = k.recorded(&call)?.slot(OTHER).get(k.engine());
      k.on(other.by_ref(), &k.s.n.end, call.arg_ref(0))?;
      call_push(k, other.by_ref(), k.engine().null().by_ref())?;
    });
    call.undefined()
  }),
  ("_destroy", 2, |call| {
    with!(call, k, {
      let other = k.recorded(&call)?.slot(OTHER).get(k.engine());
      if !other.by_ref().get(k.s.n.destroyed.id())?.by_ref().is_true() {
        k.tick(
          |ctx, args| {
            within!(ctx, k, {
              if args[0].get(k.s.n.destroyed.id())?.by_ref().is_true() {
                return Ok(());
              }
              if args[1].is_true() {
                args[0].invoke(k.s.n.destroy.id(), &[])?;
              } else {
                call_push(k, args[0], k.engine().null().by_ref())?;
              }
              Ok(())
            })
          },
          &[other.by_ref(), call.arg_ref(0)],
        )?;
      }
      k.call(call.arg_ref(1), &[call.arg_ref(0)])?;
    });
    call.undefined()
  }),
];

pub(super) fn define_pair(exports: &Object<'_>) -> Result<()> {
  methods(
    exports,
    true,
    &[("duplexPair", 1, |call| {
      with!(call, k, {
        let options = call.arg(0).into_object();
        let (one, other) = (new(k, options.as_ref())?, new(k, options.as_ref())?);
        for (side, other) in [(&one, &other), (&other, &one)] {
          let record = k.record(2)?;
          record.slot(OTHER).put(Ref::of(other.as_value()).to_own());
          for (name, length, body) in PAIR {
            let method = k.over(&record, *length, *body)?.into_value(k.ctx);
            if *name == "_read"
              && let Some(method) = method.as_object()
            {
              method.prop("record", record.object().to_value(k.ctx))?;
            }
            side.prop(
              *name,
              rquickjs::object::Property::from(method).configurable().writable(),
            )?;
          }
        }
        call.answer(vec![one, other])
      })
    })],
  )
}

/// `from` with a duplex for its stream.
pub(super) fn from_iterable<'a, 'js>(
  k: K<'a, 'js>,
  source: Ref<'_, '_>,
  options: Option<&Object<'js>>,
) -> Result<Own<'a>> {
  from::from(k, &k.s.duplex, source, options)
}
