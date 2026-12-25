//! The Web Crypto API: `crypto`, `crypto.subtle` and `CryptoKey`.
//!
//! What a call was given is read and checked before it returns, as a script may
//! change it next. What takes long is then done on another thread.

mod key;
pub(crate) mod names;
mod transfer;

use std::num::NonZeroU32;
use std::sync::Arc;

use rquickjs::atom::PredefinedAtom;
use rquickjs::{ArrayBuffer, Class, Ctx, IntoJs as _, Object, Result, Value};

pub use key::CryptoKey;
pub(crate) use key::{Made, Stuff};
use names::{Asked, Name, Op, normalize, source_bytes, usages, whole};
use transfer::{Data, Exported, Format, check_usages, cut, data_error, export, import, read_data};

use super::cipher::{self, Sealed};
use super::digest::{self, Kind, Mac};
use super::own::keccak::{Sponge, kangaroo_twelve};
use super::pair::Pair;
use super::random;
use crate::exceptions::DOMException;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, caught, getter, methods, native};
use crate::utils::raw::Ref;

#[rquickjs::class]
#[derive(rquickjs::JsLifetime, rquickjs::class::Trace)]
pub struct SubtleCrypto {}

#[rquickjs::methods]
impl SubtleCrypto {
  #[qjs(constructor)]
  fn new(ctx: Ctx<'_>) -> Result<Self> {
    Err(illegal(&ctx))
  }

  #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
  #[must_use]
  pub fn to_string_tag() -> &'static str {
    "SubtleCrypto"
  }
}

#[rquickjs::class]
#[derive(rquickjs::JsLifetime, rquickjs::class::Trace)]
struct Crypto {}

#[rquickjs::methods]
impl Crypto {
  #[qjs(constructor)]
  fn new(ctx: Ctx<'_>) -> Result<Self> {
    Err(illegal(&ctx))
  }

  #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
  fn to_string_tag() -> &'static str {
    "Crypto"
  }
}

fn illegal(ctx: &Ctx<'_>) -> rquickjs::Error {
  coded(ctx, "TypeError", "ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor")
}

/// What some work came to.
enum Done {
  Bytes(Vec<u8>),
  Truth(bool),
  Keys(Made, Made),
  /// What to send, and the secret both ends then have.
  Sent(Vec<u8>, Vec<u8>),
}

/// The one thing that is said of whatever went wrong with a key and its data.
const FAILED: &str = "The operation failed for an operation-specific reason";

type Outcome = std::result::Result<Done, &'static str>;
type Finish<'js> = Box<dyn FnOnce(&Ctx<'js>, Done) -> Result<Value<'js>> + 'js>;

/// A call that has read what it was given.
enum Work<'js> {
  Over(Value<'js>),
  Here(Box<dyn FnOnce() -> Outcome>, Finish<'js>),
  /// Of the kind that would hold up everything else.
  Aside(Box<dyn FnOnce() -> Outcome + Send>, Finish<'js>),
}

/// How much data is worth another thread: less is done sooner than one is woken.
const MUCH: usize = 128 * 1024;

fn plain<'js>(ctx: &Ctx<'js>, done: Done) -> Result<Value<'js>> {
  match done {
    Done::Bytes(bytes) => ArrayBuffer::new(ctx.clone(), bytes)?.into_js(ctx),
    Done::Truth(truth) => truth.into_js(ctx),
    Done::Keys(public, private) => {
      let pair = Object::new(ctx.clone())?;
      pair.set("publicKey", public.into_js(ctx)?)?;
      pair.set("privateKey", private.into_js(ctx)?)?;
      Ok(pair.into_value())
    },
    Done::Sent(sent, secret) => {
      let both = Object::new(ctx.clone())?;
      both.set("sharedKey", ArrayBuffer::new(ctx.clone(), secret)?)?;
      both.set("ciphertext", ArrayBuffer::new(ctx.clone(), sent)?)?;
      Ok(both.into_value())
    },
  }
}

fn work<'js>(aside: bool, run: impl FnOnce() -> Outcome + Send + 'static) -> Work<'js> {
  if aside {
    Work::Aside(Box::new(run), Box::new(plain))
  } else {
    Work::Here(Box::new(run), Box::new(plain))
  }
}

impl<'js> Work<'js> {
  fn then(self, finish: impl FnOnce(&Ctx<'js>, Done) -> Result<Value<'js>> + 'js) -> Self {
    match self {
      Self::Here(run, _) => Self::Here(run, Box::new(finish)),
      Self::Aside(run, _) => Self::Aside(run, Box::new(finish)),
      over @ Self::Over(_) => over,
    }
  }
}

fn finished<'js>(ctx: &Ctx<'js>, done: Outcome, finish: Finish<'js>) -> Result<Value<'js>> {
  match done {
    Ok(done) => finish(ctx, done),
    Err(message) => Err(DOMException::operation_error(ctx, message)),
  }
}

/// The promise that a method answers with, whatever happens in it.
fn promised<'js>(call: &Call<'_, 'js>, work: Result<Work<'js>>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let engine = call.engine();
  let done = match work {
    Ok(Work::Over(value)) => Ok(value),
    Ok(Work::Here(run, finish)) => finished(ctx, run(), finish),
    Ok(Work::Aside(run, finish)) => {
      let (promise, keep, fail) = rquickjs::Promise::new(ctx)?;
      let running = tokio::task::spawn_blocking(run);
      let ctx = ctx.clone();
      ctx.clone().spawn(async move {
        let done = running.await.unwrap_or(Err(FAILED));
        crate::background::turn(&ctx).await;
        let told = match finished(&ctx, done, finish) {
          Ok(value) => keep.call::<_, ()>((value,)),
          Err(error) => caught(&ctx, error).and_then(|error| fail.call::<_, ()>((error,))),
        };
        if let Err(error) = told {
          crate::uncaught::report_error(&ctx, &error);
        }
      });
      return Ok(promise.into_value());
    },
    Err(error) => Err(error),
  };
  let settled = match done {
    Ok(value) => engine.settled(Ref::of(&value), true)?,
    Err(error) => engine.settled(Ref::of(&caught(ctx, error)?), false)?,
  };
  Ok(call.give(settled))
}

/// The arguments of a method, as each is read.
struct Given<'a, 'b, 'js> {
  call: &'a Call<'b, 'js>,
  method: &'static str,
}

const PLACES: [&str; 7] = ["1st", "2nd", "3rd", "4th", "5th", "6th", "7th"];

impl<'a, 'b, 'js> Given<'a, 'b, 'js> {
  fn new(call: &'a Call<'b, 'js>, method: &'static str, least: usize) -> Result<Self> {
    let ctx = call.ctx();
    if Class::<SubtleCrypto>::from_value(&call.this()).is_err() {
      let message = "Value of \"this\" must be of type SubtleCrypto";
      return Err(coded(ctx, "TypeError", "ERR_INVALID_THIS", message));
    }
    let count = call.count();
    if count < least {
      let message = format!(
        "Failed to execute '{method}' on 'SubtleCrypto': {least} arguments required, but only {count} present."
      );
      return Err(coded(ctx, "TypeError", "ERR_MISSING_ARGS", &message));
    }
    Ok(Self { call, method })
  }

  fn ctx(&self) -> &Ctx<'js> {
    self.call.ctx()
  }

  fn at(&self, index: usize) -> Value<'js> {
    self.call.arg(index)
  }

  fn place(&self, index: usize) -> String {
    let (method, place) = (self.method, PLACES[index]);
    format!("Failed to execute '{method}' on 'SubtleCrypto': {place} argument")
  }

  fn wrong(&self, index: usize, what: &str) -> rquickjs::Error {
    let message = format!("{} {what}", self.place(index));
    coded(self.ctx(), "TypeError", "ERR_INVALID_ARG_TYPE", &message)
  }

  fn key(&self, index: usize) -> Result<Class<'js, CryptoKey<'js>>> {
    Class::from_value(&self.at(index)).map_err(|_| self.wrong(index, "is not of type CryptoKey."))
  }

  fn bytes(&self, index: usize) -> Result<Vec<u8>> {
    source_bytes(&self.at(index))?.ok_or_else(|| {
      self.wrong(
        index,
        "is not instance of ArrayBuffer, Buffer, TypedArray, or DataView.",
      )
    })
  }

  fn format(&self, index: usize) -> Result<Format> {
    let text = text_of(&self.at(index))?;
    Format::named(&text).ok_or_else(|| {
      let place = self.place(index);
      let message = format!("{place} '{text}' is not a valid enum value of type KeyFormat.");
      coded(self.ctx(), "TypeError", "ERR_INVALID_ARG_VALUE", &message)
    })
  }

  fn usages(&self, index: usize) -> Result<u16> {
    usages(self.ctx(), &self.at(index), &self.place(index))
  }

  fn truth(&self, index: usize) -> Result<bool> {
    check::truthy(&self.at(index))
  }

  fn asked(&self, index: usize, op: Op) -> Result<Asked> {
    normalize(self.ctx(), &self.at(index), op)
  }
}

// ---- digests and signatures

/// Memory for a digest as long as a script wants it, which there may not be.
fn room(bits: u32) -> std::result::Result<Vec<u8>, &'static str> {
  let length = bits.div_ceil(8) as usize;
  let mut out = Vec::new();
  out.try_reserve_exact(length).map_err(|_| FAILED)?;
  out.resize(length, 0);
  Ok(out)
}

fn digest_of(asked: &Asked, data: &[u8]) -> std::result::Result<Vec<u8>, &'static str> {
  let bits = asked.length.unwrap_or(0);
  let squeezed = |mut sponge: Sponge| {
    let mut out = room(bits)?;
    sponge.absorb(data);
    sponge.squeeze(&mut out);
    cut(&mut out, bits);
    Ok(out)
  };
  match asked.name() {
    Name::Digest(kind) => Ok(digest::digest(kind, data)),
    Name::CShake(strength) => squeezed(Sponge::cshake(strength, &asked.iv, &asked.more)),
    Name::TurboShake(strength) => {
      let domain = asked
        .number
        .and_then(|domain| u8::try_from(domain).ok())
        .unwrap_or(0x1f);
      squeezed(Sponge::turbo(strength, domain))
    },
    Name::Kangaroo(strength) => {
      let mut out = room(bits)?;
      kangaroo_twelve(strength, data, &asked.more, &mut out);
      Ok(out)
    },
    _ => Err(FAILED),
  }
}

fn digest_<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "digest", 2)?;
  let data = given.bytes(1)?;
  let asked = given.asked(0, Op::Digest)?;
  Ok(work(data.len() > MUCH, move || {
    digest_of(&asked, &data).map(Done::Bytes)
  }))
}

/// Which digest a key and its algorithm sign with.
fn signing_hash(key: &CryptoKey<'_>, asked: &Asked) -> Kind {
  asked.hash.or(key.hash).unwrap_or(Kind::Sha256)
}

fn mac(kind: Kind, key: &[u8], data: &[u8]) -> std::result::Result<Vec<u8>, &'static str> {
  let mut mac = Mac::new(kind, key).map_err(|_| FAILED)?;
  mac.update(data);
  Ok(mac.finish())
}

/// A salt that is not as long as the digest is something AWS-LC's interface has
/// no signatures with.
fn check_salt(ctx: &Ctx<'_>, asked: &Asked, kind: Kind) -> Result<()> {
  if asked.name() != Name::RsaPss || asked.length.map(|length| length as usize) == kind.length() {
    return Ok(());
  }
  let message = "RSA-PSS salt lengths other than the digest length are not supported";
  Err(DOMException::not_supported_error(ctx, message))
}

fn unsupported(refused: super::pair::Refused) -> &'static str {
  match refused {
    super::pair::Refused::Unsupported(message) => message,
    _ => FAILED,
  }
}

fn sign<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "sign", 3)?;
  let ctx = given.ctx();
  let (key, data) = (given.key(1)?, given.bytes(2)?);
  let asked = given.asked(0, Op::Sign)?;
  let key = key.borrow();
  key.allow(ctx, asked.name(), names::SIGN, "Unable to use this key to sign")?;
  let kind = signing_hash(&key, &asked);
  check_salt(ctx, &asked, kind)?;
  match key.stuff.clone() {
    Stuff::Secret(secret) => Ok(work(data.len() > MUCH, move || {
      mac(kind, &secret, &data).map(Done::Bytes)
    })),
    Stuff::Pair(pair) => {
      // One of RSA takes the better part of a millisecond.
      let aside = asked.name().is_rsa() || matches!(asked.name(), Name::MlDsa(_)) || data.len() > MUCH;
      Ok(work(aside, move || {
        let signed = if pair.signs_messages() {
          pair.sign_message(&data)
        } else {
          pair.sign_digest(kind, &digest::digest(kind, &data), asked.name() == Name::RsaPss)
        };
        signed.map(Done::Bytes).map_err(unsupported)
      }))
    },
  }
}

fn verify<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "verify", 4)?;
  let ctx = given.ctx();
  let (key, signature, data) = (given.key(1)?, given.bytes(2)?, given.bytes(3)?);
  let asked = given.asked(0, Op::Verify)?;
  let key = key.borrow();
  key.allow(ctx, asked.name(), names::VERIFY, "Unable to use this key to verify")?;
  let kind = signing_hash(&key, &asked);
  check_salt(ctx, &asked, kind)?;
  let stuff = key.stuff.clone();
  Ok(work(data.len() > MUCH, move || {
    let fits = match stuff {
      Stuff::Secret(secret) => {
        aws_lc_rs::constant_time::verify_slices_are_equal(&mac(kind, &secret, &data)?, &signature).is_ok()
      },
      Stuff::Pair(pair) if pair.signs_messages() => pair.verify_message(&data, &signature).map_err(unsupported)?,
      Stuff::Pair(pair) => {
        let pss = asked.name() == Name::RsaPss;
        let digest = digest::digest(kind, &data);
        pair
          .verify_digest(kind, &digest, &signature, pss)
          .map_err(unsupported)?
      },
    };
    Ok(Done::Truth(fits))
  }))
}

// ---- encryption

/// Encrypt or decrypt with a key that may do so.
fn run_cipher(
  encrypt: bool,
  asked: &Asked,
  hash: Option<Kind>,
  stuff: &Stuff,
  data: &[u8],
) -> std::result::Result<Vec<u8>, &'static str> {
  let key = match stuff {
    Stuff::Pair(pair) => {
      let hash = hash.unwrap_or(Kind::Sha1);
      let done = if encrypt {
        pair.encrypt(hash, &asked.iv, data)
      } else {
        pair.decrypt(hash, &asked.iv, data)
      };
      return done.map_err(unsupported);
    },
    Stuff::Secret(key) => key,
  };
  let how = Sealed {
    iv: &asked.iv,
    aad: &asked.more,
    tag: asked.number.unwrap_or(128) as usize / 8,
  };
  let done = match asked.name() {
    Name::AesCbc => cipher::cbc(encrypt, key, &asked.iv, data),
    Name::AesCtr => cipher::ctr(key, &asked.iv, asked.length.unwrap_or(128), data),
    Name::AesGcm => cipher::gcm(encrypt, key, &how, data),
    Name::ChaCha => cipher::chacha(encrypt, key, &how, data),
    Name::AesKw if encrypt => cipher::wrap(key, cipher::WRAP_START, data),
    Name::AesKw => cipher::unwrap(key, cipher::WRAP_START, data),
    _ => Err(cipher::Failed),
  };
  done.map_err(|_| FAILED)
}

fn crypt<'js>(call: &Call<'_, 'js>, encrypt: bool) -> Result<Work<'js>> {
  let (method, op, usage) = if encrypt {
    ("encrypt", Op::Encrypt, names::ENCRYPT)
  } else {
    ("decrypt", Op::Decrypt, names::DECRYPT)
  };
  let given = Given::new(call, method, 3)?;
  let (key, data) = (given.key(1)?, given.bytes(2)?);
  let asked = given.asked(0, op)?;
  let key = key.borrow();
  let refusal = format!("Unable to use this key to {method}");
  key.allow(given.ctx(), asked.name(), usage, &refusal)?;
  let (hash, stuff) = (key.hash, key.stuff.clone());
  let aside = data.len() > MUCH || (!encrypt && asked.name().is_rsa());
  Ok(work(aside, move || {
    run_cipher(encrypt, &asked, hash, &stuff, &data).map(Done::Bytes)
  }))
}

/// An algorithm that wraps keys, or that encrypts anything.
fn wrapping<'js>(ctx: &Ctx<'js>, value: &Value<'js>, wrap: bool) -> Result<Asked> {
  let (own, other) = if wrap {
    (Op::Wrap, Op::Encrypt)
  } else {
    (Op::Unwrap, Op::Decrypt)
  };
  match normalize(ctx, value, own) {
    Ok(asked) => Ok(asked),
    Err(error) => {
      caught(ctx, error)?;
      normalize(ctx, value, other)
    },
  }
}

fn wrap_key<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "wrapKey", 4)?;
  let ctx = given.ctx();
  let (format, key, by) = (given.format(0)?, given.key(1)?, given.key(2)?);
  let asked = wrapping(ctx, &given.at(3), true)?;
  let by = by.borrow();
  by.allow(ctx, asked.name(), names::WRAP, "Unable to use this key to wrapKey")?;
  let bytes = match export(ctx, format, &key.borrow())? {
    Exported::Bytes(bytes) => bytes,
    Exported::Jwk(jwk) => {
      let text = ctx.json_stringify(jwk)?;
      let mut text = text.map(|text| text.to_string()).transpose()?.unwrap_or_default();
      // AES-KW takes whole blocks only, and spaces are nothing to JSON.
      if asked.name() == Name::AesKw {
        while !text.len().is_multiple_of(8) {
          text.push(' ');
        }
      }
      text.into_bytes()
    },
  };
  let (hash, stuff) = (by.hash, by.stuff.clone());
  Ok(work(false, move || {
    run_cipher(true, &asked, hash, &stuff, &bytes).map(Done::Bytes)
  }))
}

fn unwrap_key<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "unwrapKey", 7)?;
  let ctx = given.ctx();
  let (format, wrapped, by) = (given.format(0)?, given.bytes(1)?, given.key(2)?);
  let (extractable, usages) = (given.truth(5)?, given.usages(6)?);
  let asked = wrapping(ctx, &given.at(3), false)?;
  let into = given.asked(4, Op::Import)?;
  let by = by.borrow();
  by.allow(ctx, asked.name(), names::UNWRAP, "Unable to use this key to unwrapKey")?;
  let (hash, stuff) = (by.hash, by.stuff.clone());
  let run = work(asked.name().is_rsa(), move || {
    run_cipher(false, &asked, hash, &stuff, &wrapped).map(Done::Bytes)
  });
  Ok(run.then(move |ctx, done| {
    let Done::Bytes(bytes) = done else {
      return Ok(Value::new_undefined(ctx.clone()));
    };
    let data = if format == Format::Jwk {
      let invalid = || data_error(ctx, "Invalid wrapped JWK key");
      let parsed = match ctx.json_parse(bytes) {
        Ok(parsed) => parsed,
        Err(error) => {
          caught(ctx, error)?;
          return Err(invalid());
        },
      };
      Data::Jwk(parsed.into_object().ok_or_else(invalid)?)
    } else {
      Data::Bytes(bytes)
    };
    import(ctx, format, data, &into, extractable, usages)?.into_js(ctx)
  }))
}

// ---- keys

fn generate_key<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "generateKey", 3)?;
  let ctx = given.ctx();
  let (extractable, usages) = (given.truth(1)?, given.usages(2)?);
  let asked = given.asked(0, Op::Generate)?;
  let name = asked.name();
  check_usages(ctx, name, usages, None)?;
  let (public_uses, private_uses) = name.usages();
  if name.is_rsa() {
    check_exponent(ctx, &asked.exponent)?;
  }
  if usages & private_uses == 0 {
    let message = "Usages cannot be empty when creating a key.";
    return Err(DOMException::syntax_error(ctx, message));
  }
  let Some(algorithm) = name.algorithm(asked.curve).filter(|_| name.is_pair()) else {
    let bits = match name {
      Name::ChaCha => 256,
      Name::Hmac => asked.length.unwrap_or_else(|| hmac_length(asked.hash)),
      _ => asked.length.unwrap_or(256),
    };
    let mut secret = crate::utils::alloc::zeroed(ctx, "algorithm.length", bits.div_ceil(8) as usize)?;
    random::fill(&mut secret);
    cut(&mut secret, bits);
    let mut asked = asked;
    asked.length = Some(bits);
    let made = Made::new(&asked, Stuff::Secret(secret.into()), extractable, usages);
    return Ok(Work::Over(made.into_js(ctx)?));
  };
  let bits = asked.length.unwrap_or(0);
  Ok(work(name.is_rsa(), move || {
    let pair = if name.is_rsa() {
      Pair::generate_rsa(bits)
    } else {
      Pair::generate(algorithm)
    };
    let pair = pair.map_err(unsupported)?;
    let public = Stuff::Pair(Arc::new(pair.public_half()));
    Ok(Done::Keys(
      Made::new(&asked, public, true, usages & public_uses),
      Made::new(&asked, Stuff::Pair(Arc::new(pair)), extractable, usages & private_uses),
    ))
  }))
}

fn check_exponent(ctx: &Ctx<'_>, exponent: &[u8]) -> Result<()> {
  let exponent = super::der::magnitude(exponent);
  match exponent {
    [1, 0, 1] => Ok(()),
    [] | [0..3] => {
      let message = "algorithm.publicExponent must be at least 3";
      Err(DOMException::operation_error(ctx, message))
    },
    _ => {
      let message = "RSA keys can be generated with exponent 65537 only";
      Err(DOMException::operation_error(ctx, message))
    },
  }
}

/// How long an HMAC key is that nobody said the length of: one block.
fn hmac_length(hash: Option<Kind>) -> u32 {
  match hash {
    Some(Kind::Sha384 | Kind::Sha512) => 1024,
    _ => 512,
  }
}

fn import_key<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "importKey", 5)?;
  let ctx = given.ctx();
  let format = given.format(0)?;
  let (extractable, usages) = (given.truth(3)?, given.usages(4)?);
  let data = read_data(ctx, format, &given.at(1))?;
  let asked = given.asked(2, Op::Import)?;
  let made = import(ctx, format, data, &asked, extractable, usages)?;
  Ok(Work::Over(made.into_js(ctx)?))
}

/// `KeyObject.prototype.toCryptoKey`: a key that is there already, for an
/// algorithm and some uses.
pub(crate) fn from_stuff<'js>(
  ctx: &Ctx<'js>,
  stuff: Stuff,
  algorithm: &Value<'js>,
  extractable: &Value<'js>,
  uses: &Value<'js>,
) -> Result<Value<'js>> {
  let asked = normalize(ctx, algorithm, Op::Import)?;
  let extractable = check::truthy(extractable)?;
  let usages = usages(ctx, uses, "keyUsages")?;
  let (format, bytes) = match &stuff {
    Stuff::Secret(bytes) => (Format::RawSecret, Ok(bytes.to_vec())),
    Stuff::Pair(pair) if pair.is_private() => (Format::Pkcs8, pair.pkcs8()),
    Stuff::Pair(pair) => (Format::Spki, pair.spki()),
  };
  let bytes = bytes.map_err(|_| DOMException::operation_error(ctx, FAILED))?;
  import(ctx, format, Data::Bytes(bytes), &asked, extractable, usages)?.into_js(ctx)
}

fn export_key<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "exportKey", 2)?;
  let ctx = given.ctx();
  let (format, key) = (given.format(0)?, given.key(1)?);
  Ok(Work::Over(match export(ctx, format, &key.borrow())? {
    Exported::Bytes(bytes) => plain(ctx, Done::Bytes(bytes))?,
    Exported::Jwk(jwk) => jwk.into_value(),
  }))
}

fn get_public_key<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "getPublicKey", 2)?;
  let ctx = given.ctx();
  let (key, usages) = (given.key(0)?, given.usages(1)?);
  let key = key.borrow();
  let message = "key must be a private key";
  let Some(pair) = key.pair() else {
    return Err(DOMException::not_supported_error(ctx, message));
  };
  if !pair.is_private() {
    return Err(DOMException::invalid_access_error(ctx, message));
  }
  check_usages(ctx, key.name, usages, Some(true))?;
  let public = Made {
    name: key.name,
    stuff: Stuff::Pair(Arc::new(pair.public_half())),
    extractable: true,
    usages,
    hash: key.hash,
    length: None,
  };
  Ok(Work::Over(public.into_js(ctx)?))
}

// ---- secrets from secrets

/// What to derive, and whether that takes long.
fn derivation<'js>(
  ctx: &Ctx<'js>,
  asked: Asked,
  key: &CryptoKey<'js>,
  bits: Option<u32>,
) -> Result<(bool, Box<dyn FnOnce() -> Outcome + Send>)> {
  let failed = |message: &str| Err(DOMException::operation_error(ctx, message));
  if let Some((peer_name, peer)) = asked.peer.clone() {
    let Some(own) = key.pair().cloned() else {
      return failed(FAILED);
    };
    if peer_name != key.name {
      return Err(DOMException::invalid_access_error(ctx, "key algorithm mismatch"));
    }
    if peer.algorithm != own.algorithm {
      return Err(DOMException::invalid_access_error(ctx, "Named curve mismatch"));
    }
    return Ok((
      false,
      Box::new(move || {
        let mut secret = own.agree(&peer).map_err(unsupported)?;
        if let Some(bits) = bits {
          if bits as usize > secret.len() * 8 {
            return Err("derived bit length is too small");
          }
          cut(&mut secret, bits);
        }
        Ok(Done::Bytes(secret))
      }),
    ));
  }
  let Some(bits) = bits else {
    return failed("length cannot be null");
  };
  if !bits.is_multiple_of(8) {
    return failed("length must be a multiple of 8");
  }
  let length = bits as usize / 8;
  let kind = asked.hash.unwrap_or(Kind::Sha256);
  let stuff = key.stuff.clone();
  if asked.name() == Name::Hkdf && length > 255 * kind.length().unwrap_or(0) {
    return failed("length exceeds the maximum derived bit length");
  }
  // What a script asks for is bounded by what there is, not by what it says.
  drop(crate::utils::alloc::zeroed(ctx, "length", length)?);
  Ok((
    asked.name() == Name::Pbkdf2,
    Box::new(move || {
      let Stuff::Secret(secret) = &stuff else {
        return Err(FAILED);
      };
      if length == 0 {
        return Ok(Done::Bytes(Vec::new()));
      }
      let derived = if asked.name() == Name::Hkdf {
        digest::hkdf(kind, secret, &asked.iv, &asked.more, length)
      } else {
        let rounds = asked.number.and_then(NonZeroU32::new).ok_or(FAILED)?;
        digest::pbkdf2(kind, secret, &asked.iv, rounds, length)
      };
      derived.map(Done::Bytes).ok_or(FAILED)
    }),
  ))
}

/// Refuse a key that may not be derived from, or not this way.
fn check_base(ctx: &Ctx<'_>, key: &CryptoKey<'_>, asked: &Asked, usage: u16, method: &str) -> Result<()> {
  if key.usages & usage == 0 {
    let message = format!("baseKey does not have {method} usage");
    return Err(DOMException::invalid_access_error(ctx, message));
  }
  if key.name != asked.name() {
    return Err(DOMException::invalid_access_error(ctx, "Key algorithm mismatch"));
  }
  Ok(())
}

fn derive_bits<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "deriveBits", 2)?;
  let ctx = given.ctx();
  let (key, length) = (given.key(1)?, given.at(2));
  let bits = if length.is_undefined() || length.is_null() {
    None
  } else {
    Some(whole(ctx, &length, 4_294_967_295.0, &given.place(2))?)
  };
  let asked = given.asked(0, Op::Derive)?;
  let key = key.borrow();
  check_base(ctx, &key, &asked, names::DERIVE_BITS, "deriveBits")?;
  let (aside, run) = derivation(ctx, asked, &key, bits)?;
  Ok(work(aside, run))
}

/// How many bits a key has that is to be derived; `None` for one that takes as
/// many as there are.
fn key_length<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<u32>> {
  let asked = normalize(ctx, value, Op::KeyLength)?;
  Ok(match asked.name() {
    Name::Hmac if asked.length == Some(0) => {
      let zero = Value::new_int(ctx.clone(), 0);
      let name = "algorithm.length";
      return Err(check::invalid_value(ctx, "TypeError", name, &zero, "must not be zero"));
    },
    Name::Hmac => Some(asked.length.unwrap_or_else(|| hmac_length(asked.hash))),
    Name::ChaCha => Some(256),
    _ => asked.length,
  })
}

fn derive_key<'js>(call: &Call<'_, 'js>) -> Result<Work<'js>> {
  let given = Given::new(call, "deriveKey", 5)?;
  let ctx = given.ctx();
  let (key, extractable, usages) = (given.key(1)?, given.truth(3)?, given.usages(4)?);
  let asked = given.asked(0, Op::Derive)?;
  let into = given.asked(2, Op::Import)?;
  let bits = key_length(ctx, &given.at(2))?;
  let key = key.borrow();
  check_base(ctx, &key, &asked, names::DERIVE_KEY, "deriveKey")?;
  let (aside, run) = derivation(ctx, asked, &key, bits)?;
  Ok(work(aside, run).then(move |ctx, done| imported(ctx, done, &into, extractable, usages)))
}

/// A secret that was derived or received, as a key.
fn imported<'js>(ctx: &Ctx<'js>, done: Done, into: &Asked, extractable: bool, usages: u16) -> Result<Value<'js>> {
  let Done::Bytes(bytes) = done else {
    return Ok(Value::new_undefined(ctx.clone()));
  };
  let data = Data::Bytes(bytes);
  import(ctx, Format::RawSecret, data, into, extractable, usages)?.into_js(ctx)
}

/// The key and the secret of `encapsulate…` and `decapsulate…`.
fn sending(given: &Given<'_, '_, '_>, op: Op, usage: u16, key_name: &str) -> Result<(super::kem::Kem, Arc<Pair>)> {
  let ctx = given.ctx();
  let key = given.key(1)?;
  let asked = given.asked(0, op)?;
  let key = key.borrow();
  if key.usages & usage == 0 {
    let message = format!("{key_name} does not have {} usage", given.method);
    return Err(DOMException::invalid_access_error(ctx, message));
  }
  match (asked.name(), key.pair()) {
    (Name::Kem(kem), Some(pair)) if key.name == asked.name() => Ok((kem, Arc::clone(pair))),
    _ => Err(DOMException::invalid_access_error(ctx, "Key algorithm mismatch")),
  }
}

fn encapsulate<'js>(call: &Call<'_, 'js>, as_key: bool) -> Result<Work<'js>> {
  let (method, least, usage) = if as_key {
    ("encapsulateKey", 5, names::ENCAPSULATE_KEY)
  } else {
    ("encapsulateBits", 2, names::ENCAPSULATE_BITS)
  };
  let given = Given::new(call, method, least)?;
  let (kem, pair) = sending(&given, Op::Encapsulate, usage, "encapsulationKey")?;
  let run = work(false, move || {
    let (sent, secret) = kem.encapsulate(&pair.public).map_err(unsupported)?;
    Ok(Done::Sent(sent, secret))
  });
  if !as_key {
    return Ok(run);
  }
  let (extractable, usages) = (given.truth(3)?, given.usages(4)?);
  let into = given.asked(2, Op::Import)?;
  Ok(run.then(move |ctx, done| {
    let Done::Sent(sent, secret) = done else {
      return Ok(Value::new_undefined(ctx.clone()));
    };
    let both = Object::new(ctx.clone())?;
    let key = imported(ctx, Done::Bytes(secret), &into, extractable, usages)?;
    both.set("ciphertext", ArrayBuffer::new(ctx.clone(), sent)?)?;
    both.set("sharedKey", key)?;
    Ok(both.into_value())
  }))
}

fn decapsulate<'js>(call: &Call<'_, 'js>, as_key: bool) -> Result<Work<'js>> {
  let (method, least, usage) = if as_key {
    ("decapsulateKey", 6, names::DECAPSULATE_KEY)
  } else {
    ("decapsulateBits", 3, names::DECAPSULATE_BITS)
  };
  let given = Given::new(call, method, least)?;
  let sent = given.bytes(2)?;
  let (kem, pair) = sending(&given, Op::Decapsulate, usage, "decapsulationKey")?;
  let run = work(false, move || {
    let seed = pair.private.as_deref().ok_or(FAILED)?;
    kem.decapsulate(seed, &sent).map(Done::Bytes).map_err(unsupported)
  });
  if !as_key {
    return Ok(run);
  }
  let (extractable, usages) = (given.truth(4)?, given.usages(5)?);
  let into = given.asked(3, Op::Import)?;
  Ok(run.then(move |ctx, done| imported(ctx, done, &into, extractable, usages)))
}

// ---- what is supported

/// `SubtleCrypto.supports`: whether a call would get past its algorithm.
fn supports<'js>(call: &Call<'_, 'js>) -> Result<bool> {
  let ctx = call.ctx();
  let (value, more) = (call.arg(1), call.arg(2));
  let secret = |value: &Value<'js>, bits: Option<u32>| -> Result<bool> {
    let into = normalize(ctx, value, Op::Import)?;
    let wanted = key_length(ctx, value)?;
    Ok(!into.name().is_pair() && (bits.is_none() || wanted.is_none() || wanted == bits))
  };
  let derives = |bits: Option<u32>| -> Result<bool> {
    let asked = normalize(ctx, &value, Op::Derive)?;
    Ok(match (asked.name(), bits) {
      (Name::Hkdf, Some(bits)) => {
        let most = 255 * asked.hash.and_then(Kind::length).unwrap_or(0);
        bits % 8 == 0 && bits as usize / 8 <= most
      },
      (Name::Pbkdf2, Some(bits)) => bits % 8 == 0,
      (Name::Hkdf | Name::Pbkdf2, None) => false,
      (_, None) => true,
      (_, Some(bits)) => {
        let most = asked.peer.map_or(0, |(_, peer)| match peer.algorithm {
          super::pair::Algorithm::Ec(curve) => curve.width() * 8,
          _ => 256,
        });
        bits as usize <= most
      },
    })
  };
  let normal = |op: Op| normalize(ctx, &value, op).map(|_| true);
  match text_of(&call.arg(0))?.as_str() {
    "digest" => normal(Op::Digest),
    "generateKey" => {
      let asked = normalize(ctx, &value, Op::Generate)?;
      Ok(!asked.name().is_rsa() || super::der::magnitude(&asked.exponent) == [1, 0, 1])
    },
    "importKey" => normal(Op::Import),
    "exportKey" => normal(Op::Export),
    "encrypt" => normal(Op::Encrypt),
    "decrypt" => normal(Op::Decrypt),
    "sign" => normal(Op::Sign),
    "verify" => normal(Op::Verify),
    "deriveBits" => {
      if more.is_undefined() || more.is_null() {
        return derives(None);
      }
      derives(Some(whole(ctx, &more, 4_294_967_295.0, "length")?))
    },
    "deriveKey" => {
      let bits = key_length(ctx, &more)?;
      Ok(derives(bits)? && secret(&more, None)?)
    },
    "wrapKey" => {
      wrapping(ctx, &value, true)?;
      Ok(more.is_undefined() || normalize(ctx, &more, Op::Export).is_ok())
    },
    "unwrapKey" => {
      wrapping(ctx, &value, false)?;
      Ok(more.is_undefined() || normalize(ctx, &more, Op::Import).is_ok())
    },
    "getPublicKey" => Ok(normalize(ctx, &value, Op::Export)?.name().is_pair()),
    "encapsulateBits" => normal(Op::Encapsulate),
    "decapsulateBits" => normal(Op::Decapsulate),
    "encapsulateKey" => Ok(normal(Op::Encapsulate)? && shared(ctx, &more)?),
    "decapsulateKey" => Ok(normal(Op::Decapsulate)? && shared(ctx, &more)?),
    _ => Ok(false),
  }
}

/// Whether a secret of 256 bits makes such a key.
fn shared<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<bool> {
  let into = normalize(ctx, value, Op::Import)?;
  Ok(!into.name().is_pair() && (into.name() != Name::Hmac || into.length.is_none_or(|bits| bits.div_ceil(8) == 32)))
}

const SUPPORTS: Native = |call| {
  let supported = match supports(&call) {
    Ok(supported) => supported,
    Err(error) => {
      caught(call.ctx(), error)?;
      false
    },
  };
  call.answer(supported)
};

const METHODS: &[(&str, i32, Native)] = &[
  ("encrypt", 3, |call| promised(&call, crypt(&call, true))),
  ("decrypt", 3, |call| promised(&call, crypt(&call, false))),
  ("sign", 3, |call| promised(&call, sign(&call))),
  ("verify", 4, |call| promised(&call, verify(&call))),
  ("digest", 2, |call| promised(&call, digest_(&call))),
  ("generateKey", 3, |call| promised(&call, generate_key(&call))),
  ("deriveKey", 5, |call| promised(&call, derive_key(&call))),
  ("deriveBits", 2, |call| promised(&call, derive_bits(&call))),
  ("importKey", 5, |call| promised(&call, import_key(&call))),
  ("exportKey", 2, |call| promised(&call, export_key(&call))),
  ("wrapKey", 4, |call| promised(&call, wrap_key(&call))),
  ("unwrapKey", 7, |call| promised(&call, unwrap_key(&call))),
  ("getPublicKey", 2, |call| promised(&call, get_public_key(&call))),
  ("encapsulateBits", 2, |call| promised(&call, encapsulate(&call, false))),
  ("encapsulateKey", 5, |call| promised(&call, encapsulate(&call, true))),
  ("decapsulateBits", 3, |call| promised(&call, decapsulate(&call, false))),
  ("decapsulateKey", 6, |call| promised(&call, decapsulate(&call, true))),
];

/// The realm's `crypto.subtle`, made when it is first looked at.
fn subtle<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  #[derive(rquickjs::JsLifetime)]
  struct Subtle<'js>(Value<'js>);

  if let Some(subtle) = ctx.userdata::<Subtle<'js>>() {
    return Ok(subtle.0.clone());
  }
  if let Some(prototype) = Class::<SubtleCrypto>::prototype(ctx)? {
    methods(&prototype, true, METHODS)?;
  }
  let made = Class::instance(ctx.clone(), SubtleCrypto {})?.into_js(ctx)?;
  let _ = ctx.store_userdata(Subtle(made.clone()));
  Ok(made)
}

pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();
  Class::<Crypto>::define(&globals)?;
  Class::<SubtleCrypto>::define(&globals)?;
  Class::<CryptoKey<'_>>::define(&globals)?;
  let class: Object<'_> = globals.get("SubtleCrypto")?;
  class.set("supports", native(ctx, "supports", 2, &[], SUPPORTS)?)?;
  if let Some(prototype) = Class::<Crypto>::prototype(ctx)? {
    getter(&prototype, true, "subtle", |call| subtle(call.ctx()))?;
    const FUNCTIONS: &[(&str, i32, Native)] = &[
      ("getRandomValues", 1, crate::node::crypto::random::VALUES),
      ("randomUUID", 0, |call| call.answer(random::uuid())),
    ];
    methods(&prototype, true, FUNCTIONS)?;
  }
  globals.set("crypto", Class::instance(ctx.clone(), Crypto {})?)
}
