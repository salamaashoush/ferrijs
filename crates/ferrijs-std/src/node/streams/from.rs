//! `Readable.from`: whatever can be iterated, as a stream.

use rquickjs::{Object, Result, Value};

use super::readable::call_push;
use super::utils::look;
use super::{K, Rec, duplex, readable, with};
use crate::node::check;
use crate::utils::literal::Literal as _;
use crate::utils::native::caught;
use crate::utils::raw::{Own, Ref};
use crate::utils::routine;

const STREAM: usize = 0;
const ITERATOR: usize = 1;
const DESTROY: usize = 2;

const ASYNC: u32 = 1;
const READING: u32 = 1 << 1;
/// A plain iterator whose values turned out to be promises.
const PROMISES: u32 = 1 << 2;

/// `kind` is the prototype of the class to make: a readable's, or a duplex's.
pub(super) fn from<'a, 'js>(
  k: K<'a, 'js>,
  kind: &Object<'js>,
  source: Ref<'_, '_>,
  options: Option<&Object<'js>>,
) -> Result<Own<'a>> {
  let source = k.here(source);
  let given = Object::new(k.ctx.clone())?;
  given.write("objectMode", true)?;
  let whole = source.is_string() || k.is_buffer(source)?;
  if !whole {
    given.write("highWaterMark", 1)?;
  }
  if let Some(options) = options {
    for entry in options.props::<Value<'js>, Value<'js>>() {
      let (name, value) = entry?;
      given.set(name, value)?;
    }
  }
  let make = |options: &Object<'js>| -> Result<Object<'js>> {
    let made = Object::new_proto(k.ctx.clone(), Some(kind))?;
    if *kind == k.s.readable {
      readable::init(k, &made, Some(options))?;
    } else {
      duplex::init(k, &made, Some(options))?;
    }
    Ok(made)
  };
  let record = k.record(3)?;
  if whole {
    // As one chunk, not letter by letter.
    record.slot(ITERATOR).put(source.to_own());
    let read = k.over(&record, 0, |call| {
      with!(call, k, {
        let chunk = k.recorded(&call)?.slot(ITERATOR).get(k.engine());
        call_push(k, call.this_ref(), chunk.by_ref())?;
        call_push(k, call.this_ref(), k.engine().null().by_ref())?;
      });
      call.undefined()
    })?;
    given.write("read", read.into_value(k.ctx))?;
    return Ok(Own::from_value(make(&given)?.into_value(), k.engine()));
  }
  let symbols = &k.s.symbols;
  let (method, is_async) = {
    let method = look(k, source).get(symbols.async_iterator.id())?;
    if method.by_ref().is_true() {
      (method, true)
    } else {
      (look(k, source).get(symbols.iterator.id())?, false)
    }
  };
  if !method.by_ref().is_true() {
    return Err(check::invalid_type(
      k.ctx,
      "iterable",
      "an instance of Iterable",
      &source.to_value(k.ctx),
    ));
  }
  let iterator = method.by_ref().call(source, &[])?;
  let made = make(&given)?;
  let stream = Ref::of(made.as_value());
  record.slot(STREAM).put(stream.to_own());
  record.slot(ITERATOR).put(iterator);
  record.slot(DESTROY).put(stream.get(k.s.n.destroy_.id())?);
  record.mark(ASYNC, is_async);
  let read = k.over(&record, 0, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      if !record.mark_once(READING) {
        advance(k, &record)?;
      }
    });
    call.undefined()
  })?;
  stream.set(k.s.n.read_.id(), read)?;
  let destroy = k.over(&record, 2, |call| {
    with!(call, k, {
      let record = k.recorded(&call)?;
      let own = record.slot(DESTROY).get(k.engine());
      let own = own.by_ref();
      let (error, done) = (call.arg_ref(0), call.arg_ref(1));
      let next = crate::utils::native::native_raw(k.engine(), c"", 1, &[record.object(), error, done], |call| {
        with!(call, k, {
          let record = k.recorded(&call)?;
          let error = if call.arg_ref(0).is_true() {
            call.arg_ref(0)
          } else {
            call.held_ref(1)
          };
          close(k, &record, error, call.held_ref(2));
        });
        call.undefined()
      })?;
      own.call(k.here(call.this_ref()), &[error, next.by_ref()])?;
    });
    call.undefined()
  })?;
  stream.set(k.s.n.destroy_.id(), destroy)?;
  Ok(Own::from_value(made.into_value(), k.engine()))
}

fn null_value<'a>(k: K<'a, '_>) -> Result<Own<'a>> {
  k.error(
    "TypeError",
    "ERR_STREAM_NULL_VALUES",
    "May not write null values to stream",
  )
}

/// Take values until the stream has enough.
fn advance(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  if let Err(error) = advance_or_fail(k, record) {
    let error = k.caught(error)?;
    return fail(k, record, error.by_ref());
  }
  Ok(())
}

fn fail(k: K<'_, '_>, record: &Rec<'_>, error: Ref<'_, '_>) -> Result<()> {
  let stream = record.slot(STREAM).get(k.engine());
  stream.by_ref().invoke(k.s.n.destroy.id(), &[error])?;
  Ok(())
}

fn advance_or_fail(k: K<'_, '_>, record: &Rec<'_>) -> Result<()> {
  let iterator = record.slot(ITERATOR).get(k.engine());
  loop {
    let step = iterator.by_ref().invoke(k.s.n.next.id(), &[])?;
    if record.has(ASYNC) {
      return wait(k, record, step.by_ref(), stepped);
    }
    if !take(k, record, step.by_ref())? {
      return Ok(());
    }
  }
}

type Settled = fn(K<'_, '_>, &Rec<'_>, Ref<'_, '_>) -> Result<()>;

/// Go on with what a promise comes to.
fn wait(k: K<'_, '_>, record: &Rec<'_>, promise: Ref<'_, '_>, then: Settled) -> Result<()> {
  let promise = if promise.is_promise() {
    k.here(promise).to_own()
  } else {
    k.engine().settled(promise, true)?
  };
  let is_step = std::ptr::fn_addr_eq(then, stepped as Settled);
  let kept = k.over(
    record,
    1,
    if is_step {
      |call| {
        with!(call, k, settled(k, &k.recorded(&call)?, call.arg_ref(0), stepped)?);
        call.undefined()
      }
    } else {
      |call| {
        with!(call, k, settled(k, &k.recorded(&call)?, call.arg_ref(0), resolved)?);
        call.undefined()
      }
    },
  )?;
  let broken = k.over(record, 1, |call| {
    with!(call, k, fail(k, &k.recorded(&call)?, call.arg_ref(0))?);
    call.undefined()
  })?;
  if crate::node::async_context::frame(k.ctx).is_undefined() {
    promise.by_ref().then(kept.by_ref(), broken.by_ref())?;
  } else {
    promise
      .by_ref()
      .invoke(k.s.n.then.id(), &[kept.by_ref(), broken.by_ref()])?;
  }
  Ok(())
}

fn settled(k: K<'_, '_>, record: &Rec<'_>, value: Ref<'_, '_>, then: Settled) -> Result<()> {
  if let Err(error) = then(k, record, value) {
    let error = k.caught(error)?;
    return fail(k, record, error.by_ref());
  }
  Ok(())
}

/// `next` of an asynchronous iterator came to this.
fn stepped(k: K<'_, '_>, record: &Rec<'_>, step: Ref<'_, '_>) -> Result<()> {
  if take(k, record, step)? {
    return advance_or_fail(k, record);
  }
  Ok(())
}

/// A value that was a promise came to this.
fn resolved(k: K<'_, '_>, record: &Rec<'_>, value: Ref<'_, '_>) -> Result<()> {
  if give(k, record, value)? {
    return advance_or_fail(k, record);
  }
  Ok(())
}

/// Take one step's value. Answers whether to go on at once.
fn take(k: K<'_, '_>, record: &Rec<'_>, step: Ref<'_, '_>) -> Result<bool> {
  if !step.is_object() {
    return Err(rquickjs::Exception::throw_type(
      k.ctx,
      "the iterator's result is not an object",
    ));
  }
  let step = k.here(step);
  if step.get(k.s.n.done.id())?.by_ref().is_true() {
    let stream = record.slot(STREAM).get(k.engine());
    call_push(k, stream.by_ref(), k.engine().null().by_ref())?;
    return Ok(false);
  }
  let value = step.get(k.s.n.value.id())?;
  let value = value.by_ref();
  if !record.has(ASYNC) && value.is_object() && look(k, value).can(k.s.n.then.id())? {
    record.mark(PROMISES, true);
    wait(k, record, value, resolved)?;
    return Ok(false);
  }
  give(k, record, value)
}

fn give(k: K<'_, '_>, record: &Rec<'_>, value: Ref<'_, '_>) -> Result<bool> {
  if value.is_null() {
    record.mark(READING, false);
    return Err(k.throw(null_value(k)?));
  }
  let stream = record.slot(STREAM).get(k.engine());
  let more = call_push(k, stream.by_ref(), value)?;
  if !more {
    record.mark(READING, false);
  }
  Ok(more)
}

/// Let the iterator go, telling it why, and then call `done`.
fn close(k: K<'_, '_>, record: &Rec<'_>, error: Ref<'_, '_>, done: Ref<'_, '_>) {
  let ctx = k.ctx.clone();
  let iterator = record.slot(ITERATOR).get(k.engine()).into_value(k.ctx);
  let (error, done) = (error.to_value(k.ctx), done.to_value(k.ctx));
  routine::start(k.ctx, async move {
    let closed = let_go(&iterator, &error).await;
    let told = (|| {
      let streams = super::streams(&ctx)?;
      let k = K { ctx: &ctx, s: &streams };
      let mut last = Ref::of(&error).to_own();
      if let Err(failed) = closed {
        let failed = caught(&ctx, failed)?;
        last = k.both_errors(Ref::of(&error), Ref::of(&failed))?;
      }
      k.tick_call(Ref::of(&done), &[last.by_ref()])
    })();
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
}

async fn let_go<'js>(iterator: &Value<'js>, error: &Value<'js>) -> Result<()> {
  let ctx = iterator.ctx();
  let Some(object) = iterator.as_object() else {
    return Ok(());
  };
  let ask = async |name: &str, args: &[Value<'js>]| -> Result<Option<bool>> {
    let method: Value<'js> = object.get(name)?;
    if !method.is_function() {
      return Ok(None);
    }
    let step = crate::utils::native::apply(&method, iterator, args)?;
    let step = routine::settle(step).await?;
    let Some(step) = step.as_object() else {
      return Err(rquickjs::Exception::throw_type(
        ctx,
        "the iterator's result is not an object",
      ));
    };
    let done = check::truthy(&step.read("done")?)?;
    routine::settle(step.read("value")?).await?;
    Ok(Some(done))
  };
  if !error.is_undefined() && !error.is_null() && ask("throw", std::slice::from_ref(error)).await? == Some(true) {
    return Ok(());
  }
  ask("return", &[]).await?;
  Ok(())
}
