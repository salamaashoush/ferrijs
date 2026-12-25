//! What a function of the host can take beside plain values.

use rquickjs::function::{FromParam, ParamRequirement, ParamsAccessor};
use rquickjs::{Ctx, FromJs, IntoJs, Result, Value};
use serde::de::DeserializeOwned;

use crate::source_map::{Position, capture_frames, remap};
use ferrijs_std::abort::Signal;

/// The last argument of most calls: an object of options, read into a type of the
/// host's, and the `signal` in it.
///
/// ```ignore
/// #[derive(Default, Deserialize)]
/// #[serde(rename_all = "camelCase", default)]
/// struct ClickOptions { button: Option<String>, click_count: u32 }
///
/// pub async fn click(&self, options: Options<'js, ClickOptions>) -> Result<()> {
///   options.signal.race(self.page.click(options.value)).await
/// }
/// ```
///
/// Left out, or `null`, it is the default of the type.
#[derive(Clone, Default)]
pub struct Options<'js, T> {
  pub value: T,
  /// What `race` stops waiting for. None was passed most of the time, and then it
  /// just waits.
  pub signal: Signal<'js>,
}

impl<'js, T: DeserializeOwned + Default> FromParam<'js> for Options<'js, T> {
  fn param_requirement() -> ParamRequirement {
    ParamRequirement::optional()
  }

  fn from_param<'a>(params: &mut ParamsAccessor<'a, 'js>) -> Result<Self> {
    if params.is_empty() {
      return Ok(Self::default());
    }
    let (value, ctx) = (params.arg(), params.ctx().clone());
    Self::read(&ctx, value)
  }
}

impl<'js, T: DeserializeOwned + Default> Options<'js, T> {
  /// Of a value that a script passed otherwise than as an argument.
  ///
  /// # Errors
  ///
  /// A `TypeError` when it is not such an object.
  pub fn read(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Self> {
    if value.is_undefined() || value.is_null() {
      return Ok(Self::default());
    }
    let Some(object) = value.as_object() else {
      return Err(crate::value::type_error(ctx, "options must be an object"));
    };
    let signal = Signal::of_options(object)?;
    let value = crate::value::serde_from_js(ctx, value)?;
    Ok(Self { value, signal })
  }
}

/// Where a script called from, in the source its author wrote.
///
/// It takes no argument. The place is taken as the call is made, which the body of
/// an `async` method is too late for. That walks the stack, so ask for it where it
/// is used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSite(Option<Position>);

impl CallSite {
  /// Of the call that is being made.
  #[must_use]
  pub fn here(ctx: &Ctx<'_>) -> Self {
    Self(CallStack::here(ctx).0.into_iter().next())
  }

  /// `None` for a call from no file, such as one from the host.
  #[must_use]
  pub fn position(&self) -> Option<&Position> {
    self.0.as_ref()
  }
}

/// Every call that led to this one, the innermost first. See [`CallSite`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallStack(pub Vec<Position>);

impl CallStack {
  /// Of the call that is being made.
  #[must_use]
  pub fn here(ctx: &Ctx<'_>) -> Self {
    let frames = capture_frames(ctx).into_iter();
    // What no map covers was run as it was written.
    let place = |(file, line, column): (String, u32, u32)| {
      remap(ctx, &file, line, column).unwrap_or(Position { file, line, column })
    };
    Self(frames.map(place).collect())
  }
}

macro_rules! of_the_call {
  ($($name:ident),*) => {
    $(impl<'js> FromParam<'js> for $name {
      fn param_requirement() -> ParamRequirement {
        ParamRequirement::none()
      }

      fn from_param<'a>(params: &mut ParamsAccessor<'a, 'js>) -> Result<Self> {
        Ok(Self::here(params.ctx()))
      }
    })*
  };
}
of_the_call!(CallSite, CallStack);

/// Bytes, which a script has as a `Uint8Array`.
///
/// Going out they are handed over and not copied. Coming in they are copied from any
/// `ArrayBuffer`, `Buffer`, typed array or `DataView`, so the script may run while
/// the host has them.
///
/// A method cannot answer with a `Vec<u8>`, which would be an array of numbers:
///
/// ```compile_fail
/// # fn main() {}
/// #[ferrijs::class]
/// struct File {}
///
/// #[ferrijs::methods]
/// impl File {
///   pub fn read(&self) -> Vec<u8> { Vec::new() }
/// }
/// ```
///
/// ```
/// # fn main() {}
/// #[ferrijs::class]
/// struct File {}
///
/// #[ferrijs::methods]
/// impl File {
///   pub fn read(&self) -> ferrijs::js::Bytes { ferrijs::js::Bytes(Vec::new()) }
/// }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

impl<'js> IntoJs<'js> for Bytes {
  fn into_js(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    crate::value::vec_to_uint8array(ctx, self.0).map(rquickjs::TypedArray::into_value)
  }
}

impl<'js> FromJs<'js> for Bytes {
  fn from_js(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Self> {
    ferrijs_std::node::bytes::buffer_source_bytes(ctx, &value).map(Self)
  }
}

/// A `RegExp` a script passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegExp {
  pub source: String,
  pub flags: String,
}

impl RegExp {
  /// `None` for anything else, an object that only looks like one included.
  ///
  /// # Errors
  ///
  /// What a getter that a script put on it throws.
  pub fn of(value: &Value<'_>) -> Result<Option<Self>> {
    // SAFETY: a live value, only looked at.
    #[allow(unsafe_code)]
    let is_one = unsafe { rquickjs::qjs::JS_IsRegExp(value.as_raw()) };
    let Some(object) = value.as_object().filter(|_| is_one) else {
      return Ok(None);
    };
    Ok(Some(Self {
      source: object.get("source")?,
      flags: object.get("flags")?,
    }))
  }
}

impl<'js> FromJs<'js> for RegExp {
  fn from_js(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Self> {
    Self::of(&value)?.ok_or_else(|| crate::value::type_error(ctx, "expected a RegExp"))
  }
}

/// `string | RegExp`, as something to compare with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
  Text(String),
  RegExp(RegExp),
}

impl Pattern {
  /// `None` for anything else.
  ///
  /// # Errors
  ///
  /// As [`RegExp::of`].
  pub fn of(value: &Value<'_>) -> Result<Option<Self>> {
    match value.as_string() {
      Some(text) => text.to_string().map(|text| Some(Self::Text(text))),
      None => Ok(RegExp::of(value)?.map(Self::RegExp)),
    }
  }
}

impl<'js> FromJs<'js> for Pattern {
  fn from_js(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Self> {
    Self::of(&value)?.ok_or_else(|| crate::value::type_error(ctx, "expected a string or a RegExp"))
  }
}
