//! `PerformanceObserver`, for the marks and measures there are.

use std::cell::RefCell;

use rquickjs::class::Trace;
use rquickjs::function::Opt;
use rquickjs::{Array, Class, Ctx, Function, JsLifetime, Object, Result, Value};

use super::performance::{Buffered, MARK, MEASURE, chosen};
use crate::exceptions::{DOMException, DOMExceptionName};
use crate::node::check;
use crate::utils::native::apply;

const TYPES: [&str; 2] = [MARK, MEASURE];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
  ByType,
  ByTypes,
}

/// Those that observe. Each is also held by whatever dispatches to it.
#[derive(Default)]
struct Observers<'js>(RefCell<Vec<Class<'js, PerformanceObserver<'js>>>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Observers<'js> {
  type Changed<'to> = Observers<'to>;
}

/// Tell whoever observes entries of this kind, once the script is done.
pub(super) fn enqueue<'js>(ctx: &Ctx<'js>, entry: &Buffered<'js>) {
  let Some(observers) = ctx.userdata::<Observers<'js>>() else {
    return;
  };
  for observer in observers.0.borrow().iter() {
    let mut own = observer.borrow_mut();
    if own.types.contains(&entry.kind()) {
      own.entries.push(entry.clone());
      queue(ctx, observer, &mut own);
    }
  }
}

fn queue<'js>(ctx: &Ctx<'js>, observer: &Class<'js, PerformanceObserver<'js>>, own: &mut PerformanceObserver<'js>) {
  if std::mem::replace(&mut own.is_pending, true) {
    return;
  }
  let (ctx, observer) = (ctx.clone(), observer.clone());
  ctx.clone().spawn(async move {
    crate::background::turn(&ctx).await;
    if let Err(error) = dispatch(&ctx, &observer) {
      crate::uncaught::report_error(&ctx, &error);
    }
    crate::uncaught::drain(&ctx);
  });
}

fn dispatch<'js>(ctx: &Ctx<'js>, observer: &Class<'js, PerformanceObserver<'js>>) -> Result<()> {
  let (entries, callback) = {
    let mut own = observer.borrow_mut();
    // `disconnect` takes it back.
    if !std::mem::take(&mut own.is_pending) || own.types.is_empty() {
      return Ok(());
    }
    (std::mem::take(&mut own.entries), own.callback.clone())
  };
  let list = PerformanceObserverEntryList { entries };
  let list = Class::instance(ctx.clone(), list)?.into_value();
  let nothing = Value::new_undefined(ctx.clone());
  apply(callback.as_value(), &nothing, &[list, observer.clone().into_value()]).map(drop)
}

pub(super) fn define(globals: &Object<'_>) -> Result<()> {
  Class::<PerformanceObserver<'_>>::define(globals)?;
  Class::<PerformanceObserverEntryList<'_>>::define(globals)
}

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct PerformanceObserver<'js> {
  callback: Function<'js>,
  entries: Vec<Buffered<'js>>,
  #[qjs(skip_trace)]
  types: Vec<&'static str>,
  #[qjs(skip_trace)]
  asked: Option<Asked>,
  #[qjs(skip_trace)]
  is_pending: bool,
}

type This<'js> = rquickjs::function::This<Class<'js, PerformanceObserver<'js>>>;

fn change(ctx: &Ctx<'_>, to: &str) -> rquickjs::Error {
  let message = format!("PerformanceObserver can not change to {to}");
  let name = DOMExceptionName::InvalidModificationError;
  let error = DOMException::new_with_name(ctx, name, message).and_then(|error| Class::instance(ctx.clone(), error));
  match error {
    Ok(error) => ctx.throw(error.into_value()),
    Err(error) => error,
  }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> PerformanceObserver<'js> {
  #[qjs(constructor)]
  fn new(ctx: Ctx<'js>, callback: Opt<Value<'js>>) -> Result<Self> {
    let callback = callback.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
    check::function(&ctx, &callback, "callback")?;
    Ok(Self {
      callback: callback.get()?,
      entries: Vec::new(),
      types: Vec::new(),
      asked: None,
      is_pending: false,
    })
  }

  fn observe(this: This<'js>, ctx: Ctx<'js>, options: Opt<Value<'js>>) -> Result<()> {
    let options = match options.0.filter(|options| !options.is_undefined()) {
      Some(options) => check::object(&ctx, &options, "options")?,
      None => Object::new(ctx.clone())?,
    };
    let (types, kind): (Value<'js>, Value<'js>) = (options.get("entryTypes")?, options.get("type")?);
    let is_given = |value: &Value<'js>| !value.is_undefined() && !value.is_null();
    if types.is_undefined() && kind.is_undefined() {
      return Err(check::missing(&ctx, &["options.entryTypes", "options.type"]));
    }
    if is_given(&types) && is_given(&kind) {
      let reason = "options.entryTypes can not set with options.type together";
      return Err(check::invalid_value(
        &ctx,
        "TypeError",
        "options.entryTypes",
        &types,
        reason,
      ));
    }
    let asked = this.0.borrow().asked;
    let asked = match asked {
      None if kind.is_undefined() => Asked::ByTypes,
      None => Asked::ByType,
      Some(Asked::ByType) if !types.is_undefined() => return Err(change(&ctx, "multiple observations")),
      Some(Asked::ByTypes) if !kind.is_undefined() => return Err(change(&ctx, "single observation")),
      Some(asked) => asked,
    };
    this.0.borrow_mut().asked = Some(asked);
    let wanted = match asked {
      Asked::ByType => vec![kind],
      Asked::ByTypes => {
        let Some(list) = types.as_array() else {
          return Err(check::invalid_type(&ctx, "options.entryTypes", "string[]", &types));
        };
        this.0.borrow_mut().types.clear();
        list.iter::<Value<'js>>().collect::<Result<_>>()?
      },
    };
    let mut known = Vec::new();
    for name in wanted.iter().filter_map(Value::as_string) {
      let name = name.to_string()?;
      known.extend(TYPES.iter().copied().find(|known| *known == name));
    }
    if asked == Asked::ByType && known.is_empty() {
      return Ok(());
    }
    let wants_old = asked == Asked::ByType && check::truthy(&options.get("buffered")?)?;
    let old = if wants_old {
      super::performance::recorded(&ctx, known[0])?
    } else {
      Vec::new()
    };
    {
      let mut own = this.0.borrow_mut();
      for kind in known {
        if !own.types.contains(&kind) {
          own.types.push(kind);
        }
      }
      if wants_old {
        own.entries.extend(old);
        queue(&ctx, &this.0, &mut own);
      }
    }
    if this.0.borrow().types.is_empty() {
      Self::disconnect(this, ctx);
      return Ok(());
    }
    if ctx.userdata::<Observers<'js>>().is_none() {
      crate::utils::userdata::keep(&ctx, Observers::default());
    }
    if let Some(observers) = ctx.userdata::<Observers<'js>>() {
      let mut observers = observers.0.borrow_mut();
      if !observers.contains(&this.0) {
        observers.push(this.0);
      }
    }
    Ok(())
  }

  #[allow(clippy::needless_pass_by_value)] // A method of the script's takes them so.
  fn disconnect(this: This<'js>, ctx: Ctx<'js>) {
    if let Some(observers) = ctx.userdata::<Observers<'js>>() {
      observers.0.borrow_mut().retain(|other| *other != this.0);
    }
    let mut own = this.0.borrow_mut();
    own.entries.clear();
    own.types.clear();
    own.asked = None;
    own.is_pending = false;
  }

  fn take_records(&mut self) -> Vec<Value<'js>> {
    let entries = std::mem::take(&mut self.entries);
    entries.into_iter().map(|entry| entry.value).collect()
  }

  #[qjs(static, get)]
  fn supported_entry_types(ctx: Ctx<'js>) -> Result<Array<'js>> {
    let list = Array::new(ctx.clone())?;
    for (index, kind) in TYPES.iter().enumerate() {
      list.set(index, *kind)?;
    }
    let object: Object<'js> = ctx.globals().get("Object")?;
    object.get::<_, Function<'js>>("freeze")?.call((list,))
  }

  #[qjs(prop, rename = rquickjs::atom::PredefinedAtom::SymbolToStringTag, configurable)]
  fn to_string_tag() -> &'static str {
    "PerformanceObserver"
  }
}

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct PerformanceObserverEntryList<'js> {
  entries: Vec<Buffered<'js>>,
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> PerformanceObserverEntryList<'js> {
  #[qjs(constructor)]
  fn new(ctx: Ctx<'js>) -> Result<Self> {
    Err(crate::node::coded(
      &ctx,
      "TypeError",
      "ERR_ILLEGAL_CONSTRUCTOR",
      "Illegal constructor",
    ))
  }

  fn get_entries(&self) -> Vec<Value<'js>> {
    chosen(&self.entries, |_| true)
  }

  fn get_entries_by_type(&self, kind: rquickjs::Coerced<String>) -> Vec<Value<'js>> {
    chosen(&self.entries, |entry| entry.kind() == kind.0)
  }

  fn get_entries_by_name(&self, name: rquickjs::Coerced<String>, kind: Opt<Option<String>>) -> Vec<Value<'js>> {
    let kind = kind.0.flatten();
    chosen(&self.entries, |entry| {
      entry.name() == name.0 && kind.as_ref().is_none_or(|kind| entry.kind() == kind)
    })
  }

  #[qjs(prop, rename = rquickjs::atom::PredefinedAtom::SymbolToStringTag, configurable)]
  fn to_string_tag() -> &'static str {
    "PerformanceObserverEntryList"
  }
}
