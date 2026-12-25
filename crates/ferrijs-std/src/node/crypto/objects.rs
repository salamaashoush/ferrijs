//! `KeyObject` and its classes, and keys in every form a function takes one,
//! after Node 27's `lib/internal/crypto/keys.js`.

use std::sync::Arc;

use rquickjs::class::Trace;
use rquickjs::{BigInt, Class, Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};

use super::fault::{EVP, Fault, PEM, Thrown as _};
use super::given::{self, bytes_as, encoded, is_bytes, member};
use super::keys::{self, Key};
use super::{Kept, crypto};
use crate::crypto::envelope;
use crate::crypto::kem::Kem;
use crate::crypto::pair::{Algorithm, Curve, MlDsa, Pair};
use crate::crypto::running::Listed;
use crate::crypto::web::CryptoKey;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, class, getter, methods};

const BUFFER: &str = "an instance of ArrayBuffer, Buffer, TypedArray, or DataView";
const KEY: &str = "of type string or an instance of ArrayBuffer, Buffer, TypedArray, DataView, or KeyObject";
const KEY_OR_URL: &str =
  "of type string or an instance of ArrayBuffer, Buffer, TypedArray, DataView, KeyObject, or URL";
const DATA_OR_URL: &str = "of type string or an instance of ArrayBuffer, Buffer, TypedArray, DataView, or URL";

/// The key a `KeyObject` stands for, which is below its prototype and out of a
/// script's reach.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct KeyHandle {
  #[qjs(skip_trace)]
  key: Key,
}

/// The key of a value that is a `KeyObject`.
pub(super) fn key_of(value: &Value<'_>) -> Option<Key> {
  let object = value.as_object()?;
  Class::<KeyHandle>::from_object(object).map(|key| key.borrow().key.clone())
}

pub(super) fn wrap<'js>(ctx: &Ctx<'js>, key: Key) -> Result<Value<'js>> {
  let kept = crypto(ctx)?;
  let prototype = match key.kind() {
    "secret" => &kept.secret,
    "public" => &kept.public,
    _ => &kept.private,
  };
  Ok(Class::instance_proto(KeyHandle { key }, prototype.clone())?.into_value())
}

fn wrong_kind(ctx: &Ctx<'_>, kind: &str, expected: &str) -> rquickjs::Error {
  let message = format!("Invalid key object type {kind}, expected {expected}.");
  coded(ctx, "TypeError", "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE", &message)
}

fn incompatible(ctx: &Ctx<'_>, what: &str, why: &str) -> rquickjs::Error {
  let message = format!("The selected key encoding {what} {why}.");
  coded(ctx, "Error", "ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS", &message)
}

/// Do something with the bytes of a secret: a `KeyObject`'s, or any others.
pub(super) fn with_secret<'js, T>(
  ctx: &Ctx<'js>,
  key: &Value<'js>,
  encoding: &Value<'js>,
  use_them: impl FnOnce(&[u8]) -> T,
) -> Result<T> {
  match key_of(key) {
    Some(Key::Secret(bytes)) => Ok(use_them(&bytes)),
    Some(other) => Err(wrong_kind(ctx, other.kind(), "secret")),
    None => given::with_bytes(ctx, key, encoding, "key", KEY, use_them),
  }
}

/// What a key is asked for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum For {
  /// To check or encrypt with either half of a pair.
  UsePublic,
  UsePrivate,
  MakePublic,
  MakePrivate,
}

impl For {
  fn is_private(self) -> bool {
    matches!(self, Self::UsePrivate | Self::MakePrivate)
  }

  fn expected(self) -> &'static str {
    match self {
      Self::MakePrivate => DATA_OR_URL,
      Self::UsePrivate => KEY_OR_URL,
      _ => KEY,
    }
  }
}

fn allow<'js>(ctx: &Ctx<'js>, key: &Key, given: &Value<'js>, what_for: For) -> Result<Key> {
  let kind = key.kind();
  if what_for == For::MakePrivate {
    return Err(check::invalid_type(ctx, "key", DATA_OR_URL, given));
  }
  if kind != "private" {
    if matches!(what_for, For::UsePrivate | For::MakePublic) {
      return Err(wrong_kind(ctx, kind, "private"));
    }
    if kind != "public" {
      return Err(wrong_kind(ctx, kind, "private or public"));
    }
  }
  Ok(key.clone())
}

/// The key pair, or half of one, that `key` is or describes.
pub(super) fn prepare<'js>(ctx: &Ctx<'js>, key: &Value<'js>, what_for: For, name: &str) -> Result<Key> {
  if let Some(own) = key_of(key) {
    return allow(ctx, &own, key, what_for);
  }
  let undefined = Value::new_undefined(ctx.clone());
  if is_bytes(key)? {
    let pem = bytes_as(ctx, key, &undefined, name, given::BYTES)?;
    return read(ctx, &pem, None, None, what_for);
  }
  if key.as_object().is_none() {
    return Err(check::invalid_type(ctx, name, what_for.expected(), key));
  }
  let (data, encoding, format) = (member(key, "key")?, member(key, "encoding")?, member(key, "format")?);
  if let Some(own) = key_of(&data) {
    return allow(ctx, &own, &data, what_for);
  }
  let inside = format!("{name}.key");
  let shown = if format.is_string() {
    text_of(&format)?
  } else {
    String::new()
  };
  if shown == "jwk" {
    let jwk = check::object(ctx, &data, &inside)?;
    let key = keys::from_jwk(&jwk, what_for.is_private()).or_throw(ctx)?;
    return Ok(key);
  }
  if matches!(shown.as_str(), "raw-public" | "raw-private" | "raw-seed") {
    return read_raw(ctx, key, &data, &shown, what_for, name);
  }
  if !is_bytes(&data)? {
    return Err(check::invalid_type(ctx, &inside, what_for.expected(), &data));
  }
  if !format.is_undefined() && !matches!(shown.as_str(), "pem" | "der") {
    let name = format!("{name}.format");
    return Err(check::invalid_value(ctx, "TypeError", &name, &format, "is invalid"));
  }
  let der = if shown == "der" {
    let form = member(key, "type")?;
    let text = if form.is_string() {
      text_of(&form)?
    } else {
      String::new()
    };
    let is_known = matches!(text.as_str(), "pkcs1" | "pkcs8" | "sec1") || (text == "spki" && !what_for.is_private());
    if !is_known {
      let name = format!("{name}.type");
      return Err(check::invalid_value(ctx, "TypeError", &name, &form, "is invalid"));
    }
    Some(text)
  } else {
    None
  };
  let passphrase = member(key, "passphrase")?;
  let opens = if passphrase.is_undefined() || passphrase.is_null() {
    None
  } else if is_bytes(&passphrase)? {
    Some(bytes_as(ctx, &passphrase, &encoding, name, given::BYTES)?)
  } else {
    let name = format!("{name}.passphrase");
    return Err(check::invalid_value(ctx, "TypeError", &name, &passphrase, "is invalid"));
  };
  let bytes = bytes_as(ctx, &data, &encoding, &inside, given::BYTES)?;
  read(ctx, &bytes, der.as_deref(), opens.as_deref(), what_for)
}

/// A key from its own bytes, which say nothing of what they are.
fn read_raw<'js>(
  ctx: &Ctx<'js>,
  given: &Value<'js>,
  data: &Value<'js>,
  format: &str,
  what_for: For,
  name: &str,
) -> Result<Key> {
  let is_public = format == "raw-public";
  if is_public && what_for.is_private() {
    let format = member(given, "format")?;
    return Err(check::invalid_value(
      ctx,
      "TypeError",
      &format!("{name}.format"),
      &format,
      "is invalid",
    ));
  }
  let inside = format!("{name}.key");
  if data.is_string() {
    return Err(check::invalid_type(ctx, &inside, BUFFER, data));
  }
  let bytes = bytes_as(ctx, data, &Value::new_undefined(ctx.clone()), &inside, BUFFER)?;
  let kind = member(given, "asymmetricKeyType")?;
  check::string(ctx, &kind, &format!("{name}.asymmetricKeyType"))?;
  let kind = text_of(&kind)?;
  let algorithm = if kind == "ec" {
    let curve = member(given, "namedCurve")?;
    check::string(ctx, &curve, &format!("{name}.namedCurve"))?;
    Some(Algorithm::Ec(named_curve(ctx, &curve)?))
  } else {
    raw_algorithm(&kind)
  };
  let seeded = matches!(algorithm, Some(Algorithm::MlDsa(_) | Algorithm::Kem(_)));
  let algorithm = algorithm
    .filter(|_| is_public || seeded == (format == "raw-seed"))
    .ok_or_else(|| not_raw(ctx))?;
  keys::from_raw(&bytes, algorithm, is_public).or_throw(ctx)
}

pub(super) fn named_curve<'js>(ctx: &Ctx<'js>, name: &Value<'js>) -> Result<Curve> {
  Curve::named(&text_of(name)?).ok_or_else(|| {
    let message = "Invalid EC curve name";
    coded(ctx, "TypeError", "ERR_CRYPTO_INVALID_CURVE", message)
  })
}

/// A kind of key that is nothing but its bytes, by Node's name for it.
pub(super) fn raw_algorithm(name: &str) -> Option<Algorithm> {
  let lattice = MlDsa::ALL.into_iter().map(Algorithm::MlDsa);
  let kems = Kem::ALL
    .into_iter()
    .filter(|kem| kem.oid().is_some())
    .map(Algorithm::Kem);
  let own = |algorithm: &Algorithm| match algorithm {
    Algorithm::MlDsa(kind) => kind.name(),
    Algorithm::Kem(kem) => kem.name(),
    _ => "",
  };
  match name {
    "ed25519" => Some(Algorithm::Ed25519),
    "x25519" => Some(Algorithm::X25519),
    _ => lattice
      .chain(kems)
      .find(|algorithm| own(algorithm).to_lowercase() == name),
  }
}

fn not_raw(ctx: &Ctx<'_>) -> rquickjs::Error {
  let message = "The selected key encoding is incompatible with the key type";
  coded(ctx, "Error", "ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS", message)
}

/// A key from PEM, or from DER of the type that is named.
fn read(
  ctx: &Ctx<'_>,
  bytes: &[u8],
  der: Option<&str>,
  passphrase: keys::Passphrase<'_>,
  what_for: For,
) -> Result<Key> {
  let key = match der {
    Some(form) => keys::from_der(bytes, form, passphrase),
    None => keys::from_pem(&String::from_utf8_lossy(bytes), passphrase),
  };
  let key = key.or_throw(ctx)?;
  if what_for.is_private() && !key.is_private() {
    return Err(Fault::undecodable().throw(ctx));
  }
  Ok(key)
}

/// How a key is to be written.
struct Written {
  form: String,
  pem: bool,
  /// What it is to be locked with.
  lock: Option<(&'static Listed, Vec<u8>)>,
}

/// `options` for a key of the type `of`, checked as Node checks them.
fn output_form<'js>(ctx: &Ctx<'js>, options: &Value<'js>, name: &str, of: &str, private: bool) -> Result<Written> {
  check::object(ctx, options, "options")?;
  let named = |part: &str| format!("{name}.{part}");
  let (format, form) = (member(options, "format")?, member(options, "type")?);
  let pem = match text_if(&format)?.as_str() {
    "pem" => true,
    "der" => false,
    _ => {
      return Err(check::invalid_value(
        ctx,
        "TypeError",
        &named("format"),
        &format,
        "is invalid",
      ));
    },
  };
  let text = text_if(&form)?;
  match text.as_str() {
    "pkcs1" if of != "rsa" => return Err(incompatible(ctx, "pkcs1", "can only be used for RSA keys")),
    "sec1" if private && of != "ec" => return Err(incompatible(ctx, "sec1", "can only be used for EC keys")),
    "pkcs1" => {},
    "sec1" | "pkcs8" if private => {},
    "spki" if !private => {},
    _ => {
      return Err(check::invalid_value(
        ctx,
        "TypeError",
        &named("type"),
        &form,
        "is invalid",
      ));
    },
  }
  let mut lock = None;
  if private {
    let (cipher, passphrase) = (member(options, "cipher")?, member(options, "passphrase")?);
    if !cipher.is_undefined() && !cipher.is_null() {
      if !cipher.is_string() {
        return Err(check::invalid_value(
          ctx,
          "TypeError",
          &named("cipher"),
          &cipher,
          "is invalid",
        ));
      }
      if !pem && text != "pkcs8" {
        return Err(incompatible(ctx, &text, "does not support encryption"));
      }
      if !is_bytes(&passphrase)? {
        let name = named("passphrase");
        return Err(check::invalid_value(ctx, "TypeError", &name, &passphrase, "is invalid"));
      }
      let encoding = member(options, "encoding")?;
      let passphrase = bytes_as(ctx, &passphrase, &encoding, "passphrase", given::BYTES)?;
      let listed = Listed::named(&text_of(&cipher)?)
        .ok_or_else(|| coded(ctx, "Error", "ERR_CRYPTO_UNKNOWN_CIPHER", "Unknown cipher"))?;
      if !envelope::can_seal(listed) {
        return Err(Fault::openssl(EVP, 122, "cipher parameter error").throw(ctx));
      }
      lock = Some((listed, passphrase));
    } else if !passphrase.is_undefined() {
      let reason = "is required when a passphrase is specified";
      return Err(check::invalid_value(
        ctx,
        "TypeError",
        &named("cipher"),
        &cipher,
        reason,
      ));
    }
  }
  Ok(Written { form: text, pem, lock })
}

fn text_if(value: &Value<'_>) -> Result<String> {
  if value.is_string() {
    text_of(value)
  } else {
    Ok(String::new())
  }
}

fn written<'js>(ctx: &Ctx<'js>, key: &Pair, how: &Written) -> Result<Value<'js>> {
  if let Some((cipher, passphrase)) = &how.lock {
    return locked(ctx, key, how, cipher, passphrase);
  }
  match keys::encoded(key, &how.form) {
    Some((der, label)) if how.pem => keys::pem(&der, label).into_js(ctx),
    Some((der, _)) => encoded(ctx, der, None),
    None => Err(incompatible(
      ctx,
      &how.form,
      "can only be used for a different key type",
    )),
  }
}

/// The same under a passphrase. PKCS #8 has a form for that, and of any other only
/// the PEM does.
fn locked<'js>(ctx: &Ctx<'js>, key: &Pair, how: &Written, cipher: &Listed, passphrase: &[u8]) -> Result<Value<'js>> {
  let failed = |_| Fault::using(crate::crypto::pair::Refused::Malformed).throw(ctx);
  let Some((der, label)) = keys::encoded(key, &how.form) else {
    let why = "can only be used for a different key type";
    return Err(incompatible(ctx, &how.form, why));
  };
  if how.form == "pkcs8" {
    let sealed = envelope::seal(&der, cipher, passphrase).map_err(failed)?;
    return if how.pem {
      keys::pem(&sealed, "ENCRYPTED PRIVATE KEY").into_js(ctx)
    } else {
      encoded(ctx, sealed, None)
    };
  }
  if cipher.iv() == 0 {
    return Err(Fault::openssl(PEM, 113, "unsupported cipher").throw(ctx));
  }
  let (by, body) = envelope::seal_pem(&der, cipher, passphrase).map_err(failed)?;
  let header = format!("Proc-Type: 4,ENCRYPTED\nDEK-Info: {by}\n\n");
  keys::pem_with(&body, label, &header).into_js(ctx)
}

/// A key of a new pair, as `options[name]` asks for it: written, or as an object
/// where that says nothing.
pub(super) fn given_as<'js>(ctx: &Ctx<'js>, key: Pair, options: &Value<'js>, name: &str) -> Result<Value<'js>> {
  let how = member(options, name)?;
  let key = Key::Pair(Arc::new(key));
  if how.is_undefined() || how.is_null() {
    return wrap(ctx, key);
  }
  let shown = format!("options.{name}");
  if !how.is_object() {
    return Err(check::invalid_value(ctx, "TypeError", &shown, &how, "is invalid"));
  }
  if text_if(&member(&how, "format")?)? == "jwk" {
    return Ok(keys::to_jwk(ctx, &key)?.into_value());
  }
  let of = keys::type_of(&key).unwrap_or_default();
  let form = output_form(ctx, &how, &shown, &of, key.is_private())?;
  match &key {
    Key::Pair(pair) => written(ctx, pair, &form),
    Key::Secret(_) => Ok(how),
  }
}

/// Whether what a pair is to be written as could be, before there is one.
pub(super) fn check_forms<'js>(ctx: &Ctx<'js>, options: &Value<'js>, of: &str) -> Result<()> {
  for (name, private) in [("publicKeyEncoding", false), ("privateKeyEncoding", true)] {
    let how = member(options, name)?;
    if how.is_object() && text_if(&member(&how, "format")?)? != "jwk" {
      output_form(ctx, &how, &format!("options.{name}"), of, private)?;
    }
  }
  Ok(())
}

fn of_this(call: &Call<'_, '_>) -> Result<Key> {
  key_of(&call.this()).ok_or_else(|| {
    let message = "Value of \"this\" must be of type KeyObject";
    coded(call.ctx(), "TypeError", "ERR_INVALID_THIS", message)
  })
}

/// Nobody has a handle to pass, so this only ever says what is wrong. `Held`: the
/// type, for the classes that have one.
const KEY_OBJECT: Native = |call| {
  let ctx = call.ctx();
  let (kind, handle) = if call.held(1).is_undefined() {
    (call.arg(0), call.arg(1))
  } else {
    (call.held(1), call.arg(0))
  };
  if !matches!(text_if(&kind)?.as_str(), "secret" | "public" | "private") {
    return Err(check::invalid_value(ctx, "TypeError", "type", &kind, "is invalid"));
  }
  Err(check::invalid_type(ctx, "handle", "of type object", &handle))
};

const EQUALS: Native = |call| {
  let other = call.arg(0);
  let Some(theirs) = key_of(&other) else {
    return Err(check::invalid_type(
      call.ctx(),
      "otherKeyObject",
      "an instance of KeyObject",
      &other,
    ));
  };
  let same = match (of_this(&call)?, theirs) {
    (Key::Secret(one), Key::Secret(other)) => aws_lc_rs::constant_time::verify_slices_are_equal(&one, &other).is_ok(),
    (Key::Pair(one), Key::Pair(other)) => one == other,
    _ => false,
  };
  call.answer(same)
};

const EXPORT_SECRET: Native = |call| {
  let ctx = call.ctx();
  let (key, options) = (of_this(&call)?, call.arg(0));
  if !options.is_undefined() {
    check::object(ctx, &options, "options")?;
    let format = member(&options, "format")?;
    match text_if(&format)?.as_str() {
      "jwk" => return call.answer(keys::to_jwk(ctx, &key)?),
      "buffer" => {},
      _ if format.is_undefined() => {},
      _ => {
        let reason = "must be one of: undefined, 'buffer', 'jwk'";
        return Err(check::invalid_value(
          ctx,
          "TypeError",
          "options.format",
          &format,
          reason,
        ));
      },
    }
  }
  match key {
    Key::Secret(bytes) => encoded(ctx, bytes.to_vec(), None),
    Key::Pair(_) => call.undefined(),
  }
};

const EXPORT_PAIR: Native = |call| {
  let ctx = call.ctx();
  let (key, options) = (of_this(&call)?, call.arg(0));
  let format = text_if(&member(&options, "format")?)?;
  let passphrase = member(&options, "passphrase")?;
  if key.is_private() && !passphrase.is_undefined() && !matches!(format.as_str(), "pem" | "der") {
    return Err(incompatible(ctx, &format, "does not support encryption"));
  }
  if format == "jwk" {
    return call.answer(keys::to_jwk(ctx, &key)?);
  }
  let Key::Pair(pair) = &key else {
    return call.undefined();
  };
  if let Some(bytes) = raw(ctx, pair, &format, &options)? {
    return encoded(ctx, bytes, None);
  }
  let of = keys::type_of(&key).unwrap_or_default();
  written(
    ctx,
    pair,
    &output_form(ctx, &options, "options", &of, key.is_private())?,
  )
};

/// A key's own bytes, where `format` asks for those.
fn raw<'js>(ctx: &Ctx<'js>, pair: &Pair, format: &str, options: &Value<'js>) -> Result<Option<Vec<u8>>> {
  let lattice = matches!(pair.algorithm, Algorithm::MlDsa(_) | Algorithm::Kem(_));
  let has = match (format, &pair.private) {
    ("raw-public", None) => pair.algorithm != Algorithm::Rsa,
    ("raw-private", Some(_)) => pair.algorithm != Algorithm::Rsa && !lattice,
    ("raw-seed", Some(_)) => lattice,
    _ => return Ok(None),
  };
  if !has {
    return Err(not_raw(ctx));
  }
  if let Some(private) = &pair.private {
    return Ok(Some(private.clone()));
  }
  let Algorithm::Ec(curve) = pair.algorithm else {
    return Ok(Some(pair.public.clone()));
  };
  let form = member(options, "type")?;
  match text_if(&form)?.as_str() {
    "uncompressed" => Ok(Some(pair.public.clone())),
    _ if form.is_undefined() => Ok(Some(pair.public.clone())),
    "compressed" => {
      let sign = pair.public.last().map_or(0, |last| last & 1);
      Ok(Some([&[2 + sign][..], &pair.public[1..=curve.width()]].concat()))
    },
    _ => {
      let reason = "must be one of: 'compressed', 'uncompressed'";
      Err(check::invalid_value(ctx, "TypeError", "options.type", &form, reason))
    },
  }
}

/// `KeyObject.from(cryptoKey)`
const FROM: Native = |call| {
  let ctx = call.ctx();
  let given = call.arg(0);
  let Ok(key) = Class::<CryptoKey<'_>>::from_value(&given) else {
    return Err(check::invalid_type(ctx, "key", "an instance of CryptoKey", &given));
  };
  let key = key.borrow();
  if !key.extractable() {
    let reason = "must be an extractable CryptoKey";
    return Err(check::invalid_value(ctx, "TypeError", "key", &given, reason));
  }
  wrap(ctx, key.stuff.clone())
};

const TO_CRYPTO_KEY: Native = |call| {
  let key = of_this(&call)?;
  crate::crypto::web::from_stuff(call.ctx(), key, &call.arg(0), &call.arg(1), &call.arg(2))
};

fn details<'js>(ctx: &Ctx<'js>, key: &Key) -> Result<Object<'js>> {
  let details = Object::new(ctx.clone())?;
  let Key::Pair(pair) = key else {
    return Ok(details);
  };
  match pair.algorithm {
    Algorithm::Rsa => {
      details.set("modulusLength", pair.modulus_bits())?;
      let exponent = pair
        .rsa_numbers()
        .map_or_default(|(_, e)| e.iter().fold(0u64, |all, byte| (all << 8) | u64::from(*byte)));
      details.set("publicExponent", BigInt::from_u64(ctx.clone(), exponent)?)?;
    },
    Algorithm::Ec(curve) => details.set("namedCurve", curve.openssl_name())?,
    _ => {},
  }
  Ok(details)
}

pub(super) const CREATE_SECRET: Native = |call| {
  let ctx = call.ctx();
  let (key, encoding) = (call.arg(0), call.arg(1));
  if !is_bytes(&key)? {
    return Err(check::invalid_type(ctx, "key", BUFFER, &key));
  }
  wrap(
    ctx,
    Key::Secret(bytes_as(ctx, &key, &encoding, "key", given::BYTES)?.into()),
  )
};

pub(super) const CREATE_PUBLIC: Native = |call| {
  let key = prepare(call.ctx(), &call.arg(0), For::MakePublic, "key")?;
  wrap(
    call.ctx(),
    match key {
      Key::Pair(pair) if pair.is_private() => Key::Pair(Arc::new(pair.public_half())),
      key => key,
    },
  )
};

pub(super) const CREATE_PRIVATE: Native = |call| {
  let key = prepare(call.ctx(), &call.arg(0), For::MakePrivate, "key")?;
  wrap(call.ctx(), key)
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, module: &Object<'js>, kept: &Kept<'js>) -> Result<()> {
  let nothing = Value::new_undefined(ctx.clone());
  let base = class(ctx, "KeyObject", 2, &kept.key, &[nothing], KEY_OBJECT)?;
  getter(&kept.key, false, "type", |call| call.answer(of_this(&call)?.kind()))?;
  methods(
    &kept.key,
    false,
    &[("equals", 1, EQUALS), ("toCryptoKey", 3, TO_CRYPTO_KEY)],
  )?;
  methods(&base, false, &[("from", 1, FROM)])?;
  let tag = rquickjs::object::Property::from("KeyObject").configurable();
  kept.key.prop(rquickjs::atom::PredefinedAtom::SymbolToStringTag, tag)?;

  let made = |name: &str, kind: &str, prototype: &Object<'js>| -> Result<Function<'js>> {
    let kind = kind.into_js(ctx)?;
    let class = class(ctx, name, 1, prototype, &[kind], KEY_OBJECT)?;
    class.set_prototype(Some(&base))?;
    Ok(class)
  };
  made("SecretKeyObject", "secret", &kept.secret)?;
  getter(&kept.secret, false, "symmetricKeySize", |call| match of_this(&call)? {
    Key::Secret(bytes) => call.answer(bytes.len()),
    Key::Pair(_) => call.undefined(),
  })?;
  methods(&kept.secret, false, &[("export", 1, EXPORT_SECRET)])?;
  getter(&kept.asymmetric, false, "asymmetricKeyType", |call| {
    call.answer(keys::type_of(&of_this(&call)?))
  })?;
  getter(&kept.asymmetric, false, "asymmetricKeyDetails", |call| {
    call.answer(details(call.ctx(), &of_this(&call)?)?)
  })?;
  methods(&kept.asymmetric, false, &[("export", 1, EXPORT_PAIR)])?;
  made("PublicKeyObject", "public", &kept.public)?;
  made("PrivateKeyObject", "private", &kept.private)?;
  module.set("KeyObject", base)
}
