//! The Node modules, and what they share.

use rquickjs::{Ctx, Object, Value};

pub mod assert;
pub mod async_context;
pub mod buffer;
pub(crate) mod bundled;
pub mod bytes;
pub(crate) mod check;
pub mod child_process;
#[cfg(feature = "crypto")]
pub mod crypto;
pub mod deep_equal;
pub mod diagnostics_channel;
#[cfg(feature = "net")]
pub mod dns;
pub mod events;
#[cfg(feature = "net")]
pub mod http;
#[cfg(feature = "net")]
mod http_server;
#[cfg(feature = "net")]
mod http_wire;
pub mod inspect;
#[cfg(feature = "net")]
pub mod net;
pub mod path;
pub mod process;
pub mod querystring;
pub(crate) mod render;
pub mod require_resolve;
pub mod stream;
pub mod stream_consumers;
pub(crate) mod streams;
pub mod system_error;
pub mod timers;
mod timers_promises;
#[cfg(feature = "tls")]
pub mod tls;
pub mod util;

/// Throw an `Error` carrying a specific `name` (`TypeError`,
/// `RangeError`, ...). `QuickJS`'s own constructors are used so the thrown
/// value is a real `Error` with a stack.
pub fn throw_named<'js>(ctx: &Ctx<'js>, name: &str, message: impl Into<String>) -> rquickjs::Error {
  let message = message.into();
  let built: rquickjs::Result<Value<'js>> = (|| {
    let ctor: rquickjs::function::Constructor<'js> = ctx.globals().get("Error")?;
    let err: Object<'js> = ctor.construct((message.as_str(),))?;
    err.set("name", name)?;
    Ok(err.into_value())
  })();
  match built {
    Ok(v) => ctx.throw(v),
    Err(_) => rquickjs::Exception::throw_message(ctx, &message),
  }
}

/// Throw a real error of the built-in class `kind` (`TypeError`,
/// `RangeError`, `Error`, ...) carrying the whole of `message`, with
/// `code` set when there is one, as Node's `internal/errors` makes them.
///
/// `rquickjs::Error::new_from_js_message` is not a substitute: it formats
/// through `QuickJS`'s 256-byte buffer, so a longer message is cut, and
/// every message reads "Error converting from js ...".
#[must_use]
pub fn throw_error(ctx: &Ctx<'_>, kind: &str, code: Option<&str>, message: &str) -> rquickjs::Error {
  match make_error(ctx, kind, code, message) {
    Ok(error) => ctx.throw(error),
    Err(error) => error,
  }
}

/// The error of [`throw_error`], not thrown.
pub(crate) fn make_error<'js>(
  ctx: &Ctx<'js>,
  kind: &str,
  code: Option<&str>,
  message: &str,
) -> rquickjs::Result<Value<'js>> {
  let ctor: rquickjs::function::Constructor<'js> = ctx.globals().get(kind)?;
  let error: Object<'js> = ctor.construct((message,))?;
  if let Some(code) = code {
    error.set("code", code)?;
    // Which names the code, though `message` does not.
    let show = crate::utils::native::native(ctx, "toString", 0, &[], |call| {
      let this = call.this();
      let part = |name: &str| match this.as_object() {
        Some(error) => render::text_of(&error.get(name)?),
        None => Ok(String::new()),
      };
      call.answer(format!("{} [{}]: {}", part("name")?, part("code")?, part("message")?))
    })?;
    error.prop(
      "toString",
      rquickjs::object::Property::from(show).configurable().writable(),
    )?;
  }
  Ok(error.into_value())
}

/// [`throw_error`] with Node's `code`.
pub(crate) fn coded(ctx: &Ctx<'_>, kind: &str, code: &str, message: &str) -> rquickjs::Error {
  throw_error(ctx, kind, Some(code), message)
}
