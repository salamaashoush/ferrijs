//! The events that are an `Event` with members of their own.

use rquickjs::object::Property;
use rquickjs::{Array, Ctx, Function, Object, Result, Value};

use crate::node::check;
use crate::node::render::text_of;
use crate::utils::native::{Call, Native, class, getter};

/// The members of such an event, on the event itself: what `init` gave for each
/// and what stands for it when it gave nothing.
const MEMBERS: &str = "ferrijs.eventMembers";

pub(crate) fn hidden<'js>(ctx: &Ctx<'js>, name: &str) -> Result<Value<'js>> {
  let symbol: Function<'js> = ctx.globals().get::<_, Object<'js>>("Symbol")?.get("for")?;
  symbol.call((name,))
}

fn member<'js>(call: &Call<'_, 'js>, name: &str) -> Result<Value<'js>> {
  let ctx = call.ctx();
  if let Some(event) = call.this().as_object()
    && let Some(members) = event.get::<_, Option<Object<'js>>>(hidden(ctx, MEMBERS)?)?
  {
    return members.get(name);
  }
  Err(rquickjs::Exception::throw_type(ctx, "Illegal invocation"))
}

/// How a member is read from `init`.
#[derive(Clone, Copy)]
enum Kind {
  Any,
  /// `null` where it is missing.
  Nullable,
  Text,
  Number,
  /// A number of 16 bits.
  Short,
  Flag,
  /// A frozen copy of a sequence.
  List,
}

fn read<'js>(ctx: &Ctx<'js>, init: Option<&Object<'js>>, name: &str, kind: Kind) -> Result<Value<'js>> {
  let given = match init {
    Some(init) => init.get(name)?,
    None => Value::new_undefined(ctx.clone()),
  };
  let missing = given.is_undefined();
  Ok(match kind {
    Kind::Any => given,
    Kind::Nullable if missing => Value::new_null(ctx.clone()),
    Kind::Nullable => given,
    Kind::Text => {
      let text = if missing { String::new() } else { text_of(&given)? };
      rquickjs::String::from_str(ctx.clone(), &text)?.into_value()
    },
    Kind::Flag => Value::new_bool(ctx.clone(), check::truthy(&given)?),
    Kind::Number | Kind::Short => {
      let number = if missing {
        0.0
      } else {
        given.get::<rquickjs::Coerced<f64>>()?.0
      };
      // `ToUint32` or `ToUint16`.
      let count = if matches!(kind, Kind::Short) {
        65_536.0
      } else {
        4_294_967_296.0
      };
      let whole = if number.is_finite() {
        number.trunc().rem_euclid(count)
      } else {
        0.0
      };
      Value::new_number(ctx.clone(), whole)
    },
    Kind::List => {
      let object: Object<'js> = ctx.globals().get("Object")?;
      let list = if missing {
        Array::new(ctx.clone())?
      } else {
        let from: Function<'js> = ctx.globals().get::<_, Object<'js>>("Array")?.get("from")?;
        from.call((given,))?
      };
      object.get::<_, Function<'js>>("freeze")?.call((list,))?
    },
  })
}

struct Extended {
  name: &'static str,
  members: &'static [(&'static str, Kind, Native)],
}

macro_rules! members {
  ($($name:literal: $kind:ident),+ $(,)?) => {
    &[$(($name, Kind::$kind, |call| member(&call, $name))),+]
  };
}

const EVENTS: &[Extended] = &[
  Extended {
    name: "CloseEvent",
    members: members!["wasClean": Flag, "code": Short, "reason": Text],
  },
  Extended {
    name: "CustomEvent",
    members: members!["detail": Nullable],
  },
  Extended {
    name: "ErrorEvent",
    members: members!["message": Text, "filename": Text, "lineno": Number, "colno": Number, "error": Any],
  },
  Extended {
    name: "MessageEvent",
    members: members!["data": Nullable, "origin": Text, "lastEventId": Text, "source": Nullable, "ports": List],
  },
  Extended {
    name: "PromiseRejectionEvent",
    members: members!["promise": Any, "reason": Any],
  },
];

/// Held after the prototype: `Event`, and which of [`EVENTS`] it is.
fn make<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let which = &EVENTS[call.held_as::<usize>(2)?];
  let given = call.arg(1);
  if which.name == "PromiseRejectionEvent"
    && given.as_object().map_or(Ok(true), |init| {
      Ok::<_, rquickjs::Error>(init.get::<_, Value<'js>>("promise")?.is_undefined())
    })?
  {
    return Err(rquickjs::Exception::throw_type(
      ctx,
      "PromiseRejectionEvent: the 'promise' member of the init dictionary is required",
    ));
  }
  let event = call.construct(&call.held(1), which.name)?;
  let init = if given.is_null() {
    None
  } else {
    check::options(ctx, &given, "options")?
  };
  let members = Object::new(ctx.clone())?;
  for (name, kind, _) in which.members {
    members.set(*name, read(ctx, init.as_ref(), name, *kind)?)?;
  }
  event.prop(hidden(ctx, MEMBERS)?, Property::from(members))?;
  call.answer(event)
}

/// Install those of these names as globals.
pub(crate) fn define(ctx: &Ctx<'_>, names: &[&str]) -> Result<()> {
  let globals = ctx.globals();
  let base: Object<'_> = globals.get("Event")?;
  let parent: Object<'_> = base.get("prototype")?;
  for (at, event) in EVENTS.iter().enumerate() {
    if !names.contains(&event.name) {
      continue;
    }
    let prototype = Object::new_proto(ctx.clone(), Some(&parent))?;
    for (name, _, read) in event.members {
      getter(&prototype, true, name, *read)?;
    }
    tag(&prototype, event.name)?;
    let at = i32::try_from(at).unwrap_or(0);
    let held = [base.clone().into_value(), Value::new_int(ctx.clone(), at)];
    let made = class(ctx, event.name, 1, &prototype, &held, make)?;
    made.set_prototype(Some(&base))?;
    globals.prop(event.name, Property::from(made).writable().configurable())?;
  }
  Ok(())
}

/// `Symbol.toStringTag`.
pub(crate) fn tag(prototype: &Object<'_>, name: &str) -> Result<()> {
  prototype.prop(
    rquickjs::atom::PredefinedAtom::SymbolToStringTag,
    Property::from(name).configurable(),
  )
}
