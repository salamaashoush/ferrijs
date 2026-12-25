//! JSON Web Keys, which both of the crypto interfaces read and write.

use rquickjs::{Object, Result, Value};

use super::der;
use super::kem::Kem;
use super::pair::{Algorithm, Curve, MlDsa, Pair};
use crate::encoding::{bytes_from_b64, bytes_to_b64_url_safe_string as text};

/// A member in base64url; `None` where there is none, or it is no such thing.
pub(crate) fn part(jwk: &Object<'_>, name: &str) -> Option<Vec<u8>> {
  let value: Value<'_> = jwk.get(name).ok()?;
  bytes_from_b64(value.as_string()?.to_string().ok()?.into_bytes()).ok()
}

pub(crate) fn has(jwk: &Object<'_>, name: &str) -> bool {
  jwk.get::<_, Value<'_>>(name).is_ok_and(|value| !value.is_undefined())
}

pub(crate) fn string(jwk: &Object<'_>, name: &str) -> Option<String> {
  let value: Value<'_> = jwk.get(name).ok()?;
  value.as_string()?.to_string().ok()
}

const SECRETS: [&str; 6] = ["d", "p", "q", "dp", "dq", "qi"];

/// The key of a JWK whose `kty` and `crv` or `alg` have been looked at already.
/// Whoever has the private half of a key may be given a wrong public one with it.
pub(crate) fn read(jwk: &Object<'_>, algorithm: Algorithm) -> Option<Pair> {
  let private_name = if matches!(algorithm, Algorithm::MlDsa(_) | Algorithm::Kem(_)) {
    "priv"
  } else {
    "d"
  };
  let public = match algorithm {
    Algorithm::Rsa => {
      let (n, e) = (part(jwk, "n")?, part(jwk, "e")?);
      let mut secrets = Vec::new();
      if has(jwk, "d") {
        for name in SECRETS {
          secrets.push(part(jwk, name)?);
        }
      }
      return Pair::from_rsa_numbers(&n, &e, &secrets).ok();
    },
    Algorithm::Ec(curve) => {
      let width = curve.width();
      let (x, y) = (part(jwk, "x")?, part(jwk, "y")?);
      [&[4][..], &der::padded(&x, width)?, &der::padded(&y, width)?].concat()
    },
    Algorithm::Ed25519 | Algorithm::X25519 => part(jwk, "x")?,
    Algorithm::MlDsa(_) | Algorithm::Kem(_) => part(jwk, "pub")?,
  };
  let public = Pair::from_public(algorithm, &public).ok()?;
  if !has(jwk, private_name) {
    return Some(public);
  }
  let private = part(jwk, private_name)?;
  let private = match algorithm {
    Algorithm::Ec(curve) => der::padded(&private, curve.width())?,
    _ => private,
  };
  let pair = Pair::from_private(algorithm, &private).ok()?;
  (pair.public == public.public).then_some(pair)
}

/// Which algorithm a JWK says that it is for.
pub(crate) fn algorithm(jwk: &Object<'_>) -> Option<Algorithm> {
  match string(jwk, "kty")?.as_str() {
    "RSA" => Some(Algorithm::Rsa),
    "EC" => Curve::named(&string(jwk, "crv")?).map(Algorithm::Ec),
    "OKP" => match string(jwk, "crv")?.as_str() {
      "Ed25519" => Some(Algorithm::Ed25519),
      "X25519" => Some(Algorithm::X25519),
      _ => None,
    },
    "AKP" => {
      let name = string(jwk, "alg")?;
      let signs = MlDsa::ALL.into_iter().find(|kind| kind.name() == name);
      let sends = Kem::ALL.into_iter().find(|kem| kem.name() == name);
      signs.map(Algorithm::MlDsa).or(sends.map(Algorithm::Kem))
    },
    _ => None,
  }
}

/// Write a key into `jwk`, its members in Node's order.
pub(crate) fn write(jwk: &Object<'_>, pair: &Pair) -> Result<()> {
  let private = pair.private.as_deref();
  match pair.algorithm {
    Algorithm::Rsa => {
      let (n, e) = pair.rsa_numbers().unwrap_or_default();
      jwk.set("kty", "RSA")?;
      jwk.set("n", text(n))?;
      jwk.set("e", text(e))?;
      for (name, secret) in SECRETS.iter().zip(pair.rsa_secrets().unwrap_or_default()) {
        jwk.set(*name, text(secret))?;
      }
    },
    Algorithm::Ec(curve) => {
      let (x, y) = pair.public[1..].split_at(curve.width());
      jwk.set("kty", "EC")?;
      jwk.set("x", text(x))?;
      jwk.set("y", text(y))?;
      jwk.set("crv", curve.name())?;
      if let Some(private) = private {
        jwk.set("d", text(private))?;
      }
    },
    Algorithm::Ed25519 | Algorithm::X25519 => {
      let is_signing = pair.algorithm == Algorithm::Ed25519;
      jwk.set("kty", "OKP")?;
      jwk.set("crv", if is_signing { "Ed25519" } else { "X25519" })?;
      jwk.set("x", text(&pair.public))?;
      if let Some(private) = private {
        jwk.set("d", text(private))?;
      }
    },
    Algorithm::MlDsa(_) | Algorithm::Kem(_) => {
      jwk.set("kty", "AKP")?;
      jwk.set(
        "alg",
        match pair.algorithm {
          Algorithm::MlDsa(kind) => kind.name(),
          Algorithm::Kem(kem) => kem.name(),
          _ => "",
        },
      )?;
      jwk.set("pub", text(&pair.public))?;
      if let Some(private) = private {
        jwk.set("priv", text(private))?;
      }
    },
  }
  Ok(())
}
