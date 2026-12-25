//! Secrets that two agree on: `ECDH`, `diffieHellman`, and `encapsulate` with
//! `decapsulate`, after Node 27's `lib/internal/crypto/{diffiehellman,kem}.js`.

use std::sync::Arc;

use rquickjs::class::Trace;
use rquickjs::{Class, Ctx, JsLifetime, Object, Result, Value};

use super::fault::{EVP, Fault, Outcome};
use super::given::{self, bytes_as, encoded, object_of, output_encoding};
use super::keys::Key;
use super::objects::{For, prepare};
use super::{crypto, job, new_target};
use crate::crypto::pair::{Algorithm, Curve, Pair, Refused};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, class, methods};

/// What an `ECDH` is, below its prototype.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
pub struct Agreeing {
  #[qjs(skip_trace)]
  curve: Curve,
  #[qjs(skip_trace)]
  own: Option<Pair>,
}

fn of_this<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, Agreeing>> {
  Class::from_value(&call.this()).map_err(|_| rquickjs::Exception::throw_type(call.ctx(), "Illegal invocation"))
}

/// A curve by the name OpenSSL has for it, which is the only one that goes here.
fn curve_of<'js>(ctx: &Ctx<'js>, name: &Value<'js>) -> Result<Curve> {
  check::string(ctx, name, "curve")?;
  let name = text_of(name)?;
  let same = |curve: &Curve| curve.openssl_name() == name;
  Curve::ALL.into_iter().find(same).ok_or_else(|| {
    let message = "Invalid EC curve name";
    coded(ctx, "TypeError", "ERR_CRYPTO_INVALID_CURVE", message)
  })
}

fn new_agreeing<'js>(call: &Call<'_, 'js>, prototype: Object<'js>) -> Result<Value<'js>> {
  let curve = curve_of(call.ctx(), &call.arg(0))?;
  Ok(Class::instance_proto(Agreeing { curve, own: None }, prototype)?.into_value())
}

const ECDH: Native = |call| {
  let prototype = new_target(&call, &crypto(call.ctx())?.ecdh)?;
  new_agreeing(&call, prototype)
};

pub(super) const CREATE_ECDH: Native = |call| new_agreeing(&call, crypto(call.ctx())?.ecdh.clone());

fn failed(ctx: &Ctx<'_>, message: &str) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_CRYPTO_OPERATION_FAILED", message)
}

/// How a point is to be written: 4 with both coordinates, 2 with one, 6 with both
/// and what the other form has besides.
fn form_of<'js>(ctx: &Ctx<'js>, form: &Value<'js>) -> Result<u8> {
  if !check::truthy(form)? {
    return Ok(4);
  }
  let name = text_of(form)?;
  match name.as_str() {
    "uncompressed" => Ok(4),
    "compressed" => Ok(2),
    "hybrid" => Ok(6),
    _ => {
      let message = format!("Invalid ECDH format: {name}");
      Err(coded(ctx, "TypeError", "ERR_CRYPTO_ECDH_INVALID_FORMAT", &message))
    },
  }
}

fn written(point: &[u8], form: u8) -> Vec<u8> {
  let mut out = point.to_vec();
  if form != 4 {
    out[0] = form | (point[point.len() - 1] & 1);
  }
  if form == 2 {
    out.truncate(1 + point.len() / 2);
  }
  out
}

fn public_key<'js>(call: &Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let form = form_of(ctx, &call.arg(1))?;
  let point = match &of_this(call)?.borrow().own {
    Some(own) => written(&own.public, form),
    None => return Err(failed(ctx, "Failed to get ECDH public key")),
  };
  encoded(ctx, point, output_encoding(ctx, &call.arg(0))?.as_ref())
}

const GENERATE_KEYS: Native = |call| {
  let agreeing = of_this(&call)?;
  let curve = agreeing.borrow().curve;
  let made = Pair::generate(Algorithm::Ec(curve)).map_err(|_| failed(call.ctx(), "Failed to generate key"))?;
  agreeing.borrow_mut().own = Some(made);
  public_key(&call)
};

const GET_PUBLIC_KEY: Native = |call| public_key(&call);

const GET_PRIVATE_KEY: Native = |call| {
  let ctx = call.ctx();
  let agreeing = of_this(&call)?;
  let own = agreeing.borrow().own.as_ref().and_then(|own| own.private.clone());
  let own = own.ok_or_else(|| failed(ctx, "Failed to get ECDH private key"))?;
  // A number, so without zeros before it.
  let start = own.iter().position(|byte| *byte != 0).unwrap_or(0);
  encoded(ctx, own[start..].to_vec(), output_encoding(ctx, &call.arg(0))?.as_ref())
};

const SET_PRIVATE_KEY: Native = |call| {
  let ctx = call.ctx();
  let agreeing = of_this(&call)?;
  let given = bytes_as(ctx, &call.arg(0), &call.arg(1), "key", given::BYTES)?;
  let curve = agreeing.borrow().curve;
  let start = given.iter().position(|byte| *byte != 0).unwrap_or(given.len());
  let number = &given[start..];
  let made = curve.width().checked_sub(number.len()).and_then(|zeros| {
    let whole = [&vec![0; zeros], number].concat();
    Pair::from_private(Algorithm::Ec(curve), &whole).ok()
  });
  let Some(made) = made else {
    let message = "Private key is not valid for specified curve.";
    return Err(coded(ctx, "RangeError", "ERR_CRYPTO_INVALID_KEYTYPE", message));
  };
  agreeing.borrow_mut().own = Some(made);
  Ok(call.this())
};

const SET_PUBLIC_KEY: Native = |call| {
  let ctx = call.ctx();
  crate::node::util::warn_once(ctx, "DEP0031", "ecdh.setPublicKey() is deprecated.")?;
  let agreeing = of_this(&call)?;
  let given = bytes_as(ctx, &call.arg(0), &call.arg(1), "key", given::BYTES)?;
  let curve = agreeing.borrow().curve;
  let mut other =
    Pair::from_public(Algorithm::Ec(curve), &given).map_err(|_| failed(ctx, "Failed to convert Buffer to EC_POINT"))?;
  other.private = agreeing.borrow_mut().own.take().and_then(|own| own.private);
  agreeing.borrow_mut().own = Some(other);
  Ok(call.this())
};

const COMPUTE_SECRET: Native = |call| {
  let ctx = call.ctx();
  let agreeing = of_this(&call)?;
  let other = bytes_as(ctx, &call.arg(0), &call.arg(1), "otherPublicKey", given::BYTES)?;
  let agreeing = agreeing.borrow();
  let other = Pair::from_public(Algorithm::Ec(agreeing.curve), &other).map_err(|_| {
    let message = "Public key is not valid for specified curve";
    coded(ctx, "Error", "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY", message)
  })?;
  let own = agreeing.own.as_ref().filter(|own| own.is_private());
  let secret = own.and_then(|own| own.agree(&other).ok());
  let secret = secret.ok_or_else(|| failed(ctx, "Failed to compute ECDH key"))?;
  encoded(ctx, secret, output_encoding(ctx, &call.arg(2))?.as_ref())
};

const CONVERT_KEY: Native = |call| {
  let ctx = call.ctx();
  check::string(ctx, &call.arg(1), "curve")?;
  let key = bytes_as(ctx, &call.arg(0), &call.arg(2), "key", given::BYTES)?;
  let form = form_of(ctx, &call.arg(4))?;
  if key.is_empty() {
    return encoded(ctx, key, output_encoding(ctx, &call.arg(3))?.as_ref());
  }
  let curve = curve_of(ctx, &call.arg(1))?;
  let pair =
    Pair::from_public(Algorithm::Ec(curve), &key).map_err(|_| failed(ctx, "Failed to convert Buffer to EC_POINT"))?;
  let point = written(&pair.public, form);
  encoded(ctx, point, output_encoding(ctx, &call.arg(3))?.as_ref())
};

fn pair_of(key: Key) -> Outcome<Arc<Pair>> {
  match key {
    Key::Pair(pair) => Ok(pair),
    Key::Secret(_) => Err(Fault::unsupported_operation()),
  }
}

/// A callback that may be left out, but may not be anything else.
fn optional<'js>(call: &Call<'_, 'js>, at: usize) -> Result<Value<'js>> {
  let callback = call.arg(at);
  if !callback.is_undefined() {
    check::function(call.ctx(), &callback, "callback")?;
  }
  Ok(callback)
}

fn agreed(own: &Pair, other: &Pair) -> Outcome<Vec<u8>> {
  match (own.algorithm, other.algorithm) {
    (Algorithm::Ec(own), Algorithm::Ec(other)) if own != other => {
      return Err(Fault::openssl(EVP, 153, "different parameters"));
    },
    (own, other) if std::mem::discriminant(&own) != std::mem::discriminant(&other) => {
      return Err(Fault::openssl(EVP, 0x000C_0103, "internal error"));
    },
    _ => {},
  }
  own.agree(other).map_err(|refused| match refused {
    Refused::Malformed => Fault::openssl(super::fault::PROVIDER, 0xe1, "failed during derivation"),
    _ => Fault::openssl(EVP, 150, "operation not supported for this keytype"),
  })
}

pub(super) const DIFFIE_HELLMAN: Native = |call| {
  let ctx = call.ctx();
  let options = check::object(ctx, &call.arg(0), "options")?;
  let callback = optional(&call, 1)?;
  let (private, public): (Value<'_>, Value<'_>) = (options.get("privateKey")?, options.get("publicKey")?);
  let public = prepare(ctx, &public, For::UsePublic, "options.publicKey")?;
  let private = prepare(ctx, &private, For::UsePrivate, "options.privateKey")?;
  let run = move || agreed(&*pair_of(private)?, &*pair_of(public)?);
  job(ctx, &callback, run, |ctx, secret| Ok(vec![encoded(ctx, secret, None)?]))
};

pub(super) const ENCAPSULATE: Native = |call| {
  let ctx = call.ctx();
  let callback = optional(&call, 1)?;
  let key = prepare(ctx, &call.arg(0), For::UsePublic, "key")?;
  let run = move || {
    let pair = pair_of(key)?;
    let Algorithm::Kem(kem) = pair.algorithm else {
      return Err(Fault::unsupported_operation());
    };
    kem.encapsulate(&pair.public).map_err(Fault::using)
  };
  job(ctx, &callback, run, |ctx, (sent, secret)| {
    let both = [
      ("sharedKey", encoded(ctx, secret, None)?),
      ("ciphertext", encoded(ctx, sent, None)?),
    ];
    Ok(vec![object_of(ctx, &both)?.into_value()])
  })
};

pub(super) const DECAPSULATE: Native = |call| {
  let ctx = call.ctx();
  let callback = optional(&call, 2)?;
  let key = prepare(ctx, &call.arg(0), For::UsePrivate, "key")?;
  let sent = given::bytes(ctx, &call.arg(1), "ciphertext")?;
  let run = move || {
    let pair = pair_of(key)?;
    let (Algorithm::Kem(kem), Some(seed)) = (pair.algorithm, &pair.private) else {
      return Err(Fault::unsupported_operation());
    };
    kem.decapsulate(seed, &sent).map_err(Fault::using)
  };
  job(ctx, &callback, run, |ctx, secret| Ok(vec![encoded(ctx, secret, None)?]))
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, module: &Object<'js>, ecdh: &Object<'js>) -> Result<()> {
  let made = class(ctx, "ECDH", 1, ecdh, &[], ECDH)?;
  if let Some(made) = made.as_object() {
    methods(made, true, &[("convertKey", 5, CONVERT_KEY)])?;
  }
  module.set("ECDH", made)?;
  methods(
    ecdh,
    true,
    &[
      ("computeSecret", 3, COMPUTE_SECRET),
      ("setPrivateKey", 2, SET_PRIVATE_KEY),
      ("setPublicKey", 2, SET_PUBLIC_KEY),
      ("getPrivateKey", 1, GET_PRIVATE_KEY),
      ("generateKeys", 2, GENERATE_KEYS),
      ("getPublicKey", 2, GET_PUBLIC_KEY),
    ],
  )
}
