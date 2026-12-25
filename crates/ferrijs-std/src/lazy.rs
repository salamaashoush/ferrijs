//! Globals installed on first touch.
//!
//! A realm built per request pays for every global it could use, and
//! most scripts use a handful. A lazy group puts an accessor under each
//! of its names; the first read of any of them, from a script or from
//! Rust, runs the group's install, which leaves ordinary data properties
//! behind. After that nothing pays for the laziness again.
//!
//! What a script did to a name before its group installed survives the
//! install: an assignment or a redefinition stands, and a deleted name
//! stays deleted.
//!
//! A group's install must not depend on running before user code. It
//! sees the realm as the script left it, so anything it captures from
//! another global it should take from a primordial, not from
//! `globalThis`.

use std::cell::RefCell;

use rquickjs::object::{AsProperty, Property, PropertyFlags};
use rquickjs::{Ctx, Function, JsLifetime, Object, Result, Value, qjs};

use crate::utils::primordials::{BasePrimordials, Primordial};

type Install = Box<dyn for<'a> FnOnce(&Ctx<'a>) -> Result<()>>;

struct Group<'js> {
  names: Box<[Box<str>]>,
  /// The getter defined under each name, by index, so an install can
  /// tell its own accessor from one a script defined in its place.
  getters: Vec<Function<'js>>,
  /// Whether these are names of the platform, of which a script that goes over the
  /// global object sees no class.
  platform: bool,
  /// Taken when the group installs; `None` means installed or installing.
  install: Option<Install>,
}

#[derive(Default)]
struct Lazy<'js> {
  groups: RefCell<Vec<Group<'js>>>,
}

// SAFETY: every `'js` value inside is tied to the context the userdata is
// stored on, and `Changed` only renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Lazy<'js> {
  type Changed<'to> = Lazy<'to>;
}

/// An accessor from functions already made, so the getter's identity can
/// be kept. rquickjs's own `Accessor` makes its functions internally.
struct Pair<'js> {
  get: Function<'js>,
  set: Function<'js>,
  enumerable: bool,
}

impl<'js> AsProperty<'js, ()> for Pair<'js> {
  fn config(self, ctx: &Ctx<'js>) -> Result<(PropertyFlags, Value<'js>, Value<'js>, Value<'js>)> {
    let seen = if self.enumerable { qjs::JS_PROP_ENUMERABLE } else { 0 };
    let flags = (qjs::JS_PROP_CONFIGURABLE
      | seen
      | qjs::JS_PROP_HAS_CONFIGURABLE
      | qjs::JS_PROP_HAS_ENUMERABLE
      | qjs::JS_PROP_HAS_GET
      | qjs::JS_PROP_HAS_SET) as PropertyFlags;
    Ok((
      flags,
      Value::new_undefined(ctx.clone()),
      self.get.into_value(),
      self.set.into_value(),
    ))
  }
}

/// Put `names` on `globalThis` behind accessors that run `install` the
/// first time any of them is read.
///
/// `install` defines every one of `names` on `globalThis` the way an
/// eager install would; it runs at most once, inside whatever read
/// triggered it. Until then each name is an enumerable, configurable
/// accessor, and assigning to it replaces it with a data property
/// without installing anything. A name already on `globalThis` is
/// replaced by its accessor.
///
/// # Errors
///
/// Propagates the property definitions.
const MAGIC_SLOT_BITS: u32 = 6;
const MAGIC_SLOT_MASK: usize = (1 << MAGIC_SLOT_BITS) - 1;

#[allow(unsafe_code)]
unsafe extern "C" fn lazy_getter(
  raw_ctx: *mut qjs::JSContext,
  _this: qjs::JSValue,
  _argc: std::ffi::c_int,
  _argv: *mut qjs::JSValue,
  magic: std::ffi::c_int,
  _func_data: *mut qjs::JSValue,
) -> qjs::JSValue {
  let Some(nn) = std::ptr::NonNull::new(raw_ctx) else {
    return qjs::JS_EXCEPTION;
  };
  let ctx = unsafe { Ctx::from_raw(nn) };
  let m = magic as usize;
  let index = m >> MAGIC_SLOT_BITS;
  let slot = m & MAGIC_SLOT_MASK;
  if install_group(&ctx, index).is_err() {
    return qjs::JS_EXCEPTION;
  }
  let name = match lazy(&ctx) {
    Ok(l) => l.groups.borrow()[index].names[slot].clone(),
    Err(_) => return qjs::JS_EXCEPTION,
  };
  match ctx.globals().get::<_, Value<'_>>(&*name) {
    // The engine takes a reference of its own. A `Value` that is forgotten would
    // keep the whole realm: it holds on to its context as well.
    Ok(val) => unsafe { qjs::JS_DupValue(raw_ctx, val.as_raw()) },
    Err(_) => qjs::JS_EXCEPTION,
  }
}

#[allow(unsafe_code)]
unsafe extern "C" fn lazy_setter(
  raw_ctx: *mut qjs::JSContext,
  _this: qjs::JSValue,
  argc: std::ffi::c_int,
  argv: *mut qjs::JSValue,
  magic: std::ffi::c_int,
  _func_data: *mut qjs::JSValue,
) -> qjs::JSValue {
  let Some(nn) = std::ptr::NonNull::new(raw_ctx) else {
    return qjs::JS_EXCEPTION;
  };
  let ctx = unsafe { Ctx::from_raw(nn) };
  let m = magic as usize;
  let index = m >> MAGIC_SLOT_BITS;
  let slot = m & MAGIC_SLOT_MASK;
  let value = if argc > 0 && !argv.is_null() {
    let raw = unsafe { qjs::JS_DupValue(raw_ctx, *argv) };
    unsafe { Value::from_raw(ctx.clone(), raw) }
  } else {
    Value::new_undefined(ctx.clone())
  };
  match assign(&ctx, index, slot, value) {
    Ok(()) => qjs::JS_UNDEFINED,
    Err(_) => qjs::JS_EXCEPTION,
  }
}

pub fn define<'js, F>(ctx: &Ctx<'js>, names: &[&str], install: F) -> Result<()>
where
  F: for<'a> FnOnce(&Ctx<'a>) -> Result<()> + 'static,
{
  put(ctx, names, false, install)
}

/// The same for names that a platform has, which are enumerable only where they
/// are in Node.
///
/// # Errors
///
/// Propagates the property definitions.
pub fn define_platform<'js, F>(ctx: &Ctx<'js>, names: &[&str], install: F) -> Result<()>
where
  F: for<'a> FnOnce(&Ctx<'a>) -> Result<()> + 'static,
{
  put(ctx, names, true, install)
}

fn is_hidden(name: &str) -> bool {
  name.starts_with(|c: char| c.is_ascii_uppercase()) || matches!(name, "process" | "console")
}

/// Put a class on `globalThis` where a script that goes over it does not see it.
///
/// # Errors
///
/// Propagates the property definition.
pub fn define_class<'js, C: rquickjs::class::JsClass<'js>>(ctx: &Ctx<'js>) -> Result<()> {
  if let Some(class) = rquickjs::Class::<C>::create_constructor(ctx)? {
    let class = Property::from(class).writable().configurable();
    ctx.globals().prop(C::NAME, class)?;
  }
  Ok(())
}

/// Define those of `names` again that a script is not to come across.
///
/// # Errors
///
/// Propagates the property definitions.
pub fn hide(ctx: &Ctx<'_>, names: &[&str]) -> Result<()> {
  let globals = ctx.globals();
  for name in names.iter().filter(|name| is_hidden(name)) {
    let value: Value<'_> = globals.get(*name)?;
    // What is left unsaid of one that is there stays as it is.
    globals.remove(*name)?;
    globals.prop(*name, Property::from(value).writable().configurable())?;
  }
  Ok(())
}

/// What a script assigns takes the place of what was put off.
fn assign<'js>(ctx: &Ctx<'js>, index: usize, slot: usize, value: Value<'js>) -> Result<()> {
  let (name, hidden) = {
    let lazy = lazy(ctx)?;
    let groups = lazy.groups.borrow();
    let name = groups[index].names[slot].clone();
    let hidden = groups[index].platform && is_hidden(&name);
    (name, hidden)
  };
  let mut property = Property::from(value).writable().configurable();
  if !hidden {
    property = property.enumerable();
  }
  ctx.globals().prop(&*name, property)
}

#[allow(unsafe_code)]
fn put<'js, F>(ctx: &Ctx<'js>, names: &[&str], platform: bool, install: F) -> Result<()>
where
  F: for<'a> FnOnce(&Ctx<'a>) -> Result<()> + 'static,
{
  if ctx.userdata::<Lazy<'js>>().is_none() {
    crate::utils::userdata::keep(ctx, Lazy::default());
  }
  let globals = ctx.globals();
  let index = lazy(ctx)?.groups.borrow().len();
  let raw_ctx = ctx.as_raw().as_ptr();
  let mut getters = Vec::with_capacity(names.len());
  // Use QuickJS `JS_NewCFunctionData` with a packed integer `magic` for up to
  // 64 names per group and 512 groups: zero Rust closure allocations per lazy
  // global at realm startup.
  let can_use_magic = names.len() <= MAGIC_SLOT_MASK + 1 && index < 512;
  for (slot, name) in names.iter().enumerate() {
    let (get, set) = if can_use_magic {
      let magic = ((index << MAGIC_SLOT_BITS) | slot) as std::ffi::c_int;
      let raw_get = unsafe { qjs::JS_NewCFunctionData(raw_ctx, Some(lazy_getter), 0, magic, 0, std::ptr::null_mut()) };
      if unsafe { qjs::JS_VALUE_GET_NORM_TAG(raw_get) } == qjs::JS_TAG_EXCEPTION {
        return Err(rquickjs::Error::Exception);
      }
      let raw_set = unsafe { qjs::JS_NewCFunctionData(raw_ctx, Some(lazy_setter), 1, magic, 0, std::ptr::null_mut()) };
      if unsafe { qjs::JS_VALUE_GET_NORM_TAG(raw_set) } == qjs::JS_TAG_EXCEPTION {
        unsafe { qjs::JS_FreeValue(raw_ctx, raw_get) };
        return Err(rquickjs::Error::Exception);
      }
      let get_val = unsafe { Value::from_raw(ctx.clone(), raw_get) };
      let set_val = unsafe { Value::from_raw(ctx.clone(), raw_set) };
      let get = get_val.into_function().ok_or(rquickjs::Error::Exception)?;
      let set = set_val.into_function().ok_or(rquickjs::Error::Exception)?;
      (get, set)
    } else {
      let get = Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
        install_group(&ctx, index)?;
        let name = lazy(&ctx)?.groups.borrow()[index].names[slot].clone();
        ctx.globals().get(&*name)
      })?;
      let set = Function::new(ctx.clone(), move |ctx: Ctx<'js>, value: Value<'js>| -> Result<()> {
        assign(&ctx, index, slot, value)
      })?;
      (get, set)
    };
    let enumerable = !(platform && is_hidden(name));
    let pair = Pair {
      get: get.clone(),
      set,
      enumerable,
    };
    globals.prop(*name, pair)?;
    getters.push(get);
  }
  lazy(ctx)?.groups.borrow_mut().push(Group {
    names: names.iter().map(|n| Box::from(*n)).collect(),
    getters,
    platform,
    install: Some(Box::new(install)),
  });
  Ok(())
}

/// Install the group that owns global `name`, if it has not installed.
/// For Rust that is about to build an object whose wiring that install
/// does (a `File` whose prototype chains to `Blob`), where reading the
/// global would not do: a script may have replaced it.
///
/// # Errors
///
/// What the group's install throws.
pub fn ensure(ctx: &Ctx<'_>, name: &str) -> Result<()> {
  let Some(lazy) = ctx.userdata::<Lazy<'_>>() else {
    return Ok(());
  };
  let index = lazy
    .groups
    .borrow()
    .iter()
    .position(|g| g.install.is_some() && g.names.iter().any(|n| &**n == name));
  drop(lazy);
  match index {
    Some(index) => install_group(ctx, index),
    None => Ok(()),
  }
}

/// Install every group still pending, for a realm that wants the eager
/// shape after all.
///
/// # Errors
///
/// What an install throws.
pub fn ensure_all(ctx: &Ctx<'_>) -> Result<()> {
  let Some(lazy) = ctx.userdata::<Lazy<'_>>() else {
    return Ok(());
  };
  let count = lazy.groups.borrow().len();
  drop(lazy);
  for index in 0..count {
    install_group(ctx, index)?;
  }
  Ok(())
}

fn lazy<'a, 'js>(ctx: &'a Ctx<'js>) -> Result<rquickjs::runtime::UserDataGuard<'a, Lazy<'js>>> {
  ctx
    .userdata::<Lazy<'js>>()
    .ok_or_else(|| rquickjs::Exception::throw_internal(ctx, "lazy globals are not set up on this realm"))
}

/// What a script left under a name before its group installed.
enum Before<'js> {
  /// Still the group's accessor: the install's definition stands.
  Lazy,
  /// Deleted: the install's definition is removed again.
  Absent,
  /// Assigned or redefined: moved aside for the install, then put back
  /// over it.
  Defined(Object<'js>),
}

fn install_group<'js>(ctx: &Ctx<'js>, index: usize) -> Result<()> {
  let (names, getters, platform, install) = {
    let lazy = lazy(ctx)?;
    let mut groups = lazy.groups.borrow_mut();
    let group = &mut groups[index];
    let Some(install) = group.install.take() else {
      return Ok(());
    };
    let getters = std::mem::take(&mut group.getters);
    (group.names.clone(), getters, group.platform, install)
  };

  BasePrimordials::init(ctx)?;
  let describe = BasePrimordials::get(ctx)?.function_get_own_property_descriptor.clone();
  let globals = ctx.globals();
  let mut before = Vec::with_capacity(names.len());
  for (name, getter) in names.iter().zip(&getters) {
    let descriptor: Value<'js> = describe.call((globals.clone(), &**name))?;
    let state = match descriptor.into_object() {
      None => Before::Absent,
      Some(descriptor) if descriptor.get::<_, Value<'js>>("get")? == *getter.as_value() => {
        globals.remove(&**name)?;
        Before::Lazy
      },
      Some(descriptor) => {
        // Out of the install's way, so an install that assigns the name
        // does not throw on a read-only property; put back afterwards. A
        // non-configurable one cannot move and stays where it is.
        if descriptor.get::<_, bool>("configurable")? {
          globals.remove(&**name)?;
        }
        Before::Defined(descriptor)
      },
    };
    before.push(state);
  }

  install(ctx)?;
  if platform {
    let still: Vec<&str> = names
      .iter()
      .zip(&before)
      .filter(|(_, state)| matches!(state, Before::Lazy))
      .map(|(name, _)| &**name)
      .collect();
    hide(ctx, &still)?;
  }
  crate::utils::harden::installed(ctx, names.iter().map(|name| &**name))?;

  let mut define_property = None;
  for (name, state) in names.iter().zip(before) {
    match state {
      Before::Lazy => {},
      Before::Absent => globals.remove(&**name)?,
      Before::Defined(descriptor) => {
        if define_property.is_none() {
          let object = BasePrimordials::get(ctx)?.constructor_object.clone();
          define_property = Some(object.get::<_, Function<'js>>("defineProperty")?);
        }
        if let Some(define) = &define_property {
          define.call::<_, Value<'js>>((globals.clone(), &**name, descriptor))?;
        }
      },
    }
  }
  Ok(())
}
