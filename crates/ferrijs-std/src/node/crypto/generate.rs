//! New keys, after Node 27's `lib/internal/crypto/keygen.js`.

use rquickjs::{Ctx, Object, Result, Value};

use super::fault::{Fault, Outcome, Thrown as _};
use super::given::{member, object_of};
use super::job;
use super::keys::Key;
use super::objects::{check_forms, given_as, named_curve, raw_algorithm, wrap};
use crate::crypto::pair::{Algorithm, Pair, Refused};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, caught, native, native_raw};
use crate::utils::raw::Ref;

/// A pair that was asked for.
#[derive(Clone, Copy)]
enum Wanted {
  /// How many bits, and the exponent.
  Rsa(u32, u32),
  Other(Algorithm),
}

fn unavailable(ctx: &Ctx<'_>, message: &str) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
fn whole<'js>(ctx: &Ctx<'js>, options: &Value<'js>, name: &str) -> Result<u32> {
  let value = member(options, name)?;
  check::between(ctx, &value, &format!("options.{name}"), 0.0, f64::from(u32::MAX)).map(|value| value as u32)
}

impl Wanted {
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
        let exponent = if exponent.is_undefined() || exponent.is_null() {
          0x10001
        } else {
          whole(ctx, options, "publicExponent")?
        };
        Ok(Self::Rsa(bits, exponent))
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
        Ok(Self::Other(Algorithm::Ec(named_curve(ctx, &curve)?)))
      },
      "rsa-pss" | "dsa" | "ed448" | "x448" | "dh" => {
        Err(unavailable(ctx, &format!("Generating {name} keys is not supported")))
      },
      _ => raw_algorithm(&name).map(Self::Other).ok_or_else(|| {
        let reason = "must be a supported key type";
        check::invalid_value(ctx, "TypeError", "type", kind, reason)
      }),
    }
  }

  fn make(self) -> Outcome<(Pair, Pair)> {
    let private = match self {
      Self::Rsa(bits, exponent) => Pair::generate_rsa(bits, u64::from(exponent)),
      Self::Other(algorithm) => Pair::generate(algorithm),
    };
    let private = private.map_err(|refused| match refused {
      Refused::NotFor => Fault::unsupported_operation(),
      refused => Fault::using(refused),
    })?;
    Ok((private.public_half(), private))
  }
}

fn written<'js>(ctx: &Ctx<'js>, options: &Value<'js>, (public, private): (Pair, Pair)) -> Result<Vec<Value<'js>>> {
  Ok(vec![
    given_as(ctx, public, options, "publicKeyEncoding")?,
    given_as(ctx, private, options, "privateKeyEncoding")?,
  ])
}

pub(super) const PAIR_SYNC: Native = |call| {
  let ctx = call.ctx();
  let options = call.arg(1);
  let pair = Wanted::asked(ctx, &call.arg(0), &options)?;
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
  let pair = Wanted::asked(ctx, &call.arg(0), &options)?;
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

fn new_secret(ctx: &Ctx<'_>, length: usize) -> Result<Key> {
  let mut bytes = crate::utils::alloc::zeroed(ctx, "options.length", length)?;
  crate::crypto::random::fill(&mut bytes);
  Ok(Key::Secret(bytes.into()))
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
