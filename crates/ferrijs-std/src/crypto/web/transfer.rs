//! Keys on their way in and out: `importKey` and `exportKey`, and what wrapping
//! and deriving share with them.

use std::sync::Arc;

use rquickjs::{Ctx, Object, Result, Value};

use super::key::{CryptoKey, Made, Stuff, usage_list};
use super::names::{Asked, Name, USAGES, source_bytes, truthy};
use crate::crypto::digest::Kind;
use crate::crypto::pair::{Algorithm, Pair};
use crate::crypto::{jwk, pair::Curve};
use crate::encoding::bytes_to_b64_url_safe_string;
use crate::exceptions::DOMException;
use crate::node::check;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
  Raw,
  Spki,
  Pkcs8,
  Jwk,
  RawSecret,
  RawPublic,
  RawSeed,
}

const FORMATS: [(&str, Format); 7] = [
  ("raw", Format::Raw),
  ("spki", Format::Spki),
  ("pkcs8", Format::Pkcs8),
  ("jwk", Format::Jwk),
  ("raw-secret", Format::RawSecret),
  ("raw-public", Format::RawPublic),
  ("raw-seed", Format::RawSeed),
];

impl Format {
  pub fn named(text: &str) -> Option<Self> {
    FORMATS
      .iter()
      .find(|(name, _)| *name == text)
      .map(|(_, format)| *format)
  }

  fn text(self) -> &'static str {
    FORMATS
      .iter()
      .find(|(_, format)| *format == self)
      .map_or("", |(name, _)| name)
  }
}

pub(super) fn data_error(ctx: &Ctx<'_>, message: &str) -> rquickjs::Error {
  DOMException::data_error(ctx, message)
}

fn unsupported_usage(ctx: &Ctx<'_>, name: Name) -> rquickjs::Error {
  DOMException::syntax_error(ctx, format!("Unsupported key usage for {} key", name.text()))
}

/// Refuse the uses that no such key has: of either half, or of the one it is.
pub(super) fn check_usages(ctx: &Ctx<'_>, name: Name, usages: u16, is_public: Option<bool>) -> Result<()> {
  let (public, private) = name.usages();
  let allowed = match is_public {
    None => public | private,
    Some(true) => public,
    Some(false) => private,
  };
  if usages & !allowed != 0 {
    return Err(unsupported_usage(ctx, name));
  }
  Ok(())
}

/// What a key comes in as: bytes, or an object that has its parts.
pub(super) enum Data<'js> {
  Bytes(Vec<u8>),
  Jwk(Object<'js>),
}

pub(super) fn read_data<'js>(ctx: &Ctx<'js>, format: Format, value: &Value<'js>) -> Result<Data<'js>> {
  let bytes = source_bytes(value)?;
  if format == Format::Jwk {
    if let Some(object) = value.as_object().filter(|_| bytes.is_none() && value.is_object()) {
      return Ok(Data::Jwk(object.clone()));
    }
    return Err(check::invalid_type(ctx, "keyData", "an instance of JsonWebKey", value));
  }
  match bytes {
    Some(bytes) => Ok(Data::Bytes(bytes)),
    None => Err(check::invalid_type(
      ctx,
      "keyData",
      "an instance of BufferSource",
      value,
    )),
  }
}

/// The JOSE name of an algorithm, where it has one that a key must agree with.
fn jose_name(name: Name, hash: Option<Kind>, bits: usize) -> Option<String> {
  let digits = match hash {
    Some(Kind::Sha1) => "1",
    Some(Kind::Sha256) => "256",
    Some(Kind::Sha384) => "384",
    Some(Kind::Sha512) => "512",
    _ => "",
  };
  Some(match name {
    Name::AesCbc => format!("A{bits}CBC"),
    Name::AesCtr => format!("A{bits}CTR"),
    Name::AesGcm => format!("A{bits}GCM"),
    Name::AesKw => format!("A{bits}KW"),
    Name::ChaCha => "C20P".to_owned(),
    Name::Hmac => format!("HS{digits}"),
    Name::RsaPkcs1 => format!("RS{digits}"),
    Name::RsaPss => format!("PS{digits}"),
    Name::RsaOaep if digits == "1" => "RSA-OAEP".to_owned(),
    Name::RsaOaep => format!("RSA-OAEP-{digits}"),
    Name::Ed25519 => "Ed25519".to_owned(),
    _ => return None,
  })
}

/// What every JWK is held to, whatever key it has.
fn check_jwk<'js>(ctx: &Ctx<'js>, key: &Object<'js>, name: Name, extractable: bool, usages: u16) -> Result<()> {
  let (kind, used_for) = match name {
    Name::RsaOaep => ("RSA", "enc"),
    Name::RsaPkcs1 | Name::RsaPss => ("RSA", "sig"),
    Name::Ecdsa => ("EC", "sig"),
    Name::Ecdh => ("EC", "enc"),
    Name::Ed25519 => ("OKP", "sig"),
    Name::X25519 => ("OKP", "enc"),
    Name::MlDsa(_) => ("AKP", "sig"),
    Name::Kem(_) => ("AKP", "enc"),
    Name::Hmac => ("oct", "sig"),
    _ => ("oct", "enc"),
  };
  if jwk::string(key, "kty").as_deref() != Some(kind) {
    return Err(data_error(ctx, "Invalid JWK \"kty\" Parameter"));
  }
  if usages != 0 && jwk::string(key, "use").is_some_and(|given| given != used_for) {
    return Err(data_error(ctx, "Invalid JWK \"use\" Parameter"));
  }
  let operations: Value<'js> = key.get("key_ops")?;
  if let Some(operations) = operations.as_array() {
    let mut seen = Vec::new();
    for operation in operations.iter::<Value<'js>>() {
      let operation = crate::node::render::text_of(&operation?)?;
      if seen.contains(&operation) {
        return Err(data_error(ctx, "Duplicate key operation"));
      }
      seen.push(operation);
    }
    let missing = |(bit, usage): (usize, &&str)| usages & (1 << bit) != 0 && !seen.iter().any(|seen| seen == usage);
    if USAGES.iter().enumerate().any(missing) {
      return Err(data_error(ctx, "Key operations and usage mismatch"));
    }
  }
  let may: Value<'js> = key.get("ext")?;
  if extractable && !may.is_undefined() && !truthy(&may)? {
    return Err(data_error(ctx, "JWK \"ext\" Parameter and extractable mismatch"));
  }
  Ok(())
}

const OTHER_ALGORITHM: &str = "JWK \"alg\" does not match the requested algorithm";
const INVALID: &str = "Invalid keyData";

/// Leave only the first `bits` of a key.
pub(super) fn cut(bytes: &mut Vec<u8>, bits: u32) {
  bytes.truncate(bits.div_ceil(8) as usize);
  if let Some(last) = bytes.last_mut().filter(|_| !bits.is_multiple_of(8)) {
    *last &= u8::MAX << (8 - bits % 8);
  }
}

/// `importKey`, once its arguments are what they should be.
pub(super) fn import<'js>(
  ctx: &Ctx<'js>,
  format: Format,
  data: Data<'js>,
  asked: &Asked,
  extractable: bool,
  usages: u16,
) -> Result<Made> {
  let name = asked.name();
  let made = if name.is_pair() {
    import_pair(ctx, format, data, asked, extractable, usages)?
  } else {
    import_secret(ctx, format, data, asked, extractable, usages)?
  };
  let kind = match &made.stuff {
    Stuff::Secret(_) => "secret",
    Stuff::Pair(pair) if pair.is_private() => "private",
    Stuff::Pair(_) => return Ok(made),
  };
  if usages == 0 {
    let message = format!("Usages cannot be empty when importing a {kind} key.");
    return Err(DOMException::syntax_error(ctx, message));
  }
  Ok(made)
}

fn no_format(ctx: &Ctx<'_>, name: Name, format: Format) -> rquickjs::Error {
  let message = format!("Unable to import {} using {} format", name.text(), format.text());
  DOMException::not_supported_error(ctx, message)
}

fn import_secret<'js>(
  ctx: &Ctx<'js>,
  format: Format,
  data: Data<'js>,
  asked: &Asked,
  extractable: bool,
  usages: u16,
) -> Result<Made> {
  let name = asked.name();
  let derives = matches!(name, Name::Hkdf | Name::Pbkdf2);
  match format {
    Format::RawSecret => {},
    Format::Raw if name != Name::ChaCha => {},
    Format::Jwk if !derives => {},
    _ => return Err(no_format(ctx, name, format)),
  }
  check_usages(ctx, name, usages, None)?;
  if derives && extractable {
    let message = format!("{} keys are not extractable", name.text());
    return Err(DOMException::syntax_error(ctx, message));
  }
  let (mut bytes, said) = match data {
    Data::Bytes(bytes) => (bytes, None),
    Data::Jwk(key) => {
      check_jwk(ctx, &key, name, extractable, usages)?;
      let bytes = jwk::part(&key, "k").ok_or_else(|| data_error(ctx, INVALID))?;
      (bytes, jwk::string(&key, "alg"))
    },
  };
  let bits = bytes.len() * 8;
  let fits = match name {
    Name::Hmac => {
      if bits == 0 {
        return Err(data_error(ctx, "Zero-length key is not supported"));
      }
      asked
        .length
        .is_none_or(|length| (bits - 7..=bits).contains(&(length as usize)))
    },
    Name::ChaCha => bits == 256,
    _ if derives => true,
    _ => matches!(bits, 128 | 192 | 256),
  };
  if !fits {
    return Err(data_error(ctx, "Invalid key length"));
  }
  if said.is_some_and(|said| jose_name(name, asked.hash, bits).is_some_and(|own| own != said)) {
    return Err(data_error(ctx, OTHER_ALGORITHM));
  }
  if let Some(length) = asked.length.filter(|_| name == Name::Hmac) {
    cut(&mut bytes, length);
  }
  Ok(Made::new(asked, Stuff::Secret(bytes.into()), extractable, usages))
}

fn import_pair<'js>(
  ctx: &Ctx<'js>,
  format: Format,
  data: Data<'js>,
  asked: &Asked,
  extractable: bool,
  usages: u16,
) -> Result<Made> {
  let name = asked.name();
  let algorithm = name
    .algorithm(asked.curve)
    .ok_or_else(|| no_format(ctx, name, format))?;
  let lattice = matches!(name, Name::MlDsa(_) | Name::Kem(_));
  let written = match name {
    Name::Kem(kem) => kem.oid().is_some(),
    _ => true,
  };
  let is_public = match (format, &data) {
    (Format::Raw, _) if !lattice && !name.is_rsa() => true,
    (Format::RawPublic, _) if !name.is_rsa() => true,
    (Format::RawSeed, _) if lattice => false,
    (Format::Spki, _) if written => true,
    (Format::Pkcs8, _) if written => false,
    (Format::Jwk, Data::Jwk(key)) => {
      check_jwk(ctx, key, name, extractable, usages)?;
      !jwk::has(key, if lattice { "priv" } else { "d" })
    },
    _ => return Err(no_format(ctx, name, format)),
  };
  check_usages(ctx, name, usages, Some(is_public))?;
  let read = match data {
    Data::Jwk(key) => {
      check_jwk_algorithm(ctx, &key, asked, algorithm)?;
      jwk::read(&key, algorithm)
    },
    Data::Bytes(bytes) => match format {
      Format::Spki => Pair::read_spki(&bytes),
      Format::Pkcs8 => Pair::read_pkcs8(&bytes),
      Format::RawSeed => Pair::from_private(algorithm, &bytes),
      _ => Pair::from_public(algorithm, &bytes),
    }
    .ok(),
  };
  let pair = read
    .filter(|pair| pair.algorithm == algorithm)
    .ok_or_else(|| data_error(ctx, INVALID))?;
  Ok(Made::new(asked, Stuff::Pair(Arc::new(pair)), extractable, usages))
}

fn check_jwk_algorithm<'js>(ctx: &Ctx<'js>, key: &Object<'js>, asked: &Asked, algorithm: Algorithm) -> Result<()> {
  let name = asked.name();
  let (said, curve) = (jwk::string(key, "alg"), jwk::string(key, "crv"));
  match algorithm {
    Algorithm::Ec(own) => {
      if curve.as_deref() != Some(own.name()) {
        return Err(data_error(ctx, "JWK \"crv\" does not match the requested algorithm"));
      }
      let signs = match own {
        Curve::P256 => "ES256",
        Curve::P384 => "ES384",
        Curve::P521 => "ES512",
      };
      if name == Name::Ecdsa && said.is_some_and(|said| said != signs) {
        return Err(data_error(ctx, OTHER_ALGORITHM));
      }
    },
    Algorithm::Ed25519 | Algorithm::X25519 => {
      if curve.as_deref() != Some(name.text()) {
        let message = "JWK \"crv\" Parameter and algorithm name mismatch";
        return Err(data_error(ctx, message));
      }
      if name == Name::Ed25519 && said.is_some_and(|said| said != "Ed25519" && said != "EdDSA") {
        return Err(data_error(ctx, OTHER_ALGORITHM));
      }
    },
    Algorithm::MlDsa(_) | Algorithm::Kem(_) => {
      if said.as_deref() != Some(name.text()) {
        let message = "JWK \"alg\" Parameter and algorithm name mismatch";
        return Err(data_error(ctx, message));
      }
    },
    Algorithm::Rsa => {
      if said.is_some_and(|said| jose_name(name, asked.hash, 0).is_some_and(|own| own != said)) {
        return Err(data_error(ctx, OTHER_ALGORITHM));
      }
    },
  }
  Ok(())
}

/// What a key goes out as.
pub(super) enum Exported<'js> {
  Bytes(Vec<u8>),
  Jwk(Object<'js>),
}

pub(super) fn export<'js>(ctx: &Ctx<'js>, format: Format, key: &CryptoKey<'js>) -> Result<Exported<'js>> {
  let name = key.name;
  if matches!(name, Name::Hkdf | Name::Pbkdf2) {
    let message = format!("{} key export is not supported", name.text());
    return Err(DOMException::not_supported_error(ctx, message));
  }
  if !key.extractable {
    return Err(DOMException::invalid_access_error(ctx, "key is not extractable"));
  }
  let no_such = || {
    let (kind, format) = (key.kind(), format.text());
    let message = format!("Unable to export {} {kind} key using {format} format", name.text());
    DOMException::not_supported_error(ctx, message)
  };
  if format == Format::Jwk {
    let out = Object::new(ctx.clone())?;
    out.set("key_ops", usage_list(ctx, key.usages)?)?;
    out.set("ext", true)?;
    if let Some(alg) = jose_name(name, key.hash, key.secret().len() * 8) {
      out.set("alg", alg)?;
    }
    match &key.stuff {
      Stuff::Secret(bytes) => {
        out.set("kty", "oct")?;
        out.set("k", bytes_to_b64_url_safe_string(bytes))?;
      },
      Stuff::Pair(pair) => jwk::write(&out, pair)?,
    }
    return Ok(Exported::Jwk(out));
  }
  let pair = match (&key.stuff, format) {
    (Stuff::Secret(bytes), Format::RawSecret) => return Ok(Exported::Bytes(bytes.to_vec())),
    (Stuff::Secret(bytes), Format::Raw) if name != Name::ChaCha => return Ok(Exported::Bytes(bytes.to_vec())),
    (Stuff::Secret(_), _) => return Err(no_such()),
    (Stuff::Pair(pair), _) => pair,
  };
  let lattice = matches!(name, Name::MlDsa(_) | Name::Kem(_));
  let (exported, wants_private) = match format {
    Format::Spki => (pair.spki().ok(), false),
    Format::Pkcs8 => (
      pair
        .public_half()
        .spki()
        .ok()
        .and(Some(pair.pkcs8().unwrap_or_default())),
      true,
    ),
    Format::RawPublic | Format::Raw if !(name.is_rsa() || lattice && format == Format::Raw) => {
      (Some(pair.public.clone()), false)
    },
    Format::RawSeed if lattice => (Some(pair.private.clone().unwrap_or_default()), true),
    _ => (None, false),
  };
  let exported = exported.ok_or_else(no_such)?;
  if wants_private != pair.is_private() {
    let half = if wants_private { "private" } else { "public" };
    return Err(DOMException::invalid_access_error(
      ctx,
      format!("Key must be a {half} key"),
    ));
  }
  Ok(Exported::Bytes(exported))
}
