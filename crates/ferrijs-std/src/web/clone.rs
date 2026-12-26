//! `structuredClone`, by HTML's structured-clone algorithm.

use rquickjs::atom::PredefinedAtom;
use rquickjs::function::{Constructor, Opt, This};
use rquickjs::object::Property;
use rquickjs::{ArrayBuffer, Class, Ctx, Function, Object, Result, Value};
use rustc_hash::FxHashMap;

use super::messaging;
use crate::buffer::{Blob, File};
use crate::exceptions::{DOMException, DOMExceptionName};
use crate::node::render::text_of;
use crate::node::util::types::{Class as Kind, class_of};
use crate::node::worker_threads::{Mark, Marked};
use crate::utils::raw::{Engine, Id, Own, Ref, Stack};

/// `structuredClone(value[, { transfer }])`.
pub(super) fn structured_clone<'js>(
  ctx: Ctx<'js>,
  value: Opt<Value<'js>>,
  options: Opt<Value<'js>>,
) -> Result<Value<'js>> {
  let Some(value) = value.0 else {
    return Err(crate::node::check::missing(&ctx, &["value"]));
  };
  let given = match options.0.as_ref().and_then(Value::as_object) {
    Some(options) => messaging::transferred(&ctx, &options.get("transfer")?)?,
    None => Vec::new(),
  };
  let clone = clone(&ctx, &value)?;
  messaging::give_up(&given)?;
  Ok(clone)
}

/// A copy of `value` that shares nothing with it.
///
/// # Errors
///
/// A `DataCloneError` where it holds what cannot be copied, what a getter
/// throws, and the engine's own for what is nested too deep.
pub(crate) fn clone<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Value<'js>> {
  if !value.is_object() && !value.is_symbol() {
    return Ok(value.clone());
  }
  let engine = Engine::new(ctx);
  let mut cloning = Cloning {
    ctx,
    engine,
    made: FxHashMap::default(),
    stack: Stack::new(engine),
    kept: Marked::of(ctx, Mark::Uncloneable),
  };
  Ok(cloning.copy(Ref::of(value))?.into_value(ctx))
}

fn refuse(ctx: &Ctx<'_>, what: &str) -> rquickjs::Error {
  data_clone(ctx, format!("{what} could not be cloned."))
}

/// For an object that `node:worker_threads` was told to keep where it is.
pub(super) fn unsupported(ctx: &Ctx<'_>, verb: &str) -> rquickjs::Error {
  data_clone(ctx, format!("Cannot {verb} object of unsupported type."))
}

fn data_clone(ctx: &Ctx<'_>, message: String) -> rquickjs::Error {
  let error = DOMException::new_with_name(ctx, DOMExceptionName::DataCloneError, message)
    .and_then(|error| Class::instance(ctx.clone(), error));
  match error {
    Ok(error) => ctx.throw(error.into_value()),
    Err(error) => error,
  }
}

struct Cloning<'c, 'js> {
  ctx: &'c Ctx<'js>,
  engine: Engine<'c>,
  /// What has been copied, by where it is, and its copy: one met again is the
  /// same one in the copy. The original is held so that its place stays its own.
  made: FxHashMap<usize, (Own<'c>, Own<'c>)>,
  stack: Stack<'c>,
  /// Tells what may not be copied, in a realm where anything may not.
  kept: Option<Marked<'js>>,
}

impl<'c, 'js> Cloning<'c, 'js> {
  fn copy(&mut self, value: Ref<'_, 'c>) -> Result<Own<'c>> {
    if !value.is_object() {
      if value.is_symbol() {
        return Err(refuse(self.ctx, &self.shown(value)));
      }
      return Ok(value.to_own());
    }
    if let Some((_, made)) = self.made.get(&(value.address() as usize)) {
      return Ok(made.by_ref().to_own());
    }
    self.stack.enter()?;
    let copied = self.object(value);
    self.stack.leave();
    copied
  }

  fn remember(&mut self, value: Ref<'_, 'c>, copy: Own<'c>) -> Own<'c> {
    let again = copy.by_ref().to_own();
    self.made.insert(value.address() as usize, (value.to_own(), copy));
    again
  }

  fn shown(&self, value: Ref<'_, 'c>) -> String {
    let value = value.to_value(self.ctx);
    if value.is_symbol() || value.is_function() {
      let shown = self
        .global("String")
        .and_then(|string| string.call::<_, Value<'js>>((value,)))
        .and_then(|shown| text_of(&shown));
      return shown.unwrap_or_else(|_| {
        self.ctx.catch();
        "The value".to_owned()
      });
    }
    let name = value.as_object().and_then(|object| {
      let class = crate::node::async_context::constructor_of(object).ok()?.into_object()?;
      class.get::<_, String>(PredefinedAtom::Name).ok()
    });
    if name.is_none() {
      self.ctx.catch();
    }
    format!("#<{}>", name.as_deref().unwrap_or("Object"))
  }

  fn global(&self, name: &str) -> Result<Function<'js>> {
    self.ctx.globals().get(name)
  }

  fn construct(&self, name: &str, args: &[Ref<'_, 'c>]) -> Result<Own<'c>> {
    let class = self.global(name)?.into_value();
    let made = Ref::of(&class).construct(args)?.into_value(self.ctx);
    Ok(Own::from_value(made, self.engine))
  }

  fn own(&self, value: Value<'js>) -> Own<'c> {
    Own::from_value(value, self.engine)
  }

  fn object(&mut self, value: Ref<'_, 'c>) -> Result<Own<'c>> {
    let kind = class_of(self.ctx, value.raw());
    if value.is_array() {
      let list = self.engine.list(&[])?;
      let list = self.remember(value, list);
      self.properties(value, list.by_ref())?;
      let length = value.len()?;
      if list.by_ref().len()? != length {
        list.by_ref().cut(length)?;
      }
      return Ok(list);
    }
    if value.is_function() {
      return Err(refuse(self.ctx, &self.shown(value)));
    }
    let is_plain = matches!(kind, Kind::Object | Kind::Arguments | Kind::Namespace);
    if let Some(kept) = self.kept.as_ref().filter(|_| is_plain || kind == Kind::Other)
      && kept.has(&value.to_value(self.ctx))?
    {
      return Err(unsupported(self.ctx, "clone"));
    }
    let copy = match kind {
      _ if is_plain || kind == Kind::Other && crate::node::environment::is_one(&value.to_value(self.ctx)) => {
        let copy = self.own(Object::new(self.ctx.clone())?.into_value());
        let copy = self.remember(value, copy);
        self.properties(value, copy.by_ref())?;
        return Ok(copy);
      },
      Kind::Map | Kind::Set => return self.collection(value, kind == Kind::Map),
      Kind::Error => return self.error(value),
      Kind::Date => {
        let time = value.invoke(Id::known(PredefinedAtom::ValueOf), &[])?;
        self.construct("Date", &[time.by_ref()])?
      },
      Kind::RegExp => {
        let source = value.get(Id::known(PredefinedAtom::Source))?;
        let flags = value.get(Id::known(PredefinedAtom::Flags))?;
        self.construct("RegExp", &[source.by_ref(), flags.by_ref()])?
      },
      Kind::Boolean | Kind::Number | Kind::String | Kind::BigInt => {
        let inside = value.invoke(Id::known(PredefinedAtom::ValueOf), &[])?;
        let boxed = self.global("Object")?.into_value();
        let undefined = self.engine.undefined();
        let boxed = Ref::of(&boxed).call(undefined.by_ref(), &[inside.by_ref()])?;
        self.own(boxed.into_value(self.ctx))
      },
      Kind::ArrayBuffer => self.buffer(value)?,
      // The same memory, as sharing it is what it is for.
      Kind::SharedArrayBuffer => value.to_own(),
      kind => match kind.view() {
        Some(name) => self.view(value, name)?,
        None => self.platform_object(value)?,
      },
    };
    Ok(self.remember(value, copy))
  }

  /// Copy every enumerable property of its own that has a text for its name.
  fn properties(&mut self, from: Ref<'_, 'c>, to: Ref<'_, 'c>) -> Result<()> {
    let keys = from.keys(false)?;
    for name in keys.iter() {
      let copy = self.copy(from.get(name)?.by_ref())?;
      to.define(name, copy)?;
    }
    Ok(())
  }

  fn collection(&mut self, value: Ref<'_, 'c>, is_map: bool) -> Result<Own<'c>> {
    let copy = self.construct(if is_map { "Map" } else { "Set" }, &[])?;
    let copy = self.remember(value, copy);
    let into = copy.by_ref().to_value(self.ctx);
    let into: Object<'js> = into.get()?;
    let add: Function<'js> = into.get(if is_map { "set" } else { "add" })?;
    // All of it is read first: a getter further in could change it.
    let from: Object<'js> = value.to_value(self.ctx).get()?;
    let entries: Function<'js> = from.get(if is_map { "entries" } else { "values" })?;
    let iterator: Object<'js> = entries.call((This(from),))?;
    let next: Function<'js> = iterator.get(PredefinedAtom::Next)?;
    let mut found = Vec::new();
    loop {
      let step: Object<'js> = next.call((This(iterator.clone()),))?;
      if step.get(PredefinedAtom::Done)? {
        break;
      }
      let entry: Value<'js> = step.get(PredefinedAtom::Value)?;
      found.push(match entry.as_array().filter(|_| is_map) {
        Some(pair) => (pair.get::<Value<'js>>(0)?, Some(pair.get::<Value<'js>>(1)?)),
        None => (entry, None),
      });
    }
    for (key, item) in found {
      let key = self.copy(self.own(key).by_ref())?.into_value(self.ctx);
      match item {
        Some(item) => {
          let item = self.copy(self.own(item).by_ref())?.into_value(self.ctx);
          add.call::<_, ()>((This(into.clone()), key, item))?;
        },
        None => add.call::<_, ()>((This(into.clone()), key))?,
      }
    }
    Ok(copy)
  }

  /// An error is one of the language's own again, whatever its class.
  fn error(&mut self, value: Ref<'_, 'c>) -> Result<Own<'c>> {
    let from: Object<'js> = value.to_value(self.ctx).get()?;
    let name: Value<'js> = from.get(PredefinedAtom::Name)?;
    let name = if name.is_string() {
      text_of(&name)?
    } else {
      String::new()
    };
    let class = match name.as_str() {
      "EvalError" | "RangeError" | "ReferenceError" | "SyntaxError" | "TypeError" | "URIError" => name.as_str(),
      _ => "Error",
    };
    let copy = self.construct(class, &[])?;
    let copy = self.remember(value, copy);
    let to: Object<'js> = copy.by_ref().to_value(self.ctx).get()?;
    for name in ["stack", "message"] {
      if from.contains_key(name)? {
        let text: Value<'js> = from.get(name)?;
        let is_own = name == "stack"
          || Ref::of(from.as_value())
            .own(Id::known(PredefinedAtom::Message))?
            .is_some();
        if is_own && (name == "message" || text.is_string()) {
          let text = rquickjs::String::from_str(self.ctx.clone(), &text_of(&text)?)?;
          to.prop(name, Property::from(text).writable().configurable())?;
        }
      }
    }
    let cause = crate::utils::raw::Name::new(self.ctx, "cause")?;
    if value.own(cause.id())?.is_some() {
      let cause = self.copy(value.get(cause.id())?.by_ref())?.into_value(self.ctx);
      to.prop("cause", Property::from(cause).writable().configurable())?;
    }
    Ok(copy)
  }

  /// A copy the engine makes, of memory that counts against its limit.
  fn buffer(&self, value: Ref<'_, 'c>) -> Result<Own<'c>> {
    let from: Object<'js> = value.to_value(self.ctx).get()?;
    if from.get("detached")? {
      return Err(refuse(self.ctx, "An ArrayBuffer that is detached"));
    }
    let slice: Function<'js> = from.get("slice")?;
    let copy: ArrayBuffer<'js> = slice.call((This(from), 0))?;
    Ok(self.own(copy.into_value()))
  }

  /// A view of a copy of its buffer, which others of the same share.
  fn view(&mut self, value: Ref<'_, 'c>, class: &str) -> Result<Own<'c>> {
    let from: Object<'js> = value.to_value(self.ctx).get()?;
    let buffer: Value<'js> = from.get("buffer")?;
    let buffer = self.copy(self.own(buffer).by_ref())?;
    let offset: f64 = from.get("byteOffset")?;
    let length: f64 = from.get(if class == "DataView" { "byteLength" } else { "length" })?;
    let (offset, length) = (self.engine.number(offset), self.engine.number(length));
    self.construct(class, &[buffer.by_ref(), offset.by_ref(), length.by_ref()])
  }

  /// One of the classes of this runtime. What it keeps cannot be told from
  /// here, but for the few that say they may be copied.
  fn platform_object(&self, value: Ref<'_, 'c>) -> Result<Own<'c>> {
    let given = value.to_value(self.ctx);
    if let Ok(error) = Class::<DOMException>::from_value(&given) {
      let error = error.borrow();
      let class: Constructor<'js> = self.ctx.globals().get("DOMException")?;
      return Ok(self.own(class.construct((error.message(), error.name()))?));
    }
    if let Ok(file) = Class::<File<'js>>::from_value(&given) {
      let copy = file.borrow().clone();
      return Ok(self.own(Class::instance(self.ctx.clone(), copy)?.into_value()));
    }
    if let Ok(blob) = Class::<Blob<'js>>::from_value(&given) {
      let copy = blob.borrow().clone();
      return Ok(self.own(Class::instance(self.ctx.clone(), copy)?.into_value()));
    }
    #[cfg(feature = "crypto")]
    if let Some(key) = crate::node::crypto::cloned_key(self.ctx, &given)? {
      return Ok(self.own(key));
    }
    Err(refuse(self.ctx, &self.shown(value)))
  }
}
