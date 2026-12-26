use alloc::boxed::Box;
use alloc::string::{String, ToString as _};
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::{error, fmt};

use rquickjs::{Ctx, Error as JSError, Exception, Value};
use serde::de::{Expected, Unexpected};
use serde::{de, ser};

/// This type represents all possible errors that can occur when serializing or
/// deserializing JS values.
///
/// One that came of a value within another says where that is: `proxy.server: expected
/// string, got number`, or `options[1]: expected object, got null`.
pub struct Error(Box<Failure>);

struct Failure {
  what: ErrorImpl,
  /// Where, the innermost first, as it is found out on the way back.
  path: Vec<Step>,
}

/// One step of the way to a value.
pub(crate) enum Step {
  Key(String),
  Index(usize),
}

impl Error {
  pub(crate) fn new(msg: impl Into<ErrorImpl>) -> Self {
    let (what, path) = (msg.into(), Vec::new());
    Error(Box::new(Failure { what, path }))
  }

  #[cold]
  pub(crate) fn within(mut self, step: Step) -> Self {
    self.0.path.push(step);
    self
  }

  /// Where the value is that did not fit: `proxy.server`. Empty for the one that was
  /// converted itself.
  #[must_use]
  pub fn path(&self) -> String {
    let mut path = String::new();
    for step in self.0.path.iter().rev() {
      match step {
        Step::Key(key) => {
          if !path.is_empty() {
            path.push('.');
          }
          path.push_str(key);
        },
        Step::Index(index) => {
          let _ = write!(path, "[{index}]");
        },
      }
    }
    path
  }

  #[must_use]
  pub fn catch<'js>(self, ctx: &Ctx<'js>) -> CaughtError<'js> {
    let path = self.path();
    match self.0.what {
      ErrorImpl::Message(message) if !path.is_empty() => CaughtError::Message(alloc::format!("{path}: {message}")),
      what => what.catch(ctx),
    }
  }
}

/// Alias for a `Result` with the error type `ferrijs_serde::Error`.
pub type Result<T> = core::result::Result<T, Error>;

impl fmt::Debug for Error {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "Error({self})")
  }
}

impl error::Error for Error {}

impl fmt::Display for Error {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let path = self.path();
    if !path.is_empty() {
      write!(f, "{path}: ")?;
    }
    fmt::Display::fmt(&self.0.what, f)
  }
}

impl de::Error for Error {
  fn custom<T: fmt::Display>(msg: T) -> Self {
    Error::new(ErrorImpl::Message(msg.to_string()))
  }

  fn invalid_type(given: Unexpected<'_>, expected: &dyn Expected) -> Self {
    let expected = expected.to_string();
    let expected = shown(&expected);
    let kind = match given {
      Unexpected::Float(number) if expected == "integer" => {
        return Self::custom(format_args!("expected integer, got float {number}"));
      },
      Unexpected::Bool(_) => "boolean",
      Unexpected::Unsigned(_) | Unexpected::Signed(_) | Unexpected::Float(_) => "number",
      Unexpected::Str(_) | Unexpected::Char(_) => "string",
      // `typeof null` tells nothing to whoever was asked for an object.
      Unexpected::Unit | Unexpected::Option if expected == "object" => "null",
      _ => "object",
    };
    Self::custom(format_args!("expected {expected}, got {kind}"))
  }

  fn invalid_value(given: Unexpected<'_>, expected: &dyn Expected) -> Self {
    // By its own name, which says what the bounds are: `u8`.
    match given {
      Unexpected::Unsigned(number) => Self::custom(format_args!("expected {expected}, got {number}")),
      Unexpected::Signed(number) => Self::custom(format_args!("expected {expected}, got {number}")),
      Unexpected::Float(number) => Self::custom(format_args!("expected {expected}, got {number}")),
      Unexpected::Str(text) => Self::custom(format_args!("expected {expected}, got {text:?}")),
      other => Self::custom(format_args!("expected {expected}, got {other}")),
    }
  }

  fn unknown_variant(_given: &str, expected: &'static [&'static str]) -> Self {
    one_of(expected)
  }

  fn missing_field(field: &'static str) -> Self {
    Self::custom("expected a value, got undefined").within(Step::Key(field.to_string()))
  }
}

/// `expected one of (load|commit)`
#[cold]
pub(crate) fn one_of(expected: &[&str]) -> Error {
  de::Error::custom(format_args!("expected one of ({})", expected.join("|")))
}

/// What a script knows by the name that serde and the types it reads have for it.
fn shown(expected: &str) -> &str {
  match expected {
    "a string" | "a borrowed string" => "string",
    "a boolean" => "boolean",
    "a character" => "a single character",
    "a map" => "object",
    "a sequence" => "array",
    "f32" | "f64" => "float",
    "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128" | "usize" => "integer",
    other if other.starts_with("struct ") => "object",
    other => other,
  }
}

impl ser::Error for Error {
  fn custom<T: fmt::Display>(msg: T) -> Self {
    Error::new(ErrorImpl::Message(msg.to_string()))
  }
}

/// The internal representation of an error.
///
/// This enum represents various errors that can occur during JS value serialization or deserialization,
/// including UTF-8 conversion errors, and errors originating from the `rquickjs` library.
#[derive(Debug)]
pub enum ErrorImpl {
  /// A generic error message
  Message(String),
  /// An error originating from the `rquickjs` library.
  Rquickjs(JSError),
}

impl ErrorImpl {
  #[must_use]
  pub fn catch<'js>(self, ctx: &Ctx<'js>) -> CaughtError<'js> {
    match self {
      ErrorImpl::Message(msg) => CaughtError::Message(msg),
      ErrorImpl::Rquickjs(JSError::Exception) => {
        let value = ctx.catch();
        if let Some(ex) = value.as_object().and_then(|x| Exception::from_object(x.clone())) {
          CaughtError::Exception(ex)
        } else {
          CaughtError::Value(value)
        }
      },
      ErrorImpl::Rquickjs(e) => CaughtError::Error(e),
    }
  }
}

impl fmt::Display for ErrorImpl {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      ErrorImpl::Message(msg) => write!(f, "{msg}"),
      // JSError prefix is used by Javy because the serde_transcode.
      // Keep it as-is for compatibility.
      ErrorImpl::Rquickjs(e) => write!(f, "JSError: {e}"),
    }
  }
}

impl From<&str> for ErrorImpl {
  fn from(value: &str) -> Self {
    ErrorImpl::Message(value.to_string())
  }
}

impl From<JSError> for ErrorImpl {
  fn from(value: JSError) -> Self {
    ErrorImpl::Rquickjs(value)
  }
}

/// An error type containing possible thrown exception values.
#[derive(Debug)]
pub enum CaughtError<'js> {
  /// Error was an exception and an instance of Error
  Exception(Exception<'js>),
  /// Error was an exception but not an instance of Error.
  Value(Value<'js>),
  /// Error wasn't an exception
  Error(JSError),
  /// A generic error message
  Message(String),
}

impl fmt::Display for CaughtError<'_> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      CaughtError::Error(e) => e.fmt(f),
      CaughtError::Exception(e) => e.fmt(f),
      CaughtError::Value(e) => {
        writeln!(f, "Exception generated by quickjs: {e:?}")
      },
      CaughtError::Message(msg) => write!(f, "{msg}"),
    }
  }
}

impl error::Error for CaughtError<'_> {}
