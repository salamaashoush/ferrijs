//! `crypto.subtle.digest`.

use std::future::Future;

use rquickjs::{ArrayBuffer, Ctx, Exception, Object, Result, Value};

use super::{
  algorithm_not_supported_error, enforce_range_u8, enforce_range_u32, get_optional_dictionary_value,
  get_required_dictionary_value, to_name_and_maybe_object,
};
use crate::crypto::digest::{Kind, digest};
use crate::crypto::own::keccak::{Sponge, Strength, kangaroo_twelve};
use crate::exceptions::DOMException;
use crate::utils::bytes::ObjectBytes;

/// What a name stands for. Those after the first come at any length.
enum Named {
  Fixed(Kind),
  Customized(Strength),
  Turbo(Strength),
  Kangaroo(Strength),
}

impl Named {
  fn of(name: &str) -> Option<Self> {
    Some(match name.to_ascii_uppercase().as_str() {
      "SHA-1" => Self::Fixed(Kind::Sha1),
      "SHA-256" => Self::Fixed(Kind::Sha256),
      "SHA-384" => Self::Fixed(Kind::Sha384),
      "SHA-512" => Self::Fixed(Kind::Sha512),
      "SHA3-256" => Self::Fixed(Kind::Sha3Of256),
      "SHA3-384" => Self::Fixed(Kind::Sha3Of384),
      "SHA3-512" => Self::Fixed(Kind::Sha3Of512),
      "CSHAKE128" => Self::Customized(Strength::Of128),
      "CSHAKE256" => Self::Customized(Strength::Of256),
      "TURBOSHAKE128" => Self::Turbo(Strength::Of128),
      "TURBOSHAKE256" => Self::Turbo(Strength::Of256),
      "KT128" => Self::Kangaroo(Strength::Of128),
      "KT256" => Self::Kangaroo(Strength::Of256),
      _ => return None,
    })
  }
}

enum Algorithm {
  Fixed(Kind),
  Customized {
    strength: Strength,
    bits: u32,
    name: Vec<u8>,
    customization: Vec<u8>,
  },
  Turbo {
    strength: Strength,
    bits: u32,
    domain: u8,
  },
  Kangaroo {
    strength: Strength,
    bits: u32,
    customization: Vec<u8>,
  },
}

impl Algorithm {
  fn digest(&self, ctx: &Ctx<'_>, input: &[u8]) -> Result<Vec<u8>> {
    match self {
      Self::Fixed(kind) => Ok(digest(*kind, input)),
      Self::Customized {
        strength,
        bits,
        name,
        customization,
      } => {
        let mut out = room(ctx, *bits)?;
        let mut sponge = Sponge::cshake(*strength, name, customization);
        sponge.absorb(input);
        sponge.squeeze(&mut out);
        if let Some(last) = out.last_mut().filter(|_| !bits.is_multiple_of(8)) {
          *last &= u8::MAX << (8 - bits % 8);
        }
        Ok(out)
      },
      Self::Turbo { strength, bits, domain } => {
        let mut out = room(ctx, *bits)?;
        let mut sponge = Sponge::turbo(*strength, *domain);
        sponge.absorb(input);
        sponge.squeeze(&mut out);
        Ok(out)
      },
      Self::Kangaroo {
        strength,
        bits,
        customization,
      } => {
        let mut out = room(ctx, *bits)?;
        kangaroo_twelve(*strength, input, customization, &mut out);
        Ok(out)
      },
    }
  }
}

pub fn subtle_digest<'js>(
  ctx: Ctx<'js>,
  algorithm: Value<'js>,
  data: ObjectBytes<'js>,
) -> impl Future<Output = Result<ArrayBuffer<'js>>> + 'js {
  // Snapshot inputs synchronously so mutating/detaching the buffer after the call can't affect the result (WPT digest.https.any.js).
  // A validation failure here throws while this function is
  // still returning `Ok(future)`, so the pending exception is gone by the
  // time the future runs and the promise rejects with an uninitialized
  // value. Take the thrown value now and re-throw it inside the future,
  // where the rejection is built.
  let prepared = prepare_digest(&ctx, algorithm, data).map_err(|e| match e {
    rquickjs::Error::Exception => Ok(ctx.catch()),
    other => Err(other),
  });

  async move {
    let (algorithm, input) = match prepared {
      Ok(p) => p,
      Err(Ok(thrown)) => return Err(ctx.throw(thrown)),
      Err(Err(e)) => return Err(e),
    };
    ArrayBuffer::new(ctx.clone(), algorithm.digest(&ctx, &input)?)
  }
}

/// `outputLength`, for those that make whole bytes and no fewer than one.
fn whole_length<'js>(ctx: &Ctx<'js>, object: &Object<'js>, name: &str) -> Result<u32> {
  let value = get_required_dictionary_value(object, "outputLength", "algorithm")?;
  let bits = enforce_range_u32(ctx, value, "outputLength")?;
  if bits == 0 || !bits.is_multiple_of(8) {
    let message = format!("{name} outputLength must be a positive multiple of 8");
    return Err(DOMException::operation_error(ctx, message));
  }
  Ok(bits)
}

fn prepare_digest<'js>(ctx: &Ctx<'js>, algorithm: Value<'js>, data: ObjectBytes<'js>) -> Result<(Algorithm, Vec<u8>)> {
  let (name, object) = to_name_and_maybe_object(ctx, algorithm)?;
  let algorithm = match Named::of(&name) {
    None => return algorithm_not_supported_error(ctx),
    Some(Named::Fixed(kind)) => Algorithm::Fixed(kind),
    Some(Named::Customized(strength)) => {
      let object = object?;
      let value = get_required_dictionary_value(&object, "outputLength", "algorithm")?;
      let bits = enforce_range_u32(ctx, value, "outputLength")?;
      if u64::from(bits).div_ceil(8) * 8 > u64::from(u32::MAX) {
        return Err(DOMException::operation_error(ctx, "Invalid cSHAKE outputLength"));
      }
      Algorithm::Customized {
        strength,
        bits,
        name: optional_bytes(ctx, &object, "functionName")?,
        customization: optional_bytes(ctx, &object, "customization")?,
      }
    },
    Some(Named::Turbo(strength)) => {
      let object = object?;
      let bits = whole_length(ctx, &object, "TurboSHAKE")?;
      let domain = get_optional_dictionary_value(&object, "domainSeparation")?
        .map(|value| enforce_range_u8(ctx, value, "domainSeparation"))
        .transpose()?
        .unwrap_or(0x1f);
      if !(0x01..=0x7f).contains(&domain) {
        return Err(DOMException::operation_error(
          ctx,
          "Invalid TurboSHAKE domainSeparation",
        ));
      }
      Algorithm::Turbo { strength, bits, domain }
    },
    Some(Named::Kangaroo(strength)) => {
      let object = object?;
      Algorithm::Kangaroo {
        strength,
        bits: whole_length(ctx, &object, "KangarooTwelve")?,
        customization: optional_bytes(ctx, &object, "customization")?,
      }
    },
  };
  let input = data.as_bytes_opt().map_or_default(<[u8]>::to_vec);
  Ok((algorithm, input))
}

pub(super) fn supports_digest_algorithm<'js>(ctx: &Ctx<'js>, algorithm: Value<'js>) -> Result<bool> {
  prepare_digest(ctx, algorithm, ObjectBytes::Vec(Vec::new()))?;
  Ok(true)
}

fn optional_bytes<'js>(ctx: &Ctx<'js>, object: &Object<'js>, name: &str) -> Result<Vec<u8>> {
  let value = object.get::<_, Value<'_>>(name)?;
  if value.is_undefined() {
    return Ok(Vec::new());
  }
  if value.is_null() {
    return Err(Exception::throw_type(ctx, &[name, " must be a BufferSource"].concat()));
  }
  ObjectBytes::from(ctx, &value)?.into_bytes(ctx)
}

/// Memory for a digest as long as a script wants it, which there may not be.
fn try_room(length: usize) -> std::result::Result<Vec<u8>, std::collections::TryReserveError> {
  let mut out = Vec::new();
  out.try_reserve_exact(length)?;
  out.resize(length, 0);
  Ok(out)
}

fn room(ctx: &Ctx<'_>, bits: u32) -> Result<Vec<u8>> {
  try_room((bits as usize).div_ceil(8))
    .map_err(|_| DOMException::operation_error(ctx, "Digest output allocation failed"))
}

#[cfg(test)]
mod tests {
  use super::try_room;

  #[test]
  fn digest_output_allocation_is_fallible() {
    assert!(try_room(usize::MAX).is_err());
  }
}
