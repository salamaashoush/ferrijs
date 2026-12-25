//! `Duplex.from` and `compose`: other things as one duplex stream.

use rquickjs::function::Constructor;
use rquickjs::{Object, Result, Value};

use super::destroy::destroyer;
use super::finished::eos;
use super::readable::{call_push, call_read};
use super::utils::{
  is_duplex_node, is_iterable, is_node, is_readable, is_readable_node, is_readable_web, is_transform_web, is_web,
  is_writable, is_writable_node, is_writable_web, look,
};
use super::{K, Rec, duplex, iterate, pipeline, readable, web, with};
use crate::node::{check, coded};
use crate::utils::literal::Literal as _;
use crate::utils::native::{Call, Native, apply, caught, native, native_raw};
use crate::utils::raw::{Own, Ref};
use crate::utils::routine::{self, settle};

fn invalid_return(k: K<'_, '_>, expected: &str, name: &str, value: Ref<'_, '_>) -> rquickjs::Error {
  let message = format!(
    "Expected {expected} to be returned from the \"{name}\" function but got {}.",
    crate::node::path::received(k.ctx, &value.to_value(k.ctx))
  );
  coded(k.ctx, "TypeError", "ERR_INVALID_RETURN_VALUE", &message)
}

fn options<'js>(k: K<'_, 'js>, list: &[(&str, bool)]) -> Result<Object<'js>> {
  let options = Object::new(k.ctx.clone())?;
  for (name, value) in list {
    options.set(*name, *value)?;
  }
  Ok(options)
}

fn own<'a, 'js>(k: K<'a, 'js>, object: Object<'js>) -> Own<'a> {
  Own::from_value(object.into_value(), k.engine())
}

/// `Duplex.from(body)`
pub(super) fn duplexify<'a>(k: K<'a, '_>, body: Ref<'_, '_>, name: &str) -> Result<Own<'a>> {
  let body = k.here(body);
  let n = &k.s.n;
  if is_duplex_node(k, body)? {
    return Ok(body.to_own());
  }
  if is_readable_node(k, body, false)? {
    return join(k, Some(body), None);
  }
  if is_writable_node(k, body)? {
    return join(k, None, Some(body));
  }
  if is_node(k, body)? {
    return join(k, None, None);
  }
  if is_readable_web(k, body)? {
    return join(k, Some(web::readable_from(k, body, None)?.by_ref()), None);
  }
  if is_writable_web(k, body)? {
    return join(k, None, Some(web::writable_from(k, body, None)?.by_ref()));
  }
  if body.is_function() {
    return from_function(k, body, name);
  }
  if is_blob(k, body)? {
    let object: Object<'_> = body.to_value(k.ctx).get()?;
    let buffer = apply(&object.read("arrayBuffer")?, object.as_value(), &[])?;
    return duplexify(k, Ref::of(&buffer), name);
  }
  if is_iterable(k, body, false)? {
    let options = options(k, &[("objectMode", true), ("writable", false)])?;
    return duplex::from_iterable(k, body, Some(&options));
  }
  let (r, w) = (look(k, body).get(n.readable.id())?, look(k, body).get(n.writable.id())?);
  let (r, w) = (r.by_ref(), w.by_ref());
  if is_readable_web(k, r)? && is_writable_web(k, w)? {
    return web::duplex_from(k, body, None);
  }
  if body.is_object() && (r.is_object() || w.is_object()) {
    let readable = match r.is_true() {
      true if is_readable_node(k, r, false)? => Some(r.to_own()),
      true => Some(duplexify(k, r, name)?),
      false => None,
    };
    let writable = match w.is_true() {
      true if is_writable_node(k, w)? => Some(w.to_own()),
      true => Some(duplexify(k, w, name)?),
      false => None,
    };
    return join(
      k,
      readable.as_ref().map(Own::by_ref),
      writable.as_ref().map(Own::by_ref),
    );
  }
  if body.is_object() && look(k, body).can(n.then.id())? {
    return from_promise(k, body);
  }
  Err(check::invalid_type(
    k.ctx,
    name,
    "an instance of Blob, ReadableStream, WritableStream, Stream, Iterable, AsyncIterable, Function, { readable, writable } pair, or Promise",
    &body.to_value(k.ctx),
  ))
}

fn is_blob(k: K<'_, '_>, value: Ref<'_, '_>) -> Result<bool> {
  let value = value.to_value(k.ctx);
  let Some(object) = value.as_object() else {
    return Ok(false);
  };
  // By what it is rather than by the global, which a script may have replaced.
  Ok(
    rquickjs::Class::<crate::buffer::Blob>::from_object(object).is_some()
      || object.is_instance_of(&k.ctx.globals().get::<_, Object<'_>>("Blob")?),
  )
}

/// What a promise comes to, as the one chunk of a stream.
fn from_promise<'a>(k: K<'a, '_>, body: Ref<'_, '_>) -> Result<Own<'a>> {
  let options = options(k, &[("objectMode", true), ("writable", false)])?;
  let nothing = native_raw(k.engine(), c"read", 0, &[], |call| call.undefined())?;
  options.write("read", nothing.into_value(k.ctx))?;
  let made = own(k, duplex::new(k, Some(&options))?);
  let kept = native_raw(k.engine(), c"", 1, &[made.by_ref()], |call| {
    with!(call, k, {
      if !call.arg_ref(0).is_nullish() {
        call_push(k, call.held_ref(0), call.arg_ref(0))?;
      }
      call_push(k, call.held_ref(0), k.engine().null().by_ref())?;
    });
    call.undefined()
  })?;
  let broken = native_raw(k.engine(), c"", 1, &[made.by_ref()], |call| {
    with!(call, k, destroyer(k, call.held_ref(0), call.arg_ref(0))?);
    call.undefined()
  })?;
  k.here(body)
    .invoke(k.s.n.then.id(), &[kept.by_ref(), broken.by_ref()])?;
  Ok(made)
}

// A function that is given an asynchronous iterable of what is written. The one
// chunk on its way, and who waits for it, are in a record.
const CHUNK: usize = 0;
/// What to call once the chunk is taken.
const TAKEN: usize = 1;
const RESOLVE: usize = 2;
const REJECT: usize = 3;
const CONTROLLER: usize = 4;

const FULL: u32 = 1;
const LAST: u32 = 1 << 1;
const OVER: u32 = 1 << 2;

fn hand_over(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  if !record.has(FULL) || record.slot(RESOLVE).is_empty() {
    return Ok(());
  }
  let (resolve, reject) = (
    record.slot(RESOLVE).take(k.engine()),
    record.slot(REJECT).take(k.engine()),
  );
  let (chunk, taken) = (record.slot(CHUNK).take(k.engine()), record.slot(TAKEN).take(k.engine()));
  record.mark(FULL, false);
  if taken.by_ref().is_function() {
    k.tick_call(taken.by_ref(), &[])?;
  }
  if record.has(LAST) {
    record.mark(OVER, true);
    k.call(
      resolve.by_ref(),
      &[iterate::result(k, k.engine().undefined().by_ref(), true)?.by_ref()],
    )?;
    return Ok(());
  }
  let controller = record.slot(CONTROLLER).get(k.engine());
  let signal = controller.by_ref().get(k.s.n.signal.id())?;
  if look(k, signal.by_ref()).is(k.s.n.aborted.id())? {
    record.mark(OVER, true);
    k.call(reject.by_ref(), &[k.abort_error(Some(signal.by_ref()))?.by_ref()])?;
    return Ok(());
  }
  k.call(resolve.by_ref(), &[iterate::result(k, chunk.by_ref(), false)?.by_ref()])?;
  Ok(())
}

const WRITTEN: &[(&str, Native)] = &[
  ("next", |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let (promise, resolve, reject) = k.engine().promise()?;
      if record.has(OVER) {
        let done = iterate::result(k, k.engine().undefined().by_ref(), true)?;
        k.call(resolve.by_ref(), &[done.by_ref()])?;
      } else {
        record.slot(RESOLVE).put(resolve);
        record.slot(REJECT).put(reject);
        hand_over(k, &record)?;
      }
      Ok(call.give(promise))
    })
  }),
  ("return", |call| {
    with!(call, k, {
      k.recorded(&call)?.mark(OVER, true);
      let done = iterate::result(k, call.arg_ref(0), true)?;
      Ok(call.give(k.engine().settled(done.by_ref(), true)?))
    })
  }),
  ("throw", |call| {
    with!(call, k, {
      k.recorded(&call)?.mark(OVER, true);
      Ok(call.give(k.engine().settled(call.arg_ref(0), false)?))
    })
  }),
];

fn from_function<'a>(k: K<'a, '_>, body: Ref<'_, '_>, name: &str) -> Result<Own<'a>> {
  let record = k.record(5)?;
  let controller: Constructor<'_> = k.ctx.globals().get("AbortController")?;
  let controller: Object<'_> = controller.construct(())?;
  let signal: Value<'_> = controller.read("signal")?;
  record
    .slot(CONTROLLER)
    .put(Own::from_value(controller.into_value(), k.engine()));
  let written = Object::new(k.ctx.clone())?;
  for (name, body) in WRITTEN {
    written.set(*name, k.over(&record, 1, *body)?.into_value(k.ctx))?;
  }
  written.set(
    rquickjs::atom::PredefinedAtom::SymbolAsyncIterator,
    native(k.ctx, "[Symbol.asyncIterator]", 0, &[], |call| Ok(call.this()))?,
  )?;
  let given = Object::new(k.ctx.clone())?;
  given.write("signal", signal)?;
  let value = k.call(body, &[Ref::of(written.as_value()), Ref::of(given.as_value())])?;
  let value = value.by_ref();
  if is_duplex_node(k, value)? {
    return Ok(value.to_own());
  }
  let options = options(k, &[("objectMode", true)])?;
  options.set(
    "write",
    k.over(&record, 3, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        record.slot(CHUNK).put(call.arg_ref(0).to_own());
        record.slot(TAKEN).put(call.arg_ref(2).to_own());
        record.mark(FULL, true);
        hand_over(k, &record)?;
      });
      call.undefined()
    })?
    .into_value(k.ctx),
  )?;
  options.set(
    "destroy",
    k.over(&record, 2, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let controller = record.slot(CONTROLLER).get(k.engine());
        controller.by_ref().invoke(k.s.n.abort.id(), &[call.arg_ref(0)])?;
        if !record.has(FULL) {
          record.mark(FULL | LAST, true);
          hand_over(k, &record)?;
        }
        k.call(call.arg_ref(1), &[call.arg_ref(0)])?;
      });
      call.undefined()
    })?
    .into_value(k.ctx),
  )?;
  let last = k.over(&record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      record.slot(TAKEN).put(call.arg_ref(0).to_own());
      record.mark(FULL | LAST, true);
      hand_over(k, &record)?;
    });
    call.undefined()
  })?;
  if is_iterable(k, value, false)? {
    options.write("final", last.into_value(k.ctx))?;
    return duplex::from_iterable(k, value, Some(&options));
  }
  if !value.is_object() || !look(k, value).can(k.s.n.then.id())? {
    return Err(invalid_return(
      k,
      "Iterable, AsyncIterable or AsyncFunction",
      name,
      value,
    ));
  }
  // A function that only takes: done once it is.
  const FINAL: u32 = 1;
  let state = k.record(2)?;
  let kept = k.over(&state, 1, |call| {
    with!(call, k, {
      if !call.arg_ref(0).is_nullish() {
        return Err(invalid_return(k, "nully", "body", call.arg_ref(0)));
      }
      let state = k.recorded(&call)?;
      if !state.has(FINAL) {
        let stream = state.slot(0).get(k.engine());
        stream.by_ref().invoke(k.s.n.destroy.id(), &[])?;
      }
    });
    call.undefined()
  })?;
  let broken = k.over(&state, 1, |call| {
    with!(call, k, {
      let stream = k.recorded(&call)?.slot(0).get(k.engine());
      destroyer(k, stream.by_ref(), call.arg_ref(0))?;
    });
    call.undefined()
  })?;
  let promise = value.invoke(k.s.n.then.id(), &[kept.by_ref(), broken.by_ref()])?;
  state.slot(1).put(promise);
  options.write("readable", false)?;
  let held = [state.object(), last.by_ref()];
  options.set(
    "final",
    native_raw(k.engine(), c"", 1, &held, |call| {
      with!(call, k, {
        let state = k.recorded(&call)?;
        state.mark(FINAL, true);
        let held = [state.object(), call.arg_ref(0)];
        let taken = native_raw(k.engine(), c"", 0, &held, |call| {
          with!(call, k, {
            let promise = k.recorded(&call)?.slot(1).get(k.engine()).into_value(k.ctx);
            let (ctx, done) = (k.ctx.clone(), call.held(1));
            routine::start(k.ctx, async move {
              let error = match settle(promise).await {
                Ok(_) => Ok(Value::new_null(ctx.clone())),
                Err(error) => caught(&ctx, error),
              };
              let told = error.and_then(|error| {
                let streams = super::streams(&ctx)?;
                let k = K { ctx: &ctx, s: &streams };
                k.tick_call(Ref::of(&done), &[Ref::of(&error)])
              });
              if let Err(error) = told {
                crate::uncaught::report_error(&ctx, &error);
              }
            });
          });
          call.undefined()
        })?;
        k.call(call.held_ref(1), &[taken.by_ref()])?;
      });
      call.undefined()
    })?
    .into_value(k.ctx),
  )?;
  let made = own(k, duplex::new(k, Some(&options))?);
  state.slot(0).put(made.by_ref().to_own());
  Ok(made)
}

// A duplex over a readable and a writable, either of which may be missing.
const DUPLEX: usize = 0;
const READABLE: usize = 1;
const WRITABLE: usize = 2;
const ON_DRAIN: usize = 3;
const ON_FINISH: usize = 4;
const ON_CLOSE: usize = 5;
/// It waits for `readable` before it reads on.
const READS: u32 = 1;
const CLOSED: u32 = 1 << 1;

/// Call what waits in a slot, once.
fn call_waiting(k: K<'_, '_>, record: &Rec<'_>, at: usize, args: &[Ref<'_, '_>]) -> Result<bool> {
  let waiting = record.slot(at).take(k.engine());
  if waiting.by_ref().is_function() {
    k.call(waiting.by_ref(), args)?;
    return Ok(true);
  }
  Ok(false)
}

/// One side is over.
fn side_over(k: K<'_, '_>, record: &Rec<'_>, error: Ref<'_, '_>) -> Result<()> {
  record.mark(CLOSED, true);
  if !call_waiting(k, record, ON_CLOSE, &[error])? && error.is_true() {
    let made = record.slot(DUPLEX).get(k.engine());
    made.by_ref().invoke(k.s.n.destroy.id(), &[error])?;
  }
  Ok(())
}

/// What a duplex writes to another stream, and hears of it.
fn write_side(k: K<'_, '_>, record: &Rec<'_>, made: Ref<'_, '_>, writable: Ref<'_, '_>) -> Result<()> {
  let n = &k.s.n;
  let write = k.over(record, 3, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let writable = record.slot(WRITABLE).get(k.engine());
      let more = writable
        .by_ref()
        .invoke(k.s.n.write.id(), &[call.arg_ref(0), call.arg_ref(1)])?;
      if more.by_ref().is_true() {
        k.call(call.arg_ref(2), &[])?;
      } else {
        record.slot(ON_DRAIN).put(call.arg_ref(2).to_own());
      }
    });
    call.undefined()
  })?;
  made.set(n.write_.id(), write)?;
  let last = k.over(record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let writable = record.slot(WRITABLE).get(k.engine());
      writable.by_ref().invoke(k.s.n.end.id(), &[])?;
      record.slot(ON_FINISH).put(call.arg_ref(0).to_own());
    });
    call.undefined()
  })?;
  made.set(n.final_.id(), last)?;
  let drain = k.over(record, 0, |call| {
    with!(call, k, call_waiting(k, &k.recorded(&call)?, ON_DRAIN, &[])?);
    call.undefined()
  })?;
  k.on(writable, &n.drain, drain.by_ref())
}

fn join<'a>(k: K<'a, '_>, readable: Option<Ref<'_, '_>>, writable: Option<Ref<'_, '_>>) -> Result<Own<'a>> {
  let n = &k.s.n;
  let mut readable = readable.map(|readable| k.here(readable).to_own());
  if let Some(old) = &readable
    && !look(k, old.by_ref()).can(n.read.id())?
  {
    readable = Some(readable::wrapped(k, old.by_ref(), None)?);
  }
  let nothing = k.engine().undefined();
  let r = readable.as_ref().map_or_else(|| nothing.by_ref(), Own::by_ref);
  let w = writable.map_or_else(|| nothing.by_ref(), |writable| k.here(writable));
  let (reads, writes) = (is_readable(k, r)? == Some(true), is_writable(k, w)? == Some(true));
  let options = options(
    k,
    &[
      ("readableObjectMode", look(k, r).is(n.readable_object_mode.id())?),
      ("writableObjectMode", look(k, w).is(n.writable_object_mode.id())?),
      ("readable", reads),
      ("writable", writes),
    ],
  )?;
  let made = own(k, duplex::new(k, Some(&options))?);
  let record = k.record(6)?;
  record.slot(DUPLEX).put(made.by_ref().to_own());
  record.slot(READABLE).put(r.to_own());
  record.slot(WRITABLE).put(w.to_own());
  if writes {
    let over = k.over(&record, 1, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let error = call.arg_ref(0);
        if error.is_true() {
          destroyer(k, record.slot(READABLE).get(k.engine()).by_ref(), error)?;
        }
        side_over(k, &record, error)?;
      });
      call.undefined()
    })?;
    eos(k, w, None, over.by_ref())?;
    write_side(k, &record, made.by_ref(), w)?;
    let finish = k.over(&record, 0, |call| {
      with!(call, k, call_waiting(k, &k.recorded(&call)?, ON_FINISH, &[])?);
      call.undefined()
    })?;
    k.on(w, &n.finish, finish.by_ref())?;
  }
  if reads {
    let over = k.over(&record, 1, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        let error = call.arg_ref(0);
        if error.is_true() {
          destroyer(k, record.slot(WRITABLE).get(k.engine()).by_ref(), error)?;
        }
        side_over(k, &record, error)?;
      });
      call.undefined()
    })?;
    eos(k, r, None, over.by_ref())?;
    let on_readable = k.over(&record, 0, |call| {
      with!(call, k, {
        let record = k.recorded(&call)?;
        if record.has(READS) {
          record.mark(READS, false);
          read_on(k, &record)?;
        }
      });
      call.undefined()
    })?;
    k.on(r, &n.readable, on_readable.by_ref())?;
    let ended = k.over(&record, 0, |call| {
      with!(call, k, {
        let made = k.recorded(&call)?.slot(DUPLEX).get(k.engine());
        call_push(k, made.by_ref(), k.engine().null().by_ref())?;
      });
      call.undefined()
    })?;
    k.on(r, &n.end, ended.by_ref())?;
    let read = k.over(&record, 0, |call| {
      with!(call, k, read_on(k, &k.recorded(&call)?)?);
      call.undefined()
    })?;
    made.by_ref().set(n.read_.id(), read)?;
  }
  let destroy = k.over(&record, 2, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let mut error = k.here(call.arg_ref(0)).to_own();
      if !error.by_ref().is_true() && !record.has(CLOSED) {
        error = k.abort_error(None)?;
      }
      record.mark(READS, false);
      record.slot(ON_DRAIN).clear(k.engine());
      record.slot(ON_FINISH).clear(k.engine());
      if record.has(CLOSED) {
        k.call(call.arg_ref(1), &[error.by_ref()])?;
      } else {
        record.slot(ON_CLOSE).put(call.arg_ref(1).to_own());
        for at in [WRITABLE, READABLE] {
          destroyer(k, record.slot(at).get(k.engine()).by_ref(), error.by_ref())?;
        }
      }
    });
    call.undefined()
  })?;
  made.by_ref().set(n.destroy_.id(), destroy)?;
  Ok(made)
}

fn read_on(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  let (made, readable) = (
    record.slot(DUPLEX).get(k.engine()),
    record.slot(READABLE).get(k.engine()),
  );
  loop {
    let Some(chunk) = call_read(k, readable.by_ref(), None)? else {
      record.mark(READS, true);
      return Ok(());
    };
    if !call_push(k, made.by_ref(), chunk.by_ref())? {
      return Ok(());
    }
  }
}

const OPEN: u32 = 1 << 2;

/// `compose(...streams)`
fn compose<'a, 'js>(k: K<'a, 'js>, given: Vec<Value<'js>>) -> Result<Own<'a>> {
  let n = &k.s.n;
  if given.is_empty() {
    return Err(check::missing(k.ctx, &["streams"]));
  }
  if let [only] = given.as_slice() {
    return duplexify(k, Ref::of(only), "body");
  }
  let mut streams = given.clone();
  let end = streams.len() - 1;
  for at in [0, end] {
    if streams[at].is_function() {
      streams[at] = duplexify(k, Ref::of(&streams[at]), "body")?.into_value(k.ctx);
    }
  }
  for (at, stream) in streams.iter().enumerate() {
    let stream = Ref::of(stream);
    if !is_node(k, stream)? && !is_web(k, stream)? {
      continue;
    }
    let transform = is_transform_web(k, stream)?;
    let reads = transform || is_readable(k, stream)? == Some(true) || is_readable_web(k, stream)?;
    let writes = transform || is_writable(k, stream)? == Some(true) || is_writable_web(k, stream)?;
    let what = if at < end && !reads {
      "must be readable"
    } else if at > 0 && !writes {
      "must be writable"
    } else {
      continue;
    };
    let shown: String = crate::node::util::inspect_function(k.ctx)?.call((given[at].clone(),))?;
    let message = format!("The argument 'streams[{at}]' {what}. Received {shown}");
    return Err(coded(k.ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message));
  }
  let record = k.record(6)?;
  let finished = k.over(&record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let error = call.arg_ref(0);
      record.mark(CLOSED, true);
      if !call_waiting(k, &record, ON_CLOSE, &[error])? {
        let made = record.slot(DUPLEX).get(k.engine());
        if error.is_true() {
          made.by_ref().invoke(k.s.n.destroy.id(), &[error])?;
        } else if !record.has(OPEN) {
          made.by_ref().invoke(k.s.n.destroy.id(), &[])?;
        }
      }
    });
    call.undefined()
  })?;
  let head = streams[0].clone();
  let head = Ref::of(&head);
  let tail = pipeline::with_callback(k, streams, finished.by_ref())?;
  let tail = tail.by_ref();
  let (head_web, tail_web) = (is_transform_web(k, head)?, is_transform_web(k, tail)?);
  let writes = head_web || is_writable(k, head)? == Some(true) || is_writable_web(k, head)?;
  let reads = tail_web || is_readable(k, tail)? == Some(true) || is_readable_web(k, tail)?;
  record.mark(OPEN, writes || reads);
  let options = options(
    k,
    &[
      ("writableObjectMode", look(k, head).is(n.writable_object_mode.id())?),
      ("readableObjectMode", look(k, tail).is(n.readable_object_mode.id())?),
      ("writable", writes),
      ("readable", reads),
    ],
  )?;
  let made = own(k, duplex::new(k, Some(&options))?);
  let made_ref = made.by_ref();
  record.slot(DUPLEX).put(made_ref.to_own());
  record.slot(READABLE).put(tail.to_own());
  record.slot(WRITABLE).put(head.to_own());
  if writes {
    if is_node(k, head)? {
      write_side(k, &record, made_ref, head)?;
    } else {
      let writable = if head_web {
        look(k, head).get(n.writable.id())?
      } else {
        head.to_own()
      };
      let writer = writable.by_ref().invoke(n.get_writer.id(), &[])?;
      write_to_web(k, &record, made_ref, writer.by_ref())?;
    }
    let over = k.over(&record, 0, |call| {
      with!(call, k, call_waiting(k, &k.recorded(&call)?, ON_FINISH, &[])?);
      call.undefined()
    })?;
    let read = if tail_web {
      look(k, tail).get(n.readable.id())?
    } else {
      tail.to_own()
    };
    eos(k, read.by_ref(), None, over.by_ref())?;
  }
  if reads {
    if is_node(k, tail)? {
      read_side(k, &record, made_ref, tail)?;
    } else {
      let readable = if tail_web {
        look(k, tail).get(n.readable.id())?
      } else {
        tail.to_own()
      };
      let reader = readable.by_ref().invoke(n.get_reader.id(), &[])?;
      read_from_web(k, made_ref, reader.by_ref())?;
    }
  }
  let destroy = k.over(&record, 2, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let mut error = k.here(call.arg_ref(0)).to_own();
      if !error.by_ref().is_true() && !record.has(CLOSED) {
        error = k.abort_error(None)?;
      }
      record.slot(ON_DRAIN).clear(k.engine());
      record.slot(ON_FINISH).clear(k.engine());
      if !record.has(CLOSED) {
        record.slot(ON_CLOSE).put(call.arg_ref(1).to_own());
      }
      let closed = record.has(CLOSED);
      let tail = record.slot(READABLE).get(k.engine());
      if is_node(k, tail.by_ref())? {
        destroyer(k, tail.by_ref(), error.by_ref())?;
      }
      if closed {
        k.call(call.arg_ref(1), &[error.by_ref()])?;
      }
    });
    call.undefined()
  })?;
  made_ref.set(n.destroy_.id(), destroy)?;
  Ok(made)
}

fn read_side(k: K<'_, '_>, record: &Rec<'_>, made: Ref<'_, '_>, tail: Ref<'_, '_>) -> Result<()> {
  let n = &k.s.n;
  let read = k.over(record, 0, |call| {
    with!(call, k, {
      let tail = k.recorded(&call)?.slot(READABLE).get(k.engine());
      tail.by_ref().invoke(k.s.n.resume.id(), &[])?;
    });
    call.undefined()
  })?;
  made.set(n.read_.id(), read)?;
  let data = k.over(record, 1, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let made = record.slot(DUPLEX).get(k.engine());
      if !call_push(k, made.by_ref(), call.arg_ref(0))? {
        let tail = record.slot(READABLE).get(k.engine());
        tail.by_ref().invoke(k.s.n.pause.id(), &[])?;
      }
    });
    call.undefined()
  })?;
  k.on(tail, &n.data, data.by_ref())?;
  let end = k.over(record, 0, |call| {
    with!(call, k, {
      let made = k.recorded(&call)?.slot(DUPLEX).get(k.engine());
      call_push(k, made.by_ref(), k.engine().null().by_ref())?;
    });
    call.undefined()
  })?;
  k.on(tail, &n.end, end.by_ref())?;
  let error = k.over(record, 1, |call| {
    with!(call, k, {
      let made = k.recorded(&call)?.slot(DUPLEX).get(k.engine());
      if !look(k, made.by_ref()).is(k.s.n.destroyed.id())? {
        made.by_ref().invoke(k.s.n.destroy.id(), &[call.arg_ref(0)])?;
      }
    });
    call.undefined()
  })?;
  k.on(tail, &n.error, error.by_ref())
}

/// Write to a writer of the web's, waiting for it to be ready.
fn write_to_web(k: K<'_, '_>, record: &Rec<'_>, made: Ref<'_, '_>, writer: Ref<'_, '_>) -> Result<()> {
  let held = [record.object(), writer];
  let write = native_raw(k.engine(), c"", 3, &held, |call| {
    let (ctx, chunk, done) = (call.ctx().clone(), call.arg(0), call.arg(2));
    let writer: Object<'_> = call.held_as(1)?;
    routine::start(call.ctx(), async move {
      let wrote = async || -> Result<()> {
        settle(writer.read("ready")?).await?;
        pipeline::quietly(&apply(&writer.read("write")?, writer.as_value(), &[chunk])?)
      };
      tell(&ctx, &done, wrote().await);
    });
    call.undefined()
  })?;
  made.set(k.s.n.write_.id(), write)?;
  let last = native_raw(k.engine(), c"", 1, &held, |call| {
    let (ctx, done, record) = (call.ctx().clone(), call.arg(0), call.held(0));
    let writer: Object<'_> = call.held_as(1)?;
    routine::start(call.ctx(), async move {
      let closed = async || -> Result<()> {
        settle(writer.read("ready")?).await?;
        pipeline::quietly(&apply(&writer.read("close")?, writer.as_value(), &[])?)?;
        let streams = super::streams(&ctx)?;
        let k = K { ctx: &ctx, s: &streams };
        if let Some(record) = k.s.records.of(Ref::of(&record).to_own()) {
          record.slot(ON_FINISH).put(Ref::of(&done).to_own());
        }
        Ok(())
      };
      if let Err(error) = closed().await {
        tell(&ctx, &done, Err(error));
      }
    });
    call.undefined()
  })?;
  made.set(k.s.n.final_.id(), last)
}

/// Call a callback with how something went.
pub(super) fn tell<'js>(ctx: &rquickjs::Ctx<'js>, done: &Value<'js>, went: Result<()>) {
  let nothing = Value::new_undefined(ctx.clone());
  let told = match went {
    Ok(()) => apply(done, &nothing, &[]),
    Err(error) => caught(ctx, error).and_then(|error| apply(done, &nothing, &[error])),
  };
  if let Err(error) = told {
    crate::uncaught::report_error(ctx, &error);
  }
}

fn read_from_web(k: K<'_, '_>, made: Ref<'_, '_>, reader: Ref<'_, '_>) -> Result<()> {
  let read = native_raw(k.engine(), c"", 0, &[reader], |call| {
    let (ctx, stream) = (call.ctx().clone(), call.this());
    let reader: Object<'_> = call.held_as(0)?;
    routine::start(call.ctx(), async move {
      let read = async || -> Result<()> {
        loop {
          let step = settle(apply(&reader.read("read")?, reader.as_value(), &[])?).await?;
          let Some(step) = step.as_object() else {
            return Ok(());
          };
          let done = check::truthy(&step.read("done")?)?;
          let value: Value<'_> = step.read("value")?;
          let streams = super::streams(&ctx)?;
          let k = K { ctx: &ctx, s: &streams };
          if done {
            call_push(k, Ref::of(&stream), k.engine().null().by_ref())?;
            return Ok(());
          }
          if !call_push(k, Ref::of(&stream), Ref::of(&value))? {
            return Ok(());
          }
        }
      };
      // A failure is told by the end of the pipeline.
      if read().await.is_err() {
        let _ = ctx.catch();
      }
    });
    call.undefined()
  })?;
  made.set(k.s.n.read_.id(), read)
}

/// `readable.compose(stream, options)`
pub(super) fn compose_onto<'a, 'js>(k: K<'a, 'js>, call: &Call<'_, 'js>) -> Result<Own<'a>> {
  let given = call.arg(1);
  let mut signal = None;
  if !given.is_undefined() && !given.is_null() {
    let options = check::object(k.ctx, &given, "options")?;
    let value: Value<'js> = options.read("signal")?;
    if !value.is_null() {
      signal = check::abort_signal(k.ctx, &value, "options.signal")?;
    }
  }
  let made = compose(k, vec![call.this(), call.arg(0)])?;
  if let Some(signal) = signal {
    super::utils::add_abort_signal(k, Ref::of(signal.as_value()), made.by_ref())?;
  }
  Ok(made)
}

pub(super) fn define(exports: &Object<'_>) -> Result<()> {
  crate::utils::native::methods(
    exports,
    true,
    &[("compose", 0, |call| {
      with!(call, k, compose(k, call.args(0)).map(|made| call.give(made)))
    })],
  )
}
