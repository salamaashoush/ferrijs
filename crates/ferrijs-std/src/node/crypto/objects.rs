//! `KeyObject` and its classes, and keys in every form a function takes one,
//! after Node 27's `lib/internal/crypto/keys.js`.

use std::rc::Rc;

use rquickjs::class::Trace;
use rquickjs::{BigInt, Class, Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};

use super::fault::{Fault, Thrown as _};
use super::given::{self, bytes_as, encoded, is_bytes, member};
use super::keys::{self, Material};
use super::{Kept, crypto};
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
  material: Rc<Material>,
}

/// The key of a value that is a `KeyObject`.
pub(super) fn key_of(value: &Value<'_>) -> Option<Rc<Material>> {
  let object = value.as_object()?;
  Class::<KeyHandle>::from_object(object).map(|key| Rc::clone(&key.borrow().material))
}

pub(super) fn wrap<'js>(ctx: &Ctx<'js>, material: Material) -> Result<Value<'js>> {
  let kept = crypto(ctx)?;
  let prototype = match material.kind() {
    "secret" => &kept.secret,
    "public" => &kept.public,
    _ => &kept.private,
  };
  let handle = KeyHandle {
    material: Rc::new(material),
  };
  Ok(Class::instance_proto(handle, prototype.clone())?.into_value())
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
  match key_of(key).as_deref() {
    Some(Material::Secret(bytes)) => Ok(use_them(bytes)),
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

fn allow<'js>(ctx: &Ctx<'js>, key: &Rc<Material>, given: &Value<'js>, what_for: For) -> Result<Rc<Material>> {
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
  Ok(Rc::clone(key))
}

/// The key pair, or half of one, that `key` is or describes.
pub(super) fn prepare<'js>(ctx: &Ctx<'js>, key: &Value<'js>, what_for: For, name: &str) -> Result<Rc<Material>> {
  if let Some(own) = key_of(key) {
    return allow(ctx, &own, key, what_for);
  }
  let undefined = Value::new_undefined(ctx.clone());
  if is_bytes(key)? {
    let pem = bytes_as(ctx, key, &undefined, name, given::BYTES)?;
    return read(ctx, &pem, None, what_for);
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
    return Ok(Rc::new(key));
  }
  if matches!(shown.as_str(), "raw-public" | "raw-private" | "raw-seed") {
    let message = format!("The {shown} key format is not supported");
    return Err(coded(ctx, "Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", &message));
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
  if !passphrase.is_undefined() && !is_bytes(&passphrase)? {
    let name = format!("{name}.passphrase");
    return Err(check::invalid_value(ctx, "TypeError", &name, &passphrase, "is invalid"));
  }
  let bytes = bytes_as(ctx, &data, &encoding, &inside, given::BYTES)?;
  read(ctx, &bytes, der.as_deref(), what_for)
}

/// A key from PEM, or from DER of the type that is named.
fn read(ctx: &Ctx<'_>, bytes: &[u8], der: Option<&str>, what_for: For) -> Result<Rc<Material>> {
  let key = match der {
    Some(form) => {
      let private = matches!(form, "pkcs8" | "sec1") || (form == "pkcs1" && what_for.is_private());
      keys::from_der(bytes, form, private)
    },
    None => keys::from_pem(&String::from_utf8_lossy(bytes)),
  };
  let key = key.or_throw(ctx)?;
  if what_for.is_private() && !key.is_private() {
    return Err(Fault::undecodable().throw(ctx));
  }
  Ok(Rc::new(key))
}

/// How a key is to be written.
struct Written {
  form: String,
  pem: bool,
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
      let message = "Encrypting a private key on export is not supported";
      return Err(coded(ctx, "Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message));
    }
    if !passphrase.is_undefined() {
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
  Ok(Written { form: text, pem })
}

fn text_if(value: &Value<'_>) -> Result<String> {
  if value.is_string() {
    text_of(value)
  } else {
    Ok(String::new())
  }
}

fn written<'js>(ctx: &Ctx<'js>, key: &Material, how: &Written) -> Result<Value<'js>> {
  match key.encoded(&how.form, key.is_private()) {
    Some((der, label)) if how.pem => keys::pem(&der, label).into_js(ctx),
    Some((der, _)) => encoded(ctx, der, None),
    None => Err(incompatible(
      ctx,
      &how.form,
      "can only be used for a different key type",
    )),
  }
}

/// A key of a new pair, as `options[name]` asks for it: written, or as an object
/// where that says nothing.
pub(super) fn given_as<'js>(ctx: &Ctx<'js>, key: Material, options: &Value<'js>, name: &str) -> Result<Value<'js>> {
  let how = member(options, name)?;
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
  let of = key.asymmetric_type().unwrap_or_default();
  written(ctx, &key, &output_form(ctx, &how, &shown, of, key.is_private())?)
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

fn of_this(call: &Call<'_, '_>) -> Result<Rc<Material>> {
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
  call.answer(of_this(&call)?.same_as(&theirs))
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
  match key.as_ref() {
    Material::Secret(bytes) => encoded(ctx, bytes.clone(), None),
    _ => call.undefined(),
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
  let of = key.asymmetric_type().unwrap_or_default();
  written(ctx, &key, &output_form(ctx, &options, "options", of, key.is_private())?)
};

fn details<'js>(ctx: &Ctx<'js>, key: &Material) -> Result<Object<'js>> {
  let details = Object::new(ctx.clone())?;
  match key {
    Material::Rsa { .. } => {
      details.set("modulusLength", key.modulus_bits())?;
      let exponent = key
        .rsa_numbers()
        .map_or_default(|(_, e)| e.iter().fold(0u64, |all, byte| (all << 8) | u64::from(*byte)));
      details.set("publicExponent", BigInt::from_u64(ctx.clone(), exponent)?)?;
    },
    Material::Ec { curve, .. } => details.set("namedCurve", keys::curve_node_name(*curve))?,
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
    Material::Secret(bytes_as(ctx, &key, &encoding, "key", given::BYTES)?),
  )
};

pub(super) const CREATE_PUBLIC: Native = |call| {
  let key = prepare(call.ctx(), &call.arg(0), For::MakePublic, "key")?;
  wrap(call.ctx(), key.public())
};

pub(super) const CREATE_PRIVATE: Native = |call| {
  let key = prepare(call.ctx(), &call.arg(0), For::MakePrivate, "key")?;
  let key = Rc::try_unwrap(key).unwrap_or_else(|_| Material::Secret(Vec::new()));
  wrap(call.ctx(), key)
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, module: &Object<'js>, kept: &Kept<'js>) -> Result<()> {
  let nothing = Value::new_undefined(ctx.clone());
  let base = class(ctx, "KeyObject", 2, &kept.key, &[nothing], KEY_OBJECT)?;
  getter(&kept.key, false, "type", |call| call.answer(of_this(&call)?.kind()))?;
  methods(&kept.key, false, &[("equals", 1, EQUALS)])?;
  let tag = rquickjs::object::Property::from("KeyObject").configurable();
  kept.key.prop(rquickjs::atom::PredefinedAtom::SymbolToStringTag, tag)?;

  let made = |name: &str, kind: &str, prototype: &Object<'js>| -> Result<Function<'js>> {
    let kind = kind.into_js(ctx)?;
    let class = class(ctx, name, 1, prototype, &[kind], KEY_OBJECT)?;
    class.set_prototype(Some(&base))?;
    Ok(class)
  };
  made("SecretKeyObject", "secret", &kept.secret)?;
  getter(&kept.secret, false, "symmetricKeySize", |call| {
    match of_this(&call)?.as_ref() {
      Material::Secret(bytes) => call.answer(bytes.len()),
      _ => call.undefined(),
    }
  })?;
  methods(&kept.secret, false, &[("export", 1, EXPORT_SECRET)])?;
  getter(&kept.asymmetric, false, "asymmetricKeyType", |call| {
    call.answer(of_this(&call)?.asymmetric_type())
  })?;
  getter(&kept.asymmetric, false, "asymmetricKeyDetails", |call| {
    call.answer(details(call.ctx(), &*of_this(&call)?)?)
  })?;
  methods(&kept.asymmetric, false, &[("export", 1, EXPORT_PAIR)])?;
  made("PublicKeyObject", "public", &kept.public)?;
  made("PrivateKeyObject", "private", &kept.private)?;
  module.set("KeyObject", base)
}
