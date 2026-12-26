//! Layouts of objects that a realm posts, or is posted, again and again.
//!
//! Most messages are small and of a few kinds. To tell of the names of each every time
//! takes longer than its values do, and the engine makes a layout anew that no object has
//! any more. So a realm keeps one object of each such layout, which has nothing in it. The
//! names go with a number that is the same in the whole process, by which the other side
//! finds what it has kept.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

use crate::utils::inside::Inside;
use crate::utils::raw::{Id, Keys, Name};

/// The most that are kept, each way.
const MOST: usize = 32;
/// The most names of one. A step is kept for each.
const NAMES: usize = 24;
/// How many layouts are remembered to have been there once.
const ONCE: usize = 16;

/// One that is posted.
struct Posted<'js> {
  layout: usize,
  known: Known,
  /// Keeps the layout what it is: the engine changes none that has more than one object.
  _object: Object<'js>,
}

#[derive(Clone)]
pub(super) struct Known {
  pub number: u32,
  pub count: usize,
  /// The names, as they are written.
  pub names: Rc<[u8]>,
}

/// One that came.
struct Come<'js> {
  number: u32,
  ids: Rc<[Id]>,
  _names: Vec<Name<'js>>,
  /// An object for each step on the way to the layout, so that the engine finds them all.
  _steps: Vec<Object<'js>>,
}

#[derive(Default)]
pub(super) struct Common<'js> {
  posted: RefCell<Vec<Posted<'js>>>,
  once: RefCell<([usize; ONCE], usize)>,
  come: RefCell<Vec<Come<'js>>>,
}

// SAFETY: the lifetime is that of the objects in it and nothing else.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Common<'js> {
  type Changed<'to> = Common<'to>;
}

static NEXT: AtomicU32 = AtomicU32::new(1);

fn with<'js, T>(ctx: &Ctx<'js>, act: impl FnOnce(&Common<'js>) -> T) -> Option<T> {
  if ctx.userdata::<Common<'js>>().is_none() {
    crate::utils::userdata::keep(ctx, Common::default());
  }
  ctx.userdata::<Common<'js>>().map(|common| act(&common))
}

/// What is kept of a layout that is posted.
pub(super) fn posted(ctx: &Ctx<'_>, layout: usize) -> Option<Known> {
  let common = ctx.userdata::<Common<'_>>()?;
  let posted = common.posted.borrow();
  let found = posted.iter().find(|posted| posted.layout == layout)?;
  Some(found.known.clone())
}

fn object_of<'js>(ctx: &Ctx<'js>, names: &[Name<'js>]) -> Result<Object<'js>> {
  let object = Object::new(ctx.clone())?;
  for name in names {
    let nothing = rquickjs::object::Property::from(rquickjs::Null);
    object.prop(name.atom(), nothing.writable().enumerable().configurable())?;
  }
  Ok(object)
}

/// A layout was posted that is not kept, with its `keys` written as `names`. It is kept
/// from the second time on.
pub(super) fn learn(ctx: &Ctx<'_>, inside: Inside, layout: usize, keys: &Keys<'_>, names: &[u8]) -> Result<()> {
  if keys.is_empty() || keys.len() > NAMES {
    return Ok(());
  }
  let is_new = with(ctx, |common| {
    let (seen, next) = &mut *common.once.borrow_mut();
    if seen.contains(&layout) {
      return common.posted.borrow().len() < MOST;
    }
    seen[*next % ONCE] = layout;
    *next += 1;
    false
  });
  if is_new != Some(true) {
    return Ok(());
  }
  let own: Vec<Name<'_>> = keys.iter().map(|id| Name::from_id(ctx, id)).collect::<Result<_>>()?;
  let object = object_of(ctx, &own)?;
  // SAFETY: a live object of this realm.
  #[allow(unsafe_code)]
  let is_same = unsafe { inside.layout(object.as_value().as_raw()) } == layout;
  if is_same {
    with(ctx, |common| {
      common.posted.borrow_mut().push(Posted {
        layout,
        known: Known {
          number: NEXT.fetch_add(1, Ordering::Relaxed),
          count: own.len(),
          names: names.into(),
        },
        _object: object,
      });
    });
  }
  Ok(())
}

/// The names of a layout that came before, by its number.
pub(super) fn come(ctx: &Ctx<'_>, number: u32) -> Option<Rc<[Id]>> {
  let common = ctx.userdata::<Common<'_>>()?;
  let come = common.come.borrow();
  come
    .iter()
    .find(|come| come.number == number)
    .map(|come| Rc::clone(&come.ids))
}

/// Keep the names of one that came, for the next time.
pub(super) fn keep(ctx: &Ctx<'_>, number: u32, ids: &Rc<[Id]>) -> Result<()> {
  if with(ctx, |common| common.come.borrow().len() < MOST) != Some(true) {
    return Ok(());
  }
  let names: Vec<Name<'_>> = ids.iter().map(|id| Name::from_id(ctx, *id)).collect::<Result<_>>()?;
  let steps = (1..=names.len()).map(|count| object_of(ctx, &names[..count]));
  let steps = steps.collect::<Result<_>>()?;
  with(ctx, |common| {
    common.come.borrow_mut().push(Come {
      number,
      ids: Rc::clone(ids),
      _names: names,
      _steps: steps,
    });
  });
  Ok(())
}

/// Something for `objects` of [`super::wire::read`] where nothing is met twice.
pub(super) fn nothing<'js>(ctx: &Ctx<'js>) -> Value<'js> {
  Value::new_undefined(ctx.clone())
}
