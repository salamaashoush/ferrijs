use alloc::string::{String, ToString as _};
use alloc::vec::Vec;

use rquickjs::{
  ArrayBuffer, Coerced, Exception, Filter, FromJs, Function, Null, Object, String as JSString, TypedArray, Value,
  atom::PredefinedAtom,
  function::This,
  object::ObjectIter,
  qjs::{self, JS_GetClassID, JS_GetProperty, JS_GetPropertyUint32, JS_TAG_EXCEPTION, JS_VALUE_GET_NORM_TAG},
};
use serde::{
  de::{self, IntoDeserializer},
  forward_to_deserialize_any,
};

use crate::err::{Error, Result, Step, one_of};
use crate::utils::{as_key, string_lossy};
use crate::{MAX_SAFE_INTEGER, MIN_SAFE_INTEGER};

// Class IDs, for internal, deserialization purposes only.
// FIXME: This can change since the ABI is not stable.
// See https://github.com/quickjs-ng/quickjs/issues/758
enum ClassId {
  Number = 4,
  String = 5,
  Bool = 6,
  BigInt = 35,
}

/// `Deserializer` is a deserializer for [Value] values, implementing the `serde::Deserializer` trait.
///
/// This struct is responsible for converting [Value], into Rust types using the Serde deserialization framework.
///
/// # Example
///
/// ```
/// # use rquickjs::{Runtime, Context, Value};
/// # use ferrijs_serde::Deserializer;
/// # use serde::Deserializer as _;
/// #
/// let rt = Runtime::new().unwrap();
/// let ctx = Context::full(&rt).unwrap();
/// ctx.with(|ctx| {
///     let value = ctx.eval::<Value<'_>, _>("42").unwrap();
///     let mut deserializer = Deserializer::from(value);
///     let number: i32 = serde::Deserialize::deserialize(&mut deserializer).unwrap();
///     assert_eq!(number, 42);
/// });
/// ```
pub struct Deserializer<'js> {
  value: Value<'js>,
  /// In strict mode, only JSON-able values are allowed.
  strict: bool,
  map_key: bool,
  /// The value belonging to the key `next_key_seed` just handed out.
  /// Only the value: the key half of the pair upstream kept here was
  /// never read, and building it cost a `JS_DupValue` plus a
  /// `JS_DupContext` for every property of every object.
  current_kv: Option<Value<'js>>,
  /// Stack to track circular dependencies.
  stack: Vec<Value<'js>>,
}

/// How deep a value may be nested. A script decides how deep it is, and what
/// the host then does with the answer recurses as well: past the end of the
/// thread's stack the process is gone.
const DEEPEST: usize = 512;

/// Whether a walk may go into a value `level` deep, with a `RangeError` pending
/// where not. It asks the engine now and then how much of the stack is left.
///
/// # Safety
///
/// `raw` is a live context, on the thread that may use it.
#[must_use]
pub unsafe fn may_enter(raw: *mut qjs::JSContext, level: usize) -> bool {
  /// It does nothing. The engine looks at the stack before it calls one.
  unsafe extern "C" fn nothing(
    _: *mut qjs::JSContext,
    _: qjs::JSValue,
    _: core::ffi::c_int,
    _: *mut qjs::JSValue,
  ) -> qjs::JSValue {
    qjs::JS_UNDEFINED
  }
  if level >= DEEPEST {
    // SAFETY: the caller's context, and a message that needs no arguments.
    unsafe { qjs::JS_ThrowRangeError(raw, c"value is nested too deep".as_ptr()) };
    return false;
  }
  if level % 8 != 7 {
    return true;
  }
  // SAFETY: a live context, and a function of the kind it is said to be, which
  // is let go of again. What it answers needs no freeing.
  unsafe {
    let kind = qjs::JSCFunctionEnum_JS_CFUNC_generic;
    let probe = qjs::JS_NewCFunction2(raw, Some(nothing), c"".as_ptr(), 0, kind, 0);
    let answer = qjs::JS_Call(raw, probe, qjs::JS_UNDEFINED, 0, core::ptr::null_mut());
    qjs::JS_FreeValue(raw, probe);
    !qjs::JS_IsException(answer)
  }
}

impl<'js> Deserializer<'js> {
  #[must_use]
  pub fn new(value: Value<'js>) -> Self {
    Self::from(value)
  }

  #[must_use]
  pub fn with_strict(self) -> Self {
    Self { strict: true, ..self }
  }
}

impl<'de> From<Value<'de>> for Deserializer<'de> {
  fn from(value: Value<'de>) -> Self {
    Self {
      value,
      strict: false,
      map_key: false,
      current_kv: None,
      // The stack tracks nesting DEPTH, which is a handful of frames
      // for any real document; reserving a hundred `Value` slots
      // allocated 1.6 KiB on every top-level conversion to hold five.
      stack: Vec::new(),
    }
  }
}

impl<'js> Deserializer<'js> {
  fn deserialize_number<'de, V>(&mut self, visitor: V) -> Result<V::Value>
  where
    V: de::Visitor<'de>,
  {
    if let Some(i) = self.value.as_int() {
      return visitor.visit_i32(i);
    }

    if let Some(f64_representation) = self.value.as_float() {
      let is_positive = f64_representation.is_sign_positive();
      let safe_integer_range = (MIN_SAFE_INTEGER as f64)..=(MAX_SAFE_INTEGER as f64);
      let whole = (f64_representation % 1.0) == 0.0;

      if whole && is_positive && f64_representation <= f64::from(u32::MAX) {
        return visitor.visit_u32(f64_representation as u32);
      }

      if whole && safe_integer_range.contains(&f64_representation) {
        let x = f64_representation as i64;
        return visitor.visit_i64(x);
      }

      return visitor.visit_f64(f64_representation);
    }

    Err(Error::new(Exception::throw_type(
      self.value.ctx(),
      "Unsupported number type",
    )))
  }

  /// The value as a `T` when it is a primitive `BigInt`, range-checked;
  /// `None` for any other value, which takes the untyped path.
  fn big_int<T>(&self) -> Result<Option<T>>
  where
    T: TryFrom<i128> + TryFrom<u128>,
  {
    if !self.value.is_big_int() {
      return Ok(None);
    }
    // `ToString` of a primitive `BigInt` is the engine's own decimal
    // rendering; it does not consult `BigInt.prototype.toString`.
    let text = Coerced::<String>::from_js(self.value.ctx(), self.value.clone())
      .map_err(Error::new)?
      .0;
    let fits = match text.parse::<i128>() {
      Ok(n) => T::try_from(n).ok(),
      Err(_) => text.parse::<u128>().ok().and_then(|n| T::try_from(n).ok()),
    };
    fits.map(Some).ok_or_else(|| {
      <Error as de::Error>::custom(alloc::format!(
        "BigInt {text}n is out of range for {}",
        core::any::type_name::<T>()
      ))
    })
  }

  /// The bytes of an `ArrayBuffer` or a `Uint8Array` (a `Buffer` among
  /// them), copied out; `None` for any other value.
  fn byte_view(&self) -> Result<Option<Vec<u8>>> {
    let detached = || <Error as de::Error>::custom("the ArrayBuffer is detached");
    if let Some(buffer) = ArrayBuffer::from_value(self.value.clone()) {
      // SAFETY: copied out before any script can run and detach or
      // resize the buffer.
      let bytes = unsafe { buffer.as_bytes() }.ok_or_else(detached)?;
      return Ok(Some(bytes.to_vec()));
    }
    if let Ok(view) = TypedArray::<u8>::from_value(self.value.clone()) {
      // SAFETY: as above.
      let bytes = unsafe { view.as_bytes() }.ok_or_else(detached)?;
      return Ok(Some(bytes.to_vec()));
    }
    Ok(None)
  }

  /// Pops the last visited value present in the stack.
  fn pop_visited(&mut self) -> Result<Value<'js>> {
    let v = self
      .stack
      .pop()
      .ok_or_else(|| Error::new("No entries found in the deserializer stack"))?;
    Ok(v)
  }

  /// When stringifying, circular dependencies are not allowed. This function
  /// checks the current value stack to ensure that if the same value (tag and
  /// bits) is found again a proper error is raised.
  fn check_cycles(&self) -> Result<()> {
    // SAFETY: the context of a live value.
    if !unsafe { may_enter(self.value.ctx().as_raw().as_ptr(), self.stack.len()) } {
      return Err(Error::new(rquickjs::Error::Exception));
    }
    for val in self.stack.iter().rev() {
      if self.value.eq(val) {
        return Err(Error::new(Exception::throw_type(val.ctx(), "circular dependency")));
      }
    }
    Ok(())
  }
}

/// An integer target: a primitive `BigInt` converts with a range check,
/// anything else (a number, a string map key) takes the untyped path,
/// whose visitor does its own checking.
macro_rules! deserialize_integer {
    ($($method:ident $ty:ident $visit:ident),* $(,)?) => {
        $(
            fn $method<V>(self, visitor: V) -> Result<V::Value>
            where
                V: de::Visitor<'de>,
            {
                match self.big_int::<$ty>()? {
                    Some(n) => visitor.$visit(n),
                    None => self.deserialize_any(visitor),
                }
            }
        )*
    };
}

impl<'de> de::Deserializer<'de> for &mut Deserializer<'de> {
  type Error = Error;

  fn deserialize_any<V>(self, visitor: V) -> Result<V::Value>
  where
    V: de::Visitor<'de>,
  {
    // A map key that is already a primitive string is the common case
    // by a wide margin (the property iterator is filtered to string
    // keys), and the ladder below would ask it three class-id
    // questions and four type questions before reaching the same
    // answer.
    if self.map_key && self.value.is_string() {
      self.map_key = false;
      return visitor.visit_string(as_key(&self.value)?);
    }

    if self.value.is_number() {
      return self.deserialize_number(visitor);
    }

    if get_class_id(&self.value) == ClassId::Number as u32 {
      let value_of = get_valueof(&self.value);
      if let Some(f) = value_of {
        let v = f.call((This(self.value.clone()),)).map_err(Error::new)?;
        self.value = v;
        return self.deserialize_number(visitor);
      }
    }

    if let Some(b) = self.value.as_bool() {
      return visitor.visit_bool(b);
    }

    if get_class_id(&self.value) == ClassId::Bool as u32 {
      let value_of = get_valueof(&self.value);
      if let Some(f) = value_of {
        let v = f.call((This(self.value.clone()),)).map_err(Error::new)?;
        return visitor.visit_bool(v);
      }
    }

    if self.value.is_null() || self.value.is_undefined() {
      return visitor.visit_unit();
    }

    if get_class_id(&self.value) == ClassId::String as u32 {
      let value_of = get_to_string(&self.value);
      if let Some(f) = value_of {
        let v = f.call(((This(self.value.clone())),)).map_err(Error::new)?;
        self.value = v;
      }
    }

    if let Some(string) = self.value.as_string() {
      if self.map_key {
        self.map_key = false;
        return visitor.visit_string(as_key(&self.value)?);
      }
      let val = string_lossy(string)?;
      // `visit_string` moves the buffer we already own; `visit_str`
      // made the visitor copy it again.
      return visitor.visit_string(val);
    }

    if is_array_or_proxy_of_array(&self.value)
      && let Some(seq) = self.value.as_object()
    {
      // A visitor of a fixed length stops at its last element, before the access learns of the
      // end and takes the sequence off the stack.
      let seq = seq.clone();
      let depth = self.stack.len();
      let visited = visitor.visit_seq(SeqAccess::new(self, seq)?);
      self.stack.truncate(depth);
      return visited;
    }

    if self.value.is_object() {
      ensure_supported(&self.value)?;

      if let Some(f) = get_to_json(&self.value) {
        let v: Value<'_> = f.call((This(self.value.clone()),)).map_err(Error::new)?;

        if v.is_undefined() {
          self.value = Value::new_undefined(v.ctx().clone());
        } else {
          self.value = v;
        }
        return self.deserialize_any(visitor);
      }

      if let Some(object) = self.value.clone().into_object() {
        let map_access = MapAccess::new(self, object)?;
        return visitor.visit_map(map_access);
      }
    }

    if get_class_id(&self.value) == ClassId::BigInt as u32 || self.value.is_big_int() {
      if let Some(f) = get_to_json(&self.value) {
        let v: Value<'_> = f.call((This(self.value.clone()),)).map_err(Error::new)?;
        self.value = v;
        return self.deserialize_any(visitor);
      }

      if let Some(f) = get_to_string(&self.value)
        && !self.strict
      {
        let v: Value<'_> = f.call((This(self.value.clone()),)).map_err(Error::new)?;
        self.value = v;
        return self.deserialize_any(visitor);
      }
    }

    Err(Error::new(Exception::throw_type(self.value.ctx(), "Unsupported type")))
  }

  fn is_human_readable(&self) -> bool {
    false
  }

  fn deserialize_option<V>(self, visitor: V) -> Result<V::Value>
  where
    V: de::Visitor<'de>,
  {
    if self.value.is_null() || self.value.is_undefined() {
      visitor.visit_none()
    } else {
      visitor.visit_some(self)
    }
  }

  fn deserialize_newtype_struct<V>(self, name: &'static str, visitor: V) -> Result<V::Value>
  where
    V: de::Visitor<'de>,
  {
    if name == crate::REG_EXP
      && let Some(parts) = reg_exp(&self.value)?
    {
      return visitor.visit_map(de::value::MapDeserializer::new(parts.into_iter()));
    }
    visitor.visit_newtype_struct(self)
  }

  fn deserialize_enum<V>(self, _name: &'static str, variants: &'static [&'static str], visitor: V) -> Result<V::Value>
  where
    V: de::Visitor<'de>,
  {
    if get_class_id(&self.value) == ClassId::String as u32
      && let Some(f) = get_to_string(&self.value)
    {
      let v = f.call((This(self.value.clone()),)).map_err(Error::new)?;
      self.value = v;
    }

    if let Some(obj) = self.value.as_object() {
      let (variant, value): (String, Value<'de>) = obj
        .props::<String, Value<'_>>()
        .next()
        .ok_or_else(|| one_of(variants))?
        .map_err(Error::new)?;

      visitor.visit_enum(EnumAccessImpl {
        variant,
        value: Some(value.clone()),
      })
    } else if let Some(s) = self.value.as_string() {
      // Now require a primitive string.
      let s = string_lossy(s)?;

      visitor.visit_enum(EnumAccessImpl {
        variant: s,
        value: None,
      })
    } else {
      Err(one_of(variants))
    }
  }

  deserialize_integer! {
      deserialize_i8 i8 visit_i8,
      deserialize_i16 i16 visit_i16,
      deserialize_i32 i32 visit_i32,
      deserialize_i64 i64 visit_i64,
      deserialize_i128 i128 visit_i128,
      deserialize_u8 u8 visit_u8,
      deserialize_u16 u16 visit_u16,
      deserialize_u32 u32 visit_u32,
      deserialize_u64 u64 visit_u64,
      deserialize_u128 u128 visit_u128,
  }

  fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value>
  where
    V: de::Visitor<'de>,
  {
    self.deserialize_byte_buf(visitor)
  }

  fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value>
  where
    V: de::Visitor<'de>,
  {
    match self.byte_view()? {
      Some(bytes) => visitor.visit_byte_buf(bytes),
      None => self.deserialize_any(visitor),
    }
  }

  forward_to_deserialize_any! {
      bool f32 f64 char str string
      unit unit_struct seq tuple
      tuple_struct map struct identifier ignored_any
  }
}

/// What a `RegExp` consists of, `None` for anything else. All of it is behind accessors,
/// so for whoever does not ask for one it is an object with nothing in it, as in JSON.
fn reg_exp(value: &Value<'_>) -> Result<Option<[(&'static str, String); 2]>> {
  // SAFETY: a live value, only looked at.
  #[allow(unsafe_code)]
  let is_one = unsafe { rquickjs::qjs::JS_IsRegExp(value.as_raw()) };
  let Some(object) = value.as_object().filter(|_| is_one) else {
    return Ok(None);
  };
  let source = object.get("source").map_err(Error::new)?;
  let flags = object.get("flags").map_err(Error::new)?;
  Ok(Some([("source", source), ("flags", flags)]))
}

/// A helper struct for deserializing objects.
struct MapAccess<'a, 'de> {
  /// The deserializer.
  de: &'a mut Deserializer<'de>,
  /// The object properties.
  properties: ObjectIter<'de, Value<'de>, Value<'de>>,
  /// The current object.
  obj: Object<'de>,
  /// How many of its properties have been handed out.
  seen: usize,
}

impl<'a, 'de> MapAccess<'a, 'de> {
  fn new(de: &'a mut Deserializer<'de>, obj: Object<'de>) -> Result<Self> {
    let properties: ObjectIter<'_, _, Value<'_>> = obj.own_props::<Value<'_>, Value<'_>>(own_members());

    let val = obj.clone().into_value();
    de.stack.push(val.clone());

    Ok(Self {
      de,
      properties,
      obj,
      seen: 0,
    })
  }

  /// The step to the member that was handed out last. Its name was given away with it, and is
  /// looked up again, since only an error asks for it.
  #[cold]
  fn step(&self) -> Step {
    let mut names = self.obj.own_keys::<String>(own_members());
    let name = names
      .nth(self.seen.saturating_sub(1))
      .and_then(core::result::Result::ok);
    Step::Key(name.unwrap_or_default())
  }

  /// Pops the top level value representing this sequence.
  /// Errors if a different value is popped.
  fn pop(&mut self) -> Result<()> {
    let v = self.de.pop_visited()?;
    if &v != self.obj.as_value() {
      return Err(Error::new(
        "Popped a mismatched value. Expected the top level sequence value",
      ));
    }

    Ok(())
  }
}

impl<'de> de::MapAccess<'de> for MapAccess<'_, 'de> {
  type Error = Error;

  fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>>
  where
    K: de::DeserializeSeed<'de>,
  {
    loop {
      if let Some(kv) = self.properties.next() {
        let (k, v) = kv.map_err(Error::new)?;
        self.seen += 1;

        let to_json = get_to_json(&v);
        let v = if let Some(f) = to_json {
          f.call((This(v.clone()), k.clone())).map_err(Error::new)?
        } else {
          v
        };

        // Entries with non-JSONable values are skipped to respect
        // JSON.stringify's spec
        if !ensure_supported(&v)? || k.is_symbol() {
          continue;
        }

        let class_id = get_class_id(&v);

        if class_id == ClassId::Bool as u32 || class_id == ClassId::Number as u32 {
          let value_of = get_valueof(&v);
          if let Some(f) = value_of {
            let v = f.call((This(v.clone()),)).map_err(Error::new)?;
            self.de.current_kv = Some(v);
          }
        } else if class_id == ClassId::String as u32 {
          let to_string = get_to_string(&v);
          if let Some(f) = to_string {
            let v = f.call((This(v.clone()),)).map_err(Error::new)?;
            self.de.current_kv = Some(v);
          }
        } else {
          self.de.current_kv = Some(v);
        }
        self.de.value = k;
        self.de.map_key = true;

        return seed.deserialize(&mut *self.de).map(Some);
      }
      self.pop()?;
      return Ok(None);
    }
  }

  fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value>
  where
    V: de::DeserializeSeed<'de>,
  {
    // Taken, not cloned: `next_key_seed` put it here for exactly this
    // call and nothing reads it afterwards.
    let value = self
      .de
      .current_kv
      .take()
      .ok_or_else(|| Error::new("next_value_seed called without a pending value"))?;
    self.de.value = value;
    self.de.check_cycles()?;
    seed
      .deserialize(&mut *self.de)
      .map_err(|error| error.within(self.step()))
  }
}

/// The members of an object that a map or a struct is read from.
fn own_members() -> Filter {
  Filter::new().enum_only().string()
}

/// A helper struct for deserializing sequences.
struct SeqAccess<'a, 'de> {
  /// The deserializer.
  de: &'a mut Deserializer<'de>,
  /// The sequence, represented as a JavaScript object.
  // Using Object instead of Array because `SeqAccess` needs to support
  // proxies of arrays and a proxy Value cannot be converted into Array.
  seq: Object<'de>,
  /// The sequence length.
  length: usize,
  /// The current index.
  index: usize,
}

impl<'a, 'de: 'a> SeqAccess<'a, 'de> {
  /// Creates a new `SeqAccess` ensuring that the top-level value is added
  /// to the `Deserializer` visitor stack.
  fn new(de: &'a mut Deserializer<'de>, seq: Object<'de>) -> Result<Self> {
    de.stack.push(seq.clone().into_value());

    // Retrieve the `length` property from the object itself rather than
    // using the bindings `Array::len` given that according to the spec
    // it's fine to return any value, not just a number from the
    // `length` property.
    let value: Value<'_> = seq.get(PredefinedAtom::Length).map_err(Error::new)?;
    let length = if let Some(n) = value.as_number() {
      n
    } else {
      Coerced::<f64>::from_js(seq.ctx(), value).map_err(Error::new)?.0
    };
    let length = length.max(0.0).min(MAX_SAFE_INTEGER as f64) as usize;

    Ok(Self {
      de,
      seq,
      length,
      index: 0,
    })
  }

  /// Pops the top level value representing this sequence.
  /// Errors if a different value is popped.
  fn pop(&mut self) -> Result<()> {
    let v = self.de.pop_visited()?;
    if &v != self.seq.as_value() {
      return Err(Error::new(
        "Popped a mismatched value. Expected the top level sequence value",
      ));
    }

    Ok(())
  }
}

impl<'de> de::SeqAccess<'de> for SeqAccess<'_, 'de> {
  type Error = Error;

  fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>>
  where
    T: de::DeserializeSeed<'de>,
  {
    if self.index < self.length {
      let el = get_index(&self.seq, self.index).map_err(Error::new)?;
      let to_json = get_to_json(&el);

      if let Some(f) = to_json {
        let index_value = JSString::from_str(el.ctx().clone(), &self.index.to_string());
        self.de.value = f.call((This(el.clone()), index_value)).map_err(Error::new)?;
      } else if ensure_supported(&el)? {
        self.de.value = el;
      } else {
        self.de.value = Null.into_value(self.seq.ctx().clone());
      }
      self.index += 1;
      // Check cycles right before starting the deserialization for the
      // sequence elements.
      self.de.check_cycles()?;
      let index = self.index - 1;
      seed
        .deserialize(&mut *self.de)
        .map(Some)
        .map_err(|error| error.within(Step::Index(index)))
    } else {
      // Pop the sequence when there are no more elements.
      self.pop()?;
      Ok(None)
    }
  }
}

/// Checks if the value is an object and contains a single `toJSON` function.
pub(crate) fn get_to_json<'a>(value: &Value<'a>) -> Option<Function<'a>> {
  get_function(value, PredefinedAtom::ToJSON)
}

/// Checks if the value is an object and contains a `valueOf` function.
fn get_valueof<'a>(value: &Value<'a>) -> Option<Function<'a>> {
  get_function(value, PredefinedAtom::ValueOf)
}

/// Checks if the value is an object and contains a `toString` function.
fn get_to_string<'a>(value: &Value<'a>) -> Option<Function<'a>> {
  get_function(value, PredefinedAtom::ToString)
}

fn get_function<'a>(value: &Value<'a>, atom: PredefinedAtom) -> Option<Function<'a>> {
  let ctx = value.ctx();
  // SAFETY: the value is live and of this context, and a predefined atom is never freed.
  let property = unsafe { JS_GetProperty(ctx.as_raw().as_ptr(), value.as_raw(), atom as u32) };
  // SAFETY: the engine passes on the one reference it returned.
  let property = unsafe { Value::from_raw(ctx.clone(), property) };
  if property.type_of() == rquickjs::Type::Exception {
    // A getter threw. Left pending, its error would surface from some later call.
    ctx.catch();
    return None;
  }
  property.into_function()
}

/// Gets the underlying class id of the value.
fn get_class_id(v: &Value<'_>) -> u32 {
  // SAFETY: reads a tag, and an object's header when it is one.
  unsafe { JS_GetClassID(v.as_raw()) }
}

/// Ensures that the value can be stringified.
fn ensure_supported(value: &Value<'_>) -> Result<bool> {
  let class_id = get_class_id(value);
  if class_id == (ClassId::Bool as u32) || class_id == (ClassId::Number as u32) {
    return Ok(true);
  }

  if class_id == ClassId::BigInt as u32 {
    return Err(Error::new(Exception::throw_type(value.ctx(), "BigInt not supported")));
  }

  Ok(!matches!(
    value.type_of(),
    rquickjs::Type::Undefined
      | rquickjs::Type::Symbol
      | rquickjs::Type::Function
      | rquickjs::Type::Uninitialized
      | rquickjs::Type::Constructor
  ))
}

fn is_array_or_proxy_of_array(val: &Value<'_>) -> bool {
  if val.is_array() {
    return true;
  }
  let mut val = val.clone();
  loop {
    let Some(proxy) = val.into_proxy() else {
      return false;
    };
    let Ok(target) = proxy.target() else {
      return false;
    };
    val = target.into_value();
    if val.is_array() {
      return true;
    }
  }
}

fn get_index<'a>(obj: &Object<'a>, idx: usize) -> rquickjs::Result<Value<'a>> {
  // SAFETY: the object is live and of this context, and what the engine returns is owned.
  unsafe {
    let ctx = obj.ctx();
    let val = JS_GetPropertyUint32(ctx.as_raw().as_ptr(), obj.as_raw(), idx as _);
    if JS_VALUE_GET_NORM_TAG(val) == JS_TAG_EXCEPTION {
      return Err(rquickjs::Error::Exception);
    }
    Ok(Value::from_raw(ctx.clone(), val))
  }
}

/// A helper struct for deserializing enums
struct EnumAccessImpl<'de> {
  /// selected enum variant
  variant: String,
  /// value of selected variant, `None` for unit variant
  value: Option<Value<'de>>,
}

impl<'de> de::EnumAccess<'de> for EnumAccessImpl<'de> {
  type Error = Error;
  type Variant = VariantAccessImpl<'de>;

  fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant)>
  where
    V: de::DeserializeSeed<'de>,
  {
    let val = seed.deserialize(self.variant.into_deserializer())?;
    Ok((val, VariantAccessImpl { value: self.value }))
  }
}

struct VariantAccessImpl<'de> {
  value: Option<Value<'de>>,
}

impl<'de> de::VariantAccess<'de> for VariantAccessImpl<'de> {
  type Error = Error;

  fn unit_variant(self) -> Result<()> {
    match self.value {
      None => Ok(()),
      Some(_) => Err(Error::new("expected unit variant")),
    }
  }

  fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value>
  where
    T: de::DeserializeSeed<'de>,
  {
    let value = self
      .value
      .ok_or_else(|| Error::new("expected value for newtype variant"))?;

    seed.deserialize(&mut Deserializer::from(value))
  }

  fn tuple_variant<V>(self, _len: usize, visitor: V) -> Result<V::Value>
  where
    V: de::Visitor<'de>,
  {
    let value = self.value.ok_or_else(|| Error::new("expected tuple variant"))?;

    de::Deserializer::deserialize_seq(&mut Deserializer::from(value), visitor)
  }

  fn struct_variant<V>(self, _fields: &'static [&'static str], visitor: V) -> Result<V::Value>
  where
    V: de::Visitor<'de>,
  {
    let value = self.value.ok_or_else(|| Error::new("expected struct variant"))?;

    de::Deserializer::deserialize_map(&mut Deserializer::from(value), visitor)
  }
}

#[cfg(test)]
#[allow(clippy::items_after_statements, reason = "a test's types read best beside their use")]
mod tests {
  use std::collections::BTreeMap;

  use rquickjs::Value;
  use serde::de::DeserializeOwned;
  use serde::{Deserialize, Serialize};

  use super::Deserializer as ValueDeserializer;
  use crate::test::Runtime;
  use crate::{MAX_SAFE_INTEGER, from_value, to_value};

  fn deserialize_value<T>(v: Value<'_>) -> T
  where
    T: DeserializeOwned,
  {
    let ctx = v.ctx().clone();
    let mut deserializer = ValueDeserializer::from(v);
    match T::deserialize(&mut deserializer) {
      Ok(val) => val,
      Err(e) => panic!("{}", e.catch(&ctx)),
    }
  }

  #[test]
  fn test_tuples_in_a_sequence() {
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Holder {
      pairs: Vec<(String, i32)>,
      last: [i32; 2],
    }
    let rt = Runtime::default();
    rt.context().with(|cx| {
      let val: Value<'_> = cx.eval(r#"({ pairs: [["a", 1], ["b", 2]], last: [3, 4] })"#).unwrap();
      let expected = Holder {
        pairs: vec![("a".into(), 1), ("b".into(), 2)],
        last: [3, 4],
      };
      assert_eq!(deserialize_value::<Holder>(val), expected);
    });
  }

  #[test]
  fn test_null() {
    let rt = Runtime::default();
    rt.context().with(|cx| {
      let val = Value::new_null(cx);
      deserialize_value::<()>(val);
    });
  }

  #[test]
  fn test_undefined() {
    let rt = Runtime::default();
    rt.context().with(|cx| {
      let val = Value::new_undefined(cx);
      deserialize_value::<()>(val);
    });
  }

  #[test]
  fn test_nan() {
    let rt = Runtime::default();
    rt.context().with(|cx| {
      let val = Value::new_float(cx, f64::NAN);
      let actual = deserialize_value::<f64>(val);
      assert!(actual.is_nan());
    });
  }

  #[test]
  fn test_infinity() {
    let rt = Runtime::default();

    rt.context().with(|cx| {
      let val = Value::new_float(cx, f64::INFINITY);
      let actual = deserialize_value::<f64>(val);
      assert!(actual.is_infinite() && actual.is_sign_positive());
    });
  }

  #[test]
  fn test_negative_infinity() {
    let rt = Runtime::default();
    rt.context().with(|cx| {
      let val = Value::new_float(cx, f64::NEG_INFINITY);
      let actual = deserialize_value::<f64>(val);
      assert!(actual.is_infinite() && actual.is_sign_negative());
    });
  }

  #[test]
  fn test_map_always_converts_keys_to_string() {
    let rt = Runtime::default();
    // Sanity check to make sure the quickjs VM always store object
    // object keys as a string an not a numerical value.
    rt.context().with(|c| {
      c.eval::<Value<'_>, _>("var a = {1337: 42};").unwrap();
      let val = c.globals().get("a").unwrap();
      let actual = deserialize_value::<BTreeMap<String, i32>>(val);

      assert_eq!(42, *actual.get("1337").unwrap());
    });
  }

  #[test]
  fn test_u64_bounds() {
    let rt = Runtime::default();
    rt.context().with(|c| {
      let max = u64::MAX;
      let val = Value::new_number(c.clone(), max as f64);
      let actual = deserialize_value::<f64>(val);
      assert_eq!(max as f64, actual);

      let min = u64::MIN;
      let val = Value::new_number(c.clone(), min as f64);
      let actual = deserialize_value::<f64>(val);
      assert_eq!(min as f64, actual);
    });
  }

  #[test]
  fn test_i64_bounds() {
    let rt = Runtime::default();

    rt.context().with(|c| {
      let max = i64::MAX;
      let val = Value::new_number(c.clone(), max as _);
      let actual = deserialize_value::<f64>(val);
      assert_eq!(max as f64, actual);

      let min = i64::MIN;
      let val = Value::new_number(c.clone(), min as _);
      let actual = deserialize_value::<f64>(val);
      assert_eq!(min as f64, actual);
    });
  }

  #[test]
  fn test_float_to_integer_conversion() {
    let rt = Runtime::default();

    rt.context().with(|c| {
      let expected = MAX_SAFE_INTEGER - 1;
      let val = Value::new_float(c.clone(), expected as _);
      let actual = deserialize_value::<i64>(val);
      assert_eq!(expected, actual);

      let expected = MAX_SAFE_INTEGER + 1;
      let val = Value::new_float(c.clone(), expected as _);
      let actual = deserialize_value::<f64>(val);
      assert_eq!(expected as f64, actual);
    });
  }

  #[test]
  fn test_u32_upper_bound() {
    let rt = Runtime::default();

    rt.context().with(|c| {
      let expected = u32::MAX;
      let val = Value::new_number(c, expected.into());
      let actual = deserialize_value::<u32>(val);
      assert_eq!(expected, actual);
    });
  }

  #[test]
  fn test_u32_lower_bound() {
    let rt = Runtime::default();

    rt.context().with(|cx| {
      let expected = i32::MAX as u32 + 1;
      let val = Value::new_number(cx, expected.into());
      let actual = deserialize_value::<u32>(val);
      assert_eq!(expected, actual);
    });
  }

  #[test]
  fn test_array() {
    let rt = Runtime::default();
    rt.context().with(|cx| {
      cx.eval::<Value<'_>, _>("var a = [1, 2, 3];").unwrap();
      let v = cx.globals().get("a").unwrap();

      let val = deserialize_value::<Vec<u8>>(v);

      assert_eq!(vec![1, 2, 3], val);
    });
  }

  #[test]
  fn test_array_proxy() {
    let rt = Runtime::default();
    rt.context().with(|cx| {
      cx.eval::<Value<'_>, _>(
        r"
                var arr = [1, 2, 3];
                var a = new Proxy(arr, {});
            ",
      )
      .unwrap();
      let v = cx.globals().get("a").unwrap();
      let val = deserialize_value::<Vec<u8>>(v);
      assert_eq!(vec![1, 2, 3], val);
    });
  }

  #[test]
  fn test_non_json_object_values_are_dropped() {
    let rt = Runtime::default();
    rt.context().with(|cx| {
      cx.eval::<Value<'_>, _>(
        r"
                var uninitialized;
                var a = {
                    a: undefined,
                    b: function() {},
                    c: Symbol(),
                    d: () => {},
                    e: uninitialized,
                };",
      )
      .unwrap();
      let v = cx.globals().get("a").unwrap();

      let val = deserialize_value::<BTreeMap<String, bool>>(v);
      assert_eq!(BTreeMap::new(), val);
    });
  }

  #[test]
  fn test_non_json_array_values_are_null() {
    let rt = Runtime::default();
    rt.context().with(|cx| {
      cx.eval::<Value<'_>, _>(
        r"
                var uninitialized;
                var a = [
                    undefined,
                    function() {},
                    Symbol(),
                    () => {},
                    uninitialized,
                ];",
      )
      .unwrap();
      let v = cx.globals().get("a").unwrap();

      let val = deserialize_value::<Vec<Option<()>>>(v);
      assert_eq!(vec![None; 5], val);
    });
  }

  #[test]
  fn test_enum_unit() {
    let rt = Runtime::default();

    #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
    enum Test {
      One,
      Two,
      Three,
    }

    rt.context().with(|cx| {
      let left = Test::Two;
      let value = to_value(cx, left).unwrap();
      let right: Test = from_value(value).unwrap();
      assert_eq!(left, right);
    });
  }

  #[test]
  fn test_enum_newtype() {
    let rt = Runtime::default();

    #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
    enum Test {
      One(i32),
      Two(i32),
    }

    rt.context().with(|cx| {
      let left = Test::One(6);
      let value = to_value(cx, left).unwrap();
      let right: Test = from_value(value).unwrap();
      assert_eq!(left, right);
    });
  }

  #[test]
  fn test_enum_struct() {
    let rt = Runtime::default();

    #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
    enum Test {
      One { a: i32 },
      Two(i32),
    }

    rt.context().with(|cx| {
      let left = Test::One { a: 6 };
      let value = to_value(cx, left).unwrap();
      let right: Test = from_value(value).unwrap();
      assert_eq!(left, right);
    });
  }

  #[test]
  fn test_enum_tuple() {
    let rt = Runtime::default();

    #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
    enum Test {
      One(i32, i32),
    }

    rt.context().with(|cx| {
      let left = Test::One(1, 2);
      let value = to_value(cx, left).unwrap();
      let right: Test = from_value(value).unwrap();
      assert_eq!(left, right);
    });
  }

  #[test]
  fn test_short_bigint() {
    let rt = Runtime::default();
    rt.context().with(|cx| {
      cx.eval::<Value<'_>, _>("var a = BigInt(1);").unwrap();
      let v = cx.globals().get("a").unwrap();
      let val = deserialize_value::<String>(v);
      assert_eq!(val, "1");
    });
  }

  #[test]
  fn test_bigint() {
    let rt = Runtime::default();
    rt.context().with(|cx| {
      cx.eval::<Value<'_>, _>(
        r"
                const left = 12345678901234567890n;
                const right = 98765432109876543210n;
                var a = left * right;
            ",
      )
      .unwrap();
      let v = cx.globals().get("a").unwrap();
      let val = deserialize_value::<String>(v);
      assert_eq!(val, "1219326311370217952237463801111263526900");
    });
  }
}
