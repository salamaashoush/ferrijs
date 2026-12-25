//! New keys, after Node 27's `lib/internal/crypto/keygen.js`.

use rquickjs::{Ctx, Object, Result, Value};

use super::fault::{Fault, Outcome, Thrown as _};
use super::given::{member, object_of};
use super::job;
use super::keys::{self, Material};
use super::objects::{check_forms, given_as, wrap};
use crate::crypto::CRYPTO_PROVIDER;
use crate::crypto::provider::CryptoProvider as _;
use crate::crypto::subtle::EllipticCurve;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, caught, native, native_raw};
use crate::utils::raw::Ref;

#[derive(Clone, Copy)]
enum Pair {
  Rsa(u32),
  Ec(EllipticCurve),
  Ed25519,
}

fn unavailable(ctx: &Ctx<'_>, message: &str) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
fn whole<'js>(ctx: &Ctx<'js>, options: &Value<'js>, name: &str) -> Result<u32> {
  let value = member(options, name)?;
  check::between(ctx, &value, &format!("options.{name}"), 0.0, f64::from(u32::MAX)).map(|value| value as u32)
}

impl Pair {
  fn asked<'js>(ctx: &Ctx<'js>, kind: &Value<'js>, options: &Value<'js>) -> Result<Self> {
    check::string(ctx, kind, "type")?;
    if !options.is_undefined() {
      check::object(ctx, options, "options")?;
    }
    let name = text_of(kind)?;
    check_forms(ctx, options, &name)?;
    match name.as_str() {
      "rsa" => {
        check::object(ctx, options, "options")?;
        let bits = whole(ctx, options, "modulusLength")?;
        let exponent = member(options, "publicExponent")?;
        if !(exponent.is_undefined() || exponent.is_null()) && whole(ctx, options, "publicExponent")? != 0x10001 {
          let message = "RSA keys can be generated with exponent 65537 only";
          return Err(unavailable(ctx, message));
        }
        Ok(Self::Rsa(bits))
      },
      "ec" => {
        check::object(ctx, options, "options")?;
        let curve = member(options, "namedCurve")?;
        check::string(ctx, &curve, "options.namedCurve")?;
        let encoding = member(options, "paramEncoding")?;
        let named =
          encoding.is_undefined() || encoding.is_null() || (encoding.is_string() && text_of(&encoding)? == "named");
        if !named && encoding.is_string() && text_of(&encoding)? == "explicit" {
          return Err(unavailable(ctx, "EC keys can be generated on named curves only"));
        }
        if !named {
          let name = "options.paramEncoding";
          return Err(check::invalid_value(ctx, "TypeError", name, &encoding, "is invalid"));
        }
        keys::curve_from_name(&text_of(&curve)?).map(Self::Ec).ok_or_else(|| {
          let message = "Invalid EC curve name";
          coded(ctx, "TypeError", "ERR_CRYPTO_INVALID_CURVE", message)
        })
      },
      "ed25519" => Ok(Self::Ed25519),
      "rsa-pss" | "dsa" | "ed448" | "x25519" | "x448" | "dh" => {
        Err(unavailable(ctx, &format!("Generating {name} keys is not supported")))
      },
      _ => {
        let reason = "must be a supported key type";
        Err(check::invalid_value(ctx, "TypeError", "type", kind, reason))
      },
    }
  }

  fn make(self) -> Outcome<(Material, Material)> {
    let failed = |error: crate::crypto::provider::CryptoError| {
      Fault::coded("Error", "ERR_CRYPTO_OPERATION_FAILED", error.to_string())
    };
    let private = match self {
      Self::Rsa(bits) => {
        let made = CRYPTO_PROVIDER.generate_rsa_key(bits, &[1, 0, 1]).map_err(|_| {
          let message = "RSA keys can be generated at 2048, 3072, 4096 or 8192 bits with exponent 65537 only";
          Fault::coded("Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message)
        })?;
        keys::from_der(&made.0, "pkcs1", true)?
      },
      Self::Ec(curve) => {
        let made = CRYPTO_PROVIDER.generate_ec_key(curve).map_err(failed)?;
        keys::from_der(&made.0, "pkcs8", true)?
      },
      Self::Ed25519 => {
        let made = CRYPTO_PROVIDER.generate_ed25519_key().map_err(failed)?;
        keys::from_der(&made.0, "pkcs8", true)?
      },
    };
    Ok((private.public(), private))
  }
}

fn written<'js>(
  ctx: &Ctx<'js>,
  options: &Value<'js>,
  (public, private): (Material, Material),
) -> Result<Vec<Value<'js>>> {
  Ok(vec![
    given_as(ctx, public, options, "publicKeyEncoding")?,
    given_as(ctx, private, options, "privateKeyEncoding")?,
  ])
}

pub(super) const PAIR_SYNC: Native = |call| {
  let ctx = call.ctx();
  let options = call.arg(1);
  let pair = Pair::asked(ctx, &call.arg(0), &options)?;
  let made = pair.make().or_throw(ctx)?;
  let made = written(ctx, &options, made)?;
  let answer = Object::new(ctx.clone())?;
  for (name, key) in ["publicKey", "privateKey"].into_iter().zip(made) {
    answer.set(name, key)?;
  }
  call.answer(answer)
};

fn with_callback<'js>(call: &Call<'_, 'js>) -> Result<(Value<'js>, Value<'js>)> {
  let (options, callback) = if call.arg_ref(1).is_function() {
    (Value::new_undefined(call.ctx().clone()), call.arg(1))
  } else {
    (call.arg(1), call.arg(2))
  };
  check::function(call.ctx(), &callback, "callback")?;
  Ok((options, callback))
}

pub(super) const PAIR: Native = |call| {
  let ctx = call.ctx();
  let (options, callback) = with_callback(&call)?;
  let pair = Pair::asked(ctx, &call.arg(0), &options)?;
  job(
    ctx,
    &callback,
    move || pair.make(),
    move |ctx, made| written(ctx, &options, made),
  )
};

/// How many bytes a secret of `type` is to have.
fn secret_length<'js>(ctx: &Ctx<'js>, kind: &Value<'js>, options: &Value<'js>) -> Result<usize> {
  check::string(ctx, kind, "type")?;
  check::object(ctx, options, "options")?;
  let length = member(options, "length")?;
  let bits = match text_of(kind)?.as_str() {
    "hmac" => check::between(ctx, &length, "options.length", 8.0, 2_147_483_647.0)?,
    "aes" => match length.as_number() {
      Some(bits) if [128.0, 192.0, 256.0].contains(&bits) => bits,
      _ => {
        let reason = "must be one of: 128, 192, 256";
        return Err(check::invalid_value(
          ctx,
          "TypeError",
          "options.length",
          &length,
          reason,
        ));
      },
    },
    _ => {
      let reason = "must be a supported key type";
      return Err(check::invalid_value(ctx, "TypeError", "type", kind, reason));
    },
  };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
  Ok(bits as usize / 8)
}

fn new_secret(ctx: &Ctx<'_>, length: usize) -> Result<Material> {
  let mut bytes = crate::utils::alloc::zeroed(ctx, "options.length", length)?;
  crate::crypto::random::fill(&mut bytes);
  Ok(Material::Secret(bytes))
}

pub(super) const SECRET_SYNC: Native = |call| {
  let ctx = call.ctx();
  let length = secret_length(ctx, &call.arg(0), &call.arg(1))?;
  wrap(ctx, new_secret(ctx, length)?)
};

pub(super) const SECRET: Native = |call| {
  let ctx = call.ctx();
  let (options, callback) = with_callback(&call)?;
  let secret = new_secret(ctx, secret_length(ctx, &call.arg(0), &options)?)?;
  job(
    ctx,
    &callback,
    move || Ok(secret),
    |ctx, secret| Ok(vec![wrap(ctx, secret)?]),
  )
};

/// The callback of a promise for both keys. Held: what keeps it, and breaks it.
const SETTLED: Native = |call| {
  let undefined = call.engine().undefined();
  let failed = !call.arg_ref(0).is_nullish();
  let answer = if failed {
    call.arg(0)
  } else {
    let keys = [("publicKey", call.arg(1)), ("privateKey", call.arg(2))];
    object_of(call.ctx(), &keys)?.into_value()
  };
  let settle = call.held_ref(usize::from(failed));
  settle.call(undefined.by_ref(), &[Ref::of(&answer)])?;
  call.undefined()
};

/// `util.promisify(generateKeyPair)`, whose promise is for both keys by name.
const PROMISED: Native = |call| {
  let engine = call.engine();
  let (promise, keep, fail) = engine.promise()?;
  let callback = native_raw(engine, c"", 3, &[keep.by_ref(), fail.by_ref()], SETTLED)?;
  let mut args = call.refs(0);
  args.push(callback.by_ref());
  if let Err(error) = call.held_ref(0).call(call.this_ref(), &args) {
    let error = caught(call.ctx(), error)?;
    fail.by_ref().call(engine.undefined().by_ref(), &[Ref::of(&error)])?;
  }
  Ok(call.give(promise))
};

pub(super) fn promised<'js>(ctx: &Ctx<'js>, module: &Object<'js>) -> Result<()> {
  let pair: Object<'js> = module.get("generateKeyPair")?;
  let custom = rquickjs::Symbol::new_global(ctx.clone(), "nodejs.util.promisify.custom")?;
  let promised = native(ctx, "generateKeyPair", 2, &[pair.clone().into_value()], PROMISED)?;
  pair.prop(custom, rquickjs::object::Property::from(promised).configurable())
}
