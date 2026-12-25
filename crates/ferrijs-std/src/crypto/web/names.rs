//! The algorithms of the Web Crypto API, by name, and what is passed with one.
//!
//! What an algorithm can do, which keys it has and what it reads from a script's
//! object are looked up in one table, so that a new one is a line in it.

use std::sync::Arc;

use rquickjs::{Class, Ctx, Object, Result, Value};

use super::key::CryptoKey;
use crate::crypto::digest::Kind;
use crate::crypto::kem::Kem;
use crate::crypto::own::keccak::Strength;
use crate::crypto::pair::{self, Curve, MlDsa, Pair};
use crate::exceptions::DOMException;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::bytes::ObjectBytes;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Name {
  AesCbc,
  AesCtr,
  AesGcm,
  AesKw,
  ChaCha,
  Hmac,
  Hkdf,
  Pbkdf2,
  RsaPkcs1,
  RsaPss,
  RsaOaep,
  Ecdsa,
  Ecdh,
  Ed25519,
  X25519,
  MlDsa(MlDsa),
  Kem(Kem),
  Digest(Kind),
  CShake(Strength),
  TurboShake(Strength),
  Kangaroo(Strength),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Op {
  Digest,
  Generate,
  Import,
  Export,
  Encrypt,
  Decrypt,
  Sign,
  Verify,
  Derive,
  Wrap,
  Unwrap,
  Encapsulate,
  Decapsulate,
  KeyLength,
}

const fn ops(list: &[Op]) -> u16 {
  let mut set = 0;
  let mut at = 0;
  while at < list.len() {
    set |= 1 << list[at] as u16;
    at += 1;
  }
  set
}

const KEPT: u16 = ops(&[Op::Generate, Op::Import, Op::Export]);
const CIPHER: u16 = KEPT | ops(&[Op::Encrypt, Op::Decrypt, Op::KeyLength]);
const SIGNS: u16 = KEPT | ops(&[Op::Sign, Op::Verify]);
const SENDS: u16 = KEPT | ops(&[Op::Encapsulate, Op::Decapsulate]);
const DERIVES: u16 = ops(&[Op::Import, Op::Derive, Op::KeyLength]);
const DIGESTS: u16 = ops(&[Op::Digest]);

const NAMES: &[(&str, Name, u16)] = &[
  ("AES-CBC", Name::AesCbc, CIPHER),
  ("AES-CTR", Name::AesCtr, CIPHER),
  ("AES-GCM", Name::AesGcm, CIPHER),
  (
    "AES-KW",
    Name::AesKw,
    KEPT | ops(&[Op::KeyLength, Op::Wrap, Op::Unwrap]),
  ),
  ("ChaCha20-Poly1305", Name::ChaCha, CIPHER),
  ("HMAC", Name::Hmac, SIGNS | ops(&[Op::KeyLength])),
  ("HKDF", Name::Hkdf, DERIVES),
  ("PBKDF2", Name::Pbkdf2, DERIVES),
  ("RSASSA-PKCS1-v1_5", Name::RsaPkcs1, SIGNS),
  ("RSA-PSS", Name::RsaPss, SIGNS),
  ("RSA-OAEP", Name::RsaOaep, KEPT | ops(&[Op::Encrypt, Op::Decrypt])),
  ("ECDSA", Name::Ecdsa, SIGNS),
  ("ECDH", Name::Ecdh, KEPT | ops(&[Op::Derive])),
  ("Ed25519", Name::Ed25519, SIGNS),
  ("X25519", Name::X25519, KEPT | ops(&[Op::Derive])),
  ("ML-DSA-44", Name::MlDsa(MlDsa::Of44), SIGNS),
  ("ML-DSA-65", Name::MlDsa(MlDsa::Of65), SIGNS),
  ("ML-DSA-87", Name::MlDsa(MlDsa::Of87), SIGNS),
  ("ML-KEM-512", Name::Kem(Kem::Of512), SENDS),
  ("ML-KEM-768", Name::Kem(Kem::Of768), SENDS),
  ("ML-KEM-1024", Name::Kem(Kem::Of1024), SENDS),
  ("MLKEM768-P256", Name::Kem(Kem::WithP256), SENDS),
  ("MLKEM768-X25519", Name::Kem(Kem::WithX25519), SENDS),
  ("MLKEM1024-P384", Name::Kem(Kem::WithP384), SENDS),
  ("SHA-1", Name::Digest(Kind::Sha1), DIGESTS),
  ("SHA-256", Name::Digest(Kind::Sha256), DIGESTS),
  ("SHA-384", Name::Digest(Kind::Sha384), DIGESTS),
  ("SHA-512", Name::Digest(Kind::Sha512), DIGESTS),
  ("SHA3-256", Name::Digest(Kind::Sha3Of256), DIGESTS),
  ("SHA3-384", Name::Digest(Kind::Sha3Of384), DIGESTS),
  ("SHA3-512", Name::Digest(Kind::Sha3Of512), DIGESTS),
  ("cSHAKE128", Name::CShake(Strength::Of128), DIGESTS),
  ("cSHAKE256", Name::CShake(Strength::Of256), DIGESTS),
  ("TurboSHAKE128", Name::TurboShake(Strength::Of128), DIGESTS),
  ("TurboSHAKE256", Name::TurboShake(Strength::Of256), DIGESTS),
  ("KT128", Name::Kangaroo(Strength::Of128), DIGESTS),
  ("KT256", Name::Kangaroo(Strength::Of256), DIGESTS),
];

/// The uses of a key, each a bit, in the order they are listed in.
pub(crate) const USAGES: [&str; 12] = [
  "encrypt",
  "decrypt",
  "sign",
  "verify",
  "deriveKey",
  "deriveBits",
  "wrapKey",
  "unwrapKey",
  "encapsulateKey",
  "encapsulateBits",
  "decapsulateKey",
  "decapsulateBits",
];

pub(crate) const ENCRYPT: u16 = 1;
pub(crate) const DECRYPT: u16 = 1 << 1;
pub(crate) const SIGN: u16 = 1 << 2;
pub(crate) const VERIFY: u16 = 1 << 3;
pub(crate) const DERIVE_KEY: u16 = 1 << 4;
pub(crate) const DERIVE_BITS: u16 = 1 << 5;
pub(crate) const WRAP: u16 = 1 << 6;
pub(crate) const UNWRAP: u16 = 1 << 7;
pub(crate) const ENCAPSULATE_KEY: u16 = 1 << 8;
pub(crate) const ENCAPSULATE_BITS: u16 = 1 << 9;
pub(crate) const DECAPSULATE_KEY: u16 = 1 << 10;
pub(crate) const DECAPSULATE_BITS: u16 = 1 << 11;

impl Name {
  pub fn text(self) -> &'static str {
    NAMES
      .iter()
      .find(|(_, name, _)| *name == self)
      .map_or("", |(text, _, _)| text)
  }

  fn named(text: &str, op: Op) -> Option<Self> {
    NAMES
      .iter()
      .find(|(known, _, set)| set & (1 << op as u16) != 0 && known.eq_ignore_ascii_case(text))
      .map(|(_, name, _)| *name)
  }

  /// The hash of that name.
  pub fn hash_text(kind: Kind) -> &'static str {
    Self::Digest(kind).text()
  }

  /// What a public key may be used for, and a private one. A secret has no public
  /// half, and its uses are the second.
  pub fn usages(self) -> (u16, u16) {
    match self {
      Self::AesCbc | Self::AesCtr | Self::AesGcm | Self::ChaCha => (0, ENCRYPT | DECRYPT | WRAP | UNWRAP),
      Self::AesKw => (0, WRAP | UNWRAP),
      Self::Hmac => (0, SIGN | VERIFY),
      Self::Hkdf | Self::Pbkdf2 | Self::Ecdh | Self::X25519 => (0, DERIVE_KEY | DERIVE_BITS),
      Self::RsaOaep => (ENCRYPT | WRAP, DECRYPT | UNWRAP),
      Self::Kem(_) => (ENCAPSULATE_KEY | ENCAPSULATE_BITS, DECAPSULATE_KEY | DECAPSULATE_BITS),
      _ => (VERIFY, SIGN),
    }
  }

  pub fn is_aes(self) -> bool {
    matches!(self, Self::AesCbc | Self::AesCtr | Self::AesGcm | Self::AesKw)
  }

  pub fn is_rsa(self) -> bool {
    matches!(self, Self::RsaPkcs1 | Self::RsaPss | Self::RsaOaep)
  }

  pub fn is_pair(self) -> bool {
    !(self.is_aes() || matches!(self, Self::ChaCha | Self::Hmac | Self::Hkdf | Self::Pbkdf2))
  }

  /// The pair behind it, on `curve` where it has one.
  pub fn algorithm(self, curve: Option<Curve>) -> Option<pair::Algorithm> {
    Some(match self {
      Self::Ecdsa | Self::Ecdh => pair::Algorithm::Ec(curve?),
      Self::Ed25519 => pair::Algorithm::Ed25519,
      Self::X25519 => pair::Algorithm::X25519,
      Self::MlDsa(kind) => pair::Algorithm::MlDsa(kind),
      Self::Kem(kem) => pair::Algorithm::Kem(kem),
      _ if self.is_rsa() => pair::Algorithm::Rsa,
      _ => return None,
    })
  }
}

/// An algorithm with all that it was passed, read once and in the order that the
/// specification has a script see.
#[derive(Clone, Default)]
pub(crate) struct Asked {
  pub name: Option<Name>,
  pub hash: Option<Kind>,
  pub curve: Option<Curve>,
  /// `length`, `modulusLength`, `outputLength` or `saltLength`.
  pub length: Option<u32>,
  /// `iv`, `counter`, `salt`, `label` or `functionName`.
  pub iv: Vec<u8>,
  /// `additionalData`, `info`, `customization` or `context`.
  pub more: Vec<u8>,
  /// `tagLength`, `iterations` or `domainSeparation`.
  pub number: Option<u32>,
  pub exponent: Vec<u8>,
  pub peer: Option<(Name, Arc<Pair>)>,
}

impl Asked {
  pub fn name(&self) -> Name {
    self.name.unwrap_or(Name::Hkdf)
  }
}

const FAILED: &str = "Failed to normalize algorithm";

/// Reads the members of one of the specification's dictionaries.
struct Members<'a, 'js> {
  ctx: &'a Ctx<'js>,
  object: Option<&'a Object<'js>>,
  kind: &'static str,
}

impl<'js> Members<'_, 'js> {
  fn optional(&self, name: &str) -> Result<Option<Value<'js>>> {
    let Some(object) = self.object else {
      return Ok(None);
    };
    let value: Value<'js> = object.get(name)?;
    Ok(Some(value).filter(|value| !value.is_undefined()))
  }

  fn required(&self, name: &str) -> Result<Value<'js>> {
    self.optional(name)?.ok_or_else(|| {
      let kind = self.kind;
      let message =
        format!("{FAILED}: passed algorithm cannot be converted to '{kind}' because '{name}' is required in '{kind}'.");
      coded(self.ctx, "TypeError", "ERR_MISSING_OPTION", &message)
    })
  }

  fn number_of(&self, value: &Value<'js>, name: &str, most: f64) -> Result<u32> {
    whole(self.ctx, value, most, &format!("{FAILED}: {name} in passed algorithm"))
  }

  fn number(&self, name: &str, most: f64) -> Result<Option<u32>> {
    let value = self.required(name)?;
    self.number_of(&value, name, most).map(Some)
  }

  fn optional_number(&self, name: &str, most: f64) -> Result<Option<u32>> {
    self
      .optional(name)?
      .map(|value| self.number_of(&value, name, most))
      .transpose()
  }

  fn bytes_of(&self, value: &Value<'js>, name: &str) -> Result<Vec<u8>> {
    source_bytes(value)?.ok_or_else(|| {
      let what = "is not instance of ArrayBuffer, Buffer, TypedArray, or DataView.";
      let message = format!("{FAILED}: {name} in passed algorithm {what}");
      coded(self.ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message)
    })
  }

  fn bytes(&self, name: &str) -> Result<Vec<u8>> {
    let value = self.required(name)?;
    self.bytes_of(&value, name)
  }

  fn optional_bytes(&self, name: &str) -> Result<Vec<u8>> {
    match self.optional(name)? {
      Some(value) => self.bytes_of(&value, name),
      None => Ok(Vec::new()),
    }
  }

  fn hash(&self) -> Result<Option<Kind>> {
    let value = self.required("hash")?;
    match normalize(self.ctx, &value, Op::Digest)?.name {
      Some(Name::Digest(kind @ (Kind::Sha1 | Kind::Sha256 | Kind::Sha384 | Kind::Sha512))) => Ok(Some(kind)),
      _ => Err(DOMException::not_supported_error(
        self.ctx,
        "SHA-3 is only supported for digest operations",
      )),
    }
  }

  fn curve(&self) -> Result<Option<Curve>> {
    let name = text_of(&self.required("namedCurve")?)?;
    match Curve::ALL.into_iter().find(|curve| curve.name() == name) {
      Some(curve) => Ok(Some(curve)),
      None => Err(DOMException::not_supported_error(self.ctx, "Unrecognized namedCurve")),
    }
  }
}

/// An `unsigned long` or a shorter one, with `[EnforceRange]`.
pub(crate) fn whole<'js>(ctx: &Ctx<'js>, value: &Value<'js>, most: f64, what: &str) -> Result<u32> {
  let number = value.get::<rquickjs::Coerced<f64>>()?.0;
  if !number.is_finite() {
    let message = format!("{what} is not a finite number.");
    return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message));
  }
  let number = number.trunc();
  if !(0.0..=most).contains(&number) {
    let message = format!("{what} is outside the expected range of 0 to {most}.");
    return Err(coded(ctx, "TypeError", "ERR_OUT_OF_RANGE", &message));
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
  Ok(number as u32)
}

/// A copy of what a `BufferSource` holds; `None` for anything else.
pub(crate) fn source_bytes(value: &Value<'_>) -> Result<Option<Vec<u8>>> {
  if value.is_string() || !crate::node::crypto::given::is_bytes(value)? {
    return Ok(None);
  }
  let bytes = match value.as_object() {
    Some(object) => ObjectBytes::from_array_buffer(object)?,
    None => None,
  };
  // One that was given away holds nothing.
  Ok(Some(
    bytes
      .and_then(|bytes| bytes.as_bytes_opt().map(<[u8]>::to_vec))
      .unwrap_or_default(),
  ))
}

const SHORT: f64 = 65_535.0;
const OCTET: f64 = 255.0;
const LONG: f64 = 4_294_967_295.0;

fn failed(ctx: &Ctx<'_>, message: &str) -> rquickjs::Error {
  DOMException::operation_error(ctx, message)
}

/// The specification's "normalize an algorithm", for one operation.
pub(crate) fn normalize<'js>(ctx: &Ctx<'js>, value: &Value<'js>, op: Op) -> Result<Asked> {
  let object = value.as_object().filter(|_| !value.is_string());
  let mut members = Members {
    ctx,
    object,
    kind: "Algorithm",
  };
  let text = if object.is_some() {
    text_of(&members.required("name")?)?
  } else {
    text_of(value)?
  };
  let unknown = || DOMException::not_supported_error(ctx, "Unrecognized algorithm name");
  let name = Name::named(&text, op).ok_or_else(unknown)?;
  let mut asked = Asked {
    name: Some(name),
    ..Asked::default()
  };
  let mut of = |kind| members.kind = kind;
  match (name, op) {
    (_, Op::Export | Op::Encapsulate | Op::Decapsulate) => {},
    (name, Op::Generate | Op::KeyLength) if name.is_aes() => {
      of(if op == Op::Generate {
        "AesKeyGenParams"
      } else {
        "AesDerivedKeyParams"
      });
      asked.length = members.number("length", SHORT)?;
      if !matches!(asked.length, Some(128 | 192 | 256)) {
        return Err(failed(ctx, "AES key length must be 128, 192, or 256 bits"));
      }
    },
    (Name::Hmac, Op::Generate | Op::Import | Op::KeyLength) => {
      of(if op == Op::Generate {
        "HmacKeyGenParams"
      } else {
        "HmacImportParams"
      });
      asked.hash = members.hash()?;
      asked.length = members.optional_number("length", LONG)?;
      if asked.length == Some(0) && op == Op::Generate {
        return Err(failed(ctx, "HmacKeyGenParams.length cannot be 0"));
      }
    },
    (name, Op::Generate) if name.is_rsa() => {
      of("RsaHashedKeyGenParams");
      asked.length = members.number("modulusLength", LONG)?;
      asked.exponent = members.bytes("publicExponent")?;
      asked.hash = members.hash()?;
    },
    (name, Op::Import) if name.is_rsa() => {
      of("RsaHashedImportParams");
      asked.hash = members.hash()?;
    },
    (Name::Ecdsa | Name::Ecdh, Op::Generate | Op::Import) => {
      of(if op == Op::Generate {
        "EcKeyGenParams"
      } else {
        "EcKeyImportParams"
      });
      asked.curve = members.curve()?;
    },
    (Name::AesCbc, Op::Encrypt | Op::Decrypt) => {
      of("AesCbcParams");
      asked.iv = members.bytes("iv")?;
      if asked.iv.len() != 16 {
        return Err(failed(ctx, "algorithm.iv must contain exactly 16 bytes"));
      }
    },
    (Name::AesCtr, Op::Encrypt | Op::Decrypt) => {
      of("AesCtrParams");
      asked.iv = members.bytes("counter")?;
      asked.length = members.number("length", OCTET)?;
      if asked.iv.len() != 16 {
        return Err(failed(ctx, "algorithm.counter must contain exactly 16 bytes"));
      }
      if !matches!(asked.length, Some(1..=128)) {
        return Err(failed(ctx, "AesCtrParams.length must be between 1 and 128"));
      }
    },
    (Name::AesGcm | Name::ChaCha, Op::Encrypt | Op::Decrypt) => {
      of("AeadParams");
      asked.iv = members.bytes("iv")?;
      asked.more = members.optional_bytes("additionalData")?;
      asked.number = members.optional_number("tagLength", OCTET)?;
      let tag = asked.number.unwrap_or(128);
      let fits = match name {
        Name::ChaCha => tag == 128,
        _ => matches!(tag, 32 | 64 | 96 | 104 | 112 | 120 | 128),
      };
      if !fits {
        let message = format!("{tag} is not a valid {} tag length", name.text());
        return Err(failed(ctx, &message));
      }
    },
    (Name::RsaOaep, Op::Encrypt | Op::Decrypt) => {
      of("RsaOaepParams");
      asked.iv = members.optional_bytes("label")?;
    },
    (Name::RsaPss, Op::Sign | Op::Verify) => {
      of("RsaPssParams");
      asked.length = members.number("saltLength", LONG)?;
    },
    (Name::Ecdsa, Op::Sign | Op::Verify) => {
      of("EcdsaParams");
      asked.hash = members.hash()?;
    },
    (Name::MlDsa(_), Op::Sign | Op::Verify) => {
      of("ContextParams");
      asked.more = members.optional_bytes("context")?;
      if asked.more.len() > 255 {
        return Err(failed(ctx, "ContextParams.context must be at most 255 bytes"));
      }
      if !asked.more.is_empty() {
        let message = "Non zero-length ContextParams.context is not supported";
        return Err(DOMException::not_supported_error(ctx, message));
      }
    },
    (Name::Hkdf, Op::Derive) => {
      of("HkdfParams");
      asked.hash = members.hash()?;
      asked.more = members.bytes("info")?;
      asked.iv = members.bytes("salt")?;
    },
    (Name::Pbkdf2, Op::Derive) => {
      of("Pbkdf2Params");
      asked.hash = members.hash()?;
      asked.number = members.number("iterations", LONG)?;
      asked.iv = members.bytes("salt")?;
      if asked.number == Some(0) {
        return Err(failed(ctx, "iterations cannot be zero"));
      }
    },
    (Name::Ecdh | Name::X25519, Op::Derive) => {
      of("EcdhKeyDeriveParams");
      let peer = members.required("public")?;
      let Ok(peer) = Class::<CryptoKey<'js>>::from_value(&peer) else {
        let message = format!("{FAILED}: public in passed algorithm is not of type CryptoKey.");
        return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message));
      };
      let peer = peer.borrow();
      let public = peer.pair().filter(|pair| !pair.is_private());
      let Some(public) = public else {
        let message = "algorithm.public must be a public key";
        return Err(DOMException::invalid_access_error(ctx, message));
      };
      asked.peer = Some((peer.name, Arc::clone(public)));
    },
    (Name::CShake(_), Op::Digest) => {
      of("CShakeParams");
      asked.length = members.number("outputLength", LONG)?;
      asked.iv = members.optional_bytes("functionName")?;
      asked.more = members.optional_bytes("customization")?;
    },
    (Name::TurboShake(_) | Name::Kangaroo(_), Op::Digest) => {
      of(match name {
        Name::Kangaroo(_) => "KangarooTwelveParams",
        _ => "TurboShakeParams",
      });
      asked.length = members.number("outputLength", LONG)?;
      if asked.length.is_none_or(|bits| bits == 0 || bits % 8 != 0) {
        return Err(failed(ctx, "Invalid outputLength"));
      }
      if matches!(name, Name::Kangaroo(_)) {
        asked.more = members.optional_bytes("customization")?;
      } else {
        asked.number = members.optional_number("domainSeparation", OCTET)?;
        if asked.number.is_some_and(|domain| !(1..=0x7f).contains(&domain)) {
          return Err(failed(ctx, "Invalid domainSeparation"));
        }
      }
    },
    _ => {},
  }
  Ok(asked)
}

/// A usage list as a set, whatever order it is in.
pub(crate) fn usages<'js>(ctx: &Ctx<'js>, value: &Value<'js>, what: &str) -> Result<u16> {
  let list = value.as_array();
  let Some(list) = list else {
    let message = format!("{what} cannot be converted to sequence.");
    return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_TYPE", &message));
  };
  let mut set = 0;
  for (index, usage) in list.iter::<Value<'js>>().enumerate() {
    let usage = text_of(&usage?)?;
    let Some(bit) = USAGES.iter().position(|known| *known == usage) else {
      let message = format!("{what}[{index}] '{usage}' is not a valid enum value of type KeyUsage.");
      return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", &message));
    };
    set |= 1 << bit;
  }
  Ok(set)
}

pub(crate) fn truthy(value: &Value<'_>) -> Result<bool> {
  check::truthy(value)
}
