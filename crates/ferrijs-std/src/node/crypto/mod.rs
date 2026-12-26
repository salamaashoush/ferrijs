//! `node:crypto`, after Node 27's `lib/crypto.js`.
//!
//! AWS-LC, by `aws-lc-rs`, does what a host's own TLS has it for already, and
//! `crate::crypto` the little it leaves out. What neither can do is refused, with
//! `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, and never answered with something else.
//!
//! One instance per realm answers both `require` and `import`, so a key made
//! through one is an instance of the other's `KeyObject`.

mod cipher;
mod derive;
mod exchange;
mod fault;
mod generate;
pub(crate) mod given;
mod groups;
mod hash;
pub(in crate::node) mod keys;
mod lazy;
mod objects;
pub(crate) mod random;
mod rsa;
mod signing;

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

use super::coded;
use crate::utils::native::{Call, Native, apply, caught, methods};
use fault::{Outcome, Thrown as _};
use lazy::Base;

const EXPORTS: &[&str] = &[
  "Cipheriv",
  "Decipheriv",
  "DiffieHellman",
  "DiffieHellmanGroup",
  "ECDH",
  "Hash",
  "Hmac",
  "KeyObject",
  "Sign",
  "Verify",
  "checkPrime",
  "checkPrimeSync",
  "constants",
  "createCipheriv",
  "createDecipheriv",
  "createDiffieHellman",
  "createDiffieHellmanGroup",
  "createECDH",
  "createHash",
  "createHmac",
  "createPrivateKey",
  "createPublicKey",
  "createSecretKey",
  "createSign",
  "createVerify",
  "decapsulate",
  "diffieHellman",
  "encapsulate",
  "generateKey",
  "generateKeyPair",
  "generateKeyPairSync",
  "generateKeySync",
  "generatePrime",
  "generatePrimeSync",
  "getCipherInfo",
  "getCiphers",
  "getCurves",
  "getDiffieHellman",
  "getFips",
  "getHashes",
  "getRandomValues",
  "hash",
  "hkdf",
  "hkdfSync",
  "pbkdf2",
  "pbkdf2Sync",
  "privateDecrypt",
  "privateEncrypt",
  "publicDecrypt",
  "publicEncrypt",
  "randomBytes",
  "randomFill",
  "randomFillSync",
  "randomInt",
  "randomUUID",
  "randomUUIDv7",
  "scrypt",
  "scryptSync",
  "secureHeapUsed",
  "setFips",
  "sign",
  "subtle",
  "timingSafeEqual",
  "verify",
  "webcrypto",
];

const FUNCTIONS: &[(&str, i32, Native)] = &[
  ("createHash", 2, hash::CREATE_HASH),
  ("createHmac", 3, hash::CREATE_HMAC),
  ("createPrivateKey", 1, objects::CREATE_PRIVATE),
  ("createPublicKey", 1, objects::CREATE_PUBLIC),
  ("createSecretKey", 2, objects::CREATE_SECRET),
  ("createSign", 2, signing::CREATE_SIGN),
  ("createVerify", 2, signing::CREATE_VERIFY),
  ("generateKey", 3, generate::SECRET),
  ("generateKeyPair", 3, generate::PAIR),
  ("generateKeyPairSync", 2, generate::PAIR_SYNC),
  ("generateKeySync", 2, generate::SECRET_SYNC),
  ("getCurves", 0, |call| {
    call.answer(vec!["prime256v1", "secp384r1", "secp521r1"])
  }),
  ("getFips", 0, |call| call.answer(0)),
  ("getHashes", 0, hash::GET_HASHES),
  ("getRandomValues", 1, random::VALUES),
  ("hash", 3, hash::ONE_SHOT),
  ("randomBytes", 2, random::BYTES),
  ("randomFill", 4, random::FILL),
  ("randomFillSync", 1, random::FILL_SYNC),
  ("randomInt", 3, random::INT),
  ("randomUUID", 1, random::UUID),
  ("randomUUIDv7", 1, random::UUID_7),
  ("secureHeapUsed", 0, |call| {
    let heap = Object::new(call.ctx().clone())?;
    for (name, value) in [("total", 0.0), ("used", 0.0), ("utilization", f64::NAN), ("min", 2.0)] {
      heap.set(name, value)?;
    }
    call.answer(heap)
  }),
  ("setFips", 1, |call| {
    if super::check::truthy(&call.arg(0))? {
      let fault = fault::Fault::using(crate::crypto::pair::Refused::Unsupported("FIPS mode is not supported"));
      return Err(fault.throw(call.ctx()));
    }
    call.undefined()
  }),
  ("sign", 4, signing::ONE_SIGN),
  ("timingSafeEqual", 0, signing::TIMING_SAFE_EQUAL),
  ("verify", 5, signing::ONE_VERIFY),
  ("createCipheriv", 4, cipher::CREATE_CIPHER),
  ("createDecipheriv", 4, cipher::CREATE_DECIPHER),
  ("createECDH", 1, exchange::CREATE_ECDH),
  ("decapsulate", 3, exchange::DECAPSULATE),
  ("diffieHellman", 2, exchange::DIFFIE_HELLMAN),
  ("encapsulate", 2, exchange::ENCAPSULATE),
  ("getCipherInfo", 2, cipher::GET_CIPHER_INFO),
  ("getCiphers", 0, cipher::GET_CIPHERS),
  ("hkdf", 6, derive::HKDF),
  ("hkdfSync", 5, derive::HKDF_SYNC),
  ("pbkdf2", 6, derive::PBKDF2),
  ("pbkdf2Sync", 5, derive::PBKDF2_SYNC),
  ("privateDecrypt", 2, rsa::PRIVATE_DECRYPT),
  ("privateEncrypt", 2, rsa::PRIVATE_ENCRYPT),
  ("publicDecrypt", 2, rsa::PUBLIC_DECRYPT),
  ("publicEncrypt", 2, rsa::PUBLIC_ENCRYPT),
  ("scrypt", 3, derive::SCRYPT),
  ("scryptSync", 3, derive::SCRYPT_SYNC),
  ("checkPrime", 1, groups::CHECK_PRIME),
  ("checkPrimeSync", 1, groups::CHECK_PRIME_SYNC),
  ("createDiffieHellman", 4, groups::CREATE),
  ("createDiffieHellmanGroup", 1, groups::CREATE_GROUP),
  ("generatePrime", 3, groups::GENERATE_PRIME),
  ("generatePrimeSync", 1, groups::GENERATE_PRIME_SYNC),
  ("getDiffieHellman", 1, groups::CREATE_GROUP),
];

const CONSTANTS: &[(&str, i64)] = &[
  ("DH_CHECK_P_NOT_SAFE_PRIME", 2),
  ("DH_CHECK_P_NOT_PRIME", 1),
  ("DH_UNABLE_TO_CHECK_GENERATOR", 4),
  ("DH_NOT_SUITABLE_GENERATOR", 8),
  ("RSA_PKCS1_PADDING", 1),
  ("RSA_SSLV23_PADDING", 2),
  ("RSA_NO_PADDING", 3),
  ("RSA_PKCS1_OAEP_PADDING", 4),
  ("RSA_X931_PADDING", 5),
  ("RSA_PKCS1_PSS_PADDING", 6),
  ("RSA_PSS_SALTLEN_DIGEST", -1),
  ("RSA_PSS_SALTLEN_MAX_SIGN", -2),
  ("RSA_PSS_SALTLEN_AUTO", -2),
  ("POINT_CONVERSION_COMPRESSED", 2),
  ("POINT_CONVERSION_UNCOMPRESSED", 4),
  ("POINT_CONVERSION_HYBRID", 6),
  ("SSL_OP_ALL", 2_147_485_760),
  ("SSL_OP_ALLOW_NO_DHE_KEX", 1_024),
  ("SSL_OP_ALLOW_UNSAFE_LEGACY_RENEGOTIATION", 262_144),
  ("SSL_OP_CIPHER_SERVER_PREFERENCE", 4_194_304),
  ("SSL_OP_CISCO_ANYCONNECT", 32_768),
  ("SSL_OP_COOKIE_EXCHANGE", 8_192),
  ("SSL_OP_CRYPTOPRO_TLSEXT_BUG", 2_147_483_648),
  ("SSL_OP_DONT_INSERT_EMPTY_FRAGMENTS", 2_048),
  ("SSL_OP_LEGACY_SERVER_CONNECT", 4),
  ("SSL_OP_NO_COMPRESSION", 131_072),
  ("SSL_OP_NO_ENCRYPT_THEN_MAC", 524_288),
  ("SSL_OP_NO_QUERY_MTU", 4_096),
  ("SSL_OP_NO_RENEGOTIATION", 1_073_741_824),
  ("SSL_OP_NO_SESSION_RESUMPTION_ON_RENEGOTIATION", 65_536),
  ("SSL_OP_NO_SSLv2", 0),
  ("SSL_OP_NO_SSLv3", 33_554_432),
  ("SSL_OP_NO_TICKET", 16_384),
  ("SSL_OP_NO_TLSv1", 67_108_864),
  ("SSL_OP_NO_TLSv1_1", 268_435_456),
  ("SSL_OP_NO_TLSv1_2", 134_217_728),
  ("SSL_OP_NO_TLSv1_3", 536_870_912),
  ("SSL_OP_PRIORITIZE_CHACHA", 2_097_152),
  ("SSL_OP_TLS_ROLLBACK_BUG", 8_388_608),
  ("TLS1_VERSION", 769),
  ("TLS1_1_VERSION", 770),
  ("TLS1_2_VERSION", 771),
  ("TLS1_3_VERSION", 772),
];

/// What a realm that loaded the module keeps.
struct Kept<'js> {
  module: Object<'js>,
  /// The prototypes of the classes.
  hash: Object<'js>,
  hmac: Object<'js>,
  cipher: Object<'js>,
  decipher: Object<'js>,
  ecdh: Object<'js>,
  field: Object<'js>,
  group: Object<'js>,
  sign: Object<'js>,
  verify: Object<'js>,
  key: Object<'js>,
  secret: Object<'js>,
  asymmetric: Object<'js>,
  public: Object<'js>,
  private: Object<'js>,
  /// What stands between them and the streams, by [`Base`], once there is any.
  lines: [RefCell<Option<Object<'js>>>; 2],
}

struct Loaded<'js>(Rc<Kept<'js>>);

// SAFETY: the values are of the context the userdata is stored on; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

fn loaded<'js>(ctx: &Ctx<'js>) -> Option<Rc<Kept<'js>>> {
  ctx.userdata::<Loaded<'js>>().map(|loaded| Rc::clone(&loaded.0))
}

fn crypto<'js>(ctx: &Ctx<'js>) -> Result<Rc<Kept<'js>>> {
  loaded(ctx).ok_or_else(|| rquickjs::Exception::throw_internal(ctx, "node:crypto is not loaded"))
}

impl<'js> Kept<'js> {
  /// The prototypes of those that are streams, by which kind.
  fn streams(&self) -> [(Base, Vec<&Object<'js>>); 2] {
    [
      (
        Base::Transform,
        vec![&self.hash, &self.hmac, &self.cipher, &self.decipher],
      ),
      (Base::Writable, vec![&self.sign, &self.verify]),
    ]
  }

  /// Whether it is one of the prototypes, and no instance.
  fn is_prototype(&self, object: &Object<'js>) -> bool {
    self
      .streams()
      .iter()
      .any(|(_, prototypes)| prototypes.contains(&object))
      || self.lines.iter().any(|line| line.borrow().as_ref() == Some(object))
  }
}

/// The prototype of what a call makes: that of the class `new` was used on, or
/// `own` for a plain call, which makes one just the same.
fn new_target<'js>(call: &Call<'_, 'js>, own: &Object<'js>) -> Result<Object<'js>> {
  let this = call.this();
  match this.as_function() {
    Some(class) => class.get(rquickjs::atom::PredefinedAtom::Prototype),
    None => Ok(own.clone()),
  }
}

fn invalid_digest(ctx: &Ctx<'_>, name: Option<&str>) -> rquickjs::Error {
  let message = match name {
    Some(name) => format!("Invalid digest: {name}"),
    None => "Invalid digest".to_owned(),
  };
  coded(ctx, "TypeError", "ERR_CRYPTO_INVALID_DIGEST", &message)
}

/// Do some work, and answer with what `finish` makes of it: here and now without
/// a callback, or on a thread that may take its time.
fn job<'js, T: Send + 'static>(
  ctx: &Ctx<'js>,
  callback: &Value<'js>,
  run: impl FnOnce() -> Outcome<T> + Send + 'static,
  finish: impl FnOnce(&Ctx<'js>, T) -> Result<Vec<Value<'js>>> + 'js,
) -> Result<Value<'js>> {
  if callback.is_undefined() {
    let values = finish(ctx, run().or_throw(ctx)?)?;
    let first = values.into_iter().next();
    return Ok(first.unwrap_or_else(|| Value::new_undefined(ctx.clone())));
  }
  let run = move || run().map(|done| Box::new(done) as Box<dyn Any + Send>);
  let finish = move |ctx: &Ctx<'js>, done: Box<dyn Any + Send>| match done.downcast::<T>() {
    Ok(done) => finish(ctx, *done),
    Err(_) => Ok(Vec::new()),
  };
  aside(ctx, callback, Box::new(run), Box::new(finish));
  Ok(Value::new_undefined(ctx.clone()))
}

type Run = Box<dyn FnOnce() -> Outcome<Box<dyn Any + Send>> + Send>;
type Finish<'js> = Box<dyn FnOnce(&Ctx<'js>, Box<dyn Any + Send>) -> Result<Vec<Value<'js>>> + 'js>;

/// The one body of [`job`] that a task is made of, whatever is done in it.
fn aside<'js>(ctx: &Ctx<'js>, callback: &Value<'js>, run: Run, finish: Finish<'js>) {
  let running = tokio::task::spawn_blocking(run);
  let callback = callback.clone();
  let ctx = ctx.clone();
  crate::background::start(&ctx.clone(), async move {
    let done = running.await;
    crate::background::turn(&ctx).await;
    let done = done
      .map_err(|error| rquickjs::Exception::throw_internal(&ctx, &error.to_string()))
      .and_then(|done| done.or_throw(&ctx))
      .and_then(|done| finish(&ctx, done));
    let args = match done {
      Ok(mut values) => {
        values.insert(0, Value::new_null(ctx.clone()));
        Ok(values)
      },
      Err(error) => caught(&ctx, error).map(|error| vec![error]),
    };
    let nothing = Value::new_undefined(ctx.clone());
    let told = args.and_then(|args| apply(&callback, &nothing, &args));
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
  });
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  crate::lazy::ensure(ctx, "Buffer")?;
  let under = |base: Option<&Object<'js>>| match base {
    Some(base) => Object::new_proto(ctx.clone(), Some(base)),
    None => Object::new(ctx.clone()),
  };
  let key = under(None)?;
  let asymmetric = under(Some(&key))?;
  let module = Object::new(ctx.clone())?;
  let kept = Rc::new(Kept {
    module: module.clone(),
    hash: under(None)?,
    hmac: under(None)?,
    cipher: under(None)?,
    decipher: under(None)?,
    ecdh: under(None)?,
    field: under(None)?,
    group: under(None)?,
    sign: under(None)?,
    verify: under(None)?,
    secret: under(Some(&key))?,
    public: under(Some(&asymmetric))?,
    private: under(Some(&asymmetric))?,
    asymmetric,
    key,
    lines: [const { RefCell::new(None) }; 2],
  });
  methods(&module, true, FUNCTIONS)?;
  generate::promised(ctx, &module)?;
  hash::define(ctx, &module, &kept.hash, &kept.hmac)?;
  cipher::define(ctx, &module, &kept.cipher, &kept.decipher)?;
  exchange::define(ctx, &module, &kept.ecdh)?;
  groups::define(ctx, &module, &kept.field, &kept.group)?;
  signing::define(ctx, &module, &kept.sign, &kept.verify)?;
  objects::define(ctx, &module, &kept)?;
  let constants = Object::new(ctx.clone())?;
  for (name, value) in CONSTANTS {
    constants.set(*name, *value)?;
  }
  module.set("constants", constants)?;
  let drawn: Value<'js> = module.get("randomBytes")?;
  for alias in ["prng", "pseudoRandomBytes", "rng"] {
    module.prop(
      alias,
      rquickjs::object::Property::from(drawn.clone())
        .writable()
        .configurable(),
    )?;
  }
  let web: Object<'js> = ctx.globals().get("crypto")?;
  module.set("subtle", web.get::<_, Value<'js>>("subtle")?)?;
  module.set("webcrypto", web)?;
  crate::utils::userdata::keep(ctx, Loaded(Rc::clone(&kept)));
  for (base, prototypes) in kept.streams() {
    lazy::are_streams(ctx, base, &prototypes)?;
  }
  Ok(module)
}

/// Another of a `KeyObject` or a `CryptoKey`, for the same key; `None` for what is
/// neither.
pub(crate) fn cloned_key<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<Value<'js>>> {
  if let Some(key) = objects::key_of(value) {
    return objects::wrap(ctx, key).map(Some);
  }
  match rquickjs::Class::<crate::crypto::web::CryptoKey<'js>>::from_value(value) {
    Ok(key) => key.borrow().made().into_js(ctx).map(Some),
    Err(_) => Ok(None),
  }
}

/// A `KeyObject` or a `CryptoKey`, by what it takes to make another in any realm.
#[derive(Clone)]
pub(crate) enum AnyKey {
  Object(keys::Key),
  Web(crate::crypto::web::Made),
}

pub(crate) fn any_key(value: &Value<'_>) -> Option<AnyKey> {
  if let Some(key) = objects::key_of(value) {
    return Some(AnyKey::Object(key));
  }
  let key = rquickjs::Class::<crate::crypto::web::CryptoKey<'_>>::from_value(value).ok()?;
  let made = key.borrow().made();
  Some(AnyKey::Web(made))
}

impl AnyKey {
  pub fn value<'js>(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    match self {
      Self::Object(key) => {
        namespace(ctx)?;
        objects::wrap(ctx, key)
      },
      Self::Web(made) => {
        crate::lazy::ensure(ctx, "CryptoKey")?;
        made.into_js(ctx)
      },
    }
  }
}

/// `require('crypto')`.
pub(crate) fn namespace<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  match loaded(ctx) {
    Some(kept) => Ok(kept.module.clone()),
    None => build(ctx),
  }
}

/// `node:stream` is there now, so that `instanceof` may ask.
pub(in crate::node) fn streams_are_made(ctx: &Ctx<'_>) -> Result<()> {
  let Some(kept) = loaded(ctx) else {
    return Ok(());
  };
  for (base, prototypes) in kept.streams() {
    lazy::are_streams(ctx, base, &prototypes)?;
  }
  Ok(())
}

pub struct CryptoModule;

impl ModuleDef for CryptoModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare("default")?;
    for name in EXPORTS {
      declare.declare(*name)?;
    }
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    let module = namespace(ctx)?;
    for name in EXPORTS {
      exports.export(*name, module.get::<_, Value<'js>>(*name)?)?;
    }
    exports.export("default", module)?;
    Ok(())
  }
}
