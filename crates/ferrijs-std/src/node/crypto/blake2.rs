//! `createHash('blake2b512')` and `createHash('blake2s256')`, the two
//! BLAKE2 digests Node serves through OpenSSL. The provider behind `Hash` takes
//! its algorithms from the `WebCrypto` provider, which has no BLAKE2, so
//! these are answered here and every other name goes on to it.
//!
//! Node accepts `outputLength` for them only at the digest's own length:
//! OpenSSL treats them as fixed-length digests, not XOFs, and refuses any
//! other length with `ERR_OSSL_EVP_NOT_XOF_OR_INVALID_LENGTH`. So does
//! this, so a script that runs here runs under Node.

use blake2::{Blake2b512, Blake2s256, Digest};
use rquickjs::class::Trace;
use rquickjs::function::{Opt, This};
use rquickjs::{ArrayBuffer, Class, Ctx, IntoJs, JsLifetime, Result, Value};

use super::super::bytes::buffer_source_bytes;
use super::super::coded;
use super::super::path::received;
use crate::buffer::Buffer;
use crate::encoding::Encoder;

#[derive(Clone, Copy)]
enum Algorithm {
  Blake2b512,
  Blake2s256,
}

impl Algorithm {
  /// The algorithm `name` names, under the spellings Node's
  /// `getHashes()` lists, in any case.
  fn named(name: &str) -> Option<Self> {
    match name.to_ascii_lowercase().as_str() {
      "blake2b512" | "blake2b-512" => Some(Self::Blake2b512),
      "blake2s256" | "blake2s-256" => Some(Self::Blake2s256),
      _ => None,
    }
  }

  fn digest_len(self) -> u32 {
    match self {
      Self::Blake2b512 => 64,
      Self::Blake2s256 => 32,
    }
  }
}

enum State {
  B(Blake2b512),
  S(Blake2s256),
}

impl State {
  fn new(algorithm: Algorithm) -> Self {
    match algorithm {
      Algorithm::Blake2b512 => Self::B(Blake2b512::new()),
      Algorithm::Blake2s256 => Self::S(Blake2s256::new()),
    }
  }

  fn update(&mut self, data: &[u8]) {
    match self {
      Self::B(state) => state.update(data),
      Self::S(state) => state.update(data),
    }
  }

  fn finalize(self) -> Vec<u8> {
    match self {
      Self::B(state) => state.finalize().to_vec(),
      Self::S(state) => state.finalize().to_vec(),
    }
  }
}

#[derive(Trace, JsLifetime)]
#[rquickjs::class(rename = "Hash")]
pub struct Blake2Hash {
  /// `None` once `digest` has run.
  #[qjs(skip_trace)]
  state: Option<State>,
}

fn finalized(ctx: &Ctx<'_>) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_CRYPTO_HASH_FINALIZED", "Digest already called")
}

/// What `update` hashes: a string under `encoding` (UTF-8 when the
/// encoding is absent or one Node does not know, as Node falls back), or
/// the bytes of a `Buffer`, typed array or `DataView`. A bare
/// `ArrayBuffer` is refused, as Node refuses it.
fn input_bytes<'js>(ctx: &Ctx<'js>, data: &Value<'js>, encoding: Option<&str>) -> Result<Vec<u8>> {
  if let Some(text) = data.as_string() {
    let text = text.to_string()?;
    let encoder = encoding
      .and_then(|name| Encoder::from_str(name).ok())
      .unwrap_or(Encoder::Utf8);
    return encoder
      .decode_from_string(text)
      .map_err(|message| coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message));
  }
  if data.is_object()
    && ArrayBuffer::from_value(data.clone()).is_none()
    && let Ok(bytes) = buffer_source_bytes(ctx, data)
  {
    return Ok(bytes);
  }
  Err(coded(
    ctx,
    "TypeError",
    "ERR_INVALID_ARG_TYPE",
    &format!(
      "The \"data\" argument must be of type string or an instance of Buffer, TypedArray, or DataView. Received {}",
      received(ctx, data)
    ),
  ))
}

#[rquickjs::methods]
impl Blake2Hash {
  fn update<'js>(
    this: This<Class<'js, Self>>,
    ctx: Ctx<'js>,
    data: Opt<Value<'js>>,
    encoding: Opt<Value<'js>>,
  ) -> Result<Class<'js, Self>> {
    let data = data.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
    let encoding = encoding
      .0
      .and_then(|value| value.as_string().and_then(|s| s.to_string().ok()));
    let bytes = input_bytes(&ctx, &data, encoding.as_deref())?;
    this
      .0
      .borrow_mut()
      .state
      .as_mut()
      .ok_or_else(|| finalized(&ctx))?
      .update(&bytes);
    Ok(this.0)
  }

  fn digest<'js>(&mut self, ctx: Ctx<'js>, encoding: Opt<Value<'js>>) -> Result<Value<'js>> {
    let bytes = self.state.take().ok_or_else(|| finalized(&ctx))?.finalize();
    let encoder = encoding
      .0
      .and_then(|value| value.as_string().and_then(|s| s.to_string().ok()))
      .filter(|name| !name.eq_ignore_ascii_case("buffer"))
      .and_then(|name| Encoder::from_str(&name).ok());
    match encoder {
      Some(encoder) => encoder
        .encode_to_string(&bytes, true)
        .map_err(|message| coded(&ctx, "Error", "ERR_INVALID_ARG_VALUE", &message))?
        .into_js(&ctx),
      // No encoding, `'buffer'`, or one Node does not know: a `Buffer`.
      None => Buffer(bytes).into_js(&ctx),
    }
  }
}

/// The hash `createHash(name, options)` makes when `name` is a BLAKE2
/// digest, or `None` for the general `createHash` to answer.
pub(super) fn create<'js>(
  ctx: &Ctx<'js>,
  name: &Value<'js>,
  options: Option<&Value<'js>>,
) -> Result<Option<Class<'js, Blake2Hash>>> {
  let Some(algorithm) = name
    .as_string()
    .and_then(|s| s.to_string().ok())
    .and_then(|name| Algorithm::named(&name))
  else {
    return Ok(None);
  };
  if let Some(options) = options.and_then(Value::as_object) {
    let length: Value<'js> = options.get("outputLength")?;
    if !length.is_undefined() && output_length(ctx, &length)? != algorithm.digest_len() {
      return Err(coded(
        ctx,
        "Error",
        "ERR_OSSL_EVP_NOT_XOF_OR_INVALID_LENGTH",
        "error:030000B2:digital envelope routines::not XOF or invalid length",
      ));
    }
  }
  Class::instance(
    ctx.clone(),
    Blake2Hash {
      state: Some(State::new(algorithm)),
    },
  )
  .map(Some)
}

/// `options.outputLength`, validated as Node's `validateUint32` does.
fn output_length<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<u32> {
  let Some(number) = value.as_number() else {
    return Err(coded(
      ctx,
      "TypeError",
      "ERR_INVALID_ARG_TYPE",
      &format!(
        "The \"options.outputLength\" property must be of type number. Received {}",
        received(ctx, value)
      ),
    ));
  };
  let shown = || {
    value
      .get::<rquickjs::convert::Coerced<String>>()
      .map_or_else(|_| number.to_string(), |text| text.0)
  };
  if !number.is_finite() || number.fract() != 0.0 {
    return Err(coded(
      ctx,
      "RangeError",
      "ERR_OUT_OF_RANGE",
      &format!(
        "The value of \"options.outputLength\" is out of range. It must be an integer. Received {}",
        shown()
      ),
    ));
  }
  if !(0.0..=f64::from(u32::MAX)).contains(&number) {
    return Err(coded(
      ctx,
      "RangeError",
      "ERR_OUT_OF_RANGE",
      &format!(
        "The value of \"options.outputLength\" is out of range. It must be >= 0 && <= 4294967295. Received {}",
        shown()
      ),
    ));
  }
  Ok(number as u32)
}
