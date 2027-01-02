//! Globals installed on first touch.
//!
//! A realm built per request pays for every global it could use, and
//! most scripts use a handful. The engine is told only the names of a
//! lazy group; the first read of any of them, from a script or from Rust,
//! runs the group's install. A script cannot tell it from a data property
//! that was there all along.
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

use rquickjs::object::Property;
use rquickjs::{Ctx, Function, JsLifetime, Object, Result, Value, qjs};

use crate::utils::primordials::{BasePrimordials, Primordial};
use crate::utils::raw::Engine;

type Install = Box<dyn for<'a> FnOnce(&Ctx<'a>) -> Result<()>>;

struct Group {
  names: Box<[Box<str>]>,
  /// Whether these are names of the platform, of which a script that goes over the
  /// global object sees no class.
  platform: bool,
  /// Taken when the group installs; `None` means installed or installing.
  install: Option<Install>,
}

#[derive(Default)]
struct Lazy {
  groups: RefCell<Vec<Group>>,
}

// SAFETY: it holds no value of a script's.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Lazy {
  type Changed<'to> = Lazy;
}

/// Put `names` on `globalThis` so that `install` runs the first time any
/// of them is read.
///
/// `install` defines every one of `names` on `globalThis` the way an
/// eager install would; it runs at most once, inside whatever read
/// triggered it. Assigning to a name before that replaces it without
/// installing anything. A name already on `globalThis` is replaced.
///
/// # Errors
///
/// Propagates the property definitions.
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

#[allow(unsafe_code)]
fn put<'js, F>(ctx: &Ctx<'js>, names: &[&str], platform: bool, install: F) -> Result<()>
where
  F: for<'a> FnOnce(&Ctx<'a>) -> Result<()> + 'static,
{
  if ctx.userdata::<Lazy>().is_none() {
    crate::utils::userdata::keep(ctx, Lazy::default());
    if ctx.userdata::<Made<'_>>().is_none() {
      crate::utils::userdata::keep(ctx, Made::default());
    }
  }
  let globals = ctx.globals();
  let index = lazy(ctx)?.groups.borrow().len();
  let magic = std::ffi::c_int::try_from(index).map_err(|_| rquickjs::Error::Unknown)?;
  let raw = ctx.as_raw().as_ptr();
  for name in names {
    let is_seen = !(platform && is_hidden(name));
    let flags = qjs::JS_PROP_CONFIGURABLE | qjs::JS_PROP_WRITABLE | if is_seen { qjs::JS_PROP_ENUMERABLE } else { 0 };
    let key = Engine::new(ctx).key(name)?;
    // SAFETY: a live context, object and name.
    let defined = unsafe {
      qjs::JS_SetLazyPropertyFunc(qjs::JS_GetRuntime(raw), Some(make));
      qjs::JS_DefineLazyProperty(raw, globals.as_raw(), key.id().raw(), magic, flags.cast_signed())
    };
    if defined < 0 {
      return Err(rquickjs::Error::Exception);
    }
  }
  lazy(ctx)?.groups.borrow_mut().push(Group {
    names: names.iter().map(|n| Box::from(*n)).collect(),
    platform,
    install: Some(Box::new(install)),
  });
  Ok(())
}

/// What the engine calls for one that somebody asks for.
#[allow(unsafe_code)]
unsafe extern "C" fn make(
  raw: *mut qjs::JSContext,
  _: qjs::JSValue,
  _: qjs::JSAtom,
  magic: std::ffi::c_int,
) -> std::ffi::c_int {
  let (Some(raw), Ok(index)) = (std::ptr::NonNull::new(raw), usize::try_from(magic)) else {
    return -1;
  };
  // SAFETY: the engine passes the live context that the property was defined in.
  let ctx = unsafe { Ctx::from_raw(raw) };
  match install_group(&ctx, index) {
    Ok(()) => 0,
    Err(error) => {
      if !error.is_exception() {
        let _ = rquickjs::CaughtError::from_error(&ctx, error).throw(&ctx);
      }
      -1
    },
  }
}

/// Whether global `name` is one of a group that has not installed, and nobody wrote over it.
/// To ask installs nothing, as reading its descriptor would.
#[must_use]
pub fn is_pending(ctx: &Ctx<'_>, name: &str) -> bool {
  let Some(lazy) = ctx.userdata::<Lazy>() else {
    return false;
  };
  let groups = lazy.groups.borrow();
  let index = groups
    .iter()
    .position(|group| group.names.iter().any(|known| **known == *name));
  index.is_some_and(|index| is_put_off(ctx, name, index))
}

#[allow(unsafe_code)]
fn is_put_off(ctx: &Ctx<'_>, name: &str, index: usize) -> bool {
  let (Ok(key), Ok(magic)) = (Engine::new(ctx).key(name), std::ffi::c_int::try_from(index)) else {
    return false;
  };
  // SAFETY: a live context, object and name.
  unsafe { qjs::JS_IsLazyProperty(ctx.as_raw().as_ptr(), ctx.globals().as_raw(), key.id().raw(), magic) }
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
  let Some(lazy) = ctx.userdata::<Lazy>() else {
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

/// What the groups made, for [`made`].
#[derive(Default)]
struct Made<'js>(RefCell<Vec<(Box<str>, Value<'js>)>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Made<'js> {
  type Changed<'to> = Made<'to>;
}

/// Keep `names` for [`made`] as they are now, for what installs without a group.
pub(crate) fn keep(ctx: &Ctx<'_>, names: impl IntoIterator<Item = impl AsRef<str>>) -> Result<()> {
  if ctx.userdata::<Made<'_>>().is_none() {
    crate::utils::userdata::keep(ctx, Made::default());
  }
  for name in names {
    let value: Value<'_> = ctx.globals().get(name.as_ref())?;
    if let Some(made) = ctx.userdata::<Made<'_>>() {
      made.0.borrow_mut().push((name.as_ref().into(), value));
    }
  }
  Ok(())
}

/// Global `name` as its group made it, which may have to install for that. None where no
/// group has it.
pub(crate) fn made<'js>(ctx: &Ctx<'js>, name: &str) -> Result<Option<Value<'js>>> {
  ensure(ctx, name)?;
  let made = ctx.userdata::<Made<'js>>();
  // One that was defined again is what the later group made.
  Ok(made.and_then(|made| {
    let made = made.0.borrow();
    let found = made.iter().rfind(|(known, _)| **known == *name);
    found.map(|(_, value)| value.clone())
  }))
}

/// Install every group still pending, for a realm that wants the eager
/// shape after all.
///
/// # Errors
///
/// What an install throws.
pub fn ensure_all(ctx: &Ctx<'_>) -> Result<()> {
  let Some(lazy) = ctx.userdata::<Lazy>() else {
    return Ok(());
  };
  let count = lazy.groups.borrow().len();
  drop(lazy);
  for index in 0..count {
    install_group(ctx, index)?;
  }
  Ok(())
}

fn lazy<'a>(ctx: &'a Ctx<'_>) -> Result<rquickjs::UserDataGuard<'a, Lazy>> {
  ctx
    .userdata::<Lazy>()
    .ok_or_else(|| rquickjs::Exception::throw_internal(ctx, "lazy globals are not set up on this realm"))
}

/// What a script left under a name before its group installed.
enum Before<'js> {
  /// Still put off: the install's definition stands.
  Lazy,
  /// Deleted: the install's definition is removed again.
  Absent,
  /// Assigned or redefined: moved aside for the install, then put back
  /// over it.
  Defined(Object<'js>),
}

fn install_group<'js>(ctx: &Ctx<'js>, index: usize) -> Result<()> {
  let (names, platform, install) = {
    let lazy = lazy(ctx)?;
    let mut groups = lazy.groups.borrow_mut();
    let group = &mut groups[index];
    let Some(install) = group.install.take() else {
      return Ok(());
    };
    (group.names.clone(), group.platform, install)
  };

  let globals = ctx.globals();
  let mut before = Vec::with_capacity(names.len());
  for name in &names {
    if is_put_off(ctx, name, index) {
      globals.remove(&**name)?;
      before.push(Before::Lazy);
      continue;
    }
    BasePrimordials::init(ctx)?;
    let describe = BasePrimordials::get(ctx)?.function_get_own_property_descriptor.clone();
    let descriptor: Value<'js> = describe.call((globals.clone(), &**name))?;
    let state = match descriptor.into_object() {
      None => Before::Absent,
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
  keep(ctx, &names)?;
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
