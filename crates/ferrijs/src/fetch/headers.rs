//! `Headers`, after the Fetch Standard. The list under it and what may be in one is
//! [`ferrijs_fetch::Headers`], which the HTTP client has too.

use std::cell::{Cell, RefCell};

use ferrijs_fetch::Headers as List;
use ferrijs_fetch::headers::{is_valid_name, is_valid_value, normalize_value};
use ferrijs_std::utils::instance::instance;
use ferrijs_std::utils::native::{Call, Native, apply, methods};
use ferrijs_std::utils::primordials::{BasePrimordials, Primordial as _};
use ferrijs_std::utils::stepping::{Steps, stepper};
use ferrijs_std::utils::webidl::{byte_string, each};
use rquickjs::atom::PredefinedAtom;
use rquickjs::class::{Trace, Tracer};
use rquickjs::function::{Opt, This};
use rquickjs::object::{Filter, Property};
use rquickjs::{Array, Class, Ctx, Exception, JsLifetime, Null, Object, Result, Value};

use super::members::{class, constructed, lives, on, required, tag};

/// `Headers`.
#[derive(Trace, JsLifetime)]
#[rquickjs::class(rename = "Headers")]
pub struct HeadersJs {
  #[qjs(skip_trace)]
  list: List,
  /// Those of an answer, which nobody may change.
  #[qjs(skip_trace)]
  fixed: bool,
  /// How often they changed, for an iterator to see that they did.
  #[qjs(skip_trace)]
  changes: u32,
}

#[rquickjs::methods]
impl<'js> HeadersJs {
  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'js>, this: This<Value<'js>>, init: Opt<Value<'js>>) -> Result<Self> {
    constructed(&ctx, &this, "Headers")?;
    let list = match init.0.filter(|init| !init.is_undefined()) {
      Some(init) => list_of(&ctx, &init)?,
      None => List::new(),
    };
    Ok(Self::of(list, false))
  }
}

impl HeadersJs {
  pub(crate) fn of(list: List, fixed: bool) -> Self {
    Self {
      list,
      fixed,
      changes: 0,
    }
  }

  fn change(&mut self, ctx: &Ctx<'_>, body: impl FnOnce(&mut List)) -> Result<()> {
    if self.fixed {
      return Err(Exception::throw_type(ctx, "immutable"));
    }
    body(&mut self.list);
    self.changes = self.changes.wrapping_add(1);
    Ok(())
  }
}

/// Pairs that came from elsewhere, as a script sees them: with lower-case names, and
/// what is there twice as one.
pub(crate) fn combined(pairs: impl IntoIterator<Item = (String, String)>) -> List {
  let mut list = List::new();
  for (mut name, value) in pairs {
    name.make_ascii_lowercase();
    list.append_combined(name, value);
  }
  list
}

fn name_of<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<String> {
  let mut name = byte_string(ctx, value)?;
  if !is_valid_name(&name) {
    let message = format!("Headers: {name} is an invalid header name.");
    return Err(Exception::throw_type(ctx, &message));
  }
  name.make_ascii_lowercase();
  Ok(name)
}

fn value_of<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<String> {
  let value = normalize_value(&byte_string(ctx, value)?);
  if !is_valid_value(&value) {
    let message = format!("Headers: {value} is an invalid header value.");
    return Err(Exception::throw_type(ctx, &message));
  }
  Ok(value)
}

/// The headers in what a script passed for them: a `Headers`, something that
/// iterates over pairs, or an object.
pub(crate) fn list_of<'js>(ctx: &Ctx<'js>, init: &Value<'js>) -> Result<List> {
  let Some(object) = init.as_object() else {
    let message = "Headers constructor: init was given by neither sequence<sequence<ByteString>> nor record<ByteString, ByteString>.";
    return Err(Exception::throw_type(ctx, message));
  };
  if let Some(other) = instance::<HeadersJs>(init) {
    return Ok(other.borrow().list.clone());
  }
  let mut list = List::new();
  let method: Value<'js> = object.get(PredefinedAtom::SymbolIterator)?;
  if method.is_undefined() || method.is_null() {
    for key in object.own_keys::<Value<'js>>(Filter::new().string().symbol().enum_only()) {
      let key = key?;
      let name = name_of(ctx, &key)?;
      list.append_combined(name, value_of(ctx, &object.get(key)?)?);
    }
    return Ok(list);
  }
  let no_pair = || Exception::throw_type(ctx, "Headers constructor: expected name/value pair to be length 2");
  each(ctx, init, &method, |pair| {
    let (name, value) = match pair.as_array() {
      Some(pair) if pair.len() == 2 => (pair.get(0)?, pair.get(1)?),
      Some(_) => return Err(no_pair()),
      None => {
        let method: Value<'js> = match pair.as_object() {
          Some(pair) => pair.get(PredefinedAtom::SymbolIterator)?,
          None => return Err(no_pair()),
        };
        let mut parts = Vec::new();
        each(ctx, &pair, &method, |part| {
          // No more is kept of one that has too many.
          if parts.len() < 3 {
            parts.push(part);
          }
          Ok(())
        })?;
        <[Value<'js>; 2]>::try_from(parts).map_err(|_| no_pair())?.into()
      },
    };
    list.append_combined(name_of(ctx, &name)?, value_of(ctx, &value)?);
    Ok(())
  })?;
  Ok(list)
}

/// The headers of a request or a response. They are a list until a script asks for
/// the object, which has them from then on: it is the same one each time, and what
/// is changed there is changed here.
pub(super) struct Held<'js> {
  list: List,
  object: Option<Class<'js, HeadersJs>>,
  fixed: bool,
}

impl<'js> Trace<'js> for Held<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    self.object.trace(tracer);
  }
}

lives!(Held, Walk);

impl<'js> Held<'js> {
  pub fn new(list: List) -> Self {
    Self {
      list,
      object: None,
      fixed: false,
    }
  }

  pub fn fixed(list: List) -> Self {
    Self {
      fixed: true,
      ..Self::new(list)
    }
  }

  fn read<T>(&self, body: impl FnOnce(&List) -> T) -> T {
    match &self.object {
      Some(object) => body(&object.borrow().list),
      None => body(&self.list),
    }
  }

  pub fn list(&self) -> List {
    self.read(Clone::clone)
  }

  /// The list, for a message that nobody asks for it again.
  pub fn take(&mut self) -> List {
    match &self.object {
      Some(_) => self.list(),
      None => std::mem::take(&mut self.list),
    }
  }

  pub fn content_type(&self) -> Option<String> {
    self.read(|list| list.get_joined("content-type"))
  }

  /// The same headers for another message.
  pub fn copy(&self) -> Self {
    Self {
      list: self.list(),
      object: None,
      fixed: self.fixed,
    }
  }

  pub fn object(&mut self, ctx: &Ctx<'js>) -> Result<Class<'js, HeadersJs>> {
    if let Some(object) = &self.object {
      return Ok(object.clone());
    }
    let headers = HeadersJs::of(std::mem::take(&mut self.list), self.fixed);
    let object = Class::instance(ctx.clone(), headers)?;
    self.object = Some(object.clone());
    Ok(object)
  }
}

const METHODS: &[(&str, i32, Native)] = &[
  ("append", 2, |call| {
    let headers = on::<HeadersJs>(&call)?;
    required(&call, "Headers.append", 2)?;
    let (name, value) = (name_of(call.ctx(), &call.arg(0))?, value_of(call.ctx(), &call.arg(1))?);
    headers
      .borrow_mut()
      .change(call.ctx(), |list| list.append_combined(name, value))?;
    call.undefined()
  }),
  ("delete", 1, |call| {
    let headers = on::<HeadersJs>(&call)?;
    required(&call, "Headers.delete", 1)?;
    let name = name_of(call.ctx(), &call.arg(0))?;
    headers.borrow_mut().change(call.ctx(), |list| list.remove(&name))?;
    call.undefined()
  }),
  ("get", 1, |call| {
    let headers = on::<HeadersJs>(&call)?;
    required(&call, "Headers.get", 1)?;
    let name = name_of(call.ctx(), &call.arg(0))?;
    let headers = headers.borrow();
    let mut values = headers
      .list
      .iter()
      .filter(|(one, _)| *one == name)
      .map(|(_, value)| value);
    let Some(first) = values.next() else {
      return call.answer(Null);
    };
    // Only `set-cookie` is there more than once.
    match values.next() {
      None => call.answer(first.as_str()),
      Some(_) => call.answer(headers.list.get_joined(&name)),
    }
  }),
  ("has", 1, |call| {
    let headers = on::<HeadersJs>(&call)?;
    required(&call, "Headers.has", 1)?;
    let name = name_of(call.ctx(), &call.arg(0))?;
    let has = headers.borrow().list.contains(&name);
    call.answer(has)
  }),
  ("set", 2, |call| {
    let headers = on::<HeadersJs>(&call)?;
    required(&call, "Headers.set", 2)?;
    let (name, value) = (name_of(call.ctx(), &call.arg(0))?, value_of(call.ctx(), &call.arg(1))?);
    headers.borrow_mut().change(call.ctx(), |list| list.set(&name, value))?;
    call.undefined()
  }),
  ("getSetCookie", 0, |call| {
    let headers = on::<HeadersJs>(&call)?;
    let headers = headers.borrow();
    call.answer(headers.list.get_set_cookie())
  }),
  ("keys", 0, |call| iterate(&call, Kind::Names)),
  ("values", 0, |call| iterate(&call, Kind::Values)),
  ("entries", 0, |call| iterate(&call, Kind::Pairs)),
  ("forEach", 1, |call| {
    let headers = on::<HeadersJs>(&call)?;
    required(&call, "Headers.forEach", 1)?;
    let callback = call.arg(0);
    if !callback.is_function() {
      let message = "Failed to execute 'forEach' on 'Headers': parameter 1 is not of type 'Function'.";
      return Err(Exception::throw_type(call.ctx(), message));
    }
    let steps = Walk::new(headers, Kind::Pairs);
    while let Some((name, value)) = steps.next(|name, value| Ok((name.to_owned(), value.to_owned())))? {
      let args = [call.answer(value)?, call.answer(name)?, call.this()];
      apply(&callback, &call.arg(1), &args)?;
    }
    call.undefined()
  }),
];

#[derive(Clone, Copy)]
enum Kind {
  Names,
  Values,
  Pairs,
}

/// A way through the headers by name, as they are at each step.
#[derive(Trace)]
#[rquickjs::class(rename = "HeadersIterator")]
pub struct Walk<'js> {
  headers: Class<'js, HeadersJs>,
  #[qjs(skip_trace)]
  at: Cell<usize>,
  #[qjs(skip_trace)]
  kind: Kind,
  /// Where each is in the list, and at which change of it that was so.
  #[qjs(skip_trace)]
  order: RefCell<Option<(u32, Vec<usize>)>>,
}

impl<'js> Walk<'js> {
  fn new(headers: Class<'js, HeadersJs>, kind: Kind) -> Self {
    Self {
      headers,
      at: Cell::new(0),
      kind,
      order: RefCell::new(None),
    }
  }

  fn next<T>(&self, body: impl FnOnce(&str, &str) -> Result<T>) -> Result<Option<T>> {
    let headers = self.headers.borrow();
    let mut order = self.order.borrow_mut();
    if order.as_ref().is_none_or(|(changes, _)| *changes != headers.changes) {
      let entries = headers.list.entries();
      let mut sorted: Vec<usize> = (0..entries.len()).collect();
      sorted.sort_by(|one, other| entries[*one].0.cmp(&entries[*other].0));
      *order = Some((headers.changes, sorted));
    }
    let at = self.at.get();
    let place = order.as_ref().and_then(|(_, order)| order.get(at));
    let Some((name, value)) = place.and_then(|place| headers.list.entries().get(*place)) else {
      return Ok(None);
    };
    self.at.set(at + 1);
    body(name, value).map(Some)
  }
}

fn iterate<'js>(call: &Call<'_, 'js>, kind: Kind) -> Result<Value<'js>> {
  let walk = Walk::new(on::<HeadersJs>(call)?, kind);
  Ok(Class::instance(call.ctx().clone(), walk)?.into_value())
}

struct Step;

impl Steps for Step {
  fn step<'js>(ctx: &Ctx<'js>, this: &Value<'js>) -> Result<Option<Value<'js>>> {
    let Some(walk) = instance::<Walk<'js>>(this) else {
      return Err(Exception::throw_type(ctx, "Illegal invocation"));
    };
    let text = |text: &str| Ok::<_, rquickjs::Error>(rquickjs::String::from_str(ctx.clone(), text)?.into_value());
    let walk = walk.borrow();
    walk.next(|name, value| match walk.kind {
      Kind::Names => text(name),
      Kind::Values => text(value),
      Kind::Pairs => {
        let pair = Array::new(ctx.clone())?;
        pair.set(0, text(name)?)?;
        pair.set(1, text(value)?)?;
        Ok(pair.into_value())
      },
    })
  }
}

pub(super) fn define(ctx: &Ctx<'_>) -> Result<()> {
  let (_, prototype) = class::<HeadersJs>(ctx, 0)?;
  methods(&prototype, true, METHODS)?;
  let entries: Value<'_> = prototype.get("entries")?;
  prototype.prop(
    PredefinedAtom::SymbolIterator,
    Property::from(entries).writable().configurable(),
  )?;
  tag(&prototype, "Headers")?;
  if let Some(prototype) = Class::<Walk<'_>>::prototype(ctx)? {
    let next = Property::from(stepper::<Step>(ctx, "next")?);
    prototype.prop(PredefinedAtom::Next, next.writable().enumerable().configurable())?;
    tag(&prototype, "Headers Iterator")?;
    BasePrimordials::init(ctx)?;
    let base: &Object<'_> = &BasePrimordials::get(ctx)?.prototype_iterator;
    prototype.set_prototype(Some(base))?;
  }
  Ok(())
}
