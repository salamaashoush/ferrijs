//! `node:crypto`, after Node 27's `lib/crypto.js`.
//!
//! AWS-LC, by `aws-lc-rs`, does what a host's own TLS has it for already, and
//! `crate::crypto` the little it leaves out. What neither can do is refused, with
//! `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, and never answered with something else.
//!
//! One instance per realm answers both `require` and `import`, so a key made
//! through one is an instance of the other's `KeyObject`.

mod fault;
mod generate;
pub(crate) mod given;
mod hash;
mod keys;
mod lazy;
mod objects;
pub(crate) mod random;
mod signing;

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

use super::{async_context, coded};
use crate::utils::native::{Call, Native, apply, caught, methods};
use fault::{Outcome, Thrown as _};
use lazy::Base;

const EXPORTS: &[&str] = &[
  "Hash",
  "Hmac",
  "KeyObject",
  "Sign",
  "Verify",
  "constants",
  "createHash",
  "createHmac",
  "createPrivateKey",
  "createPublicKey",
  "createSecretKey",
  "createSign",
  "createVerify",
  "generateKey",
  "generateKeyPair",
  "generateKeyPairSync",
  "generateKeySync",
  "getCurves",
  "getHashes",
  "getRandomValues",
  "hash",
  "randomBytes",
  "randomFill",
  "randomFillSync",
  "randomInt",
  "randomUUID",
  "randomUUIDv7",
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
  ("getHashes", 0, hash::GET_HASHES),
  ("getRandomValues", 1, random::VALUES),
  ("hash", 3, hash::ONE_SHOT),
  ("randomBytes", 2, random::BYTES),
  ("randomFill", 4, random::FILL),
  ("randomFillSync", 1, random::FILL_SYNC),
  ("randomInt", 3, random::INT),
  ("randomUUID", 1, random::UUID),
  ("randomUUIDv7", 1, random::UUID_7),
  ("sign", 4, signing::ONE_SIGN),
  ("timingSafeEqual", 0, signing::TIMING_SAFE_EQUAL),
  ("verify", 5, signing::ONE_VERIFY),
];

const CONSTANTS: &[(&str, i32)] = &[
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
];

/// What a realm that loaded the module keeps.
struct Kept<'js> {
  module: Object<'js>,
  /// The prototypes of the classes.
  hash: Object<'js>,
  hmac: Object<'js>,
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
  fn streams(&self) -> [(Base, [&Object<'js>; 2]); 2] {
    [
      (Base::Transform, [&self.hash, &self.hmac]),
      (Base::Writable, [&self.sign, &self.verify]),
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
  let (frame, callback) = (async_context::frame(ctx), callback.clone());
  let ctx = ctx.clone();
  ctx.clone().spawn(async move {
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
    let told = args.and_then(|args| async_context::within(&ctx, frame, || apply(&callback, &nothing, &args)));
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
  signing::define(ctx, &module, &kept.sign, &kept.verify)?;
  objects::define(ctx, &module, &kept)?;
  let constants = Object::new(ctx.clone())?;
  for (name, value) in CONSTANTS {
    constants.set(*name, *value)?;
  }
  module.set("constants", constants)?;
  let web: Object<'js> = ctx.globals().get("crypto")?;
  module.set("subtle", web.get::<_, Value<'js>>("subtle")?)?;
  module.set("webcrypto", web)?;
  let _ = ctx.store_userdata(Loaded(Rc::clone(&kept)));
  for (base, prototypes) in kept.streams() {
    lazy::are_streams(ctx, base, &prototypes)?;
  }
  Ok(module)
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
