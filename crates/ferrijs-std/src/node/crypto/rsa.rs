//! `publicEncrypt` and its like, after Node 27's `lib/internal/crypto/cipher.js`.

use rquickjs::{Ctx, Result, Value};

use super::fault::{Fault, Outcome, RSA, Thrown as _};
use super::given::{self, bytes_as, encoded, member};
use super::invalid_digest;
use super::keys::Key;
use super::objects::{For, prepare};
use crate::crypto::digest::Kind;
use crate::crypto::pair::{Pair, Refused};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native};

const PKCS1: i32 = 1;
const NONE: i32 = 3;
const OAEP: i32 = 4;

struct Request {
  pair: std::sync::Arc<Pair>,
  data: Vec<u8>,
  padding: i32,
  hash: Kind,
  mask: Kind,
  label: Vec<u8>,
}

fn too_large() -> Fault {
  Fault::openssl(RSA, 110, "data too large for key size")
}

fn kind_named<'js>(ctx: &Ctx<'js>, name: &Value<'js>) -> Result<Option<Kind>> {
  if name.is_undefined() {
    return Ok(None);
  }
  let kind = Kind::named(&text_of(name)?);
  kind
    .map(Some)
    .ok_or_else(|| coded(ctx, "Error", "ERR_OSSL_EVP_INVALID_DIGEST", "Invalid digest used"))
}

fn request(call: &Call<'_, '_>, what_for: For, padding: i32) -> Result<Request> {
  let ctx = call.ctx();
  let key = call.arg(0);
  let name = if what_for == For::UsePrivate {
    "privateKey"
  } else {
    "key"
  };
  let prepared = prepare(ctx, &key, what_for, name)?;
  let asked = member(&key, "padding")?;
  let padding = if check::truthy(&asked)? {
    asked.as_int().unwrap_or(0)
  } else {
    padding
  };
  let (hash, mask) = (member(&key, "oaepHash")?, member(&key, "mgf1Hash")?);
  for (value, name) in [(&hash, "key.oaepHash"), (&mask, "key.mgf1Hash")] {
    if !value.is_undefined() {
      check::string(ctx, value, name)?;
    }
  }
  let (encoding, label) = (member(&key, "encoding")?, member(&key, "oaepLabel")?);
  let label = if label.is_undefined() {
    Vec::new()
  } else {
    bytes_as(ctx, &label, &encoding, "key.oaepLabel", given::BYTES)?
  };
  let data = bytes_as(ctx, &call.arg(1), &encoding, "buffer", given::BYTES)?;
  let hash = kind_named(ctx, &hash)?.unwrap_or(Kind::Sha1);
  let mask = kind_named(ctx, &mask)?.unwrap_or(hash);
  let Key::Pair(pair) = prepared else {
    return Err(invalid_digest(ctx, None));
  };
  if pair.rsa_numbers().is_none() {
    let error = "error:03000096:digital envelope routines::operation not supported for this keytype";
    let code = "ERR_OSSL_EVP_OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE";
    return Err(coded(ctx, "Error", code, error));
  }
  Ok(Request {
    pair,
    data,
    padding,
    hash,
    mask,
    label,
  })
}

impl Request {
  fn width(&self) -> usize {
    self.pair.rsa_numbers().map_or(0, |(n, _)| n.len())
  }

  /// The data, as a number that is below the modulus.
  fn whole(&self) -> Outcome<&[u8]> {
    let n = self.pair.rsa_numbers().map_or(&[][..], |(n, _)| n);
    if self.data.len() < n.len() {
      return Err(Fault::openssl(RSA, 122, "data too small for key size"));
    }
    if self.data.len() > n.len() {
      return Err(too_large());
    }
    if self.data.as_slice() >= n {
      return Err(Fault::openssl(RSA, 132, "data too large for modulus"));
    }
    Ok(&self.data)
  }

  fn check_oaep(&self) -> Outcome<()> {
    if self.mask == self.hash {
      return Ok(());
    }
    let message = "an MGF1 digest other than the OAEP one is not supported";
    Err(Fault::using(Refused::Unsupported(message)))
  }

  fn encrypt(&self) -> Outcome<Vec<u8>> {
    match self.padding {
      PKCS1 if self.data.len() + 11 > self.width() => Err(too_large()),
      PKCS1 => self.pair.encrypt_pkcs1(&self.data).map_err(Fault::using),
      NONE => self.pair.raw_public(self.whole()?).map_err(Fault::using),
      OAEP => {
        self.check_oaep()?;
        let digest = self.hash.length().unwrap_or(0);
        if self.data.len() + 2 * digest + 2 > self.width() {
          return Err(too_large());
        }
        let sent = self.pair.encrypt(self.hash, &self.label, &self.data);
        sent.map_err(Fault::using)
      },
      _ => Err(unknown_padding()),
    }
  }

  fn decrypt(&self) -> Outcome<Vec<u8>> {
    match self.padding {
      PKCS1 => {
        self.whole()?;
        self.pair.decrypt_pkcs1(&self.data).map_err(Fault::using)
      },
      NONE => self.pair.raw_private(self.whole()?).map_err(Fault::using),
      OAEP => {
        self.check_oaep()?;
        self
          .pair
          .decrypt(self.hash, &self.label, &self.data)
          .map_err(|refused| match refused {
            Refused::Malformed => Fault::openssl(RSA, 121, "oaep decoding error"),
            other => Fault::using(other),
          })
      },
      _ => Err(unknown_padding()),
    }
  }

  /// What is encrypted with the private key hides nothing: it shows who wrote it.
  fn seal(&self) -> Outcome<Vec<u8>> {
    match self.padding {
      PKCS1 => {
        let width = self.width();
        if self.data.len() + 11 > width {
          return Err(too_large());
        }
        let mut whole = vec![0xff; width];
        (whole[0], whole[1]) = (0, 1);
        let start = width - self.data.len();
        whole[start - 1] = 0;
        whole[start..].copy_from_slice(&self.data);
        self.pair.raw_private(&whole).map_err(Fault::using)
      },
      NONE => self.pair.raw_private(self.whole()?).map_err(Fault::using),
      _ => Err(unknown_padding()),
    }
  }

  fn open(&self) -> Outcome<Vec<u8>> {
    let whole = self.pair.raw_public(self.whole()?).map_err(Fault::using)?;
    match self.padding {
      PKCS1 => {
        let body = whole.strip_prefix(&[0, 1]);
        let end = body.and_then(|body| body.iter().position(|byte| *byte != 0xff));
        match (body, end) {
          (Some(body), Some(end)) if end >= 8 && body[end] == 0 => Ok(body[end + 1..].to_vec()),
          _ => Err(Fault::openssl(RSA, 114, "padding check failed")),
        }
      },
      NONE => Ok(whole),
      _ => Err(unknown_padding()),
    }
  }
}

fn unknown_padding() -> Fault {
  Fault::openssl(RSA, 118, "unknown padding type")
}

fn done<'js>(
  call: &Call<'_, 'js>,
  what_for: For,
  padding: i32,
  run: fn(&Request) -> Outcome<Vec<u8>>,
) -> Result<Value<'js>> {
  let request = request(call, what_for, padding)?;
  encoded(call.ctx(), run(&request).or_throw(call.ctx())?, None)
}

pub(super) const PUBLIC_ENCRYPT: Native = |call| done(&call, For::UsePublic, OAEP, Request::encrypt);
pub(super) const PRIVATE_DECRYPT: Native = |call| done(&call, For::UsePrivate, OAEP, Request::decrypt);
pub(super) const PRIVATE_ENCRYPT: Native = |call| done(&call, For::UsePrivate, PKCS1, Request::seal);
pub(super) const PUBLIC_DECRYPT: Native = |call| done(&call, For::UsePublic, PKCS1, Request::open);
