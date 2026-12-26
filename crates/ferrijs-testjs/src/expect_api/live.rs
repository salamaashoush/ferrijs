use std::cmp::Ordering;

use ferrijs_expect::{Asymmetric, Members, Shape, StringOrRegex, TypeTag};
use ferrijs_std::node::util::types::{Class, kind};
use ferrijs_std::utils::literal::literal;
use ferrijs_std::utils::raw::{Engine, Id, Key, Name, Own, Ref};

use super::{
  Ctx, Function, JsType, JsonValue, LiveValue, Value, cached_error, cached_symbol, serde_from_js, type_error,
};

/// A live JS value under assertion — the host half of
/// [`ferrijs_expect::LiveValue`]. Every method here is one JS
/// operation; the matcher decisions all live in core.
///
/// It is there for the length of a matcher's call, so it goes without a context of its
/// own: a comparison makes one of these for every part of what it compares.
pub(super) struct JsLive<'a, 'js> {
  ctx: &'a Ctx<'js>,
  held: Own<'a>,
}

/// The parts of an asymmetric matcher that its description does not show.
const CLASS: &str = "@@class";

impl<'a, 'js> JsLive<'a, 'js> {
  pub(super) fn new(ctx: &'a Ctx<'js>, value: Value<'js>) -> Self {
    let held = Own::from_value(value, Engine::new(ctx));
    Self { ctx, held }
  }

  pub(super) fn value(&self) -> Value<'js> {
    self.held.by_ref().to_value(self.ctx)
  }

  fn as_ref(&self) -> Ref<'_, 'a> {
    self.held.by_ref()
  }

  fn made(&self, held: Own<'a>) -> Self {
    Self { ctx: self.ctx, held }
  }

  fn get(&self, name: Id) -> rquickjs::Result<Self> {
    Ok(self.made(self.as_ref().get(name)?))
  }

  fn read(&self, name: &'static str) -> rquickjs::Result<Self> {
    self.get(literal(self.ctx, name)?)
  }

  fn call(&self, name: &'static str) -> rquickjs::Result<Self> {
    Ok(self.made(self.as_ref().invoke(literal(self.ctx, name)?, &[])?))
  }

  fn is_object(&self) -> bool {
    self.as_ref().is_object()
  }

  fn kind(&self) -> Class {
    kind(self.ctx, self.as_ref())
  }

  /// What it is called in, if it can be gone over.
  fn is_iterable(&self) -> rquickjs::Result<bool> {
    let iterator = cached_symbol(self.ctx, "iterator")?;
    Ok(self.get(iterator)?.as_ref().is_function())
  }

  /// `[...self]`
  fn all(&self) -> rquickjs::Result<Vec<Self>> {
    if self.as_ref().is_array() {
      return (0..self.as_ref().len()?)
        .map(|index| Ok(self.made(self.as_ref().at(index)?)))
        .collect();
    }
    let items: rquickjs::JsIterator<'js, Value<'js>> = rquickjs::FromJs::from_js(self.ctx, self.value())?;
    items.map(|item| Ok(Self::new(self.ctx, item?))).collect()
  }

  /// Its own members, symbols among them.
  fn members(&self) -> rquickjs::Result<Members<Self>> {
    let keys = self.as_ref().keys(true)?;
    keys.iter().map(|id| self.member(id)).collect()
  }

  fn member(&self, id: Id) -> rquickjs::Result<(Key<'a>, Self)> {
    Ok((id.hold(self.as_ref().engine()), self.get(id)?))
  }

  fn array(&self) -> rquickjs::Result<Shape<Self>> {
    let count = self.as_ref().len()?;
    // The engine names the elements that are there first, then what else there is.
    let keys = self.as_ref().keys(true)?;
    let mut items = Vec::with_capacity(keys.len().min(count as usize));
    let mut place = 0;
    for index in 0..count {
      let value = self.made(self.as_ref().at(index)?);
      let mut is_there = !value.as_ref().is_undefined();
      if !is_there {
        let name = self.as_ref().engine().number(f64::from(index));
        is_there = self.as_ref().own(name.by_ref().key()?.id())?.is_some();
      }
      place += usize::from(is_there);
      items.push(is_there.then_some(value));
    }
    let more = (place..keys.len())
      .map(|at| self.member(keys.at(at)))
      .collect::<Result<_, _>>()?;
    Ok(Shape::Array(items, more))
  }

  fn bytes(&self, class: Class) -> rquickjs::Result<Shape<Self>> {
    let (buffer, offset, length) = if matches!(class, Class::ArrayBuffer | Class::SharedArrayBuffer) {
      (self.value(), 0, usize::MAX)
    } else {
      let part =
        |name| Ok::<_, rquickjs::Error>(crate::convert::f64_to_usize(self.read(name)?.number().unwrap_or(0.0)));
      (self.read("buffer")?.value(), part("byteOffset")?, part("byteLength")?)
    };
    let bytes = buffer
      .into_object()
      .and_then(rquickjs::ArrayBuffer::from_object)
      .and_then(|buffer| crate::convert::array_buffer_bytes(&buffer, offset, length))
      .unwrap_or_default();
    let class = class.view().unwrap_or("ArrayBuffer").to_owned();
    Ok(Shape::Bytes { class, bytes })
  }

  fn error(&self) -> rquickjs::Result<Shape<Self>> {
    let part = |name| Ok::<_, rquickjs::Error>(self.read(name)?.text().unwrap_or_default());
    let (name, message) = (part("name")?, part("message")?);
    Ok(Shape::Error { name, message })
  }

  /// The names and values of what an asymmetric matcher wants of an object.
  fn wanted(&self) -> Option<Vec<(String, Self)>> {
    let keys = self.as_ref().keys(false).ok()?;
    let name = |id: Id| id.hold(self.as_ref().engine()).text().ok();
    keys.iter().map(|id| Some((name(id)?, self.get(id).ok()?))).collect()
  }

  /// A `bigint` or a whole number in decimal, with its sign, and what is left of a
  /// number that is not whole.
  fn decimal(&self) -> Option<(bool, String, f64)> {
    if self.js_type() == JsType::BigInt {
      let digits: String = self.value().get::<rquickjs::Coerced<String>>().ok()?.0;
      return Some(match digits.strip_prefix('-') {
        Some(digits) => (true, digits.to_owned(), 0.0),
        None => (false, digits, 0.0),
      });
    }
    let number = self.number()?;
    let whole = number.trunc().abs();
    let digits = if whole > 0.0 {
      format!("{whole:.0}")
    } else {
      "0".to_owned()
    };
    Some((number < 0.0, digits, number.fract().abs()))
  }
}

impl<'a> LiveValue for JsLive<'a, '_> {
  type Error = rquickjs::Error;
  type Key = Key<'a>;

  fn js_type(&self) -> JsType {
    let value = self.as_ref();
    if value.is_object() {
      if value.is_function() {
        JsType::Function
      } else if value.is_array() {
        JsType::Array
      } else {
        JsType::Object
      }
    } else if value.is_string() {
      JsType::String
    } else if value.is_number() {
      JsType::Number
    } else if value.is_bool() {
      JsType::Boolean
    } else if value.is_null() {
      JsType::Null
    } else if value.is_big_int() {
      JsType::BigInt
    } else if value.is_symbol() {
      JsType::Symbol
    } else {
      JsType::Undefined
    }
  }

  fn same_value(&self, other: &Self) -> rquickjs::Result<bool> {
    Ok(self.as_ref().is_same_value(other.as_ref()))
  }

  fn structurally_equal(&self, other: &Self) -> bool {
    ferrijs_expect::equals(self, other, ferrijs_expect::EqualityMode::Loose, None).unwrap_or_else(|_| {
      let _ = self.ctx.catch();
      false
    })
  }

  fn truthy(&self) -> bool {
    self.as_ref().is_true()
  }

  fn number(&self) -> Option<f64> {
    self.as_ref().as_number()
  }

  fn text(&self) -> Option<String> {
    self.as_ref().is_string().then(|| self.value().get().ok()).flatten()
  }

  fn length(&self) -> rquickjs::Result<Option<f64>> {
    if !self.is_object() && !self.as_ref().is_string() {
      return Ok(None);
    }
    Ok(self.read("length")?.number())
  }

  fn spread(&self) -> rquickjs::Result<Option<Vec<Self>>> {
    if let Some(text) = self.text() {
      let letter = |letter: char| {
        let letter = rquickjs::String::from_str(self.ctx.clone(), letter.encode_utf8(&mut [0; 4]))?;
        Ok(Self::new(self.ctx, letter.into_value()))
      };
      return text.chars().map(letter).collect::<Result<_, _>>().map(Some);
    }
    if !self.is_object() || !self.is_iterable()? {
      return Ok(None);
    }
    self.all().map(Some)
  }

  fn instance_of(&self, ctor: &Self) -> rquickjs::Result<bool> {
    // `v instanceof C` IS `C[Symbol.hasInstance](v)` — every function
    // inherits the ordinary implementation from `Function.prototype`,
    // and a class defining its own is honoured for free.
    if !ctor.is_object() {
      return Ok(false);
    }
    let has_instance = cached_symbol(self.ctx, "hasInstance")?;
    let answer = ctor.as_ref().invoke(has_instance, &[self.as_ref()])?;
    Ok(answer.by_ref().is_true())
  }

  fn describe(&self) -> String {
    let mut out = String::new();
    let value = self.value();
    if ferrijs::std::node::inspect::Inspector::new(false)
      .quoted()
      .value(&mut out, &value, 0)
      .is_err()
    {
      let _ = self.ctx.catch();
      return value.type_name().to_string();
    }
    out
  }

  fn shape(&self) -> rquickjs::Result<Shape<Self>> {
    let value = self.as_ref();
    if !value.is_object() {
      return Ok(Shape::Primitive);
    }
    if value.is_function() {
      return Ok(Shape::Function);
    }
    if value.is_array() {
      return self.array();
    }
    let class = self.kind();
    Ok(match class {
      Class::Date => Shape::Date(self.call("getTime")?.number().unwrap_or(f64::NAN)),
      Class::RegExp => Shape::RegExp {
        source: self.read("source")?.text().unwrap_or_default(),
        flags: self.read("flags")?.text().unwrap_or_default(),
      },
      Class::Error => self.error()?,
      Class::Map => {
        let pairs = self.all()?.into_iter().map(|pair| {
          if !pair.as_ref().is_array() {
            return Err(type_error(self.ctx, "expect: a Map entry was not a [key, value] pair"));
          }
          let part = |at| Ok::<_, rquickjs::Error>(self.made(pair.as_ref().at(at)?));
          Ok((part(0)?, part(1)?))
        });
        Shape::Map(pairs.collect::<Result<_, _>>()?)
      },
      Class::Set => Shape::Set(self.all()?),
      Class::Number | Class::String | Class::Boolean | Class::BigInt | Class::Symbol => {
        Shape::Boxed(self.call("valueOf")?)
      },
      Class::ArrayBuffer | Class::SharedArrayBuffer => self.bytes(class)?,
      class if class.view().is_some() => self.bytes(class)?,
      // A class written in Rust, the web's among them, has nothing of its own to see.
      Class::Other if value.inherits(Ref::of(&cached_error(self.ctx)?))? => self.error()?,
      Class::Other if self.get(cached_symbol(self.ctx, "toStringTag")?)?.text().as_deref() == Some("URL") => {
        Shape::Url(self.read("href")?.text().unwrap_or_default())
      },
      _ if self.is_iterable()? => Shape::Iterable(self.all()?, self.members()?),
      _ => Shape::Object(self.members()?),
    })
  }

  fn get_prop(&self, key: &str) -> rquickjs::Result<Option<Self>> {
    // A property read, not a structural walk: `toHaveProperty` should
    // see a getter and an inherited field, which own-enumerable-keys
    // would miss.
    if !self.is_object() {
      // All that a string has.
      let length = if key == "length" { self.length()? } else { None };
      return Ok(length.map(|length| self.made(self.as_ref().engine().number(length))));
    }
    let name = Name::new(self.ctx, key)?;
    self.property(name.id())
  }

  fn get_key(&self, key: &Key<'a>) -> rquickjs::Result<Option<Self>> {
    if self.is_object() {
      self.property(key.id())
    } else {
      Ok(None)
    }
  }

  fn class_name(&self) -> Option<String> {
    if !self.is_object() {
      return None;
    }
    let class = self.read("constructor").ok()?;
    if !class.is_object() {
      return None;
    }
    class.read("name").ok()?.text()
  }

  fn ref_id(&self) -> Option<u64> {
    self.is_object().then(|| self.as_ref().address() as u64)
  }

  fn enter(&self, level: usize) -> rquickjs::Result<()> {
    self.as_ref().engine().enter(level)
  }

  fn as_json(&self) -> Option<JsonValue> {
    serde_from_js(self.ctx, self.value()).ok().or_else(|| {
      let _ = self.ctx.catch();
      None
    })
  }

  fn asymmetric(&self) -> Option<Asymmetric<Self>> {
    if !self.as_ref().is_plain() {
      return None;
    }
    let tag = self.read(ferrijs_expect::ASYM_TAG_KEY).ok()?;
    if !tag.as_ref().is_string() {
      return None;
    }
    let part = |name| self.read(name).ok();
    let said = |name| part(name)?.text();
    Some(match tag.text()?.as_str() {
      "anything" => Asymmetric::Anything,
      "any" => {
        let name = said("name")?;
        match TypeTag::from_name(&name) {
          // Told apart by the class itself where there is one: two may have one name.
          TypeTag::Custom(_) if part(CLASS)?.is_object() => Asymmetric::InstanceOf {
            name,
            class: part(CLASS)?,
          },
          tag => Asymmetric::Any(tag),
        }
      },
      "arrayContaining" => Asymmetric::ArrayContaining(part("items")?.all().ok()?),
      "objectContaining" => Asymmetric::ObjectContaining(part("subset")?.wanted()?),
      "stringContaining" => Asymmetric::StringContaining(said("substring")?),
      "stringMatching" => {
        let source = said("regex").or_else(|| said("substring"))?;
        Asymmetric::StringMatching(StringOrRegex::regex(source, said("flags").unwrap_or_default()))
      },
      "closeTo" => Asymmetric::CloseTo {
        value: part("value")?.number()?,
        digits: part("digits")?.as_ref().int(),
      },
      "arrayOf" => Asymmetric::ArrayOf(Box::new(part("sample")?)),
      "custom" => Asymmetric::Custom {
        name: said("name")?,
        args: part("args")?.all().ok()?,
      },
      "not" => Asymmetric::Not(Box::new(part("inner")?.asymmetric()?)),
      _ => return None,
    })
  }

  fn order(&self, other: &Self) -> Option<Ordering> {
    if let (Some(a), Some(b)) = (self.number(), other.number()) {
      return a.partial_cmp(&b);
    }
    // A `bigint` has no end, so one is compared in full. Next to an infinite number all
    // of them are the same.
    for (number, is_ours) in [(self.number(), true), (other.number(), false)] {
      if let Some(number) = number.filter(|number| !number.is_finite()) {
        let order = number.partial_cmp(&0.0)?;
        return Some(if is_ours { order } else { order.reverse() });
      }
    }
    let ((is_less, a, more), (other_is_less, b, other_more)) = (self.decimal()?, other.decimal()?);
    let size = a.len().cmp(&b.len()).then_with(|| a.cmp(&b));
    let size = size.then_with(|| more.total_cmp(&other_more));
    let is_zero = |digits: &str, more: f64| digits == "0" && more <= 0.0;
    Some(
      match (is_less && !is_zero(&a, more), other_is_less && !is_zero(&b, other_more)) {
        (false, false) => size,
        (true, true) => size.reverse(),
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
      },
    )
  }

  fn is_in(&self, text: &Self) -> rquickjs::Result<Option<bool>> {
    if self.as_ref().is_string() {
      return Ok(
        text
          .text()
          .zip(self.text())
          .map(|(text, wanted)| text.contains(&wanted)),
      );
    }
    if self.kind() != Class::RegExp {
      return Ok(None);
    }
    // One with `g` goes on from where it was, and is left there.
    let last = literal(self.ctx, "lastIndex")?;
    let before = self.as_ref().get(last)?;
    self.as_ref().set(last, self.as_ref().engine().number(0.0))?;
    let answer = self.as_ref().invoke(literal(self.ctx, "test")?, &[text.as_ref()]);
    self.as_ref().set(last, before)?;
    Ok(Some(answer?.by_ref().is_true()))
  }
}

impl JsLive<'_, '_> {
  /// `self[name]` if it is there, on it or on what it inherits from.
  fn property(&self, name: Id) -> rquickjs::Result<Option<Self>> {
    let found = self.get(name)?;
    if found.as_ref().is_undefined() && !self.as_ref().has(name)? {
      return Ok(None);
    }
    Ok(Some(found))
  }
}

/// `expect.any(class)`, which carries the class where nobody prints it.
pub(super) fn any_of<'js>(ctx: &Ctx<'js>, class: &Function<'js>) -> rquickjs::Result<rquickjs::Object<'js>> {
  let made = rquickjs::Object::new(ctx.clone())?;
  made.set("name", class.get::<_, Option<String>>("name")?.unwrap_or_default())?;
  made.prop(CLASS, rquickjs::object::Property::from(class.clone()))?;
  Ok(made)
}
