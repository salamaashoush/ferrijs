//! What a `KeyObject` holds, in the encodings that Node reads and writes.

use std::sync::Arc;

use rquickjs::{Ctx, Object};

use super::fault::{Fault, Outcome, PROVIDER};
use crate::crypto::envelope::{self, Locked};
use crate::crypto::jwk;
use crate::crypto::pair::{Algorithm, Pair};
pub(super) use crate::crypto::web::Stuff as Key;
use crate::encoding::{bytes_from_b64, bytes_to_b64_string, bytes_to_b64_url_safe_string};

fn of(pair: Pair) -> Key {
  Key::Pair(Arc::new(pair))
}

/// `asymmetricKeyType`
pub(super) fn type_of(key: &Key) -> Option<String> {
  let Key::Pair(pair) = key else {
    return None;
  };
  Some(match pair.algorithm {
    Algorithm::Rsa => "rsa".to_owned(),
    Algorithm::Ec(_) => "ec".to_owned(),
    Algorithm::Ed25519 => "ed25519".to_owned(),
    Algorithm::X25519 => "x25519".to_owned(),
    Algorithm::MlDsa(kind) => kind.name().to_lowercase(),
    Algorithm::Kem(kem) => kem.name().to_lowercase(),
  })
}

/// The DER of a key in the form that is named, and its PEM label.
pub(super) fn encoded(pair: &Pair, form: &str) -> Option<(Vec<u8>, &'static str)> {
  let written = match (form, &pair.private) {
    ("spki", None) => (pair.spki(), "PUBLIC KEY"),
    ("pkcs8", Some(_)) => (pair.pkcs8(), "PRIVATE KEY"),
    ("sec1", Some(_)) => (pair.sec1(), "EC PRIVATE KEY"),
    ("pkcs1", private) if pair.algorithm == Algorithm::Rsa => {
      return Some(match private {
        Some(private) => (private.clone(), "RSA PRIVATE KEY"),
        None => (pair.public.clone(), "RSA PUBLIC KEY"),
      });
    },
    _ => return None,
  };
  Some((written.0.ok()?, written.1))
}

pub(super) fn pem(der: &[u8], label: &str) -> String {
  pem_with(der, label, "")
}

/// The same with a header, which ends in an empty line.
pub(super) fn pem_with(der: &[u8], label: &str, header: &str) -> String {
  let body = bytes_to_b64_string(der);
  let mut out = String::with_capacity(body.len() + body.len() / 64 + label.len() * 2 + 40);
  out.push_str("-----BEGIN ");
  out.push_str(label);
  out.push_str("-----\n");
  out.push_str(header);
  for line in body.as_bytes().chunks(64) {
    out.push_str(std::str::from_utf8(line).unwrap_or_default());
    out.push('\n');
  }
  out.push_str("-----END ");
  out.push_str(label);
  out.push_str("-----\n");
  out
}

/// What opens a key, where something was given for that.
pub(super) type Passphrase<'a> = Option<&'a [u8]>;

fn unlocked(passphrase: Passphrase<'_>, open: impl FnOnce(&[u8]) -> Result<Vec<u8>, Locked>) -> Outcome<Vec<u8>> {
  let Some(passphrase) = passphrase else {
    let message = "Passphrase required for encrypted key";
    return Err(Fault::coded("TypeError", "ERR_MISSING_PASSPHRASE", message));
  };
  open(passphrase).map_err(|locked| match locked {
    Locked::Wrong => Fault::openssl(PROVIDER, 100, "bad decrypt"),
    Locked::Refused(refused) => Fault::reading(refused),
  })
}

/// The first PEM block in `text`, opened if it is locked: its label and body.
fn unpem<'a>(text: &'a str, passphrase: Passphrase<'_>) -> Outcome<(&'a str, Vec<u8>)> {
  let parts = || {
    let start = text.find("-----BEGIN ")?;
    let (label, rest) = text[start + 11..].split_once("-----")?;
    let (body, _) = rest.split_once(&format!("-----END {label}-----"))?;
    // Lines of a header come first, up to one that is empty.
    let (header, body) = match body.replace('\r', "").split_once("\n\n") {
      Some((header, body)) if header.contains(':') => (header.to_owned(), body.to_owned()),
      _ => (String::new(), body.to_owned()),
    };
    let compact: Vec<u8> = body.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    Some((label, header, bytes_from_b64(compact).ok()?))
  };
  let (label, header, body) = parts().ok_or_else(Fault::undecodable)?;
  if let Some(how) = header.lines().find_map(|line| line.strip_prefix("DEK-Info:")) {
    return Ok((label, unlocked(passphrase, |by| envelope::open_pem(how, &body, by))?));
  }
  Ok((label, body))
}

/// The PEM of a key that is locked with the lock taken off; `None` for any other.
#[cfg(feature = "tls")]
pub(in crate::node) fn unlock(
  text: &[u8],
  passphrase: Passphrase<'_>,
  ctx: &Ctx<'_>,
) -> Result<Option<Vec<u8>>, rquickjs::Error> {
  let text = String::from_utf8_lossy(text);
  if !text.contains("ENCRYPTED") {
    return Ok(None);
  }
  let Key::Pair(pair) = from_pem(&text, passphrase).map_err(|fault| fault.throw(ctx))? else {
    return Ok(None);
  };
  Ok(encoded(&pair, "pkcs8").map(|(der, label)| pem(&der, label).into_bytes()))
}

/// A key from DER of a named type. PKCS#1 may be either half of one.
pub(super) fn from_der(bytes: &[u8], form: &str, passphrase: Passphrase<'_>) -> Outcome<Key> {
  let read = match form {
    "spki" => Pair::read_spki(bytes),
    "pkcs1" => Pair::read_pkcs1(bytes),
    "pkcs8" if envelope::is_sealed(bytes) => Pair::read_pkcs8(&unlocked(passphrase, |by| envelope::open(bytes, by))?),
    "pkcs8" => Pair::read_pkcs8(bytes),
    _ => Pair::read_sec1(bytes, None),
  };
  read.map(of).map_err(Fault::reading)
}

/// A key from the first PEM block in `text`, private or public as the
/// block is.
pub(super) fn from_pem(text: &str, passphrase: Passphrase<'_>) -> Outcome<Key> {
  let (label, bytes) = unpem(text, passphrase)?;
  let form = match label {
    "PUBLIC KEY" => "spki",
    "RSA PUBLIC KEY" | "RSA PRIVATE KEY" => "pkcs1",
    "PRIVATE KEY" | "ENCRYPTED PRIVATE KEY" => "pkcs8",
    "EC PRIVATE KEY" => "sec1",
    "CERTIFICATE" => return Pair::read_certificate(&bytes).map(of).map_err(Fault::reading),
    _ => return Err(Fault::undecodable()),
  };
  from_der(&bytes, form, passphrase)
}

/// A key from its own bytes, of the type and on the curve that are named.
pub(super) fn from_raw(bytes: &[u8], algorithm: Algorithm, is_public: bool) -> Outcome<Key> {
  let read = if is_public {
    Pair::from_public(algorithm, bytes)
  } else {
    Pair::from_private(algorithm, bytes)
  };
  let invalid = |_| Fault::coded("TypeError", "ERR_INVALID_ARG_VALUE", "Invalid key data");
  read.map(of).map_err(invalid)
}

fn wrong_jwk(what: &str) -> Fault {
  Fault::coded("TypeError", "ERR_CRYPTO_INVALID_JWK", what)
}

/// A key from a JWK. `private` asks for the private half; a public JWK
/// then fails.
pub(super) fn from_jwk(key: &Object<'_>, private: bool) -> Outcome<Key> {
  let kind = jwk::string(key, "kty").ok_or_else(|| wrong_jwk("Invalid JWK format"))?;
  if !matches!(kind.as_str(), "RSA" | "EC" | "OKP" | "AKP") {
    return Err(wrong_jwk(&format!("{kind} is not a supported JWK key type")));
  }
  let invalid = || wrong_jwk(&format!("Invalid JWK {kind} key"));
  let algorithm = jwk::algorithm(key).ok_or_else(|| {
    if kind == "EC" && jwk::has(key, "crv") {
      Fault::coded("TypeError", "ERR_CRYPTO_INVALID_CURVE", "Invalid EC curve name")
    } else {
      invalid()
    }
  })?;
  let pair = jwk::read(key, algorithm).ok_or_else(invalid)?;
  if private && !pair.is_private() {
    return Err(wrong_jwk("JWK does not contain private key material"));
  }
  Ok(of(pair))
}

pub(super) fn to_jwk<'js>(ctx: &Ctx<'js>, key: &Key) -> rquickjs::Result<Object<'js>> {
  let out = Object::new(ctx.clone())?;
  match key {
    Key::Secret(bytes) => {
      out.set("kty", "oct")?;
      out.set("k", bytes_to_b64_url_safe_string(bytes))?;
    },
    Key::Pair(pair) => jwk::write(&out, pair)?,
  }
  Ok(out)
}
