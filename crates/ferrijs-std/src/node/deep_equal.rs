//! Structural equality, after Node 27's `internal/util/comparisons`.
//!
//! One implementation, shared by `util.isDeepStrictEqual` and by
//! `assert.deepEqual` / `assert.deepStrictEqual`.

use rquickjs::atom::PredefinedAtom;
use rquickjs::{Class, Ctx, Result, Value, qjs};

use super::util::types::{Class as Kind, class_of};
use crate::url::url_class::URL;
use crate::utils::raw::{Engine, Id, Keys, Own, Ref, Stack};

/// How two values are to be equal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
  /// `assert.deepEqual`: `==` on primitives, prototypes ignored.
  Loose,
  /// `assert.deepStrictEqual`: `Object.is` on primitives, prototypes must
  /// match.
  Strict,
  /// `Strict`, but for the prototypes.
  Structure,
  /// The first has at least what the second does.
  Partial,
}

/// Compare two values the way `assert.deepEqual` / `deepStrictEqual` do.
///
/// # Errors
///
/// What a getter throws, or the engine for what is nested too deep.
pub fn deep_equal<'js>(a: &Value<'js>, b: &Value<'js>, mode: Mode) -> Result<bool> {
  let ctx = a.ctx();
  let engine = Engine::new(ctx);
  let mut comparison = Comparison {
    ctx,
    engine,
    mode,
    open: Vec::new(),
    stack: Stack::new(engine),
  };
  comparison.equal(Ref::of(a), Ref::of(b))
}

/// `Object.is`, which `assert.strictEqual` asks for.
#[must_use]
pub fn strict_equal<'js>(a: &Value<'js>, b: &Value<'js>) -> bool {
  Ref::of(a).is_same_value(Ref::of(b))
}

/// `==`, but for `NaN`, which is itself here.
///
/// # Errors
///
/// What a `valueOf` throws.
pub fn loose_equal<'js>(a: &Value<'js>, b: &Value<'js>) -> Result<bool> {
  Ok(Ref::of(a).is_loosely(Ref::of(b))? || both_nan(Ref::of(a), Ref::of(b)))
}

fn both_nan(a: Ref<'_, '_>, b: Ref<'_, '_>) -> bool {
  let is = |value: Ref<'_, '_>| value.as_number().is_some_and(f64::is_nan);
  is(a) && is(b)
}

fn is_plain_object(value: Ref<'_, '_>) -> bool {
  value.is_object() && !value.is_function()
}

struct Comparison<'c, 'js> {
  ctx: &'c Ctx<'js>,
  engine: Engine<'c>,
  mode: Mode,
  /// The pairs being compared, outermost first: where the two come round to
  /// themselves together, they are equal as far as they go.
  open: Vec<(*mut std::ffi::c_void, *mut std::ffi::c_void)>,
  stack: Stack<'c>,
}

/// What a value is by `Object.prototype.toString`.
fn tag(kind: Kind, value: Ref<'_, '_>) -> &'static str {
  match kind {
    Kind::Arguments => "Arguments",
    Kind::Error => "Error",
    Kind::Boolean => "Boolean",
    Kind::Number => "Number",
    Kind::String => "String",
    Kind::Date => "Date",
    Kind::RegExp => "RegExp",
    _ if value.is_array() => "Array",
    _ if value.is_function() => "Function",
    _ => "Object",
  }
}

const fn is_typed(kind: Kind) -> bool {
  kind as u8 >= Kind::Int8Array as u8
}

const fn is_boxed(kind: Kind) -> bool {
  matches!(
    kind,
    Kind::BigInt | Kind::Boolean | Kind::Number | Kind::String | Kind::Symbol
  )
}

const fn is_buffer(kind: Kind) -> bool {
  matches!(kind, Kind::ArrayBuffer | Kind::SharedArrayBuffer)
}

/// The memory of a buffer or a view, until anything runs.
#[allow(unsafe_code)]
fn memory<'a>(engine: Engine<'_>, value: Ref<'a, '_>, kind: Kind) -> &'a [u8] {
  let raw = engine.raw();
  // SAFETY: a live value of the class that was found, whose memory is read
  // before anything could take it away.
  unsafe {
    if is_buffer(kind) {
      let mut length = 0;
      let start = qjs::JS_GetArrayBuffer(raw, &raw mut length, value.raw());
      if start.is_null() {
        qjs::JS_FreeValue(raw, qjs::JS_GetException(raw));
        return &[];
      }
      #[allow(clippy::cast_possible_truncation)] // It is in memory.
      return std::slice::from_raw_parts(start, length as usize);
    }
    let (mut offset, mut length, mut total) = (0, 0, 0);
    let buffer = if kind == Kind::DataView {
      return &[];
    } else {
      qjs::JS_GetTypedArrayBuffer(raw, value.raw(), &raw mut offset, &raw mut length, std::ptr::null_mut())
    };
    if qjs::JS_IsException(buffer) {
      qjs::JS_FreeValue(raw, qjs::JS_GetException(raw));
      return &[];
    }
    let start = qjs::JS_GetArrayBuffer(raw, &raw mut total, buffer);
    // The view has a reference to it as well.
    qjs::JS_FreeValue(raw, buffer);
    if start.is_null() {
      qjs::JS_FreeValue(raw, qjs::JS_GetException(raw));
      return &[];
    }
    #[allow(clippy::cast_possible_truncation)] // As above.
    std::slice::from_raw_parts(start.add(offset as usize), length as usize)
  }
}

/// Whether `part` is in `whole`, in order, with anything between.
fn has_in_order(whole: &[u8], part: &[u8]) -> bool {
  let mut whole = whole.iter();
  part.iter().all(|wanted| whole.any(|byte| byte == wanted))
}

impl<'c> Comparison<'c, '_> {
  fn name(&self, text: &str) -> Result<Id> {
    // Some built-in has each of these names, so the engine keeps its atom.
    crate::utils::raw::Name::new(self.ctx, text).map(|name| name.id())
  }

  fn is_strict(&self) -> bool {
    self.mode != Mode::Loose
  }

  fn is_partial(&self) -> bool {
    self.mode == Mode::Partial
  }

  fn equal(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>) -> Result<bool> {
    if a.is_same_value(b) {
      return Ok(true);
    }
    let objects = (is_plain_object(a), is_plain_object(b));
    if objects == (true, true) {
      return self.objects(a, b);
    }
    if objects != (false, false) || self.is_strict() {
      return Ok(false);
    }
    Ok(a.is_loosely(b)? || both_nan(a, b))
  }

  fn objects(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>) -> Result<bool> {
    if self.mode == Mode::Strict && !self.is_of_one_class(a, b)? {
      return Ok(false);
    }
    let (kind, other) = (class_of(self.ctx, a.raw()), class_of(self.ctx, b.raw()));
    let is_array = a.is_array();
    if is_array != b.is_array() || !self.has_one_tag(a, kind, b, other)? {
      return Ok(false);
    }
    if is_array {
      let (length, wanted) = (a.len()?, b.len()?);
      if length != wanted && !(self.is_partial() && length > wanted) {
        return Ok(false);
      }
      return self.within(a, b, kind, true);
    }
    // Some that only look alike by their tags are not.
    if (kind != other && !(is_buffer(kind) && is_buffer(other)))
      || (kind != Kind::Other && !self.has_one_state(a, b, kind)?)
    {
      return Ok(false);
    }
    if kind == Kind::Other && !self.is_one_url(a, b) {
      return Ok(false);
    }
    self.within(a, b, kind, false)
  }

  fn is_of_one_class(&self, a: Ref<'_, 'c>, b: Ref<'_, 'c>) -> Result<bool> {
    let name = Id::known(PredefinedAtom::Constructor);
    let class_of = |value: Ref<'_, 'c>| {
      if value.is_promise() {
        return super::async_context::unwatched(self.ctx, || value.get(name));
      }
      value.get(name)
    };
    let class = class_of(a)?;
    if !class.by_ref().is_undefined() && a.own(name)?.is_none() {
      return Ok(class.by_ref().is(class_of(b)?.by_ref()));
    }
    Ok(a.prototype()?.by_ref().is(b.prototype()?.by_ref()))
  }

  fn has_one_tag(&self, a: Ref<'_, 'c>, kind: Kind, b: Ref<'_, 'c>, other: Kind) -> Result<bool> {
    let name = Id::known(PredefinedAtom::SymbolToStringTag);
    let (one, two) = (a.get(name)?, b.get(name)?);
    let (one, two) = (one.by_ref(), two.by_ref());
    if !one.is_undefined() || !two.is_undefined() {
      return Ok(one.is(two));
    }
    Ok(tag(kind, a) == tag(other, b))
  }

  fn is_one_url(&self, a: Ref<'_, 'c>, b: Ref<'_, 'c>) -> bool {
    let read = |value: Ref<'_, 'c>| Class::<URL<'_>>::from_value(&value.to_value(self.ctx)).ok();
    match (read(a), read(b)) {
      (Some(a), Some(b)) => a.borrow().read(|a| b.borrow().read(|b| a == b)),
      (None, None) => true,
      _ => false,
    }
  }

  /// Whether two of a class are equal in what is no property of theirs.
  fn has_one_state(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>, kind: Kind) -> Result<bool> {
    match kind {
      Kind::WeakMap | Kind::WeakSet | Kind::Promise => Ok(false),
      Kind::Set | Kind::Map => {
        let (size, wanted) = (self.size(a)?, self.size(b)?);
        Ok(size.total_cmp(&wanted).is_eq() || (self.is_partial() && size > wanted))
      },
      Kind::Date => {
        let name = Id::known(PredefinedAtom::ValueOf);
        let (a, b) = (a.invoke(name, &[])?, b.invoke(name, &[])?);
        Ok(a.by_ref().is_same_value(b.by_ref()))
      },
      Kind::RegExp => {
        for name in [PredefinedAtom::Source, PredefinedAtom::Flags, PredefinedAtom::LastIndex] {
          let name = Id::known(name);
          if !a.get(name)?.by_ref().is(b.get(name)?.by_ref()) {
            return Ok(false);
          }
        }
        Ok(true)
      },
      Kind::Error => {
        for name in ["message", "name", "cause", "errors"] {
          if !self.has_same_detail(a, b, self.name(name)?, name == "message")? {
            return Ok(false);
          }
        }
        let cause = self.name("cause")?;
        let (has, wanted) = (a.own(cause)?.is_some(), b.own(cause)?.is_some());
        Ok(has == wanted || (self.is_partial() && !wanted))
      },
      kind if is_boxed(kind) => {
        let name = Id::known(PredefinedAtom::ValueOf);
        let (a, b) = (a.invoke(name, &[])?, b.invoke(name, &[])?);
        Ok(a.by_ref().is_same_value(b.by_ref()))
      },
      Kind::DataView => {
        let bytes = self.name("byteLength")?;
        let length = a.get(bytes)?.by_ref().to_number()?;
        if length.to_bits() != b.get(bytes)?.by_ref().to_number()?.to_bits() {
          return Ok(false);
        }
        let read = self.name("getUint8")?;
        let mut at = 0.0;
        while at < length {
          let place = self.engine.number(at);
          let (one, two) = (a.invoke(read, &[place.by_ref()])?, b.invoke(read, &[place.by_ref()])?);
          if !one.by_ref().is(two.by_ref()) {
            return Ok(false);
          }
          at += 1.0;
        }
        Ok(true)
      },
      kind if is_buffer(kind) || is_typed(kind) => {
        let other = class_of(self.ctx, b.raw());
        let (one, two) = (memory(self.engine, a, kind), memory(self.engine, b, other));
        if self.is_partial() && one.len() != two.len() {
          return Ok(has_in_order(one, two));
        }
        let floats = matches!(kind, Kind::Float16Array | Kind::Float32Array | Kind::Float64Array);
        if one == two && (self.is_strict() || !floats) {
          return Ok(true);
        }
        if one.len() != two.len() || self.is_strict() || !floats {
          return Ok(false);
        }
        // Loosely, 0 is -0, and NaN is not itself.
        for at in 0..a.len()? {
          if !a.at(at)?.by_ref().is(b.at(at)?.by_ref()) {
            return Ok(false);
          }
        }
        Ok(true)
      },
      _ => Ok(true),
    }
  }

  /// One that is enumerable is compared with the rest.
  fn has_same_detail(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>, name: Id, may_be_empty: bool) -> Result<bool> {
    if b.own(name)? == Some(true) {
      return Ok(true);
    }
    let wanted = b.get(name)?;
    let wanted = wanted.by_ref();
    if self.is_partial() && (wanted.is_undefined() || (may_be_empty && wanted.is_string() && wanted.is_empty_text())) {
      return Ok(true);
    }
    self.equal(a.get(name)?.by_ref(), wanted)
  }

  /// Compare what the two hold, unless that is already being done.
  fn within(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>, kind: Kind, is_array: bool) -> Result<bool> {
    let pair = (a.address(), b.address());
    if let Some((_, other)) = self.open.iter().rev().find(|(one, _)| *one == pair.0) {
      return Ok(*other == pair.1);
    }
    self.stack.enter()?;
    self.open.push(pair);
    let equal = self.contents(a, b, kind, is_array);
    self.open.pop();
    self.stack.leave();
    equal
  }

  fn contents(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>, kind: Kind, is_array: bool) -> Result<bool> {
    let indexed = is_array || is_typed(kind);
    let symbols = self.is_strict();
    let wanted = b.keys(symbols)?;
    let count = |keys: &Keys<'_>| keys.iter().filter(|name| !indexed || !name.is_index()).count();
    if !self.is_partial() && count(&wanted) != count(&a.keys(symbols)?) {
      return Ok(false);
    }
    for name in wanted.iter().filter(|name| !indexed || !name.is_index()) {
      if a.own(name)? != Some(true) || !self.equal(a.get(name)?.by_ref(), b.get(name)?.by_ref())? {
        return Ok(false);
      }
    }
    match kind {
      _ if is_array && self.is_partial() => self.has_items(a, b),
      _ if is_array => self.has_same_items(a, b),
      Kind::Set => self.sets(a, b),
      Kind::Map => self.maps(a, b),
      _ => Ok(true),
    }
  }

  fn has_same_items(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>) -> Result<bool> {
    let loose = self.mode == Mode::Loose;
    let nothing = |value: Ref<'_, '_>| loose && value.is_null();
    for at in 0..a.len()? {
      let (one, two) = (a.at(at)?, b.at(at)?);
      let (one, two) = (one.by_ref(), two.by_ref());
      if one.is_undefined() || two.is_undefined() {
        let place = self.engine.number(f64::from(at));
        let name = place.by_ref().key()?;
        let (has, wanted) = (a.own(name.id())?.is_some(), b.own(name.id())?.is_some());
        if !has && !wanted {
          // There may be many more holes than items.
          return self.has_same_indices(a, b);
        }
        if (has != wanted || !one.is_undefined() || !two.is_undefined()) && !nothing(one) && !nothing(two) {
          return Ok(false);
        }
      } else if !self.equal(one, two)? {
        return Ok(false);
      }
    }
    Ok(true)
  }

  fn has_same_indices(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>) -> Result<bool> {
    let (keys, wanted) = (a.keys(false)?, b.keys(false)?);
    if keys.len() != wanted.len() {
      return Ok(false);
    }
    for name in wanted.iter() {
      if a.own(name)?.is_none() || !self.equal(a.get(name)?.by_ref(), b.get(name)?.by_ref())? {
        return Ok(false);
      }
    }
    Ok(true)
  }

  /// Whether the items of `b` are in `a`, in order, with anything between.
  fn has_items(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>) -> Result<bool> {
    let (keys, wanted) = (a.keys(false)?, b.keys(false)?);
    let mut from = 0;
    for name in wanted.iter().filter(|name| name.is_index()) {
      let item = b.get(name)?;
      loop {
        if from == keys.len() || !keys.at(from).is_index() {
          return Ok(false);
        }
        from += 1;
        if self.equal(a.get(keys.at(from - 1))?.by_ref(), item.by_ref())? {
          break;
        }
      }
    }
    Ok(true)
  }

  fn size(&self, of: Ref<'_, 'c>) -> Result<f64> {
    of.get(self.name("size")?)?.by_ref().to_number()
  }

  /// What a `Set` holds, or the keys of a `Map`.
  fn members(&self, of: Ref<'_, 'c>) -> Result<Vec<Own<'c>>> {
    let iterator = of.invoke(self.name("keys")?, &[])?;
    let iterator = iterator.by_ref();
    let next = iterator.get(Id::known(PredefinedAtom::Next))?;
    let (done, value) = (Id::known(PredefinedAtom::Done), Id::known(PredefinedAtom::Value));
    let mut members = Vec::new();
    loop {
      let step = next.by_ref().call(iterator, &[])?;
      if step.by_ref().get(done)?.by_ref().is_true() {
        return Ok(members);
      }
      members.push(step.by_ref().get(value)?);
    }
  }

  fn has(&self, of: Ref<'_, 'c>, member: Ref<'_, 'c>) -> Result<bool> {
    let has = of.invoke(Id::known(PredefinedAtom::Has), &[member])?;
    Ok(has.by_ref().is_true())
  }

  fn value_of(&self, map: Ref<'_, 'c>, key: Ref<'_, 'c>) -> Result<Own<'c>> {
    map.invoke(self.name("get")?, &[key])
  }

  /// Whether a primitive that is not there may loosely be another that is.
  fn may_be_another(&self, member: Ref<'_, 'c>) -> Result<bool> {
    if self.is_strict() || is_plain_object(member) {
      return Ok(false);
    }
    if member.is_string() {
      return Ok(!member.to_number()?.is_nan());
    }
    Ok(member.is_nullish() || member.is_bool() || member.as_number().is_some_and(|number| !number.is_nan()))
  }

  fn sets(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>) -> Result<bool> {
    let mut missing = Vec::new();
    for member in self.members(b)? {
      if !self.has(a, member.by_ref())? {
        if !is_plain_object(member.by_ref()) && !self.may_be_another(member.by_ref())? {
          return Ok(false);
        }
        missing.push(member);
      }
    }
    if missing.is_empty() {
      return Ok(true);
    }
    for member in self.members(a)? {
      if self.has(b, member.by_ref())? {
        continue;
      }
      let mut found = None;
      for (at, wanted) in missing.iter().enumerate() {
        if self.equal(member.by_ref(), wanted.by_ref())? {
          found = Some(at);
          break;
        }
      }
      match found {
        Some(at) => drop(missing.remove(at)),
        None if self.is_partial() => {},
        None => return Ok(false),
      }
    }
    Ok(missing.is_empty())
  }

  fn maps(&mut self, a: Ref<'_, 'c>, b: Ref<'_, 'c>) -> Result<bool> {
    let mut missing = Vec::new();
    for key in self.members(b)? {
      if is_plain_object(key.by_ref()) {
        missing.push(key);
        continue;
      }
      let wanted = self.value_of(b, key.by_ref())?;
      if self.has(a, key.by_ref())? && self.equal(self.value_of(a, key.by_ref())?.by_ref(), wanted.by_ref())? {
        continue;
      }
      if !self.may_be_another(key.by_ref())? {
        return Ok(false);
      }
      missing.push(key);
    }
    if missing.is_empty() {
      return Ok(true);
    }
    for key in self.members(a)? {
      let value = self.value_of(a, key.by_ref())?;
      if !is_plain_object(key.by_ref())
        && self.has(b, key.by_ref())?
        && (self.is_strict() || self.equal(value.by_ref(), self.value_of(b, key.by_ref())?.by_ref())?)
      {
        continue;
      }
      let mut found = None;
      for (at, wanted) in missing.iter().enumerate() {
        if self.equal(key.by_ref(), wanted.by_ref())?
          && self.equal(value.by_ref(), self.value_of(b, wanted.by_ref())?.by_ref())?
        {
          found = Some(at);
          break;
        }
      }
      match found {
        Some(at) => drop(missing.remove(at)),
        None if self.is_partial() => {},
        None => return Ok(false),
      }
    }
    Ok(missing.is_empty())
  }
}
