//! `URLSearchParams`, after the URL Standard and Node 27's `lib/internal/url.js`.
//!
//! The pairs are kept as they were parsed. Those of a `URL` are shared with it: it
//! has its query from them once somebody asks for it after they changed, and they
//! are read from its query again once that was set.

use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;

use rquickjs::atom::PredefinedAtom;
use rquickjs::class::Trace;
use rquickjs::convert::Coerced;
use rquickjs::function::Opt;
use rquickjs::object::{Filter, Property};
use rquickjs::{Array, Class, Ctx, JsLifetime, Null, Object, Result, Value};
use url::{Url, form_urlencoded};

use crate::node::{check, coded};
use crate::utils::bytes::get_lossy_string;
use crate::utils::instance::instance;
use crate::utils::native::{Call, Native, apply, getter, methods};
use crate::utils::primordials::{BasePrimordials, Primordial as _};
use crate::utils::stepping::{Steps, stepper};

pub(super) type Pairs = Vec<(String, String)>;

/// A list of pairs, and the URL whose query they are if they are of one.
#[derive(Default)]
pub(super) struct Query {
  url: Option<RefCell<Url>>,
  /// `None` until somebody wants them, and once the URL has another query.
  pairs: RefCell<Option<Pairs>>,
  /// Whether they changed since the URL was told.
  changed: Cell<bool>,
}

fn parsed(query: &str) -> Pairs {
  form_urlencoded::parse(query.as_bytes()).into_owned().collect()
}

impl Query {
  fn of_pairs(pairs: Pairs) -> Self {
    Self {
      pairs: RefCell::new(Some(pairs)),
      ..Self::default()
    }
  }

  pub fn of_url(url: Url) -> Self {
    Self {
      url: Some(RefCell::new(url)),
      ..Self::default()
    }
  }

  fn load(&self) {
    let mut pairs = self.pairs.borrow_mut();
    if pairs.is_none() {
      let url = self.url.as_ref().map(RefCell::borrow);
      *pairs = Some(url.and_then(|url| url.query().map(parsed)).unwrap_or_default());
    }
  }

  fn read<T>(&self, body: impl FnOnce(&Pairs) -> T) -> T {
    self.load();
    body(self.pairs.borrow().as_ref().unwrap_or(&Vec::new()))
  }

  fn change(&self, body: impl FnOnce(&mut Pairs)) {
    self.load();
    body(self.pairs.borrow_mut().get_or_insert_default());
    self.changed.set(true);
  }

  /// Give the URL its query, if that changed.
  fn tell(&self) {
    if !self.changed.replace(false) {
      return;
    }
    let Some(url) = &self.url else { return };
    let query = self.read(|pairs| (!pairs.is_empty()).then(|| written(pairs)));
    let mut url = url.borrow_mut();
    super::convert_trailing_space(&mut url);
    url.set_query(query.as_deref());
  }

  pub fn url(&self) -> Option<Ref<'_, Url>> {
    self.tell();
    self.url.as_ref().map(RefCell::borrow)
  }

  /// Change the URL. The pairs are read from it again if its query is another then.
  pub fn change_url<T>(&self, is_query: bool, body: impl FnOnce(&mut Url) -> T) -> Option<T> {
    self.tell();
    let mut url = self.url.as_ref()?.borrow_mut();
    super::convert_trailing_space(&mut url);
    let done = body(&mut url);
    if is_query {
      self.pairs.replace(None);
    }
    Some(done)
  }
}

fn written(pairs: &Pairs) -> String {
  let mut out = form_urlencoded::Serializer::new(String::new());
  out.extend_pairs(pairs);
  out.finish()
}

/// A value as the text that the web has everywhere: with no half of a character.
pub(super) fn text<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<String> {
  if value.is_string() {
    return get_lossy_string(value.clone());
  }
  if value.is_symbol() {
    let message = "Cannot convert a Symbol value to a string";
    return Err(rquickjs::Exception::throw_type(ctx, message));
  }
  get_lossy_string(value.get::<Coerced<rquickjs::String<'js>>>()?.0.into_value())
}

/// See the [module](self).
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct URLSearchParams {
  #[qjs(skip_trace)]
  query: Rc<Query>,
}

#[rquickjs::methods]
impl<'js> URLSearchParams {
  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'js>, init: Opt<Value<'js>>) -> Result<Self> {
    let init = init.0.filter(|init| !init.is_undefined());
    let pairs = match (&init, init.as_ref().and_then(Value::as_object)) {
      (None, _) => Pairs::new(),
      (Some(init), Some(object)) => given(&ctx, init, object)?,
      (Some(init), None) => {
        let text = text(&ctx, init)?;
        parsed(text.strip_prefix('?').unwrap_or(&text))
      },
    };
    Ok(Self {
      query: Rc::new(Query::of_pairs(pairs)),
    })
  }
}

impl URLSearchParams {
  pub(super) fn of(query: &Rc<Query>) -> Self {
    Self {
      query: Rc::clone(query),
    }
  }

  /// What `toString` answers.
  #[must_use]
  pub fn serialized(&self) -> String {
    self.query.read(written)
  }
}

fn no_tuple(ctx: &Ctx<'_>) -> rquickjs::Error {
  let message = "Each query pair must be an iterable [name, value] tuple";
  coded(ctx, "TypeError", "ERR_INVALID_TUPLE", message)
}

/// The pairs of an object: another list of them, what it iterates over, or its own
/// properties.
fn given<'js>(ctx: &Ctx<'js>, init: &Value<'js>, object: &Object<'js>) -> Result<Pairs> {
  let method: Value<'js> = object.get(PredefinedAtom::SymbolIterator)?;
  if let Some(other) = instance::<URLSearchParams>(init) {
    let own = Class::<URLSearchParams>::prototype(ctx)?;
    let own: Option<Value<'js>> = own.map(|own| own.get(PredefinedAtom::SymbolIterator)).transpose()?;
    if own.as_ref() == Some(&method) {
      return Ok(other.borrow().query.read(Clone::clone));
    }
  }
  if method.is_undefined() || method.is_null() {
    return record(ctx, object);
  }
  if !method.is_function() {
    let message = "Query pairs must be iterable";
    return Err(coded(ctx, "TypeError", "ERR_ARG_NOT_ITERABLE", message));
  }
  let mut pairs = Pairs::new();
  each(ctx, init, &method, |pair| {
    if let Some(array) = pair.as_array() {
      if array.len() != 2 {
        return Err(no_tuple(ctx));
      }
      pairs.push((text(ctx, &array.get(0)?)?, text(ctx, &array.get(1)?)?));
      return Ok(());
    }
    let method: Value<'js> = match pair.as_object() {
      Some(pair) => pair.get(PredefinedAtom::SymbolIterator)?,
      None => return Err(no_tuple(ctx)),
    };
    if !method.is_function() {
      return Err(no_tuple(ctx));
    }
    let mut parts = Vec::new();
    each(ctx, &pair, &method, |part| {
      // No more is kept of one that has too many.
      if parts.len() < 3 {
        parts.push(text(ctx, &part)?);
      }
      Ok(())
    })?;
    let [name, value] = <[String; 2]>::try_from(parts).map_err(|_| no_tuple(ctx))?;
    pairs.push((name, value));
    Ok(())
  })?;
  Ok(pairs)
}

/// `for (const item of of)`. The iterator is told when `body` fails.
fn each<'js>(
  ctx: &Ctx<'js>,
  of: &Value<'js>,
  method: &Value<'js>,
  mut body: impl FnMut(Value<'js>) -> Result<()>,
) -> Result<()> {
  let not_iterator = || rquickjs::Exception::throw_type(ctx, "Result of the Symbol.iterator method is not an object");
  let iterator = apply(method, of, &[])?;
  let object = iterator.as_object().ok_or_else(not_iterator)?;
  let next: Value<'js> = object.get(PredefinedAtom::Next)?;
  loop {
    let step = apply(&next, &iterator, &[])?;
    let step = step.as_object().ok_or_else(not_iterator)?;
    if check::truthy(&step.get(PredefinedAtom::Done)?)? {
      return Ok(());
    }
    if let Err(error) = body(step.get(PredefinedAtom::Value)?) {
      let thrown = ctx.catch();
      let end: Value<'js> = object.get("return")?;
      if end.is_function() {
        // What it fails with is not what went wrong first.
        let _ = apply(&end, &iterator, &[]);
        let _ = ctx.catch();
      }
      return Err(if error.is_exception() { ctx.throw(thrown) } else { error });
    }
  }
}

fn record<'js>(ctx: &Ctx<'js>, object: &Object<'js>) -> Result<Pairs> {
  let mut pairs = Pairs::new();
  let names = Filter::new().string().symbol().enum_only();
  for name in object.own_keys::<Value<'js>>(names) {
    let name = name?;
    let (key, value) = (text(ctx, &name)?, text(ctx, &object.get(name)?)?);
    // Two names are one only where something was put in the place of a half.
    let known = if key.contains(char::REPLACEMENT_CHARACTER) {
      pairs.iter_mut().find(|(known, _)| *known == key)
    } else {
      None
    };
    match known {
      Some((_, known)) => *known = value,
      None => pairs.push((key, value)),
    }
  }
  Ok(pairs)
}

fn no_this(ctx: &Ctx<'_>, name: &str) -> rquickjs::Error {
  let message = format!("Value of \"this\" must be of type {name}");
  coded(ctx, "TypeError", "ERR_INVALID_THIS", &message)
}

/// The list a method is called on, once it has as many arguments as it takes.
fn on(call: &Call<'_, '_>, names: &[&str]) -> Result<Rc<Query>> {
  let Some(this) = instance::<URLSearchParams>(&call.this()) else {
    return Err(no_this(call.ctx(), "URLSearchParams"));
  };
  if call.count() < names.len() {
    return Err(check::missing(call.ctx(), names));
  }
  let query = Rc::clone(&this.borrow().query);
  Ok(query)
}

fn arg(call: &Call<'_, '_>, at: usize) -> Result<String> {
  text(call.ctx(), &call.arg(at))
}

/// The second argument, where it is there to tell pairs of one name apart.
fn wanted(call: &Call<'_, '_>) -> Result<Option<String>> {
  let value = call.arg(1);
  if value.is_undefined() {
    return Ok(None);
  }
  text(call.ctx(), &value).map(Some)
}

const METHODS: &[(&str, i32, Native)] = &[
  ("append", 2, |call| {
    let query = on(&call, &["name", "value"])?;
    let pair = (arg(&call, 0)?, arg(&call, 1)?);
    query.change(|pairs| pairs.push(pair));
    call.undefined()
  }),
  ("delete", 1, |call| {
    let query = on(&call, &["name"])?;
    let (name, value) = (arg(&call, 0)?, wanted(&call)?);
    let is_one = |pair: &(String, String)| pair.0 == name && value.as_ref().is_none_or(|value| pair.1 == *value);
    query.change(|pairs| pairs.retain(|pair| !is_one(pair)));
    call.undefined()
  }),
  ("get", 1, |call| {
    let query = on(&call, &["name"])?;
    let name = arg(&call, 0)?;
    query.read(|pairs| match pairs.iter().find(|pair| pair.0 == name) {
      Some((_, value)) => call.answer(value.as_str()),
      None => call.answer(Null),
    })
  }),
  ("getAll", 1, |call| {
    let query = on(&call, &["name"])?;
    let name = arg(&call, 0)?;
    query.read(|pairs| {
      let all = pairs.iter().filter(|pair| pair.0 == name);
      call.answer(all.map(|(_, value)| value.as_str()).collect::<Vec<_>>())
    })
  }),
  ("has", 1, |call| {
    let query = on(&call, &["name"])?;
    let (name, value) = (arg(&call, 0)?, wanted(&call)?);
    let is_one = |pair: &(String, String)| pair.0 == name && value.as_ref().is_none_or(|value| pair.1 == *value);
    call.answer(query.read(|pairs| pairs.iter().any(is_one)))
  }),
  ("set", 2, |call| {
    let query = on(&call, &["name", "value"])?;
    let (name, value) = (arg(&call, 0)?, arg(&call, 1)?);
    query.change(|pairs| {
      // The first of the name has the value, and there are no others.
      let Some(first) = pairs.iter().position(|pair| pair.0 == name) else {
        pairs.push((name, value));
        return;
      };
      pairs[first].1 = value;
      let mut at = 0;
      pairs.retain(|pair| {
        at += 1;
        at <= first + 1 || pair.0 != name
      });
    });
    call.undefined()
  }),
  ("sort", 0, |call| {
    let query = on(&call, &[])?;
    query.change(|pairs| pairs.sort_by(|one, other| one.0.encode_utf16().cmp(other.0.encode_utf16())));
    call.undefined()
  }),
  ("entries", 0, |call| iterate(&call, Kind::Pairs)),
  ("forEach", 1, |call| {
    let query = on(&call, &[])?;
    let callback = call.arg(0);
    check::function(call.ctx(), &callback, "callback")?;
    let (this, params) = (call.arg(1), call.this());
    let mut at = 0;
    // Read anew each time, since what is called may change them.
    while let Some((name, value)) = query.read(|pairs| pairs.get(at).cloned()) {
      apply(
        &callback,
        &this,
        &[call.answer(value)?, call.answer(name)?, params.clone()],
      )?;
      at += 1;
    }
    call.undefined()
  }),
  ("keys", 0, |call| iterate(&call, Kind::Names)),
  ("values", 0, |call| iterate(&call, Kind::Values)),
  ("toString", 0, |call| call.answer(on(&call, &[])?.read(written))),
];

#[derive(Clone, Copy)]
enum Kind {
  Names,
  Values,
  Pairs,
}

/// An iterator over a list as it is at each step.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct URLSearchParamsIterator {
  #[qjs(skip_trace)]
  query: Rc<Query>,
  #[qjs(skip_trace)]
  at: Cell<usize>,
  #[qjs(skip_trace)]
  kind: Kind,
}

fn iterate<'js>(call: &Call<'_, 'js>, kind: Kind) -> Result<Value<'js>> {
  let iterator = URLSearchParamsIterator {
    query: on(call, &[])?,
    at: Cell::new(0),
    kind,
  };
  Ok(Class::instance(call.ctx().clone(), iterator)?.into_value())
}

impl URLSearchParamsIterator {
  fn item<'js>(&self, ctx: &Ctx<'js>, at: usize) -> Result<Option<Value<'js>>> {
    let text = |text: &str| Ok::<_, rquickjs::Error>(rquickjs::String::from_str(ctx.clone(), text)?.into_value());
    self.query.read(|pairs| {
      let Some((name, value)) = pairs.get(at) else {
        return Ok(None);
      };
      Ok(Some(match self.kind {
        Kind::Names => text(name)?,
        Kind::Values => text(value)?,
        Kind::Pairs => {
          let pair = Array::new(ctx.clone())?;
          pair.set(0, text(name)?)?;
          pair.set(1, text(value)?)?;
          pair.into_value()
        },
      }))
    })
  }
}

impl Steps for URLSearchParamsIterator {
  fn step<'js>(ctx: &Ctx<'js>, this: &Value<'js>) -> Result<Option<Value<'js>>> {
    let Some(iterator) = instance::<Self>(this) else {
      return Err(no_this(ctx, "URLSearchParamsIterator"));
    };
    let iterator = iterator.borrow();
    let at = iterator.at.get();
    let item = iterator.item(ctx, at)?;
    if item.is_some() {
      iterator.at.set(at + 1);
    }
    Ok(item)
  }
}

/// What is left of an iterator, for it to be shown.
pub(crate) fn left<'js>(ctx: &Ctx<'js>, value: &Value<'js>, most: usize) -> Result<Option<Vec<Value<'js>>>> {
  let Some(iterator) = instance::<URLSearchParamsIterator>(value) else {
    return Ok(None);
  };
  let iterator = iterator.borrow();
  let from = iterator.at.get();
  let mut left = Vec::new();
  while left.len() < most
    && let Some(item) = iterator.item(ctx, from + left.len())?
  {
    left.push(item);
  }
  Ok(Some(left))
}

pub(super) fn define(ctx: &Ctx<'_>) -> Result<()> {
  crate::lazy::define_class::<URLSearchParams>(ctx)?;
  if let Some(prototype) = Class::<URLSearchParams>::prototype(ctx)? {
    methods(&prototype, true, METHODS)?;
    getter(&prototype, true, "size", |call| {
      call.answer(on(&call, &[])?.read(Vec::len))
    })?;
    let entries: Value<'_> = prototype.get("entries")?;
    prototype.prop(
      PredefinedAtom::SymbolIterator,
      Property::from(entries).writable().configurable(),
    )?;
    tag(&prototype, "URLSearchParams")?;
  }
  if let Some(prototype) = Class::<URLSearchParamsIterator>::prototype(ctx)? {
    let next = stepper::<URLSearchParamsIterator>(ctx, "next")?;
    prototype.prop(
      PredefinedAtom::Next,
      Property::from(next).writable().enumerable().configurable(),
    )?;
    tag(&prototype, "URLSearchParams Iterator")?;
    BasePrimordials::init(ctx)?;
    prototype.set_prototype(Some(&BasePrimordials::get(ctx)?.prototype_iterator))?;
  }
  Ok(())
}

pub(super) fn tag(prototype: &Object<'_>, name: &str) -> Result<()> {
  prototype.prop(PredefinedAtom::SymbolToStringTag, Property::from(name).configurable())
}

#[cfg(test)]
mod tests {
  use crate::test::test_sync_with;
  use rquickjs::CatchResultExt;

  fn setup(ctx: &rquickjs::Ctx<'_>) {
    crate::url::init(ctx).unwrap();
  }

  #[tokio::test]
  async fn test_basic() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                params.append('b', '4');
                params.append('c', 8);
                params.delete('a');
                params.delete('b', '2');
                params.toString()
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "b=4&c=8");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_iterate() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                let res = [];
                for (const [name, value] of params) {
                    res.push(`${name}=${value}`);
                }
                res.join('&')
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a=1&b=2&a=3");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_iterate_live_delete() {
    // Deleting the current/later entry during iteration skips it.
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r#"
                const params = new URLSearchParams("foo=0&baz=1&BAR=2");
                const keys = [];
                for (const [name] of params) {
                    keys.push(name);
                    params.delete("baz");
                }
                keys.join(",")
            "#,
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "foo,BAR");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_iterate_live_append() {
    // Appending during iteration causes the new pair to be reached.
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r#"
                const params = new URLSearchParams("foo=0&baz=1");
                const keys = [];
                for (const [name] of params) {
                    keys.push(name);
                    if (name === "baz") params.append("end", "9");
                }
                keys.join(",")
            "#,
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "foo,baz,end");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_iterate_keys_values_live() {
    // keys()/values() must also be live index-based iterators.
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r#"
                const params = new URLSearchParams("a=1&b=2&c=3");
                const k = [...params.keys()].join(",");
                const v = [...params.values()].join(",");
                `${k}|${v}`
            "#,
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a,b,c|1,2,3");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_iterate_entries() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                let res = [];
                for (const [name, value] of params.entries()) {
                    res.push(`${name}=${value}`);
                }
                res.join('&')
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a=1&b=2&a=3");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_iterate_keys() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                let res = [];
                for (const name of params.keys()) {
                    res.push(name);
                }
                res.join('&')
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a&b&a");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_iterate_values() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                let res = [];
                for (const name of params.values()) {
                    res.push(name);
                }
                res.join('&')
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "1&2&3");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_new_string() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams('a=1&b=2&a=3');
                params.toString()
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a=1&b=2&a=3");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_new_string_url() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams('https://google.com?a=1&b=2&a=3');
                params.toString()
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "https%3A%2F%2Fgoogle.com%3Fa=1&b=2&a=3");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_new_object() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams({'a': 1, 'b': 2});
                params.toString()
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a=1&b=2");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_new_array() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams([['a', 1], ['b', 2], ['a', 3]]);
                params.toString()
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a=1&b=2&a=3");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_new_iterator() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                const params2 = new URLSearchParams(params.entries());
                params2.toString()
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a=1&b=2&a=3");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_size() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<usize, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                params.size
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, 3);
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_set() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                params.set('a', '4');
                params.toString()
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a=4&b=2");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_get() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                params.get('a')
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "1");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_get_missing() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<bool, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                params.get('c') === null
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert!(result);
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_get_all() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                params.getAll('a').join('&')
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "1&3");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_get_all_missing() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                params.getAll('c').join('&')
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_has() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<bool, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                params.has('b')
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert!(result);
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_has_value() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<bool, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                params.has('b', 5)
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert!(!result);
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_has_not() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<bool, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '1');
                params.append('b', '2');
                params.append('a', '3');
                params.has('c')
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert!(!result);
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_sort() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '3');
                params.append('b', '2');
                params.append('a', '1');
                params.sort();
                params.toString()
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a=3&a=1&b=2");
      Ok(())
    })
    .await;
  }

  #[tokio::test]
  async fn test_for_each() {
    test_sync_with(|ctx| {
      setup(&ctx);
      let result = ctx
        .eval::<String, _>(
          r"
                const params = new URLSearchParams();
                params.append('a', '3');
                params.append('b', '2');
                params.append('a', '1');
                let res = [];
                params.forEach((value, name) => {
                    res.push(`${name}=${value}`);
                });
                res.join('&')
            ",
        )
        .catch(&ctx)
        .unwrap();
      assert_eq!(result, "a=3&b=2&a=1");
      Ok(())
    })
    .await;
  }
}
