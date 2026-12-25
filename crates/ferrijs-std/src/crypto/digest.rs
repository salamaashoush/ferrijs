//! Digests by the names Node and the web know them under, and what is built on
//! them: HMAC, HKDF and PBKDF2.

use std::num::NonZeroU32;

use aws_lc_rs::{digest as lc, hkdf, hmac, pbkdf2};

use super::own::blake2::{Blake2b512, Blake2s256};
use super::own::keccak::{Sponge, Strength};
use super::own::md5::Md5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
  Md5,
  Sha1,
  Sha224,
  Sha256,
  Sha384,
  Sha512,
  Sha512Of256,
  Sha3Of224,
  Sha3Of256,
  Sha3Of384,
  Sha3Of512,
  Shake128,
  Shake256,
  Blake2b,
  Blake2s,
}

/// Every name `getHashes` gives, in Node's order.
pub(crate) const NAMES: &[(&str, Kind)] = &[
  ("RSA-MD5", Kind::Md5),
  ("RSA-SHA1", Kind::Sha1),
  ("RSA-SHA1-2", Kind::Sha1),
  ("RSA-SHA224", Kind::Sha224),
  ("RSA-SHA256", Kind::Sha256),
  ("RSA-SHA3-224", Kind::Sha3Of224),
  ("RSA-SHA3-256", Kind::Sha3Of256),
  ("RSA-SHA3-384", Kind::Sha3Of384),
  ("RSA-SHA3-512", Kind::Sha3Of512),
  ("RSA-SHA384", Kind::Sha384),
  ("RSA-SHA512", Kind::Sha512),
  ("RSA-SHA512/256", Kind::Sha512Of256),
  ("blake2b-512", Kind::Blake2b),
  ("blake2b512", Kind::Blake2b),
  ("blake2s-256", Kind::Blake2s),
  ("blake2s256", Kind::Blake2s),
  ("id-rsassa-pkcs1-v1_5-with-sha3-224", Kind::Sha3Of224),
  ("id-rsassa-pkcs1-v1_5-with-sha3-256", Kind::Sha3Of256),
  ("id-rsassa-pkcs1-v1_5-with-sha3-384", Kind::Sha3Of384),
  ("id-rsassa-pkcs1-v1_5-with-sha3-512", Kind::Sha3Of512),
  ("md5", Kind::Md5),
  ("md5WithRSAEncryption", Kind::Md5),
  ("sha-1", Kind::Sha1),
  ("sha-224", Kind::Sha224),
  ("sha-256", Kind::Sha256),
  ("sha-384", Kind::Sha384),
  ("sha-512", Kind::Sha512),
  ("sha-512/256", Kind::Sha512Of256),
  ("sha1", Kind::Sha1),
  ("sha1WithRSAEncryption", Kind::Sha1),
  ("sha2-224", Kind::Sha224),
  ("sha2-256", Kind::Sha256),
  ("sha2-384", Kind::Sha384),
  ("sha2-512", Kind::Sha512),
  ("sha2-512/256", Kind::Sha512Of256),
  ("sha224", Kind::Sha224),
  ("sha224WithRSAEncryption", Kind::Sha224),
  ("sha256", Kind::Sha256),
  ("sha256WithRSAEncryption", Kind::Sha256),
  ("sha3-224", Kind::Sha3Of224),
  ("sha3-256", Kind::Sha3Of256),
  ("sha3-384", Kind::Sha3Of384),
  ("sha3-512", Kind::Sha3Of512),
  ("sha384", Kind::Sha384),
  ("sha384WithRSAEncryption", Kind::Sha384),
  ("sha512", Kind::Sha512),
  ("sha512-256", Kind::Sha512Of256),
  ("sha512-256WithRSAEncryption", Kind::Sha512Of256),
  ("sha512WithRSAEncryption", Kind::Sha512),
  ("shake-128", Kind::Shake128),
  ("shake-256", Kind::Shake256),
  ("shake128", Kind::Shake128),
  ("shake256", Kind::Shake256),
  ("ssl3-md5", Kind::Md5),
  ("ssl3-sha1", Kind::Sha1),
];

/// A digest was asked for at a length it does not come in.
#[derive(Debug)]
pub(crate) struct NotThatLong;

impl Kind {
  pub fn named(name: &str) -> Option<Self> {
    // Those that nearly every script means.
    match name {
      "sha256" => return Some(Self::Sha256),
      "md5" => return Some(Self::Md5),
      "sha1" => return Some(Self::Sha1),
      "sha512" => return Some(Self::Sha512),
      _ => {},
    }
    NAMES
      .iter()
      .find(|(known, _)| known.eq_ignore_ascii_case(name))
      .map(|(_, kind)| *kind)
  }

  /// How long its digests are, `None` where that is for the caller to say.
  pub fn length(self) -> Option<usize> {
    Some(match self {
      Self::Md5 => 16,
      Self::Sha1 => 20,
      Self::Sha224 | Self::Sha3Of224 => 28,
      Self::Sha256 | Self::Sha512Of256 | Self::Sha3Of256 | Self::Blake2s => 32,
      Self::Sha384 | Self::Sha3Of384 => 48,
      Self::Sha512 | Self::Sha3Of512 | Self::Blake2b => 64,
      Self::Shake128 | Self::Shake256 => return None,
    })
  }

  /// How much it takes in at a time, which is what a MAC over it goes by.
  fn block(self) -> usize {
    match self {
      Self::Md5 | Self::Sha1 | Self::Sha224 | Self::Sha256 | Self::Blake2s => 64,
      Self::Sha384 | Self::Sha512 | Self::Sha512Of256 | Self::Blake2b => 128,
      Self::Sha3Of224 => 144,
      Self::Sha3Of256 | Self::Shake256 => 136,
      Self::Sha3Of384 => 104,
      Self::Sha3Of512 => 72,
      Self::Shake128 => 168,
    }
  }

  /// AWS-LC's, where it has one.
  pub fn lc(self) -> Option<&'static lc::Algorithm> {
    Some(match self {
      Self::Sha1 => &lc::SHA1_FOR_LEGACY_USE_ONLY,
      Self::Sha224 => &lc::SHA224,
      Self::Sha256 => &lc::SHA256,
      Self::Sha384 => &lc::SHA384,
      Self::Sha512 => &lc::SHA512,
      Self::Sha512Of256 => &lc::SHA512_256,
      Self::Sha3Of256 => &lc::SHA3_256,
      Self::Sha3Of384 => &lc::SHA3_384,
      Self::Sha3Of512 => &lc::SHA3_512,
      _ => return None,
    })
  }

  /// AWS-LC's MAC over it, where it has one.
  pub fn hmac(self) -> Option<hmac::Algorithm> {
    Some(match self {
      Self::Sha1 => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
      Self::Sha224 => hmac::HMAC_SHA224,
      Self::Sha256 => hmac::HMAC_SHA256,
      Self::Sha384 => hmac::HMAC_SHA384,
      Self::Sha512 => hmac::HMAC_SHA512,
      _ => return None,
    })
  }

  fn length_for(self, asked: Option<usize>) -> Result<usize, NotThatLong> {
    match (self.length(), asked) {
      (Some(own), None) => Ok(own),
      (Some(own), Some(asked)) if own == asked => Ok(own),
      (None, Some(asked)) => Ok(asked),
      _ => Err(NotThatLong),
    }
  }

  fn start(self) -> State {
    if let Some(algorithm) = self.lc() {
      return State::Lc(lc::Context::new(algorithm));
    }
    match self {
      Self::Md5 => State::Md5(Md5::new()),
      Self::Blake2b => State::Blake2b(Box::new(Blake2b512::new())),
      Self::Blake2s => State::Blake2s(Blake2s256::new()),
      Self::Shake128 => State::Sponge(Box::new(Sponge::shake(Strength::Of128))),
      Self::Shake256 => State::Sponge(Box::new(Sponge::shake(Strength::Of256))),
      _ => State::Sponge(Box::new(Sponge::sha3_224())),
    }
  }
}

#[derive(Clone)]
enum State {
  Lc(lc::Context),
  Md5(Md5),
  Blake2b(Box<Blake2b512>),
  Blake2s(Blake2s256),
  Sponge(Box<Sponge>),
}

/// A digest that is being made.
#[derive(Clone)]
pub(crate) struct Digest {
  kind: Kind,
  state: State,
  length: usize,
}

impl Digest {
  pub fn new(kind: Kind, asked: Option<usize>) -> Result<Self, NotThatLong> {
    let length = kind.length_for(asked)?;
    Ok(Self {
      kind,
      state: kind.start(),
      length,
    })
  }

  pub fn update(&mut self, data: &[u8]) {
    match &mut self.state {
      State::Lc(state) => state.update(data),
      State::Md5(state) => state.update(data),
      State::Blake2b(state) => state.update(data),
      State::Blake2s(state) => state.update(data),
      State::Sponge(state) => state.absorb(data),
    }
  }

  /// The same state again, for a digest of another length where it has none of
  /// its own.
  pub fn copy(&self, asked: Option<usize>) -> Result<Self, NotThatLong> {
    let length = self.kind.length_for(asked)?;
    Ok(Self { length, ..self.clone() })
  }

  /// How long the digest will be.
  pub fn length(&self) -> usize {
    self.length
  }

  /// Fill `room`, of [`Self::length`] bytes.
  pub fn finish(self, room: &mut [u8]) {
    match self.state {
      State::Lc(state) => room.copy_from_slice(state.finish().as_ref()),
      State::Md5(state) => room.copy_from_slice(&state.finish()),
      State::Blake2b(state) => room.copy_from_slice(&state.finish()),
      State::Blake2s(state) => room.copy_from_slice(&state.finish()),
      State::Sponge(state) => state.squeeze(room),
    }
  }

  fn finished(self) -> Vec<u8> {
    let mut bytes = vec![0; self.length];
    self.finish(&mut bytes);
    bytes
  }
}

/// The digest of `data`; empty for a kind that has no length of its own.
pub(crate) fn digest(kind: Kind, data: &[u8]) -> Vec<u8> {
  let Ok(mut digest) = Digest::new(kind, None) else {
    return Vec::new();
  };
  digest.update(data);
  digest.finished()
}

/// A keyed digest that is being made.
#[derive(Clone)]
pub(crate) enum Mac {
  Lc(hmac::Context),
  /// By RFC 2104, over what AWS-LC has no MAC for: the inner digest, and the outer.
  Own(Box<(Digest, Digest)>),
}

impl Mac {
  pub fn new(kind: Kind, key: &[u8]) -> Result<Self, NotThatLong> {
    if let Some(algorithm) = kind.hmac() {
      return Ok(Self::Lc(hmac::Context::with_key(&hmac::Key::new(algorithm, key))));
    }
    let start = Digest::new(kind, None)?;
    let mut block = vec![0; kind.block()];
    if key.len() > block.len() {
      let short = digest(kind, key);
      block[..short.len()].copy_from_slice(&short);
    } else {
      block[..key.len()].copy_from_slice(key);
    }
    let keyed = |pad: u8| {
      let mut digest = start.clone();
      digest.update(&block.iter().map(|byte| byte ^ pad).collect::<Vec<u8>>());
      digest
    };
    Ok(Self::Own(Box::new((keyed(0x36), keyed(0x5c)))))
  }

  pub fn update(&mut self, data: &[u8]) {
    match self {
      Self::Lc(mac) => mac.update(data),
      Self::Own(both) => both.0.update(data),
    }
  }

  pub fn finish(self) -> Vec<u8> {
    match self {
      Self::Lc(mac) => mac.sign().as_ref().to_vec(),
      Self::Own(both) => {
        let (inner, mut outer) = *both;
        outer.update(&inner.finished());
        outer.finished()
      },
    }
  }
}

/// How much HKDF is to give, which its interface has a type for.
struct Length(usize);

impl hkdf::KeyType for Length {
  fn len(&self) -> usize {
    self.0
  }
}

/// `None` for a digest it is not made over here, or for more than it can give.
pub(crate) fn hkdf(kind: Kind, secret: &[u8], salt: &[u8], info: &[u8], length: usize) -> Option<Vec<u8>> {
  let algorithm = match kind {
    Kind::Sha1 => hkdf::HKDF_SHA1_FOR_LEGACY_USE_ONLY,
    Kind::Sha256 => hkdf::HKDF_SHA256,
    Kind::Sha384 => hkdf::HKDF_SHA384,
    Kind::Sha512 => hkdf::HKDF_SHA512,
    _ => return hkdf_by_hand(kind, secret, salt, info, length),
  };
  let mut out = vec![0; length];
  let key = hkdf::Salt::new(algorithm, salt).extract(secret);
  key.expand(&[info], Length(length)).ok()?.fill(&mut out).ok()?;
  Some(out)
}

/// By RFC 5869, for the others.
fn hkdf_by_hand(kind: Kind, secret: &[u8], salt: &[u8], info: &[u8], length: usize) -> Option<Vec<u8>> {
  let mac = |key: &[u8], parts: &[&[u8]]| {
    let mut mac = Mac::new(kind, key).ok()?;
    for part in parts {
      mac.update(part);
    }
    Some(mac.finish())
  };
  let key = mac(salt, &[secret])?;
  let (mut out, mut last) = (Vec::with_capacity(length), Vec::new());
  for index in 1..=u8::MAX {
    if out.len() >= length {
      break;
    }
    last = mac(&key, &[&last, info, &[index]])?;
    out.extend_from_slice(&last);
  }
  (out.len() >= length).then(|| {
    out.truncate(length);
    out
  })
}

pub(crate) fn pbkdf2(kind: Kind, secret: &[u8], salt: &[u8], rounds: NonZeroU32, length: usize) -> Option<Vec<u8>> {
  let algorithm = match kind {
    Kind::Sha1 => pbkdf2::PBKDF2_HMAC_SHA1,
    Kind::Sha256 => pbkdf2::PBKDF2_HMAC_SHA256,
    Kind::Sha384 => pbkdf2::PBKDF2_HMAC_SHA384,
    Kind::Sha512 => pbkdf2::PBKDF2_HMAC_SHA512,
    _ => return pbkdf2_by_hand(kind, secret, salt, rounds.get(), length),
  };
  let mut out = vec![0; length];
  pbkdf2::derive(algorithm, rounds, salt, secret, &mut out);
  Some(out)
}

/// By RFC 8018, for the digests the library has no PBKDF2 over.
fn pbkdf2_by_hand(kind: Kind, secret: &[u8], salt: &[u8], rounds: u32, length: usize) -> Option<Vec<u8>> {
  let mac = |parts: &[&[u8]]| {
    let mut mac = Mac::new(kind, secret).ok()?;
    for part in parts {
      mac.update(part);
    }
    Some(mac.finish())
  };
  let mut out = Vec::with_capacity(length);
  let mut index = 0u32;
  while out.len() < length {
    index = index.checked_add(1)?;
    let mut last = mac(&[salt, &index.to_be_bytes()])?;
    let mut sum = last.clone();
    for _ in 1..rounds {
      last = mac(&[&last])?;
      sum.iter_mut().zip(&last).for_each(|(sum, byte)| *sum ^= byte);
    }
    out.extend(sum);
  }
  out.truncate(length);
  Some(out)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::encoding::bytes_to_hex_string as hex;

  #[test]
  fn every_digest_is_as_long_as_it_says() {
    for (name, kind) in NAMES {
      let digest = Digest::new(*kind, kind.length().is_none().then_some(5)).expect(name);
      let mut bytes = vec![0; digest.length()];
      digest.finish(&mut bytes);
      assert!(bytes.iter().any(|byte| *byte != 0), "{name}");
    }
  }

  #[test]
  fn names_are_found_in_any_case() {
    assert_eq!(Kind::named("Sha256"), Some(Kind::Sha256));
    assert_eq!(Kind::named("rsa-sha512"), Some(Kind::Sha512));
    assert_eq!(Kind::named("nope"), None);
  }

  #[test]
  fn macs_of_our_own_are_those_of_rfc_2202() {
    let mac = |key: &[u8], data: &[u8]| {
      let mut mac = Mac::new(Kind::Md5, key).expect("mac");
      mac.update(data);
      hex(&mac.finish())
    };
    assert_eq!(mac(&[0x0b; 16], b"Hi There"), "9294727a3638bb1c13f48ef8158bfc9d");
    assert_eq!(
      mac(&[0xaa; 80], b"Test Using Larger Than Block-Size Key - Hash Key First"),
      "6b1ab7fe4bd7bf8f0b62e6ce61b9d0cd"
    );
  }
}
