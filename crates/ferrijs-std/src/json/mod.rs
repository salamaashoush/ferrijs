//! `JSON.parse` and `JSON.stringify`, in place of the engine's.
//!
//! The engine makes each object through its general way to define a property, which looks
//! a name up anew each time it is read, and writes text a value at a time. These do the
//! common cases themselves and hand the rest to the engine: a reviver or a replacer,
//! text that is no JSON, objects that are no plain ones. So an error is always the
//! engine's own.

mod read;
mod write;

use rquickjs::object::Property;
use rquickjs::{Ctx, Function, JsLifetime, Object, Result, Value};

use self::read::Reader;
use self::write::Writer;
use crate::utils::chars::Text;
use crate::utils::native::{Call, native};
use crate::utils::raw::{Engine, Ref};

/// The engine's own `JSON.stringify`, whatever a script did to that name.
struct Original<'js>(Function<'js>);

// SAFETY: the value is of the context the userdata is stored on; `Changed` only renames
// that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Original<'js> {
  type Changed<'to> = Original<'to>;
}

/// `JSON.parse(text)`
///
/// # Errors
///
/// The engine's `SyntaxError` for what is no JSON.
pub fn parse<'js>(ctx: &Ctx<'js>, text: &[u8]) -> Result<Value<'js>> {
  if let Ok(text) = std::str::from_utf8(text)
    && let Ok(value) = Reader::new(ctx, text).read()
  {
    return Ok(value.into_value(ctx));
  }
  ctx.json_parse(text)
}

/// `JSON.stringify(value)`, as UTF-8 and `None` for what has no text.
///
/// # Errors
///
/// What a getter or a `toJSON` throws, and for an object within itself.
pub fn stringify<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<Vec<u8>>> {
  let original = ctx.userdata::<Original<'js>>().map(|original| original.0.clone());
  match original {
    Some(original) => Writer::new(ctx, &original, b"")?.write(value),
    None => Ok(match ctx.json_stringify(value.clone())? {
      Some(text) => Some(text.to_string()?.into_bytes()),
      None => None,
    }),
  }
}

/// It holds the engine's own.
fn parse_text<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let (ctx, text) = (call.ctx(), call.arg_ref(0));
  if text.is_string() && !call.arg_ref(1).is_function() {
    let text = Text::of(text)?;
    if let Ok(text) = std::str::from_utf8(text.bytes())
      && let Ok(value) = Reader::new(ctx, text).read()
    {
      return Ok(value.into_value(ctx));
    }
  }
  Ok(call.give(call.pass_on(call.held_ref(0), call.this_ref(), 0)?))
}

/// What each level is indented by, or `None` for what the engine is to read.
fn gap(space: Ref<'_, '_>) -> Result<Option<Vec<u8>>> {
  if space.is_object() {
    return Ok(None);
  }
  if let Some(count) = space.as_number() {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // At most 10.
    let count = count.clamp(0.0, 10.0) as usize;
    return Ok(Some(vec![b' '; count]));
  }
  if space.is_string() {
    let text = Text::of(space)?;
    // Ten of its characters are ten bytes only here.
    return Ok(
      text
        .bytes()
        .is_ascii()
        .then(|| text.bytes()[..text.bytes().len().min(10)].to_vec()),
    );
  }
  Ok(Some(Vec::new()))
}

/// It holds the engine's own.
fn write_text<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  if !call.arg_ref(1).is_object()
    && let Some(gap) = gap(call.arg_ref(2))?
  {
    let original: Function<'js> = call.held_as(0)?;
    let Some(text) = Writer::new(ctx, &original, &gap)?.write(&call.arg(0))? else {
      return call.undefined();
    };
    return Ok(call.give(Engine::new(ctx).text(&text)?));
  }
  Ok(call.give(call.pass_on(call.held_ref(0), call.this_ref(), 0)?))
}

/// Put both on `JSON`.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  let json: Object<'_> = ctx.globals().get("JSON")?;
  let (parse, stringify): (Function<'_>, Function<'_>) = (json.get("parse")?, json.get("stringify")?);
  crate::utils::userdata::keep(ctx, Original(stringify.clone()));
  let parse = native(ctx, "parse", 2, &[parse.into_value()], parse_text)?;
  let stringify = native(ctx, "stringify", 3, &[stringify.into_value()], write_text)?;
  json.prop("parse", Property::from(parse).writable().configurable())?;
  json.prop("stringify", Property::from(stringify).writable().configurable())
}
