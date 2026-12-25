//! Keys out of passwords and other secrets: `pbkdf2`, `scrypt` and `hkdf`.

use std::num::NonZeroU32;

use rquickjs::{ArrayBuffer, Ctx, IntoJs as _, Result, Value};

use super::fault::{Fault, Outcome};
use super::given::{self, bytes, member};
use super::{invalid_digest, job, objects};
use crate::buffer::Buffer;
use crate::crypto::digest::{Kind, hkdf, pbkdf2};
use crate::crypto::own::scrypt::{Work, scrypt};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native};

/// The most that `validateInt32` lets by.
const MOST: f64 = 2_147_483_647.0;

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
fn count<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str, least: f64) -> Result<u32> {
  Ok(check::between(ctx, value, name, least, MOST)? as u32)
}

fn digest_of(ctx: &Ctx<'_>, name: &Value<'_>) -> Result<Kind> {
  check::string(ctx, name, "digest")?;
  let name = text_of(name)?;
  Kind::named(&name).ok_or_else(|| invalid_digest(ctx, Some(&name)))
}

/// The callback of the kind that does not wait, where it has to have one.
fn callback_of<'js>(call: &Call<'_, 'js>, at: usize, waits: bool) -> Result<Value<'js>> {
  if waits {
    return call.undefined();
  }
  check::function(call.ctx(), &call.arg(at), "callback")?;
  Ok(call.arg(at))
}

fn as_buffer<'js>(ctx: &Ctx<'js>, bytes: Vec<u8>) -> Result<Vec<Value<'js>>> {
  Ok(vec![Buffer(bytes).into_js(ctx)?])
}

fn stretched<'js>(call: &Call<'_, 'js>, waits: bool) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (mut digest, mut last) = (call.arg(4), 5);
  if !waits && digest.is_function() {
    (digest, last) = (call.undefined()?, 4);
  }
  if !waits {
    check::function(ctx, &call.arg(last), "callback")?;
  }
  if digest.is_undefined() || !digest.is_string() {
    check::string(ctx, &digest, "digest")?;
  }
  let password = bytes(ctx, &call.arg(0), "password")?;
  let salt = bytes(ctx, &call.arg(1), "salt")?;
  let rounds = count(ctx, &call.arg(2), "iterations", 1.0)?;
  let length = count(ctx, &call.arg(3), "keylen", 0.0)? as usize;
  let kind = digest_of(ctx, &digest)?;
  let rounds = NonZeroU32::new(rounds).unwrap_or(NonZeroU32::MIN);
  let failed = || Fault::plain("PBKDF2 derivation failed");
  let run = move || -> Outcome<Vec<u8>> {
    if length == 0 {
      return Err(failed());
    }
    pbkdf2(kind, &password, &salt, rounds, length).ok_or_else(failed)
  };
  job(ctx, &callback_of(call, last, waits)?, run, as_buffer)
}

pub(super) const PBKDF2: Native = |call| stretched(&call, false);
pub(super) const PBKDF2_SYNC: Native = |call| stretched(&call, true);

fn wrong_work(ctx: &Ctx<'_>, why: &str) -> rquickjs::Error {
  let message = format!("Invalid scrypt params{why}");
  coded(ctx, "RangeError", "ERR_CRYPTO_INVALID_SCRYPT_PARAMS", &message)
}

fn hardened<'js>(call: &Call<'_, 'js>, waits: bool) -> Result<Value<'js>> {
  const ENOUGH: f64 = 9_007_199_254_740_991.0;
  let ctx = call.ctx();
  let (mut options, mut last) = (call.arg(3), 4);
  if !waits && options.is_function() {
    (options, last) = (call.undefined()?, 3);
  }
  let callback = callback_of(call, last, waits)?;
  let password = bytes(ctx, &call.arg(0), "password")?;
  let salt = bytes(ctx, &call.arg(1), "salt")?;
  let length = count(ctx, &call.arg(2), "keylen", 0.0)? as usize;
  let mut found = [16384.0, 8.0, 1.0];
  for (place, (short, long)) in found
    .iter_mut()
    .zip([("N", "cost"), ("r", "blockSize"), ("p", "parallelization")])
  {
    let (one, other) = (member(&options, short)?, member(&options, long)?);
    if !one.is_undefined() && !other.is_undefined() {
      let message = format!("Option \"{short}\" cannot be used in combination with option \"{long}\"");
      return Err(coded(ctx, "TypeError", "ERR_INCOMPATIBLE_OPTION_PAIR", &message));
    }
    let (name, value) = if one.is_undefined() {
      (long, other)
    } else {
      (short, one)
    };
    if !value.is_undefined() {
      *place = check::between(ctx, &value, name, 0.0, 4_294_967_295.0)?;
    }
  }
  let limit = member(&options, "maxmem")?;
  let limit = if limit.is_undefined() {
    32.0 * 1024.0 * 1024.0
  } else {
    check::between(ctx, &limit, "maxmem", 0.0, ENOUGH)?
  };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and within bounds.
  let ([cost, block, parallel], limit) = (found.map(|number| number as u64), limit as u64);
  let work = Work { cost, block, parallel };
  if !work.is_valid() {
    return Err(wrong_work(ctx, ""));
  }
  // The limit is what keeps a script from having the host's memory.
  if work.memory().is_none_or(|memory| memory > limit) {
    let why = ": error:030000AC:digital envelope routines::memory limit exceeded";
    return Err(wrong_work(ctx, why));
  }
  let run = move || scrypt(&password, &salt, work, length).ok_or_else(|| Fault::plain("Scrypt derivation failed"));
  job(ctx, &callback, run, as_buffer)
}

pub(super) const SCRYPT: Native = |call| hardened(&call, false);
pub(super) const SCRYPT_SYNC: Native = |call| hardened(&call, true);

fn expanded<'js>(call: &Call<'_, 'js>, waits: bool) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let callback = callback_of(call, 5, waits)?;
  let (digest, info) = (call.arg(0), call.arg(3));
  check::string(ctx, &digest, "digest")?;
  let undefined = call.undefined()?;
  let secret = if objects::key_of(&call.arg(1)).is_some() || given::is_bytes(&call.arg(1))? {
    objects::with_secret(ctx, &call.arg(1), &undefined, <[u8]>::to_vec)?
  } else {
    let expected = "of type string or an instance of SecretKeyObject, ArrayBuffer, TypedArray, DataView, or Buffer";
    return Err(check::invalid_type(ctx, "ikm", expected, &call.arg(1)));
  };
  let salt = bytes(ctx, &call.arg(2), "salt")?;
  let about = bytes(ctx, &info, "info")?;
  let length = count(ctx, &call.arg(4), "length", 0.0)? as usize;
  if about.len() > 1024 {
    #[allow(clippy::cast_precision_loss)] // The length of something in memory.
    let shown = Value::new_number(ctx.clone(), about.len() as f64);
    let range = "must not contain more than 1024 bytes";
    return Err(check::out_of_range(ctx, "info", range, &shown));
  }
  let kind = digest_of(ctx, &digest)?;
  if kind.length().is_some_and(|digest| length > digest * 255) {
    return Err(coded(
      ctx,
      "RangeError",
      "ERR_CRYPTO_INVALID_KEYLEN",
      "Invalid key length",
    ));
  }
  let failed = || Fault::plain("HKDF derivation failed");
  let run = move || -> Outcome<Vec<u8>> {
    if length == 0 {
      return Err(failed());
    }
    hkdf(kind, &secret, &salt, &about, length).ok_or_else(failed)
  };
  job(ctx, &callback, run, |ctx, bytes| {
    Ok(vec![ArrayBuffer::new(ctx.clone(), bytes)?.into_value()])
  })
}

pub(super) const HKDF: Native = |call| expanded(&call, false);
pub(super) const HKDF_SYNC: Native = |call| expanded(&call, true);
