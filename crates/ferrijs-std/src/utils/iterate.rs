use rquickjs::atom::PredefinedAtom;
use rquickjs::function::This;
use rquickjs::promise::MaybePromise;
use rquickjs::{Ctx, Function, Object, Result, Value};

/// What `for await` walks: an async iterable, or a plain one whose values may
/// be promises. Left early, it tells the iterator so, as the loop would.
pub struct Iterated<'js> {
  iterator: Object<'js>,
  next: Function<'js>,
  over: bool,
}

impl<'js> Iterated<'js> {
  pub fn of(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Self> {
    let not_iterable = || rquickjs::Exception::throw_type(ctx, "value is not async iterable");
    let object = match value.as_object() {
      Some(object) => object.clone(),
      // A string is iterable, and nothing else that is no object.
      None if value.is_string() => ctx
        .globals()
        .get::<_, Function<'js>>("Object")?
        .call((value.clone(),))?,
      None => return Err(not_iterable()),
    };
    let method = |atom: PredefinedAtom| -> Result<Option<Function<'js>>> {
      Ok(object.get::<_, Value<'js>>(atom)?.into_function())
    };
    let method = match method(PredefinedAtom::SymbolAsyncIterator)? {
      Some(method) => method,
      None => method(PredefinedAtom::SymbolIterator)?.ok_or_else(not_iterable)?,
    };
    let iterator: Object<'js> = method.call((This(object),))?;
    Ok(Self {
      next: iterator.get(PredefinedAtom::Next)?,
      iterator,
      over: false,
    })
  }

  pub async fn next(&mut self) -> Result<Option<Value<'js>>> {
    let step: MaybePromise<'js> = self.next.call((This(self.iterator.clone()),))?;
    // An iterator that fails has ended itself.
    let was = std::mem::replace(&mut self.over, true);
    let step: Object<'js> = step.into_future().await?;
    if step.get::<_, bool>(PredefinedAtom::Done)? {
      return Ok(None);
    }
    let value: MaybePromise<'js> = step.get(PredefinedAtom::Value)?;
    let value = value.into_future().await?;
    self.over = was;
    Ok(Some(value))
  }
}

impl Drop for Iterated<'_> {
  fn drop(&mut self) {
    if self.over {
      return;
    }
    // The error that led here is still pending, and is the one to tell of.
    let ctx = self.iterator.ctx().clone();
    let pending = ctx.catch();
    if let Ok(Some(end)) = self.iterator.get::<_, Value<'_>>("return").map(Value::into_function) {
      let _ = end.call::<_, Value<'_>>((This(self.iterator.clone()),));
      let _ = ctx.catch();
    }
    if !pending.is_null() && !pending.is_undefined() {
      let _ = ctx.throw(pending);
    }
  }
}
