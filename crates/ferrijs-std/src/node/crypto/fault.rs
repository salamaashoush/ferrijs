//! Failures as Node reports them. Its messages and codes are OpenSSL's, which
//! scripts test for, so they are spelled the same whoever found the fault.

use rquickjs::{Array, Ctx, Object, Value};

use crate::crypto::pair::Refused;

/// Why an operation failed, thrown as Node throws it.
#[derive(Debug)]
pub(super) struct Fault {
  class: &'static str,
  code: Option<String>,
  message: String,
  /// The library and the reason, where OpenSSL was the one to say so.
  said: Option<(String, String)>,
  stack: bool,
}

pub(super) type Outcome<T> = Result<T, Fault>;

/// OpenSSL's libraries: number, name, and what stands for it in a code.
pub(super) type Library = (u32, &'static str, &'static str);

pub(super) const PROVIDER: Library = (0x39, "Provider routines", "");
const DECODER: Library = (0x3c, "DECODER routines", "");
pub(super) const EVP: Library = (6, "digital envelope routines", "EVP_");
pub(super) const PEM: Library = (9, "PEM routines", "PEM_");
pub(super) const RSA: Library = (4, "rsa routines", "RSA_");

impl Fault {
  /// One of Node's own.
  pub fn coded(class: &'static str, code: &str, message: impl Into<String>) -> Self {
    Self {
      class,
      code: Some(code.to_owned()),
      message: message.into(),
      said: None,
      stack: false,
    }
  }

  /// One without a code.
  pub fn plain(message: impl Into<String>) -> Self {
    Self {
      class: "Error",
      code: None,
      message: message.into(),
      said: None,
      stack: false,
    }
  }

  /// What OpenSSL says, `reason` by its own number.
  pub fn openssl((number, name, short): Library, reason: u32, text: &str) -> Self {
    // Where a reason is every library's own, its number says so.
    let packed = (number << 23) | reason;
    let code: String = text
      .chars()
      .map(|letter| {
        if letter == ' ' {
          '_'
        } else {
          letter.to_ascii_uppercase()
        }
      })
      .collect();
    Self {
      class: "Error",
      code: Some(format!("ERR_OSSL_{short}{code}")),
      message: format!("error:{packed:08X}:{name}::{text}"),
      said: Some((name.to_owned(), text.to_owned())),
      stack: false,
    }
  }

  /// The same with `opensslErrorStack`, which has what led to it.
  fn stacked(mut self) -> Self {
    self.stack = true;
    self
  }

  /// Said of whatever could not be read as a key.
  pub fn undecodable() -> Self {
    Self::openssl(DECODER, 0x8010C, "unsupported").stacked()
  }

  pub fn not_xof() -> Self {
    Self::openssl(EVP, 178, "not XOF or invalid length")
  }

  pub fn digest_with_key() -> Self {
    Self::openssl(PROVIDER, 122, "invalid digest")
  }

  /// Of something that was to be a key.
  pub fn reading(refused: Refused) -> Self {
    match refused {
      Refused::Unsupported(message) => Self::coded("Error", "ERR_OSSL_UNSUPPORTED", message),
      _ => Self::undecodable(),
    }
  }

  /// Of something that was to be done with one.
  pub fn using(refused: Refused) -> Self {
    match refused {
      Refused::Unsupported(message) => Self::coded("Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message),
      Refused::NotFor => Self::unsupported_operation(),
      Refused::NoRoom => Self::openssl(RSA, 112, "digest too big for rsa key"),
      Refused::Malformed => Self::coded("Error", "ERR_CRYPTO_OPERATION_FAILED", "The operation failed"),
    }
  }

  /// Node's for a key that has no such operation.
  pub fn unsupported_operation() -> Self {
    Self::coded(
      "Error",
      "ERR_CRYPTO_UNSUPPORTED_OPERATION",
      "Unsupported crypto operation",
    )
  }

  pub fn error<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let Some((library, reason)) = self.said else {
      return crate::node::make_error(ctx, self.class, self.code.as_deref(), &self.message);
    };
    let class: rquickjs::function::Constructor<'js> = ctx.globals().get(self.class)?;
    let error: Object<'js> = class.construct((self.message.as_str(),))?;
    if self.stack {
      let stack = Array::new(ctx.clone())?;
      stack.set(0, self.message)?;
      error.set("opensslErrorStack", stack)?;
    }
    error.set("library", library)?;
    error.set("reason", reason)?;
    error.set("code", self.code)?;
    Ok(error.into_value())
  }

  pub fn throw(self, ctx: &Ctx<'_>) -> rquickjs::Error {
    match self.error(ctx) {
      Ok(error) => ctx.throw(error),
      Err(error) => error,
    }
  }
}

/// An outcome as a script sees it.
pub(super) trait Thrown<T> {
  fn or_throw(self, ctx: &Ctx<'_>) -> rquickjs::Result<T>;
}

impl<T> Thrown<T> for Outcome<T> {
  fn or_throw(self, ctx: &Ctx<'_>) -> rquickjs::Result<T> {
    self.map_err(|fault| fault.throw(ctx))
  }
}
