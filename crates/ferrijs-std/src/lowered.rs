//! What a bundler has a class call where it is written with decorators or `accessor`, which
//! the engine does not parse. A script never names this module: the bundler writes the
//! import.
//!
//! The calls are those oxc's transform makes, and so is what each has to do. They are
//! adapted from its runtime (Copyright (c) 2024-present `VoidZero` Inc. & Contributors, MIT
//! License), which adapts those for decorators from esbuild's (Copyright (c) 2020 Evan
//! Wallace, MIT License).

use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Array, Ctx, Exception, Object, Result, Value};

use crate::utils::literal::{Literal, literal};
use crate::utils::native::{Call, Native, accessor, apply, native};
use crate::utils::raw::Ref;

/// The module's name.
pub const SPECIFIER: &str = "ferrijs:lowered";

/// By the names oxc has for them.
const HELPERS: &[(&str, i32, Native)] = &[
  ("assertClassBrand", 3, assert_class_brand),
  ("checkInRHS", 1, check_in_rhs),
  ("classPrivateFieldGet2", 2, private_get),
  ("classPrivateFieldInitSpec", 3, private_init),
  ("classPrivateFieldSet2", 3, private_set),
  ("classPrivateMethodInitSpec", 2, private_method_init),
  ("decorateElement", 6, decorate_element),
  ("decoratorKey", 0, decorator_key),
  ("decoratorMetadata", 2, decorator_metadata),
  ("decoratorStart", 3, decorator_start),
  ("defineProperty", 3, define_property),
  ("readOnlyError", 1, read_only_error),
  ("runInitializers", 4, run_initializers),
  ("setClassName", 2, set_class_name),
  ("setFunctionName", 3, set_function_name),
  ("superPropGet", 4, super_prop_get),
  ("superPropSet", 6, super_prop_set),
  ("toPropertyKey", 1, to_property_key),
  ("toSetter", 3, to_setter),
  ("writeOnlyError", 1, write_only_error),
];

pub struct LoweredModule;

impl ModuleDef for LoweredModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    for (name, ..) in HELPERS {
      declare.declare(*name)?;
    }
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    let helpers = namespace(ctx)?;
    for (name, ..) in HELPERS {
      exports.export(*name, helpers.get::<_, Value<'js>>(*name)?)?;
    }
    Ok(())
  }
}

pub(crate) fn namespace<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let global =
    |object: &str, name: &str| -> Result<Value<'js>> { ctx.globals().get::<_, Object<'js>>(object)?.get(name) };
  // Taken now, so that a script that replaces one later is not called.
  let held = [
    global("Object", "getOwnPropertyDescriptor")?,
    global("Object", "defineProperty")?,
    global("Reflect", "get")?,
    global("Reflect", "set")?,
    ctx.globals().get("Symbol")?,
  ];
  let helpers = Object::new(ctx.clone())?;
  for (name, length, body) in HELPERS {
    helpers.set(*name, native(ctx, name, *length, &held, *body)?)?;
  }
  Ok(helpers)
}

/// What every one of these functions holds, in its order.
#[derive(Clone, Copy)]
enum Held {
  Describe,
  Define,
  ReflectGet,
  ReflectSet,
  Symbol,
}

/// The engine's own functions that these call.
struct Natives<'js> {
  describe: Value<'js>,
  define: Value<'js>,
  symbol: Value<'js>,
}

impl<'js> Natives<'js> {
  fn of(call: &Call<'_, 'js>) -> Self {
    Self {
      describe: call.held(Held::Describe as usize),
      define: call.held(Held::Define as usize),
      symbol: call.held(Held::Symbol as usize),
    }
  }

  /// `Object.getOwnPropertyDescriptor(object, key)`
  fn describe(&self, object: &Value<'js>, key: &Value<'js>) -> Result<Option<Object<'js>>> {
    let found = apply(&self.describe, &undefined(object.ctx()), &[object.clone(), key.clone()])?;
    Ok(found.into_object())
  }

  /// `Object.defineProperty(object, key, descriptor)`
  fn define(&self, object: &Value<'js>, key: &Value<'js>, descriptor: &Object<'js>) -> Result<()> {
    let args = [object.clone(), key.clone(), descriptor.clone().into_value()];
    apply(&self.define, &undefined(object.ctx()), &args)?;
    Ok(())
  }

  fn rename(&self, function: &Value<'js>, name: &str) -> Result<()> {
    let ctx = function.ctx();
    let descriptor = Object::new(ctx.clone())?;
    descriptor.write("value", name)?;
    descriptor.write("configurable", true)?;
    self.define(function, &text(ctx, "name")?, &descriptor)
  }

  /// Give a class or function its name, unless a static member of its own has that place.
  fn name(&self, function: &Value<'js>, name: &str) -> Result<()> {
    let is_free = match self.describe(function, &text(function.ctx(), "name")?)? {
      Some(own) => own.contains_key("value")? && !own.read::<bool>("writable")?,
      None => true,
    };
    if is_free { self.rename(function, name) } else { Ok(()) }
  }

  /// `Symbol.metadata`, or what stands for it where the engine has none.
  fn metadata(&self) -> Result<Value<'js>> {
    let symbol = Ref::of(&self.symbol);
    let ctx = self.symbol.ctx();
    let known = symbol.get(literal(ctx, "metadata")?)?;
    if known.by_ref().is_true() {
      return Ok(known.into_value(ctx));
    }
    let made = symbol.invoke(literal(ctx, "for")?, &[Ref::of(&text(ctx, "Symbol.metadata")?)])?;
    Ok(made.into_value(ctx))
  }
}

fn undefined<'js>(ctx: &Ctx<'js>) -> Value<'js> {
  Value::new_undefined(ctx.clone())
}

fn text<'js>(ctx: &Ctx<'js>, text: &str) -> Result<Value<'js>> {
  Ok(rquickjs::String::from_str(ctx.clone(), text)?.into_value())
}

/// What a function is called that is the value of the property `key`.
fn function_name(key: &Value<'_>) -> Result<String> {
  let Some(symbol) = key.as_symbol() else {
    return key.get::<rquickjs::Coerced<String>>().map(|text| text.0);
  };
  let description: Option<String> = symbol.description()?.get()?;
  Ok(description.map_or_default(|text| format!("[{text}]")))
}

fn type_error<T>(ctx: &Ctx<'_>, message: &str) -> Result<T> {
  Err(Exception::throw_type(ctx, message))
}

/// What is decorated, the lowest bits of the flags of a call.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
  Class,
  Method,
  Getter,
  Setter,
  Accessor,
  Field,
}

impl Kind {
  fn of(flags: i32) -> Self {
    match flags & 7 {
      0 => Self::Class,
      1 => Self::Method,
      2 => Self::Getter,
      3 => Self::Setter,
      4 => Self::Accessor,
      _ => Self::Field,
    }
  }

  fn name(self) -> &'static str {
    match self {
      Self::Class => "class",
      Self::Method => "method",
      Self::Getter => "getter",
      Self::Setter => "setter",
      Self::Accessor => "accessor",
      Self::Field => "field",
    }
  }

  /// Which part of its descriptor a decorator is given, and replaces.
  fn part(self) -> Option<&'static str> {
    match self {
      Self::Method => Some("value"),
      Self::Getter => Some("get"),
      Self::Setter => Some("set"),
      Self::Class | Self::Accessor | Self::Field => None,
    }
  }

  /// Whether it has initializers, of its value and extra ones, for itself alone.
  fn is_stored(self) -> bool {
    matches!(self, Self::Accessor | Self::Field)
  }
}

const STATIC: i32 = 8;
const PRIVATE: i32 = 16;

/// Where a class's metadata is in its state, after the extra initializers of the class, of
/// its static methods and of its instances' methods. Two lists for each decorated field and
/// accessor follow.
const METADATA: usize = 3;

/// `decoratorStart(base, class, elements)`: the state of a class's decorators.
fn decorator_start<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let natives = Natives::of(&call);
  let base = call.arg(0);
  let inherited = if call.arg_ref(0).is_nullish() {
    None
  } else {
    let key = natives.metadata()?;
    let found = Ref::of(&base).get(Ref::of(&key).key()?.id())?.into_value(ctx);
    found.into_object()
  };
  let state = Array::new(ctx.clone())?;
  state.set(METADATA, Object::new_proto(ctx.clone(), inherited.as_ref())?)?;
  let Some(elements) = call.arg(2).into_array() else {
    return Ok(state.into_value());
  };

  let class = call.arg(1);
  let prototype: Value<'js> = match class.as_object() {
    Some(class) => class.read("prototype")?,
    None => return type_error(ctx, "a class is expected"),
  };
  let mut parts = Vec::with_capacity(elements.len());
  for element in elements.iter::<Array<'js>>() {
    let element = element?;
    let flags: i32 = element.get(0)?;
    let target = if flags & STATIC == 0 { &prototype } else { &class };
    parts.push((
      flags,
      element.get::<Value<'js>>(1)?,
      element.get::<Value<'js>>(2)?,
      target,
    ));
  }
  // All are taken before any decorator can see the names they had meanwhile.
  let descriptors = Array::new(ctx.clone())?;
  for (index, (flags, name, key, target)) in parts.iter().enumerate() {
    let Some(descriptor) = natives.describe(target, key)? else {
      return type_error(ctx, "a decorated element is not there");
    };
    Ref::of(target).remove(Ref::of(key).key()?.id())?;
    let called = function_name(name)?;
    for (part, prefix) in [("value", ""), ("get", "get "), ("set", "set ")] {
      let function: Value<'js> = descriptor.read(part)?;
      if function.is_function() {
        natives.name(&function, &format!("{prefix}{called}"))?;
      }
    }
    // One half of a pair leaves the other as it is.
    match Kind::of(*flags) {
      Kind::Getter => descriptor.remove("set")?,
      Kind::Setter => descriptor.remove("get")?,
      _ => {},
    }
    descriptors.set(index, descriptor)?;
  }
  // The first of each name is defined here, for the members to keep their order.
  for (index, (flags, name, _, target)) in parts.iter().enumerate() {
    let is_first = !parts[..index]
      .iter()
      .any(|(other, known, ..)| (other ^ flags) & STATIC == 0 && Ref::of(known).is(Ref::of(name)));
    if is_first || Kind::of(*flags) == Kind::Accessor {
      natives.define(target, name, &descriptors.get(index)?)?;
    }
  }
  state.as_object().write("p", descriptors)?;
  Ok(state.into_value())
}

/// The list at `index` of a class's state.
fn list_at<'js>(state: &Array<'js>, index: usize) -> Result<Array<'js>> {
  if let Some(list) = state.get::<Option<Array<'js>>>(index)? {
    return Ok(list);
  }
  let list = Array::new(state.ctx().clone())?;
  state.set(index, list.clone())?;
  Ok(list)
}

/// `decorateElement(state, flags, name, decorators, class, element)`: apply `decorators`,
/// each a receiver and a function, to one element of a class, or to the class. For a private
/// one `element` is its brand and descriptor, and for a public one the descriptor that
/// [`decorator_start`] took, if it did.
fn decorate_element<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let natives = Natives::of(&call);
  let state: Array<'js> = call.arg(0).get()?;
  let flags = call.arg_ref(1).int();
  let kind = Kind::of(flags);
  let (is_static, is_private) = (flags & STATIC != 0, flags & PRIVATE != 0);
  let name = call.arg(2);
  let decorators: Array<'js> = call.arg(3).get()?;
  let element = call.arg(5).into_object();
  let mut target = call.arg(4);
  if kind != Kind::Class
    && !is_static
    && !is_private
    && let Some(class) = target.as_object()
  {
    target = class.read("prototype")?;
  }
  if !is_private
    && decorators.is_empty()
    && let Some(descriptor) = &element
  {
    natives.define(&target, &name, descriptor)?;
    return Ok(target);
  }

  let slot = match kind {
    Kind::Class => 0,
    Kind::Accessor | Kind::Field => state.len().max(METADATA + 1) + 1,
    _ if is_static => 1,
    _ => 2,
  };
  let extra = list_at(&state, slot)?;
  let mut initializers = Vec::new();
  let (brand, descriptor) = if is_private {
    let element = element.and_then(|element| element.into_value().into_array());
    let Some(element) = element else {
      return type_error(ctx, "a private element is expected");
    };
    (
      Some(element.get::<Value<'js>>(0)?),
      element.get::<Option<Object<'js>>>(1)?,
    )
  } else if element.is_some() {
    (None, element)
  } else if matches!(kind, Kind::Class | Kind::Field) {
    (None, None)
  } else {
    (None, natives.describe(&target, &name)?)
  };
  if is_private
    && kind != Kind::Field
    && let Some(descriptor) = &descriptor
  {
    let called = function_name(&name)?;
    for (part, prefix) in [("value", ""), ("get", "get "), ("set", "set ")] {
      let function: Value<'js> = descriptor.read(part)?;
      if function.is_function() {
        natives.rename(&function, &format!("{prefix}{called}"))?;
      }
    }
  }
  let shown = if kind == Kind::Class {
    let called = function_name(&name)?;
    natives.name(&target, &called)?;
    text(ctx, &called)?
  } else {
    name.clone()
  };

  for index in (0..decorators.len()).rev() {
    let pair: Array<'js> = decorators.get(index)?;
    let decorator: Value<'js> = pair.get(1)?;
    if !decorator.is_function() {
      return type_error(ctx, "A decorator must be a function");
    }
    let done = Object::new(ctx.clone())?;
    let context = Object::new(ctx.clone())?;
    context.write("kind", kind.name())?;
    context.write("name", shown.clone())?;
    context.write("metadata", state.get::<Value<'js>>(METADATA)?)?;
    let held = [done.clone().into_value(), extra.clone().into_value()];
    context.write(
      "addInitializer",
      native(ctx, "addInitializer", 1, &held, add_initializer)?,
    )?;
    if kind != Kind::Class {
      context.write("static", is_static)?;
      context.write("private", is_private)?;
      let descriptor = descriptor.clone().map_or_else(|| undefined(ctx), Object::into_value);
      context.write("access", access(ctx, kind, &name, brand.as_ref(), &descriptor)?)?;
    }
    let given = match (kind, &descriptor) {
      (Kind::Class, _) => target.clone(),
      (Kind::Accessor, Some(descriptor)) => {
        let pair = Object::new(ctx.clone())?;
        pair.write("get", descriptor.read::<Value<'js>>("get")?)?;
        pair.write("set", descriptor.read::<Value<'js>>("set")?)?;
        pair.into_value()
      },
      (_, Some(descriptor)) if let Some(part) = kind.part() => descriptor.read(part)?,
      _ => undefined(ctx),
    };
    let answer = apply(&decorator, &pair.get(0)?, &[given, context.into_value()])?;
    done.write("is", true)?;
    if answer.is_undefined() {
      continue;
    }
    if kind == Kind::Accessor {
      let Some(answer) = answer.as_object() else {
        let message = "accessor decorators must return an object with get, set, or init properties or undefined";
        return type_error(ctx, message);
      };
      for (part, message) in [
        ("get", "accessor.get must be a function"),
        ("set", "accessor.set must be a function"),
        ("init", "accessor.init must be a function"),
      ] {
        let function: Value<'js> = answer.read(part)?;
        match &descriptor {
          _ if function.is_undefined() => {},
          _ if !function.is_function() => return type_error(ctx, message),
          _ if part == "init" => initializers.push(function),
          Some(descriptor) => descriptor.write(part, function)?,
          None => {},
        }
      }
      continue;
    }
    if !answer.is_function() {
      let what = match kind {
        Kind::Class => "class",
        Kind::Field => "field",
        _ => "method",
      };
      return type_error(ctx, &format!("{what} decorators must return a function or undefined"));
    }
    match (kind.part(), &descriptor) {
      (Some(part), Some(descriptor)) => descriptor.write(part, answer)?,
      _ if kind == Kind::Class => target = answer,
      _ => initializers.push(answer),
    }
  }

  if kind.is_stored() {
    // The decorator nearest to the element was called first, and its initializer is the last.
    let list = Array::new(ctx.clone())?;
    for (index, initializer) in initializers.into_iter().rev().enumerate() {
      list.set(index, initializer)?;
    }
    state.set(slot - 1, list)?;
  }
  if kind == Kind::Class {
    put_metadata(&natives, &state, &target)?;
  }
  if is_private {
    return match (kind.part(), descriptor) {
      (Some(part), Some(descriptor)) => descriptor.read(part),
      (None, Some(descriptor)) if kind == Kind::Accessor => Ok(descriptor.into_value()),
      _ => call.undefined(),
    };
  }
  if let Some(descriptor) = &descriptor {
    natives.define(&target, &name, descriptor)?;
  }
  Ok(target)
}

/// `context.addInitializer`, which holds whether the decorator has returned, and the list.
fn add_initializer<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let done: Object<'js> = call.held_as(0)?;
  if done.read::<Option<bool>>("is")?.is_some() {
    return type_error(ctx, "attempted to call addInitializer after decoration was finished");
  }
  if !call.arg_ref(0).is_function() {
    return type_error(ctx, "An initializer must be a function");
  }
  let list: Array<'js> = call.held_as(1)?;
  list.set(list.len(), call.arg(0))?;
  call.undefined()
}

/// `context.access`: how a decorator reads and writes the element on an object. Each of its
/// functions holds the element's name, and where it is private its brand and descriptor.
fn access<'js>(
  ctx: &Ctx<'js>,
  kind: Kind,
  name: &Value<'js>,
  brand: Option<&Value<'js>>,
  descriptor: &Value<'js>,
) -> Result<Object<'js>> {
  let access = Object::new(ctx.clone())?;
  let is_read = kind != Kind::Setter;
  let is_written = matches!(kind, Kind::Setter | Kind::Accessor | Kind::Field);
  let (held, has, get, set): (Vec<_>, Native, Native, Native) = match brand {
    None => (vec![name.clone()], public_has, public_get, public_set),
    Some(brand) => {
      let held = vec![brand.clone(), descriptor.clone()];
      match kind {
        Kind::Field => (held, brand_has, field_get, field_set),
        Kind::Method => (held, brand_has, method_get, method_get),
        _ => (held, brand_has, accessor_get, accessor_set),
      }
    },
  };
  access.write("has", native(ctx, "has", 1, &held, has)?)?;
  if is_read {
    access.write("get", native(ctx, "get", 1, &held, get)?)?;
  }
  if is_written {
    access.write("set", native(ctx, "set", 2, &held, set)?)?;
  }
  Ok(access)
}

fn expect_object(call: &Call<'_, '_>) -> Result<()> {
  if call.arg_ref(0).is_object() {
    return Ok(());
  }
  type_error(call.ctx(), "Decorator access receiver must be an object")
}

fn public_has<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  if !call.arg_ref(0).is_object() {
    return type_error(call.ctx(), "invalid 'in' operand");
  }
  let has = call.arg_ref(0).has(call.held_ref(0).key()?.id())?;
  call.answer(has)
}

fn public_get<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_object(&call)?;
  Ok(call.give(call.arg_ref(0).get(call.held_ref(0).key()?.id())?))
}

fn public_set<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_object(&call)?;
  let value = call.arg_ref(1).to_own();
  call.arg_ref(0).set(call.held_ref(0).key()?.id(), value)?;
  call.undefined()
}

/// Whether `object` has what `brand` marks: the class itself for its static methods, and
/// for anything else the weak set or map of the objects that do.
fn has_brand(ctx: &Ctx<'_>, brand: Ref<'_, '_>, object: Ref<'_, '_>) -> Result<bool> {
  if brand.is_function() {
    return Ok(brand.is_same(object));
  }
  Ok(brand.invoke(literal(ctx, "has")?, &[object])?.by_ref().is_true())
}

fn expect_brand(ctx: &Ctx<'_>, brand: Ref<'_, '_>, object: Ref<'_, '_>) -> Result<()> {
  if has_brand(ctx, brand, object)? {
    return Ok(());
  }
  type_error(ctx, "Private element is not present on this object")
}

fn brand_has<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_object(&call)?;
  let has = has_brand(call.ctx(), call.held_ref(0), call.arg_ref(0))?;
  call.answer(has)
}

fn expect_held_brand(call: &Call<'_, '_>) -> Result<()> {
  expect_object(call)?;
  expect_brand(call.ctx(), call.held_ref(0), call.arg_ref(0))
}

fn field_get<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_held_brand(&call)?;
  let get = literal(call.ctx(), "get")?;
  Ok(call.give(call.held_ref(0).invoke(get, &[call.arg_ref(0)])?))
}

fn field_set<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_held_brand(&call)?;
  let set = literal(call.ctx(), "set")?;
  call.held_ref(0).invoke(set, &[call.arg_ref(0), call.arg_ref(1)])?;
  call.undefined()
}

fn method_get<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_held_brand(&call)?;
  Ok(call.give(call.held_ref(1).get(literal(call.ctx(), "value")?)?))
}

fn accessor_get<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_held_brand(&call)?;
  let get = call.held_ref(1).get(literal(call.ctx(), "get")?)?;
  Ok(call.give(get.by_ref().call(call.arg_ref(0), &[])?))
}

fn accessor_set<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_held_brand(&call)?;
  let set = call.held_ref(1).get(literal(call.ctx(), "set")?)?;
  set.by_ref().call(call.arg_ref(0), &[call.arg_ref(1)])?;
  call.undefined()
}

/// `runInitializers(state, flags, this, value)`: call the functions of the list `flags >> 1`
/// for what they do where `flags & 1`, and otherwise for the value that each makes of the
/// one before's.
fn run_initializers<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let flags = call.arg_ref(1).int();
  let mut value = call.arg_ref(3).to_own();
  let list = call.arg_ref(0).at(u32::try_from(flags >> 1).unwrap_or(0))?;
  if !list.by_ref().is_object() {
    return Ok(call.give(value));
  }
  for index in 0..list.by_ref().len()? {
    let initializer = list.by_ref().at(index)?;
    if flags & 1 == 0 {
      value = initializer.by_ref().call(call.arg_ref(2), &[value.by_ref()])?;
    } else {
      initializer.by_ref().call(call.arg_ref(2), &[])?;
    }
  }
  Ok(call.give(value))
}

fn put_metadata<'js>(natives: &Natives<'js>, state: &Array<'js>, class: &Value<'js>) -> Result<()> {
  let descriptor = Object::new(class.ctx().clone())?;
  for flag in ["enumerable", "configurable", "writable"] {
    descriptor.write(flag, true)?;
  }
  descriptor.write("value", state.get::<Value<'js>>(METADATA)?)?;
  natives.define(class, &natives.metadata()?, &descriptor)
}

fn decorator_metadata<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  put_metadata(&Natives::of(&call), &call.arg(0).get()?, &call.arg(1))?;
  Ok(call.arg(1))
}

/// A name no other element has, for one that is decorated later.
fn decorator_key<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  apply(&call.held(Held::Symbol as usize), &undefined(call.ctx()), &[])
}

fn set_class_name<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  Natives::of(&call).name(&call.arg(0), &function_name(&call.arg(1))?)?;
  Ok(call.arg(0))
}

/// `setFunctionName(function, name, prefix)`
fn set_function_name<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let name = function_name(&call.arg(1))?;
  let name = match call.arg(2).get::<Option<String>>()? {
    Some(prefix) => format!("{prefix} {name}"),
    None => name,
  };
  // One whose name cannot be changed keeps it.
  if Natives::of(&call).rename(&call.arg(0), &name).is_err() {
    call.ctx().catch();
  }
  Ok(call.arg(0))
}

fn to_property_key<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  if call.arg_ref(0).is_symbol() || call.arg_ref(0).is_string() {
    return Ok(call.arg(0));
  }
  rquickjs::Atom::from_value(call.ctx().clone(), &call.arg(0))?.to_value()
}

/// `defineProperty(object, key, value)`, as a class defines a field.
fn define_property<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let value = call.arg_ref(2).to_own();
  call.arg_ref(0).define_field(call.arg_ref(1).key()?.id(), value)?;
  Ok(call.arg(0))
}

fn expect_new(call: &Call<'_, '_>) -> Result<()> {
  let has = literal(call.ctx(), "has")?;
  if call.arg_ref(1).invoke(has, &[call.arg_ref(0)])?.by_ref().is_true() {
    return type_error(
      call.ctx(),
      "Cannot initialize the same private elements twice on an object",
    );
  }
  Ok(())
}

/// `classPrivateFieldInitSpec(object, map, value)`
fn private_init<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_new(&call)?;
  let set = literal(call.ctx(), "set")?;
  call.arg_ref(1).invoke(set, &[call.arg_ref(0), call.arg_ref(2)])?;
  call.undefined()
}

/// `classPrivateMethodInitSpec(object, set)`
fn private_method_init<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_new(&call)?;
  call
    .arg_ref(1)
    .invoke(literal(call.ctx(), "add")?, &[call.arg_ref(0)])?;
  call.undefined()
}

/// `classPrivateFieldGet2(map, object)`
fn private_get<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let get = literal(call.ctx(), "get")?;
  let found = call.arg_ref(0).invoke(get, &[call.arg_ref(1)])?;
  if found.by_ref().is_undefined() {
    expect_brand(call.ctx(), call.arg_ref(0), call.arg_ref(1))?;
  }
  Ok(call.give(found))
}

/// `classPrivateFieldSet2(map, object, value)`
fn private_set<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_brand(call.ctx(), call.arg_ref(0), call.arg_ref(1))?;
  let set = literal(call.ctx(), "set")?;
  call.arg_ref(0).invoke(set, &[call.arg_ref(1), call.arg_ref(2)])?;
  Ok(call.arg(2))
}

/// `assertClassBrand(brand, object, value)`: `value`, or the object where none is passed.
fn assert_class_brand<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  expect_brand(call.ctx(), call.arg_ref(0), call.arg_ref(1))?;
  Ok(call.arg(if call.count() < 3 { 1 } else { 2 }))
}

fn check_in_rhs<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  if call.arg_ref(0).is_object() {
    return Ok(call.arg(0));
  }
  type_error(call.ctx(), "right-hand side of 'in' should be an object")
}

/// `toSetter(setter, args, this)`: an object whose `_` calls `setter` with `args` and what
/// is assigned to it, for a private name in a pattern.
fn to_setter<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let made = Object::new(call.ctx().clone())?;
  let held = [call.arg(0), call.arg(1), call.arg(2)];
  accessor(
    &made,
    false,
    "_",
    &held,
    |call| call.undefined(),
    Some(assign_to_setter),
  )?;
  Ok(made.into_value())
}

fn assign_to_setter<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let args = call.held(1).into_array();
  let mut args = args.map_or_else(
    || Ok(Vec::new()),
    |args| args.iter().collect::<Result<Vec<Value<'js>>>>(),
  )?;
  args.push(call.arg(0));
  apply(&call.held(0), &call.held(2), &args)?;
  call.undefined()
}

/// The object that `super` stands for in a member of `class`, or of its prototype.
fn super_of<'js>(class: &Value<'js>, is_instance: bool) -> Result<Value<'js>> {
  let ctx = class.ctx();
  let home = Ref::of(class);
  if is_instance {
    let prototype = home.get(literal(ctx, "prototype")?)?;
    return Ok(prototype.by_ref().prototype()?.into_value(ctx));
  }
  Ok(home.prototype()?.into_value(ctx))
}

/// `superPropGet(class, key, this, flags)`: 1 for a member of the prototype, and 2 for a
/// method, which is then called with a list of its arguments.
fn super_prop_get<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let flags = call.arg_ref(3).int();
  let args = [super_of(&call.arg(0), flags & 1 != 0)?, call.arg(1), call.arg(2)];
  let found = apply(&call.held(Held::ReflectGet as usize), &undefined(call.ctx()), &args)?;
  if flags & 2 == 0 || !found.is_function() {
    return Ok(found);
  }
  let method = native(call.ctx(), "", 1, &[found, call.arg(2)], |call| {
    let args: Vec<Value<'_>> = call.arg(0).get()?;
    apply(&call.held(0), &call.held(1), &args)
  })?;
  Ok(method.into_value())
}

/// `superPropSet(class, key, value, this, isStrict, isInstance)`
fn super_prop_set<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let home = super_of(&call.arg(0), call.arg_ref(5).is_true())?;
  let args = [home, call.arg(1), call.arg(2), call.arg(3)];
  let is_set = apply(&call.held(Held::ReflectSet as usize), &undefined(call.ctx()), &args)?;
  if !Ref::of(&is_set).is_true() && call.arg_ref(4).is_true() {
    return type_error(call.ctx(), "failed to set property");
  }
  Ok(call.arg(2))
}

fn read_only_error<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let name = function_name(&call.arg(0))?;
  type_error(call.ctx(), &format!("\"{name}\" is read-only"))
}

fn write_only_error<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let name = function_name(&call.arg(0))?;
  type_error(call.ctx(), &format!("\"{name}\" is write-only"))
}
