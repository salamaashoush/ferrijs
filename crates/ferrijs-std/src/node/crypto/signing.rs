//! `Sign`, `Verify`, `crypto.sign` and `crypto.verify`, after Node 27's
//! `lib/internal/crypto/sig.js`.

use std::sync::Arc;

use rquickjs::class::Trace;
use rquickjs::{Class, Ctx, JsLifetime, Object, Result, Value};

use super::fault::{Fault, Outcome, Thrown as _};
use super::given::{self, bytes, bytes_as, encoded, member, output_encoding, with_bytes};
use super::hash::{whole_text, with_options};
use super::keys::Key;
use super::objects::{For, prepare};
use super::{crypto, invalid_digest, job, new_target};
use crate::crypto::digest::{Digest, Kind, digest};
use crate::crypto::pair::{Algorithm, Pair, ecdsa_from_der, ecdsa_to_der};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, class, methods};

const RSA_PKCS1_PADDING: i32 = 1;
const RSA_PKCS1_PSS_PADDING: i32 = 6;
const SALT_OF_DIGEST: i32 = -1;
const LONGEST_SALT: i32 = -2;

struct Options {
  padding: Option<i32>,
  salt_length: Option<i32>,
  /// DER, as Node has it unless told otherwise, or the two numbers side by side.
  dsa_der: bool,
}

fn unavailable(message: &str) -> Fault {
  Fault::coded("Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message)
}

/// Whether a signature of RSA's is a PSS one.
///
/// AWS-LC's interface makes and checks only those whose salt is as long as the
/// digest. Node signs with the longest the key has room for where it is told
/// nothing, so that has to be asked for; what it would check with any salt is
/// checked here with that one.
fn is_pss(pair: &Pair, kind: Kind, options: &Options, signing: bool) -> Outcome<bool> {
  match options.padding.unwrap_or(RSA_PKCS1_PADDING) {
    RSA_PKCS1_PADDING => return Ok(false),
    RSA_PKCS1_PSS_PADDING => {},
    _ => return Err(unavailable("this RSA padding is not supported for signatures")),
  }
  let digest = kind.length().unwrap_or(0);
  let fits = match options.salt_length {
    Some(SALT_OF_DIGEST) => true,
    None | Some(LONGEST_SALT) => {
      let bits = pair.modulus_bits() as usize;
      !signing || bits.saturating_sub(1).div_ceil(8).saturating_sub(digest + 2) == digest
    },
    Some(length) => usize::try_from(length) == Ok(digest),
  };
  if fits {
    return Ok(true);
  }
  Err(unavailable(
    "RSA-PSS salt lengths other than the digest length are not supported",
  ))
}

fn sign_digest(pair: &Pair, kind: Kind, digest: &[u8], options: &Options) -> Outcome<Vec<u8>> {
  let is_rsa = pair.algorithm == Algorithm::Rsa;
  let pss = is_rsa && is_pss(pair, kind, options, true)?;
  let signature = pair.sign_digest(kind, digest, pss).map_err(Fault::using)?;
  Ok(if is_rsa || !options.dsa_der {
    signature
  } else {
    ecdsa_to_der(&signature)
  })
}

fn verify_digest(pair: &Pair, kind: Kind, digest: &[u8], signature: &[u8], options: &Options) -> Outcome<bool> {
  let pss = pair.algorithm == Algorithm::Rsa && is_pss(pair, kind, options, false)?;
  let read;
  let signature = match pair.algorithm {
    Algorithm::Ec(curve) if options.dsa_der => match ecdsa_from_der(signature, curve.width()) {
      Some(fixed) => {
        read = fixed;
        &read
      },
      None => return Ok(false),
    },
    _ => signature,
  };
  pair.verify_digest(kind, digest, signature, pss).map_err(Fault::using)
}

/// The pair to sign with, or to check by.
fn pair_for<'js>(ctx: &Ctx<'js>, key: &Value<'js>, what_for: For, name: &str) -> Result<Arc<Pair>> {
  match prepare(ctx, key, what_for, name)? {
    Key::Pair(pair) => Ok(pair),
    Key::Secret(_) => Err(Fault::unsupported_operation().throw(ctx)),
  }
}

/// What a `Sign` or a `Verify` has taken in.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct Signing {
  #[qjs(skip_trace)]
  kind: Kind,
  /// `None` once it has been used.
  #[qjs(skip_trace)]
  digest: Option<Digest>,
}

fn kind_named(ctx: &Ctx<'_>, name: &str, shown: Option<&str>) -> Result<Kind> {
  let kind = Kind::named(name)
    .filter(|kind| kind.length().is_some())
    .ok_or_else(|| invalid_digest(ctx, shown))?;
  // Refused now, before a script has everything to sign go through it.
  if !matches!(kind, Kind::Sha1 | Kind::Sha256 | Kind::Sha384 | Kind::Sha512) {
    return Err(unavailable("this digest is not supported for signatures").throw(ctx));
  }
  Ok(kind)
}

fn begin<'js>(call: &Call<'_, 'js>, prototype: Object<'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let algorithm = call.arg(0);
  check::string(ctx, &algorithm, "algorithm")?;
  let kind = kind_named(ctx, &text_of(&algorithm)?, None)?;
  let made = Signing {
    kind,
    digest: Digest::new(kind, None).ok(),
  };
  let made = Class::instance_proto(made, prototype)?;
  with_options(&made, &call.arg(1))?;
  Ok(made.into_value())
}

const SIGN: Native = |call| {
  let prototype = new_target(&call, &crypto(call.ctx())?.sign)?;
  begin(&call, prototype)
};

const VERIFY: Native = |call| {
  let prototype = new_target(&call, &crypto(call.ctx())?.verify)?;
  begin(&call, prototype)
};

pub(super) const CREATE_SIGN: Native = |call| begin(&call, crypto(call.ctx())?.sign.clone());
pub(super) const CREATE_VERIFY: Native = |call| begin(&call, crypto(call.ctx())?.verify.clone());

fn of_this<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, Signing>> {
  Class::from_value(&call.this()).map_err(|_| rquickjs::Exception::throw_type(call.ctx(), "Illegal invocation"))
}

fn used(ctx: &Ctx<'_>) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_CRYPTO_INVALID_STATE", "Not initialised")
}

fn take_in<'js>(ctx: &Ctx<'js>, signing: &Class<'js, Signing>, data: &Value<'js>, encoding: &Value<'js>) -> Result<()> {
  whole_text(ctx, data, encoding)?;
  let taken = with_bytes(ctx, data, encoding, "data", given::VIEW, |bytes| {
    signing
      .borrow_mut()
      .digest
      .as_mut()
      .map(|digest| digest.update(bytes))
      .is_some()
  })?;
  if taken { Ok(()) } else { Err(used(ctx)) }
}

const UPDATE: Native = |call| {
  take_in(call.ctx(), &of_this(&call)?, &call.arg(0), &call.arg(1))?;
  Ok(call.this())
};

const WRITE: Native = |call| {
  take_in(call.ctx(), &of_this(&call)?, &call.arg(0), &call.arg(1))?;
  let undefined = call.engine().undefined();
  call.arg_ref(2).call(undefined.by_ref(), &[])?;
  call.undefined()
};

/// The digest of all that came in, which is asked for once.
fn finished(ctx: &Ctx<'_>, signing: &Class<'_, Signing>) -> Result<(Kind, Vec<u8>)> {
  let mut signing = signing.borrow_mut();
  let digest = signing.digest.take().ok_or_else(|| used(ctx))?;
  let mut bytes = vec![0; digest.length()];
  digest.finish(&mut bytes);
  Ok((signing.kind, bytes))
}

/// How a signature is made, from what the key was passed with.
fn options<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<Options> {
  let whole = |name: &str| {
    let value = member(given, name)?;
    if value.is_undefined() {
      return Ok(None);
    }
    #[allow(clippy::cast_possible_truncation)] // A whole number that fits.
    match value.as_number() {
      Some(number) if number.fract() == 0.0 && number.abs() <= f64::from(i32::MAX) => Ok(Some(number as i32)),
      _ => {
        let name = format!("options.{name}");
        Err(check::invalid_value(ctx, "TypeError", &name, &value, "is invalid"))
      },
    }
  };
  let (padding, salt_length) = (whole("padding")?, whole("saltLength")?);
  let encoding = member(given, "dsaEncoding")?;
  let dsa_der = match &encoding {
    value if value.is_undefined() => true,
    value if value.is_string() && text_of(value)? == "der" => true,
    value if value.is_string() && text_of(value)? == "ieee-p1363" => false,
    value => {
      let name = "options.dsaEncoding";
      return Err(check::invalid_value(ctx, "TypeError", name, value, "is invalid"));
    },
  };
  Ok(Options {
    padding,
    salt_length,
    dsa_der,
  })
}

fn no_key(ctx: &Ctx<'_>) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_CRYPTO_SIGN_KEY_REQUIRED", "No key provided to sign")
}

const SIGN_IT: Native = |call| {
  let ctx = call.ctx();
  let given = call.arg(0);
  if !check::truthy(&given)? {
    return Err(no_key(ctx));
  }
  let key = pair_for(ctx, &given, For::UsePrivate, "privateKey")?;
  let options = options(ctx, &given)?;
  let (kind, digest) = finished(ctx, &of_this(&call)?)?;
  let signature = sign_digest(&key, kind, &digest, &options).or_throw(ctx)?;
  encoded(ctx, signature, output_encoding(ctx, &call.arg(1))?.as_ref())
};

const VERIFY_IT: Native = |call| {
  let ctx = call.ctx();
  let given = call.arg(0);
  let key = pair_for(ctx, &given, For::UsePublic, "key")?;
  let options = options(ctx, &given)?;
  let signature = bytes_as(ctx, &call.arg(1), &call.arg(2), "signature", given::BYTES)?;
  let (kind, digest) = finished(ctx, &of_this(&call)?)?;
  call.answer(verify_digest(&key, kind, &digest, &signature, &options).or_throw(ctx)?)
};

/// A signature to make or to check, on any thread.
struct Work {
  key: Arc<Pair>,
  kind: Option<Kind>,
  data: Vec<u8>,
  options: Options,
}

impl Work {
  /// What a pair of functions is passed before the key says more.
  fn read<'js>(call: &Call<'_, 'js>, callback: &Value<'js>, what_for: For) -> Result<Self> {
    let ctx = call.ctx();
    let (algorithm, given) = (call.arg(0), call.arg(2));
    let has_algorithm = !algorithm.is_undefined() && !algorithm.is_null();
    if has_algorithm {
      check::string(ctx, &algorithm, "algorithm")?;
    }
    if !callback.is_undefined() {
      check::function(ctx, callback, "callback")?;
    }
    let data = bytes(ctx, &call.arg(1), "data")?;
    if what_for == For::UsePrivate && !check::truthy(&given)? {
      return Err(no_key(ctx));
    }
    let options = options(ctx, &given)?;
    let key = pair_for(ctx, &given, what_for, "key")?;
    let kind = if has_algorithm {
      let name = text_of(&algorithm)?;
      Some(kind_named(ctx, &name, Some(&name))?)
    } else {
      None
    };
    Ok(Self {
      key,
      kind,
      data,
      options,
    })
  }

  /// One that takes the message itself has no use for a digest.
  fn digest(&self) -> Outcome<Option<(Kind, Vec<u8>)>> {
    if self.key.signs_messages() {
      return match self.kind {
        None => Ok(None),
        Some(_) => Err(Fault::digest_with_key()),
      };
    }
    let kind = self.kind.unwrap_or(Kind::Sha256);
    Ok(Some((kind, digest(kind, &self.data))))
  }

  fn sign(self) -> Outcome<Vec<u8>> {
    match self.digest()? {
      None => self.key.sign_message(&self.data).map_err(Fault::using),
      Some((kind, digest)) => sign_digest(&self.key, kind, &digest, &self.options),
    }
  }

  fn verify(self, signature: &[u8]) -> Outcome<bool> {
    match self.digest()? {
      None => self.key.verify_message(&self.data, signature).map_err(Fault::using),
      Some((kind, digest)) => verify_digest(&self.key, kind, &digest, signature, &self.options),
    }
  }
}

pub(super) const ONE_SIGN: Native = |call| {
  let callback = call.arg(3);
  let work = Work::read(&call, &callback, For::UsePrivate)?;
  job(
    call.ctx(),
    &callback,
    move || work.sign(),
    |ctx, signature| Ok(vec![encoded(ctx, signature, None)?]),
  )
};

pub(super) const ONE_VERIFY: Native = |call| {
  let ctx = call.ctx();
  let callback = call.arg(4);
  let work = Work::read(&call, &callback, For::UsePublic)?;
  let signature = bytes(ctx, &call.arg(3), "signature")?;
  job(
    ctx,
    &callback,
    move || work.verify(&signature),
    |ctx, fits| Ok(vec![Value::new_bool(ctx.clone(), fits)]),
  )
};

pub(super) const TIMING_SAFE_EQUAL: Native = |call| {
  let ctx = call.ctx();
  let undefined = call.engine().undefined();
  for (index, name) in ["buf1", "buf2"].into_iter().enumerate() {
    let value = call.arg(index);
    if value.is_string() || !given::is_bytes(&value)? {
      let message =
        format!("The \"{name}\" argument must be an instance of ArrayBuffer, Buffer, TypedArray, or DataView.");
      return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message));
    }
  }
  let nothing = undefined.by_ref().to_value(ctx);
  let (one, other) = (call.arg(0), call.arg(1));
  let equal = with_bytes(ctx, &one, &nothing, "buf1", given::BYTES, |one| {
    with_bytes(ctx, &other, &nothing, "buf2", given::BYTES, |other| {
      if one.len() == other.len() {
        Some(aws_lc_rs::constant_time::verify_slices_are_equal(one, other).is_ok())
      } else {
        None
      }
    })
  })??;
  let Some(equal) = equal else {
    let message = "Input buffers must have the same byte length";
    return Err(coded(ctx, "RangeError", "ERR_CRYPTO_TIMING_SAFE_EQUAL_LENGTH", message));
  };
  call.answer(equal)
};

pub(super) fn define<'js>(
  ctx: &Ctx<'js>,
  module: &Object<'js>,
  sign: &Object<'js>,
  verify: &Object<'js>,
) -> Result<()> {
  module.set("Sign", class(ctx, "Sign", 2, sign, &[], SIGN)?)?;
  methods(
    sign,
    true,
    &[("_write", 3, WRITE), ("update", 2, UPDATE), ("sign", 2, SIGN_IT)],
  )?;
  module.set("Verify", class(ctx, "Verify", 2, verify, &[], VERIFY)?)?;
  for name in ["_write", "update"] {
    verify.set(name, sign.get::<_, Value<'js>>(name)?)?;
  }
  methods(verify, true, &[("verify", 3, VERIFY_IT)])
}
