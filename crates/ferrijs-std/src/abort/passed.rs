//! The signal among the arguments of a call, without the method having to look for it.

use std::cell::RefCell;
use std::rc::Rc;

use rquickjs::class::JsClass;
use rquickjs::function::{FromParam, ParamRequirement, ParamsAccessor};
use rquickjs::object::{Filter, Property};
use rquickjs::{Class, Ctx, Function, JsLifetime, Object, Result, Value};

use super::Signal;
use crate::utils::instance::instance;
use crate::utils::native::{Native, native};
use crate::utils::raw::{Name, Ref};

/// What is on its way from the arguments to the parameter.
#[derive(Clone)]
struct Passing<'js>(Rc<Slot<'js>>);

struct Slot<'js> {
  signal: Name<'js>,
  found: RefCell<Signal<'js>>,
}

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Passing<'js> {
  type Changed<'to> = Passing<'to>;
}

/// The `signal` of the last argument that is an object with one, for a method of a class
/// that was [prepared](Self::prepare). It takes no argument, so the options stay whole
/// for the parameter that reads them, and it can be anywhere among the parameters.
///
/// A `signal` that is no `AbortSignal` is not looked at: what an object means is for the
/// method to say.
#[derive(Clone, Default)]
pub struct CallSignal<'js>(pub Signal<'js>);

impl<'js> CallSignal<'js> {
  /// Let the methods that `C` has now find it. An accessor or a static method does not.
  ///
  /// # Errors
  ///
  /// When the engine is out of memory.
  pub fn prepare<C: JsClass<'js>>(ctx: &Ctx<'js>) -> Result<()> {
    if ctx.userdata::<Passing<'js>>().is_none() {
      crate::utils::userdata::keep(
        ctx,
        Passing(Rc::new(Slot {
          signal: Name::new(ctx, "signal")?,
          found: RefCell::default(),
        })),
      );
    }
    match Class::<C>::prototype(ctx)? {
      Some(prototype) => prepare(ctx, &prototype),
      None => Ok(()),
    }
  }
}

impl<'js> FromParam<'js> for CallSignal<'js> {
  fn param_requirement() -> ParamRequirement {
    ParamRequirement::none()
  }

  fn from_param<'a>(params: &mut ParamsAccessor<'a, 'js>) -> Result<Self> {
    let passing = params.ctx().userdata::<Passing<'js>>();
    Ok(Self(
      passing.map_or_else(Signal::default, |passing| passing.0.found.take()),
    ))
  }
}

fn prepare<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>) -> Result<()> {
  let object: Object<'js> = ctx.globals().get("Object")?;
  let describe: Function<'js> = object.get("getOwnPropertyDescriptor")?;
  for name in prototype.own_keys::<String>(Filter::new().string()) {
    let name = name?;
    if name == "constructor" {
      continue;
    }
    let described: Object<'js> = describe.call((prototype.clone(), name.as_str()))?;
    let Some(method) = described.get::<_, Value<'js>>("value")?.into_function() else {
      continue;
    };
    let length: i32 = method.get("length")?;
    let looking: Function<'js> = native(ctx, &name, length, &[method.into_value()], LOOK)?;
    let mut property = Property::from(looking).writable().configurable();
    if described.get("enumerable")? {
      property = property.enumerable();
    }
    prototype.prop(name, property)?;
  }
  Ok(())
}

const LOOK: Native = |call| {
  let ctx = call.ctx();
  let method = call.held_ref(0);
  // Not the realm's store itself, which would take nothing new for as long as the method
  // runs.
  let passing = ctx.userdata::<Passing<'_>>().map(|passing| Rc::clone(&passing.0));
  let Some(passing) = passing else {
    return Ok(call.give(call.pass_on(method, call.this_ref(), 0)?));
  };
  let mut found = Signal::default();
  for argument in call.refs(0).into_iter().rev().filter(|argument| argument.is_object()) {
    let given = argument.get(passing.signal.id())?.into_value(ctx);
    if Ref::of(&given).is_object()
      && let Some(signal) = instance(&given)
    {
      found = Signal::from(signal);
      break;
    }
  }
  // A parameter that is read can run a script, so this may be a call within another that
  // has yet to take its own.
  let outer = passing.found.replace(found);
  let answer = call.pass_on(method, call.this_ref(), 0);
  passing.found.replace(outer);
  Ok(call.give(answer?))
};
