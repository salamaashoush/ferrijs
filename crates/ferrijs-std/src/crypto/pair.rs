//! Keys that come in pairs: what they are, their encodings, and what is done
//! with them.
//!
//! Each kind keeps its two halves in the one form that everything else is made
//! from, so that a key read from any encoding is written to any other as OpenSSL
//! writes it.

use std::sync::OnceLock;

use aws_lc_rs::encoding::{AsBigEndian as _, AsDer as _, AsRawBytes as _};
use aws_lc_rs::signature::{
  self as lc, EcdsaKeyPair, EcdsaSigningAlgorithm, EcdsaVerificationAlgorithm, Ed25519KeyPair, KeyPair as _,
  ParsedPublicKey, PqdsaKeyPair, RsaParameters, RsaSignatureEncoding,
};
use aws_lc_rs::{agreement, digest as lcd, rsa};

use super::der;
use super::digest::{Kind, Mac, digest, hkdf};
use super::kem::Kem;
use super::own::number::Modulus;
use super::own::rsa as by_hand;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Curve {
  P256,
  P384,
  P521,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MlDsa {
  Of44,
  Of65,
  Of87,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Algorithm {
  Rsa,
  Ec(Curve),
  Ed25519,
  X25519,
  MlDsa(MlDsa),
  Kem(Kem),
}

/// Why something was not done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Refused {
  /// It is no such key, or a broken one.
  Malformed,
  /// It may be fine, and is something there is nothing for here.
  Unsupported(&'static str),
  /// The key is of a kind that has no such operation.
  NotFor,
  /// The key is too short for what it is to sign.
  NoRoom,
}

use Refused::{Malformed, NoRoom, NotFor, Unsupported};

pub(crate) type Answer<T> = Result<T, Refused>;

const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const RSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a];
const EC: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const X448: &[u8] = &[0x2b, 0x65, 0x6f];
const ED448: &[u8] = &[0x2b, 0x65, 0x71];
const SECP256K1: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x0a];

impl Curve {
  pub const ALL: [Self; 3] = [Self::P256, Self::P384, Self::P521];

  /// How many bytes a coordinate has, and a private key.
  pub fn width(self) -> usize {
    match self {
      Self::P256 => 32,
      Self::P384 => 48,
      Self::P521 => 66,
    }
  }

  fn oid(self) -> &'static [u8] {
    match self {
      Self::P256 => &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07],
      Self::P384 => &[0x2b, 0x81, 0x04, 0x00, 0x22],
      Self::P521 => &[0x2b, 0x81, 0x04, 0x00, 0x23],
    }
  }

  fn of(oid: &[u8]) -> Answer<Self> {
    match Self::ALL.into_iter().find(|curve| curve.oid() == oid) {
      Some(curve) => Ok(curve),
      None if oid == SECP256K1 => Err(Unsupported("the secp256k1 curve is not supported")),
      None => Err(Unsupported("unsupported elliptic curve")),
    }
  }

  /// The prime it is over, and the `b` of its equation.
  fn equation(self) -> (&'static [u8], &'static [u8]) {
    match self {
      Self::P256 => (
        &[
          0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
          0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ],
        &[
          0x5a, 0xc6, 0x35, 0xd8, 0xaa, 0x3a, 0x93, 0xe7, 0xb3, 0xeb, 0xbd, 0x55, 0x76, 0x98, 0x86, 0xbc, 0x65, 0x1d,
          0x06, 0xb0, 0xcc, 0x53, 0xb0, 0xf6, 0x3b, 0xce, 0x3c, 0x3e, 0x27, 0xd2, 0x60, 0x4b,
        ],
      ),
      Self::P384 => (
        &[
          0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
          0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0xff, 0xff, 0xff, 0xff,
          0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff,
        ],
        &[
          0xb3, 0x31, 0x2f, 0xa7, 0xe2, 0x3e, 0xe7, 0xe4, 0x98, 0x8e, 0x05, 0x6b, 0xe3, 0xf8, 0x2d, 0x19, 0x18, 0x1d,
          0x9c, 0x6e, 0xfe, 0x81, 0x41, 0x12, 0x03, 0x14, 0x08, 0x8f, 0x50, 0x13, 0x87, 0x5a, 0xc6, 0x56, 0x39, 0x8d,
          0x8a, 0x2e, 0xd1, 0x9d, 0x2a, 0x85, 0xc8, 0xed, 0xd3, 0xec, 0x2a, 0xef,
        ],
      ),
      Self::P521 => (
        &[
          0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
          0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
          0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
          0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ],
        &[
          0x00, 0x51, 0x95, 0x3e, 0xb9, 0x61, 0x8e, 0x1c, 0x9a, 0x1f, 0x92, 0x9a, 0x21, 0xa0, 0xb6, 0x85, 0x40, 0xee,
          0xa2, 0xda, 0x72, 0x5b, 0x99, 0xb3, 0x15, 0xf3, 0xb8, 0xb4, 0x89, 0x91, 0x8e, 0xf1, 0x09, 0xe1, 0x56, 0x19,
          0x39, 0x51, 0xec, 0x7e, 0x93, 0x7b, 0x16, 0x52, 0xc0, 0xbd, 0x3b, 0xb1, 0xbf, 0x07, 0x35, 0x73, 0xdf, 0x88,
          0x3d, 0x2c, 0x34, 0xf1, 0xef, 0x45, 0x1f, 0xd4, 0x6b, 0x50, 0x3f, 0x00,
        ],
      ),
    }
  }

  /// The name the web has for it.
  pub fn name(self) -> &'static str {
    match self {
      Self::P256 => "P-256",
      Self::P384 => "P-384",
      Self::P521 => "P-521",
    }
  }

  /// OpenSSL's, and so Node's.
  pub fn openssl_name(self) -> &'static str {
    match self {
      Self::P256 => "prime256v1",
      Self::P384 => "secp384r1",
      Self::P521 => "secp521r1",
    }
  }

  /// By any name it goes by.
  pub fn named(name: &str) -> Option<Self> {
    let same = |curve: &Self| name == curve.name() || name == curve.openssl_name();
    if name == "secp256r1" {
      return Some(Self::P256);
    }
    Self::ALL.into_iter().find(same)
  }

  pub fn agreement(self) -> &'static agreement::Algorithm {
    match self {
      Self::P256 => &agreement::ECDH_P256,
      Self::P384 => &agreement::ECDH_P384,
      Self::P521 => &agreement::ECDH_P521,
    }
  }

  /// The digest that is as strong as it is.
  fn digest(self) -> Kind {
    match self {
      Self::P256 => Kind::Sha256,
      Self::P384 => Kind::Sha384,
      Self::P521 => Kind::Sha512,
    }
  }

  fn signing(self) -> &'static EcdsaSigningAlgorithm {
    match self {
      Self::P256 => &lc::ECDSA_P256_SHA256_FIXED_SIGNING,
      Self::P384 => &lc::ECDSA_P384_SHA384_FIXED_SIGNING,
      Self::P521 => &lc::ECDSA_P521_SHA512_FIXED_SIGNING,
    }
  }

  fn verifying(self) -> &'static EcdsaVerificationAlgorithm {
    match self {
      Self::P256 => &lc::ECDSA_P256_SHA256_FIXED,
      Self::P384 => &lc::ECDSA_P384_SHA384_FIXED,
      Self::P521 => &lc::ECDSA_P521_SHA512_FIXED,
    }
  }
}

/// How PSS is to pad.
#[derive(Clone, Copy)]
pub(crate) struct Pss {
  /// How long the salt is, or `None` for as long as the digest is, and any when it
  /// is only looked at.
  pub salt: Option<usize>,
  /// What the mask is made with.
  pub mask: Kind,
}

const OTHER_DIGEST: Refused = Unsupported("this digest is not supported with this key");

impl MlDsa {
  pub const ALL: [Self; 3] = [Self::Of44, Self::Of65, Self::Of87];

  pub fn name(self) -> &'static str {
    match self {
      Self::Of44 => "ML-DSA-44",
      Self::Of65 => "ML-DSA-65",
      Self::Of87 => "ML-DSA-87",
    }
  }

  fn public_length(self) -> usize {
    match self {
      Self::Of44 => 1312,
      Self::Of65 => 1952,
      Self::Of87 => 2592,
    }
  }

  fn signing(self) -> &'static lc::PqdsaSigningAlgorithm {
    match self {
      Self::Of44 => &lc::ML_DSA_44_SIGNING,
      Self::Of65 => &lc::ML_DSA_65_SIGNING,
      Self::Of87 => &lc::ML_DSA_87_SIGNING,
    }
  }

  fn verifying(self) -> &'static lc::PqdsaVerificationAlgorithm {
    match self {
      Self::Of44 => &lc::ML_DSA_44,
      Self::Of65 => &lc::ML_DSA_65,
      Self::Of87 => &lc::ML_DSA_87,
    }
  }
}

impl Algorithm {
  fn oid(self) -> Option<&'static [u8]> {
    Some(match self {
      Self::Rsa => RSA,
      Self::Ec(_) => EC,
      Self::Ed25519 => &[0x2b, 0x65, 0x70],
      Self::X25519 => &[0x2b, 0x65, 0x6e],
      Self::MlDsa(MlDsa::Of44) => &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x11],
      Self::MlDsa(MlDsa::Of65) => &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x12],
      Self::MlDsa(MlDsa::Of87) => &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x13],
      Self::Kem(kem) => return kem.oid(),
    })
  }

  /// Of the content of an `AlgorithmIdentifier`.
  fn read(content: &[u8]) -> Answer<Self> {
    let parts = der::elements(content).ok_or(Malformed)?;
    let Some((der::OID, oid)) = parts.first() else {
      return Err(Malformed);
    };
    if *oid == EC {
      return match parts.get(1) {
        Some((der::OID, curve)) => Curve::of(curve).map(Self::Ec),
        _ => Err(Unsupported("unsupported elliptic curve")),
      };
    }
    let fixed = [Self::Rsa, Self::Ed25519, Self::X25519].into_iter();
    let lattice = MlDsa::ALL.into_iter().map(Self::MlDsa);
    let kems = Kem::ALL.into_iter().map(Self::Kem);
    match fixed.chain(lattice).chain(kems).find(|one| one.oid() == Some(oid)) {
      Some(algorithm) => Ok(algorithm),
      None => Err(Unsupported(match *oid {
        RSA_PSS => "RSA-PSS keys are not supported",
        ED448 => "Ed448 keys are not supported",
        X448 => "X448 keys are not supported",
        _ => "this key algorithm is not supported",
      })),
    }
  }

  /// The `AlgorithmIdentifier`.
  fn identifier(self) -> Option<Vec<u8>> {
    let oid = der::tlv(der::OID, self.oid()?);
    Some(match self {
      Self::Rsa => der::sequence(&[&oid, &der::tlv(der::NULL, &[])]),
      Self::Ec(curve) => der::sequence(&[&oid, &der::tlv(der::OID, curve.oid())]),
      _ => der::sequence(&[&oid]),
    })
  }

  /// How long the private half is that all others are made from, where that is
  /// the same for each key.
  pub fn private_length(self) -> Option<usize> {
    Some(match self {
      Self::Rsa => return None,
      Self::Ec(curve) => curve.width(),
      Self::Ed25519 | Self::X25519 | Self::MlDsa(_) => 32,
      Self::Kem(kem) => kem.seed_length(),
    })
  }
}

/// What a private key signs with, once it has been taken apart.
enum Signer {
  Rsa(rsa::KeyPair),
  /// For the digest that goes with its curve.
  Ec(EcdsaKeyPair),
  Ed25519(Ed25519KeyPair),
  MlDsa(PqdsaKeyPair),
}

pub(crate) struct Pair {
  pub algorithm: Algorithm,
  /// `RSAPublicKey`, an uncompressed point, or the key's own bytes.
  pub public: Vec<u8>,
  /// `RSAPrivateKey`, a number as wide as the curve's, or the seed.
  pub private: Option<Vec<u8>>,
  signer: OnceLock<Signer>,
  readers: Readers,
}

impl Clone for Pair {
  fn clone(&self) -> Self {
    Self::made(self.algorithm, self.public.clone(), self.private.clone())
  }
}

impl PartialEq for Pair {
  fn eq(&self, other: &Self) -> bool {
    self.algorithm == other.algorithm && self.public == other.public && self.private == other.private
  }
}

/// A point that is on the curve, uncompressed: there is no telling the other half
/// of a compressed one here.
/// A point in the form that is kept, which has both coordinates, from any.
fn lc_point(curve: Curve, point: &[u8]) -> Answer<Vec<u8>> {
  let width = curve.width();
  let (form, rest) = point.split_first().ok_or(Malformed)?;
  let whole = match (form, rest.len()) {
    (4, length) if length == 2 * width => point.to_vec(),
    // Both, and which of the two it would be besides.
    (6 | 7, length) if length == 2 * width && rest[length - 1] & 1 == form & 1 => [&[4], rest].concat(),
    (2 | 3, length) if length == width => {
      let (field, b) = curve.equation();
      let field = Modulus::new(field).ok_or(Malformed)?;
      let y = field.point(rest, b, *form == 3).ok_or(Malformed)?;
      [&[4], rest, &y].concat()
    },
    _ => return Err(Malformed),
  };
  let key = agreement::UnparsedPublicKey::new(curve.agreement(), &whole);
  agreement::ParsedPublicKey::try_from(key).map_err(|_| Malformed)?;
  Ok(whole)
}

/// The public half that belongs to a private key of these.
fn lc_public(algorithm: &'static agreement::Algorithm, private: &[u8]) -> Answer<Vec<u8>> {
  let key = agreement::PrivateKey::from_private_key(algorithm, private).map_err(|_| Malformed)?;
  let public = key.compute_public_key().map_err(|_| Malformed)?;
  Ok(public.as_ref().to_vec())
}

/// The private key as the library has it for each other use, where one was made:
/// it is checked as it is read, which takes longer than most of what is done with it.
#[derive(Default)]
struct Readers {
  agree: OnceLock<agreement::PrivateKey>,
  oaep: OnceLock<rsa::OaepPrivateDecryptingKey>,
}

fn kept<T>(place: &OnceLock<T>, make: impl FnOnce() -> Answer<T>) -> Answer<&T> {
  if let Some(made) = place.get() {
    return Ok(made);
  }
  let made = make()?;
  Ok(place.get_or_init(|| made))
}

impl Pair {
  fn made(algorithm: Algorithm, public: Vec<u8>, private: Option<Vec<u8>>) -> Self {
    Self {
      algorithm,
      public,
      private,
      signer: OnceLock::new(),
      readers: Readers::default(),
    }
  }

  /// The public half alone.
  pub fn public_half(&self) -> Self {
    Self::made(self.algorithm, self.public.clone(), None)
  }

  pub fn is_private(&self) -> bool {
    self.private.is_some()
  }

  /// From the bytes of a public key, in the form that is kept or, for a point, in
  /// any.
  pub fn from_public(algorithm: Algorithm, bytes: &[u8]) -> Answer<Self> {
    let public = match algorithm {
      Algorithm::Rsa => {
        // The library also takes one that is wrapped, which is not what is kept.
        let parts = der::expect(bytes, der::SEQUENCE).and_then(|(content, _)| der::elements(content));
        if !matches!(parts.as_deref(), Some([(der::INTEGER, _), (der::INTEGER, _)])) {
          return Err(Malformed);
        }
        let pair = Self::made(algorithm, bytes.to_vec(), None);
        let (n, e) = pair.rsa_numbers().ok_or(Malformed)?;
        let is_one = by_hand::BITS.contains(&(pair.modulus_bits() as usize)) && Modulus::new(n).is_some();
        if !is_one || e.last().is_none_or(|last| last & 1 == 0) || e == [1] {
          return Err(Malformed);
        }
        return Ok(pair);
      },
      Algorithm::Ec(curve) => lc_point(curve, bytes)?,
      Algorithm::Ed25519 | Algorithm::X25519 if bytes.len() == 32 => bytes.to_vec(),
      Algorithm::MlDsa(kind) if bytes.len() == kind.public_length() => {
        ParsedPublicKey::new(kind.verifying(), bytes).map_err(|_| Malformed)?;
        bytes.to_vec()
      },
      Algorithm::Kem(kem) => kem.check_public(bytes)?,
      _ => return Err(Malformed),
    };
    Ok(Self::made(algorithm, public, None))
  }

  /// From the bytes of a private key, which its public one is made from.
  pub fn from_private(algorithm: Algorithm, bytes: &[u8]) -> Answer<Self> {
    if algorithm.private_length().is_some_and(|length| bytes.len() != length) {
      return Err(Malformed);
    }
    let public = match algorithm {
      Algorithm::Rsa => {
        let Ok(key) = rsa::KeyPair::from_der(bytes) else {
          return Self::own_rsa(bytes);
        };
        let public = key.public_key().as_ref().to_vec();
        let pair = Self::made(algorithm, public, Some(bytes.to_vec()));
        let _ = pair.signer.set(Signer::Rsa(key));
        return Ok(pair);
      },
      Algorithm::Ec(curve) => lc_public(curve.agreement(), bytes)?,
      Algorithm::X25519 => lc_public(&agreement::X25519, bytes)?,
      Algorithm::Ed25519 => {
        let key = Ed25519KeyPair::from_seed_unchecked(bytes).map_err(|_| Malformed)?;
        key.public_key().as_ref().to_vec()
      },
      Algorithm::MlDsa(kind) => {
        let key = PqdsaKeyPair::from_seed(kind.signing(), bytes).map_err(|_| Malformed)?;
        key.public_key().as_ref().to_vec()
      },
      Algorithm::Kem(kem) => kem.public_of(bytes)?,
    };
    Ok(Self::made(algorithm, public, Some(bytes.to_vec())))
  }

  /// One nobody has had before.
  pub fn generate(algorithm: Algorithm) -> Answer<Self> {
    let made = match algorithm {
      Algorithm::Rsa => return Err(NotFor),
      Algorithm::Ec(curve) => {
        let key = agreement::PrivateKey::generate(curve.agreement()).map_err(|_| Malformed)?;
        let private: aws_lc_rs::encoding::EcPrivateKeyBin<'_> = key.as_be_bytes().map_err(|_| Malformed)?;
        private.as_ref().to_vec()
      },
      _ => super::random::bytes(algorithm.private_length().unwrap_or(32)),
    };
    Self::from_private(algorithm, &made)
  }

  pub fn generate_rsa(bits: u32, exponent: u64) -> Answer<Self> {
    let size = match bits {
      2048 => Some(rsa::KeySize::Rsa2048),
      3072 => Some(rsa::KeySize::Rsa3072),
      4096 => Some(rsa::KeySize::Rsa4096),
      8192 => Some(rsa::KeySize::Rsa8192),
      _ => None,
    };
    if let Some(size) = size.filter(|_| exponent == 0x10001) {
      let key = rsa::KeyPair::generate(size).map_err(|_| Malformed)?;
      let whole = key.as_der().map_err(|_| Malformed)?;
      return Self::read_pkcs8(whole.as_ref());
    }
    let made = by_hand::generate(bits as usize, exponent);
    let [n, e, secrets @ ..] = made.ok_or(Unsupported("RSA keys have from 512 to 16384 bits and an odd exponent"))?;
    Self::from_rsa_numbers(&n, &e, &secrets)
  }

  /// A key the library does not take: a short one, or one with another exponent.
  fn own_rsa(bytes: &[u8]) -> Answer<Self> {
    let (content, _) = der::expect(bytes, der::SEQUENCE).ok_or(Malformed)?;
    let parts = der::elements(content).ok_or(Malformed)?;
    let [_, (der::INTEGER, n), (der::INTEGER, e), ..] = parts[..] else {
      return Err(Malformed);
    };
    let public = Self::from_rsa_numbers(der::magnitude(n), der::magnitude(e), &[])?;
    let pair = Self::made(Algorithm::Rsa, public.public, Some(bytes.to_vec()));
    if pair.numbers()?.fit() {
      Ok(pair)
    } else {
      Err(Malformed)
    }
  }

  // ---- reading

  /// `SubjectPublicKeyInfo`
  pub fn read_spki(input: &[u8]) -> Answer<Self> {
    let (content, rest) = der::expect(input, der::SEQUENCE).ok_or(Malformed)?;
    let parts = der::elements(content).filter(|_| rest.is_empty()).ok_or(Malformed)?;
    let [(der::SEQUENCE, identifier), (der::BIT_STRING, key)] = parts.as_slice() else {
      return Err(Malformed);
    };
    Self::from_public(Algorithm::read(identifier)?, der::unbits(key).ok_or(Malformed)?)
  }

  /// `PrivateKeyInfo`
  pub fn read_pkcs8(input: &[u8]) -> Answer<Self> {
    let (content, rest) = der::expect(input, der::SEQUENCE).ok_or(Malformed)?;
    let parts = der::elements(content).filter(|_| rest.is_empty()).ok_or(Malformed)?;
    let [
      (der::INTEGER, _),
      (der::SEQUENCE, identifier),
      (der::OCTET_STRING, key),
      ..,
    ] = parts.as_slice()
    else {
      return Err(Malformed);
    };
    let algorithm = Algorithm::read(identifier)?;
    match algorithm {
      Algorithm::Rsa => Self::from_private(algorithm, key),
      Algorithm::Ec(curve) => Self::read_sec1(key, Some(curve)),
      Algorithm::Ed25519 | Algorithm::X25519 => {
        let (seed, _) = der::expect(key, der::OCTET_STRING).ok_or(Malformed)?;
        Self::from_private(algorithm, seed)
      },
      Algorithm::MlDsa(_) | Algorithm::Kem(_) => {
        // The seed alone, or the seed and what it expands to. What it expands to
        // alone is no way back to it.
        let (tag, inside, _) = der::read(key).ok_or(Malformed)?;
        match tag {
          0x80 => Self::from_private(algorithm, inside),
          der::SEQUENCE => match der::elements(inside).ok_or(Malformed)?.as_slice() {
            [(der::OCTET_STRING, seed), (der::OCTET_STRING, expanded)] => {
              Self::from_seed_and_expanded(algorithm, seed, expanded)
            },
            _ => Err(Malformed),
          },
          _ => Err(Unsupported("a private key without its seed is not supported")),
        }
      },
    }
  }

  fn from_seed_and_expanded(algorithm: Algorithm, seed: &[u8], expanded: &[u8]) -> Answer<Self> {
    let pair = Self::from_private(algorithm, seed)?;
    let fits = match algorithm {
      Algorithm::MlDsa(kind) => {
        let key = PqdsaKeyPair::from_seed(kind.signing(), seed).map_err(|_| Malformed)?;
        let whole: aws_lc_rs::encoding::PqdsaPrivateKeyRaw<'_> =
          key.private_key().as_raw_bytes().map_err(|_| Malformed)?;
        whole.as_ref() == expanded
      },
      Algorithm::Kem(kem) => kem.expanded(seed)? == expanded,
      _ => false,
    };
    if fits { Ok(pair) } else { Err(Malformed) }
  }

  /// SEC1's `ECPrivateKey`, on the curve that what is around it names, or on its
  /// own.
  pub fn read_sec1(input: &[u8], curve: Option<Curve>) -> Answer<Self> {
    let (content, _) = der::expect(input, der::SEQUENCE).ok_or(Malformed)?;
    let parts = der::elements(content).ok_or(Malformed)?;
    let [(der::INTEGER, [1]), (der::OCTET_STRING, private), more @ ..] = parts.as_slice() else {
      return Err(Malformed);
    };
    let mut curve = curve;
    for (tag, inside) in more {
      if *tag == der::CONTEXT_0 {
        let (oid, _) = der::expect(inside, der::OID).ok_or(Malformed)?;
        let own = Curve::of(oid)?;
        if curve.is_some_and(|curve| curve != own) {
          return Err(Malformed);
        }
        curve = Some(own);
      }
    }
    let curve = curve.ok_or(Malformed)?;
    let private = der::padded(private, curve.width()).ok_or(Malformed)?;
    let pair = Self::from_private(Algorithm::Ec(curve), &private)?;
    for (tag, inside) in more {
      if *tag == der::CONTEXT_1 {
        let (bits, _) = der::expect(inside, der::BIT_STRING).ok_or(Malformed)?;
        if lc_point(curve, der::unbits(bits).ok_or(Malformed)?)? != pair.public {
          return Err(Malformed);
        }
      }
    }
    Ok(pair)
  }

  /// PKCS#1, either half: a private key begins with its version.
  pub fn read_pkcs1(input: &[u8]) -> Answer<Self> {
    let (content, _) = der::expect(input, der::SEQUENCE).ok_or(Malformed)?;
    let parts = der::elements(content).ok_or(Malformed)?;
    if parts.len() >= 9 {
      Self::from_private(Algorithm::Rsa, input)
    } else {
      Self::from_public(Algorithm::Rsa, input)
    }
  }

  /// The key an X.509 certificate is for.
  pub fn read_certificate(input: &[u8]) -> Answer<Self> {
    let (content, _) = der::expect(input, der::SEQUENCE).ok_or(Malformed)?;
    let (inner, _) = der::expect(content, der::SEQUENCE).ok_or(Malformed)?;
    let parts = der::elements(inner).ok_or(Malformed)?;
    let skip = usize::from(matches!(parts.first(), Some((der::CONTEXT_0, _))));
    match parts.get(skip + 5) {
      Some((der::SEQUENCE, key)) => Self::read_spki(&der::tlv(der::SEQUENCE, key)),
      _ => Err(Malformed),
    }
  }

  // ---- writing

  pub fn spki(&self) -> Answer<Vec<u8>> {
    let identifier = self.algorithm.identifier().ok_or(NotFor)?;
    Ok(der::sequence(&[&identifier, &der::bits(&self.public)]))
  }

  pub fn pkcs8(&self) -> Answer<Vec<u8>> {
    let private = self.private.as_ref().ok_or(NotFor)?;
    let identifier = self.algorithm.identifier().ok_or(NotFor)?;
    let key = match self.algorithm {
      Algorithm::Rsa => private.clone(),
      Algorithm::Ec(_) => self.ec_private(private, None),
      Algorithm::Ed25519 | Algorithm::X25519 => der::tlv(der::OCTET_STRING, private),
      Algorithm::MlDsa(_) | Algorithm::Kem(_) => der::tlv(0x80, private),
    };
    Ok(der::sequence(&[
      &der::tlv(der::INTEGER, &[0]),
      &identifier,
      &der::tlv(der::OCTET_STRING, &key),
    ]))
  }

  fn ec_private(&self, private: &[u8], curve: Option<Curve>) -> Vec<u8> {
    let curve = curve.map_or_else(Vec::new, |curve| {
      der::tlv(der::CONTEXT_0, &der::tlv(der::OID, curve.oid()))
    });
    der::sequence(&[
      &der::tlv(der::INTEGER, &[1]),
      &der::tlv(der::OCTET_STRING, private),
      &curve,
      &der::tlv(der::CONTEXT_1, &der::bits(&self.public)),
    ])
  }

  pub fn sec1(&self) -> Answer<Vec<u8>> {
    match (self.algorithm, &self.private) {
      (Algorithm::Ec(curve), Some(private)) => Ok(self.ec_private(private, Some(curve))),
      _ => Err(NotFor),
    }
  }

  // ---- RSA's numbers

  /// The modulus and the exponent, with no zeros before them.
  pub fn rsa_numbers(&self) -> Option<(&[u8], &[u8])> {
    let (content, _) = der::expect(&self.public, der::SEQUENCE)?;
    match (self.algorithm, der::elements(content)?.as_slice()) {
      (Algorithm::Rsa, [(_, n), (_, e)]) => Some((der::magnitude(n), der::magnitude(e))),
      _ => None,
    }
  }

  /// `d`, `p`, `q`, `dp`, `dq` and `qi`.
  pub fn rsa_secrets(&self) -> Option<Vec<&[u8]>> {
    let (content, _) = der::expect(self.private.as_ref()?, der::SEQUENCE)?;
    let parts = der::elements(content)?;
    Some(parts.iter().skip(3).map(|(_, number)| der::magnitude(number)).collect())
  }

  pub fn modulus_bits(&self) -> u32 {
    let n = self.rsa_numbers().map_or(&[][..], |(n, _)| n);
    let bits = u32::try_from(n.len() * 8).unwrap_or(u32::MAX);
    bits - n.first().map_or(0, |first| first.leading_zeros())
  }

  /// RSA without padding: a number that everybody can turn back.
  pub fn raw_public(&self, data: &[u8]) -> Answer<Vec<u8>> {
    let (n, e) = self.rsa_numbers().ok_or(NotFor)?;
    Ok(Modulus::new(n).ok_or(Malformed)?.power(data, e))
  }

  /// And one that only the holder of the private key can.
  pub fn raw_private(&self, data: &[u8]) -> Answer<Vec<u8>> {
    self.numbers()?.private(data).ok_or(Malformed)
  }

  /// From the numbers of a JWK: `n` and `e`, and then none or all of the secrets.
  pub fn from_rsa_numbers(n: &[u8], e: &[u8], secrets: &[Vec<u8>]) -> Answer<Self> {
    let (n, e) = (der::unsigned(n), der::unsigned(e));
    if secrets.is_empty() {
      return Self::from_public(Algorithm::Rsa, &der::sequence(&[&n, &e]));
    }
    let mut parts = vec![der::tlv(der::INTEGER, &[0]), n, e];
    parts.extend(secrets.iter().map(|secret| der::unsigned(secret)));
    Self::from_private(Algorithm::Rsa, &der::tlv(der::SEQUENCE, &parts.concat()))
  }

  // ---- signatures

  fn signer(&self) -> Answer<&Signer> {
    if let Some(signer) = self.signer.get() {
      return Ok(signer);
    }
    let private = self.private.as_ref().ok_or(NotFor)?;
    let made = match self.algorithm {
      Algorithm::Rsa => Signer::Rsa(rsa::KeyPair::from_der(private).map_err(|_| Malformed)?),
      Algorithm::Ec(curve) => Signer::Ec(self.ecdsa(curve)?),
      Algorithm::Ed25519 => Signer::Ed25519(Ed25519KeyPair::from_seed_unchecked(private).map_err(|_| Malformed)?),
      Algorithm::MlDsa(kind) => Signer::MlDsa(PqdsaKeyPair::from_seed(kind.signing(), private).map_err(|_| Malformed)?),
      _ => return Err(NotFor),
    };
    Ok(self.signer.get_or_init(|| made))
  }

  fn ecdsa(&self, curve: Curve) -> Answer<EcdsaKeyPair> {
    let private = self.private.as_ref().ok_or(NotFor)?;
    EcdsaKeyPair::from_private_key_and_public_key(curve.signing(), private, &self.public).map_err(|_| Malformed)
  }

  /// Whether it signs messages as they are, not digests of them.
  pub fn signs_messages(&self) -> bool {
    matches!(self.algorithm, Algorithm::Ed25519 | Algorithm::MlDsa(_))
  }

  pub fn sign_message(&self, message: &[u8]) -> Answer<Vec<u8>> {
    match self.signer()? {
      Signer::Ed25519(key) => Ok(key.sign(message).as_ref().to_vec()),
      Signer::MlDsa(key) => {
        let mut signature = vec![0; key.algorithm().signature_len()];
        key.sign(message, &mut signature).map_err(|_| Malformed)?;
        Ok(signature)
      },
      Signer::Rsa(_) | Signer::Ec(_) => Err(NotFor),
    }
  }

  pub fn verify_message(&self, message: &[u8], signature: &[u8]) -> Answer<bool> {
    let algorithm: &'static dyn lc::VerificationAlgorithm = match self.algorithm {
      Algorithm::Ed25519 => &lc::ED25519,
      Algorithm::MlDsa(kind) => kind.verifying(),
      _ => return Err(NotFor),
    };
    let key = lc::UnparsedPublicKey::new(algorithm, &self.public);
    Ok(key.verify(message, signature).is_ok())
  }

  /// Sign a digest made with `kind`: RSA by PKCS#1 or PSS, or ECDSA, whose
  /// signature is its two numbers side by side.
  /// The numbers of an RSA key with its secrets.
  fn numbers(&self) -> Answer<by_hand::Numbers<'_>> {
    let (n, e) = self.rsa_numbers().ok_or(NotFor)?;
    let secrets = self.rsa_secrets().ok_or(NotFor)?;
    let secrets = secrets.try_into().map_err(|_| Malformed)?;
    Ok(by_hand::Numbers { n, e, secrets })
  }

  /// With a curve, only as many bits of a digest count as the curve has, so that one
  /// of any length can stand as one of that which the library has for it.
  fn cut_to(curve: Curve, digest: &[u8]) -> Vec<u8> {
    let length = curve.digest().length().unwrap_or(0);
    let least = length.saturating_sub(digest.len());
    let kept = &digest[..digest.len().min(length)];
    [&vec![0; least][..], kept].concat()
  }

  pub fn sign_digest(&self, kind: Kind, digest: &[u8], pss: Option<Pss>) -> Answer<Vec<u8>> {
    if let Algorithm::Ec(curve) = self.algorithm {
      let Signer::Ec(key) = self.signer()? else {
        return Err(NotFor);
      };
      let digest = imported(curve.digest(), &Self::cut_to(curve, digest))?;
      return Ok(key.sign_digest(&digest).map_err(|_| Malformed)?.as_ref().to_vec());
    }
    if self.algorithm != Algorithm::Rsa {
      return Err(NotFor);
    }
    let is_common = pss.is_none_or(|pss| pss.mask == kind && pss.salt == kind.length());
    let padding: Option<&'static RsaSignatureEncoding> = match (kind, pss.is_some()) {
      (Kind::Sha256, false) => Some(&lc::RSA_PKCS1_SHA256),
      (Kind::Sha384, false) => Some(&lc::RSA_PKCS1_SHA384),
      (Kind::Sha512, false) => Some(&lc::RSA_PKCS1_SHA512),
      (Kind::Sha256, true) => Some(&lc::RSA_PSS_SHA256),
      (Kind::Sha384, true) => Some(&lc::RSA_PSS_SHA384),
      (Kind::Sha512, true) => Some(&lc::RSA_PSS_SHA512),
      _ => None,
    };
    if let (true, Some(padding), Ok(Signer::Rsa(key))) = (is_common, padding, self.signer()) {
      let mut signature = vec![0; key.public_modulus_len()];
      key
        .sign_digest(padding, &imported(kind, digest)?, &mut signature)
        .map_err(|_| Malformed)?;
      return Ok(signature);
    }
    let numbers = self.numbers()?;
    let bits = self.modulus_bits() as usize;
    let padded = match pss {
      None => by_hand::pkcs1(kind, digest, numbers.n.len()),
      Some(pss) => by_hand::pss(kind, pss.mask, digest, pss.salt.unwrap_or(digest.len()), bits),
    };
    numbers.private(&padded.ok_or(NoRoom)?).ok_or(Malformed)
  }

  pub fn verify_digest(&self, kind: Kind, digest: &[u8], signature: &[u8], pss: Option<Pss>) -> Answer<bool> {
    if let Algorithm::Ec(curve) = self.algorithm {
      let how = curve.verifying();
      let key = ParsedPublicKey::new(how, &self.public).map_err(|_| OTHER_DIGEST)?;
      let digest = imported(curve.digest(), &Self::cut_to(curve, digest))?;
      return Ok(key.verify_digest_sig(&digest, signature).is_ok());
    }
    let (n, e) = self.rsa_numbers().ok_or(NotFor)?;
    let is_common = pss.is_none_or(|pss| pss.mask == kind && pss.salt.is_none_or(|salt| Some(salt) == kind.length()));
    let how: Option<&'static RsaParameters> = match (kind, pss.is_some()) {
      (Kind::Sha1, false) => Some(&lc::RSA_PKCS1_1024_8192_SHA1_FOR_LEGACY_USE_ONLY),
      (Kind::Sha256, false) => Some(&lc::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY),
      (Kind::Sha384, false) => Some(&lc::RSA_PKCS1_2048_8192_SHA384),
      (Kind::Sha512, false) => Some(&lc::RSA_PKCS1_1024_8192_SHA512_FOR_LEGACY_USE_ONLY),
      (Kind::Sha256, true) => Some(&lc::RSA_PSS_2048_8192_SHA256),
      (Kind::Sha384, true) => Some(&lc::RSA_PSS_2048_8192_SHA384),
      (Kind::Sha512, true) => Some(&lc::RSA_PSS_2048_8192_SHA512),
      _ => None,
    };
    if let Some(how) = how.filter(|_| is_common)
      && let Ok(key) = ParsedPublicKey::new(how, &self.public)
      && key.verify_digest_sig(&imported(kind, digest)?, signature).is_ok()
    {
      return Ok(true);
    }
    // One it does not take may be of a key or of a salt it does not know.
    let modulus = Modulus::new(n).ok_or(Malformed)?;
    if signature.len() != n.len() || signature >= n {
      return Ok(false);
    }
    let opened = modulus.power(signature, e);
    Ok(match pss {
      None => by_hand::pkcs1(kind, digest, n.len()).ok_or(NoRoom)? == opened,
      Some(pss) => by_hand::is_pss(kind, pss.mask, digest, pss.salt, self.modulus_bits() as usize, &opened),
    })
  }

  // ---- secrets

  /// What this private key and that public one have in common.
  pub fn agree(&self, other: &Self) -> Answer<Vec<u8>> {
    if self.algorithm != other.algorithm {
      return Err(Malformed);
    }
    let algorithm = match self.algorithm {
      Algorithm::Ec(curve) => curve.agreement(),
      Algorithm::X25519 => &agreement::X25519,
      _ => return Err(NotFor),
    };
    let private = self.private.as_ref().ok_or(NotFor)?;
    let own = kept(&self.readers.agree, || {
      agreement::PrivateKey::from_private_key(algorithm, private).map_err(|_| Malformed)
    })?;
    agree_with(own, algorithm, &other.public)
  }

  /// RSA with the padding of PKCS #1 v1.5.
  pub fn encrypt_pkcs1(&self, data: &[u8]) -> Answer<Vec<u8>> {
    let Ok(key) = rsa::PublicEncryptingKey::from_der(&self.spki()?) else {
      return self.raw_public(&self.filled(data)?);
    };
    let key = rsa::Pkcs1PublicEncryptingKey::new(key).map_err(|_| Malformed)?;
    let mut out = vec![0; key.ciphertext_size()];
    Ok(key.encrypt(data, &mut out).map_err(|_| Malformed)?.to_vec())
  }

  /// A message with random bytes before it, none of them zero.
  fn filled(&self, data: &[u8]) -> Answer<Vec<u8>> {
    let (n, _) = self.rsa_numbers().ok_or(NotFor)?;
    let filling = n.len().checked_sub(data.len() + 3).filter(|filling| *filling >= 8);
    let mut filling = super::random::bytes(filling.ok_or(Malformed)?);
    for byte in &mut filling {
      while *byte == 0 {
        *byte = super::random::bytes(1)[0];
      }
    }
    Ok([&[0, 2], &filling[..], &[0], data].concat())
  }

  /// What RSA with the padding of PKCS #1 v1.5 gives for `sent`.
  ///
  /// Whoever can send messages and learn which had good padding can read any other,
  /// so one that has none is not refused: it gives bytes that are always the same for
  /// it, and that nobody without the key can tell from a message.
  pub fn decrypt_pkcs1(&self, sent: &[u8]) -> Answer<Vec<u8>> {
    let opened = self.raw_private(sent)?;
    let secret = self.private.as_ref().ok_or(NotFor)?;
    let mut mac = Mac::new(Kind::Sha256, &digest(Kind::Sha256, secret)).map_err(|_| Malformed)?;
    mac.update(sent);
    let seed = mac.finish();
    let most = opened.len() - 11;
    let made_up = hkdf(Kind::Sha256, &seed, &[], b"message", opened.len()).ok_or(Malformed)?;
    let made_up_length = usize::from(u16::from_be_bytes([seed[0], seed[1]])) % (most + 1);
    // Which of the two it is shows in nothing but how long it is and what it says.
    let mut wrong = opened[0] | (opened[1] ^ 2);
    let (mut looking, mut end) = (0xffu8, 0usize);
    for (at, byte) in opened.iter().enumerate().skip(2) {
      let is_zero = (u16::from(*byte).wrapping_sub(1) >> 8).to_be_bytes()[1];
      let found = looking & is_zero;
      end |= at & usize::from(found).wrapping_mul(usize::MAX / 0xff);
      if at < 10 {
        wrong |= is_zero;
      }
      looking &= !is_zero;
    }
    wrong |= looking;
    let is_wrong = usize::from((u16::from(wrong).wrapping_sub(1) >> 8).to_be_bytes()[1] ^ 0xff);
    let take = std::hint::black_box(is_wrong.wrapping_mul(usize::MAX / 0xff));
    let length = (made_up_length & take) | (opened.len().wrapping_sub(end + 1) & !take);
    let byte_mask = take.to_be_bytes()[0];
    let either: Vec<u8> = opened
      .iter()
      .zip(&made_up)
      .map(|(opened, made_up)| (made_up & byte_mask) | (opened & !byte_mask))
      .collect();
    Ok(either[either.len() - length..].to_vec())
  }

  fn opener(&self) -> Answer<rsa::PrivateDecryptingKey> {
    rsa::PrivateDecryptingKey::from_pkcs8(&self.pkcs8()?).map_err(|_| Malformed)
  }

  /// RSA-OAEP, with a mask made with `by`.
  pub fn encrypt(&self, kind: Kind, by: Kind, label: &[u8], data: &[u8]) -> Answer<Vec<u8>> {
    let spki = self.spki()?;
    let (Some(how), true, Ok(key)) = (oaep(kind), by == kind, rsa::PublicEncryptingKey::from_der(&spki)) else {
      let (n, _) = self.rsa_numbers().ok_or(NotFor)?;
      let padded = by_hand::oaep(kind, by, label, data, n.len()).ok_or(Malformed)?;
      return self.raw_public(&padded);
    };
    let key = rsa::OaepPublicEncryptingKey::new(key).map_err(|_| Malformed)?;
    let mut out = vec![0; key.ciphertext_size()];
    let label = Some(label).filter(|label| !label.is_empty());
    let out = key.encrypt(how, data, &mut out, label).map_err(|_| Malformed)?;
    Ok(out.to_vec())
  }

  pub fn decrypt(&self, kind: Kind, by: Kind, label: &[u8], sent: &[u8]) -> Answer<Vec<u8>> {
    let read = || rsa::OaepPrivateDecryptingKey::new(self.opener()?).map_err(|_| Malformed);
    let how = oaep(kind).filter(|_| by == kind);
    let Some((how, key)) = how.and_then(|how| Some((how, kept(&self.readers.oaep, read).ok()?))) else {
      let (n, _) = self.rsa_numbers().ok_or(NotFor)?;
      if sent.len() != n.len() || sent >= n {
        return Err(Malformed);
      }
      return by_hand::from_oaep(kind, by, label, &self.raw_private(sent)?).ok_or(Malformed);
    };
    let mut out = vec![0; key.min_output_size()];
    let label = Some(label).filter(|label| !label.is_empty());
    let out = key.decrypt(how, sent, &mut out, label).map_err(|_| Malformed)?;
    Ok(out.to_vec())
  }
}

fn oaep(kind: Kind) -> Option<&'static rsa::OaepAlgorithm> {
  match kind {
    Kind::Sha1 => Some(&rsa::OAEP_SHA1_MGF1SHA1),
    Kind::Sha256 => Some(&rsa::OAEP_SHA256_MGF1SHA256),
    Kind::Sha384 => Some(&rsa::OAEP_SHA384_MGF1SHA384),
    Kind::Sha512 => Some(&rsa::OAEP_SHA512_MGF1SHA512),
    _ => None,
  }
}

fn imported(kind: Kind, digest: &[u8]) -> Answer<lcd::Digest> {
  let algorithm = kind.lc().ok_or(OTHER_DIGEST)?;
  lcd::Digest::import_less_safe(digest, algorithm).map_err(|_| Malformed)
}

/// The secret of a private key and another's public one. One that is all zeros
/// is none: whoever sent such a key knows it, whatever the other half is.
pub(super) fn agree(algorithm: &'static agreement::Algorithm, private: &[u8], public: &[u8]) -> Answer<Vec<u8>> {
  let private = agreement::PrivateKey::from_private_key(algorithm, private).map_err(|_| Malformed)?;
  agree_with(&private, algorithm, public)
}

fn agree_with(
  private: &agreement::PrivateKey,
  algorithm: &'static agreement::Algorithm,
  public: &[u8],
) -> Answer<Vec<u8>> {
  let public = agreement::UnparsedPublicKey::new(algorithm, public);
  let secret = agreement::agree(private, public, Malformed, |secret| Ok(secret.to_vec()))?;
  if secret.iter().all(|byte| *byte == 0) {
    return Err(Malformed);
  }
  Ok(secret)
}

/// An ECDSA signature as DER, from its two numbers side by side.
pub(crate) fn ecdsa_to_der(fixed: &[u8]) -> Vec<u8> {
  let (r, s) = fixed.split_at(fixed.len() / 2);
  der::sequence(&[&der::unsigned(r), &der::unsigned(s)])
}

/// And back; `None` for what is no signature on a curve this wide.
pub(crate) fn ecdsa_from_der(signature: &[u8], width: usize) -> Option<Vec<u8>> {
  let (content, rest) = der::expect(signature, der::SEQUENCE)?;
  match der::elements(content)?.as_slice() {
    [(der::INTEGER, r), (der::INTEGER, s)] if rest.is_empty() => {
      Some([der::padded(r, width)?, der::padded(s, width)?].concat())
    },
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn ecdsa_signatures_convert_both_ways() {
    let fixed: Vec<u8> = (0u8..64).map(|i| if i == 0 || i == 32 { 0x80 } else { i }).collect();
    assert_eq!(ecdsa_from_der(&ecdsa_to_der(&fixed), 32), Some(fixed));
    let short = [vec![0u8; 31], vec![1u8], vec![0u8; 31], vec![2u8]].concat();
    assert_eq!(ecdsa_from_der(&ecdsa_to_der(&short), 32), Some(short));
  }

  #[test]
  fn a_malformed_der_signature_is_no_signature() {
    assert_eq!(ecdsa_from_der(b"garbage", 32), None);
    assert_eq!(ecdsa_from_der(&[der::SEQUENCE, 0], 32), None);
    let oversized = der::sequence(&[&der::unsigned(&[1u8; 33]), &der::unsigned(&[1])]);
    assert_eq!(ecdsa_from_der(&oversized, 32), None);
  }

  #[test]
  fn every_kind_of_key_reads_what_it_writes() {
    let curves = Curve::ALL.into_iter().map(Algorithm::Ec);
    let lattice = MlDsa::ALL.into_iter().map(Algorithm::MlDsa);
    let kems = Kem::ALL.into_iter().map(Algorithm::Kem);
    let all = [Algorithm::Ed25519, Algorithm::X25519].into_iter();
    for algorithm in all.chain(curves).chain(lattice).chain(kems) {
      let pair = Pair::generate(algorithm).expect("generated");
      assert!(Pair::from_public(algorithm, &pair.public).expect("public") == pair.public_half());
      if algorithm.oid().is_none() {
        continue;
      }
      let spki = pair.spki().expect("spki");
      assert!(
        Pair::read_spki(&spki).expect("read") == pair.public_half(),
        "{algorithm:?}"
      );
      let pkcs8 = pair.pkcs8().expect("pkcs8");
      assert!(Pair::read_pkcs8(&pkcs8).expect("read") == pair, "{algorithm:?}");
      assert!(Pair::read_pkcs8(&pkcs8[..pkcs8.len() - 1]).is_err());
    }
  }
}
