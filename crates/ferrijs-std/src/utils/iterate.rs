use rquickjs::atom::PredefinedAtom;
use rquickjs::function::This;
use rquickjs::{Ctx, Function, Object, Result, Value};

use super::routine::settle;

/// What `for await` walks: an async iterable, or a plain one whose values may
/// be promises. Left early, it tells the iterator so, as the loop would.
pub struct Iterated<'js> {
  iterator: Object<'js>,
  next: Function<'js>,
  over: bool,
  /// Whether its values come as they are, and not as promises for them.
  is_async: bool,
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
    let (method, is_async) = match method(PredefinedAtom::SymbolAsyncIterator)? {
      Some(method) => (method, true),
      None => (method(PredefinedAtom::SymbolIterator)?.ok_or_else(not_iterable)?, false),
    };
    let iterator: Object<'js> = method.call((This(object),))?;
    Ok(Self {
      next: iterator.get(PredefinedAtom::Next)?,
      iterator,
      over: false,
      is_async,
    })
  }

  pub async fn next(&mut self) -> Result<Option<Value<'js>>> {
    // An iterator that fails has ended itself.
    let was = std::mem::replace(&mut self.over, true);
    let step: Value<'js> = self.next.call((This(self.iterator.clone()),))?;
    let step: Object<'js> = settle(step).await?.get()?;
    if step.get::<_, bool>(PredefinedAtom::Done)? {
      return Ok(None);
    }
    let mut value: Value<'js> = step.get(PredefinedAtom::Value)?;
    if !self.is_async {
      value = settle(value).await?;
    }
    self.over = was;
    Ok(Some(value))
  }
}

impl Drop for Iterated<'_> {
  fn drop(&mut self) {
    if self.over {
      return;
    }
    let ctx = self.iterator.ctx().clone();
    if crate::ending::is_over(&ctx) {
      return;
    }
    // The error that led here is still pending, and is the one to tell of.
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
