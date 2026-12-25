//! `Hash` and `Hmac`, after Node 27's `lib/internal/crypto/hash.js`.

use rquickjs::class::Trace;
use rquickjs::{Array, Class, Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use super::fault::Fault;
use super::given::{self, encoded, length_option, output_encoding, with_bytes};
use super::{crypto, new_target, objects};
use crate::crypto::digest::{Digest, Kind, Mac, NAMES, NotThatLong};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, class, methods};
use crate::utils::raw::Ref;

/// The longest digest a script may ask for: `validateUint32`'s most.
const MOST: f64 = 4_294_967_295.0;

enum State {
  Digest(Digest),
  Mac(Mac),
  Over,
}

/// What a `Hash` or an `Hmac` is, below its prototype.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
pub struct Hashing {
  #[qjs(skip_trace)]
  state: State,
  /// A stream that has been flushed, which a digest may still be asked of.
  #[qjs(skip_trace)]
  flushed: Option<Vec<u8>>,
}

impl Hashing {
  fn new(state: State) -> Self {
    Self { state, flushed: None }
  }
}

fn over(ctx: &Ctx<'_>) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_CRYPTO_HASH_FINALIZED", "Digest already called")
}

fn of_this<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, Hashing>> {
  Class::from_value(&call.this()).map_err(|_| rquickjs::Exception::throw_type(call.ctx(), "Illegal invocation"))
}

fn unknown(ctx: &Ctx<'_>) -> rquickjs::Error {
  Fault::plain("Digest method not supported").throw(ctx)
}

fn wrong_length(ctx: &Ctx<'_>) -> rquickjs::Error {
  Fault::not_xof().throw(ctx)
}

/// `options.outputLength`, or whatever that is called.
fn asked_length<'js>(ctx: &Ctx<'js>, options: &Value<'js>, name: &str) -> Result<Option<usize>> {
  let length = given::member(options, "outputLength")?;
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
  Ok(length_option(ctx, &length, name, MOST)?.map(|length| length as usize))
}

/// What only the cSHAKE functions take, which there are none of here.
fn no_customization<'js>(ctx: &Ctx<'js>, options: &Value<'js>) -> Result<()> {
  for name in ["functionName", "customization"] {
    let value = given::member(options, name)?;
    if !value.is_undefined() {
      let shown = format!("options.{name}");
      with_bytes(
        ctx,
        &value,
        &Value::new_undefined(ctx.clone()),
        &shown,
        given::BYTES,
        |_| (),
      )?;
      return Err(unknown(ctx));
    }
  }
  Ok(())
}

/// Keep the options a stream would be made with, where there are any.
pub(super) fn with_options<'js, C: rquickjs::class::JsClass<'js>>(
  made: &Class<'js, C>,
  options: &Value<'js>,
) -> Result<()> {
  if options.is_object() {
    let options = rquickjs::object::Property::from(options.clone())
      .writable()
      .configurable();
    made.prop("_options", options)?;
  }
  Ok(())
}

fn new_hash<'js>(call: &Call<'_, 'js>, prototype: Object<'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (algorithm, options) = (call.arg(0), call.arg(1));
  check::string(ctx, &algorithm, "algorithm")?;
  let length = asked_length(ctx, &options, "options.outputLength")?;
  no_customization(ctx, &options)?;
  let kind = Kind::named(&text_of(&algorithm)?).ok_or_else(|| unknown(ctx))?;
  let digest = Digest::new(kind, length).map_err(|_| wrong_length(ctx))?;
  let made = Class::instance_proto(Hashing::new(State::Digest(digest)), prototype)?;
  with_options(&made, &options)?;
  Ok(made.into_value())
}

const HASH: Native = |call| {
  let prototype = new_target(&call, &crypto(call.ctx())?.hash)?;
  new_hash(&call, prototype)
};

pub(super) const CREATE_HASH: Native = |call| new_hash(&call, crypto(call.ctx())?.hash.clone());

fn new_hmac<'js>(call: &Call<'_, 'js>, prototype: Object<'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (name, options) = (call.arg(0), call.arg(2));
  check::string(ctx, &name, "hmac")?;
  let encoding = given::member(&options, "encoding")?;
  if !encoding.is_undefined() && !encoding.is_null() {
    check::string(ctx, &encoding, "options.encoding")?;
  }
  let start = |key: &[u8]| {
    let name = text_of(&name)?;
    let kind = Kind::named(&name).ok_or_else(|| super::invalid_digest(ctx, Some(&name)))?;
    Mac::new(kind, key).map_err(|NotThatLong| Fault::plain("error:00000000:lib(0)::reason(0)").throw(ctx))
  };
  let mac = objects::with_secret(ctx, &call.arg(1), &encoding, start)??;
  let made = Class::instance_proto(Hashing::new(State::Mac(mac)), prototype)?;
  with_options(&made, &options)?;
  Ok(made.into_value())
}

const HMAC: Native = |call| {
  let prototype = new_target(&call, &crypto(call.ctx())?.hmac)?;
  new_hmac(&call, prototype)
};

pub(super) const CREATE_HMAC: Native = |call| new_hmac(&call, crypto(call.ctx())?.hmac.clone());

/// Refuse what `Buffer.from` would only cut short.
pub(super) fn whole_text<'js>(ctx: &Ctx<'js>, data: &Value<'js>, encoding: &Value<'js>) -> Result<()> {
  let Some(text) = data.as_string().filter(|_| encoding.is_string()) else {
    return Ok(());
  };
  if !text_of(encoding)?.eq_ignore_ascii_case("hex") {
    return Ok(());
  }
  let length = text.clone().to_cstring()?.len();
  if length % 2 == 0 {
    return Ok(());
  }
  let reason = format!("is invalid for data of length {length}");
  Err(check::invalid_value(ctx, "TypeError", "encoding", encoding, &reason))
}

const UPDATE: Native = |call| {
  let ctx = call.ctx();
  let hashing = of_this(&call)?;
  let (data, encoding) = (call.arg(0), call.arg(1));
  if matches!(hashing.borrow().state, State::Over) {
    return Err(over(ctx));
  }
  whole_text(ctx, &data, &encoding)?;
  with_bytes(ctx, &data, &encoding, "data", given::VIEW, |bytes| {
    match &mut hashing.borrow_mut().state {
      State::Digest(digest) => digest.update(bytes),
      State::Mac(mac) => mac.update(bytes),
      State::Over => {},
    }
  })?;
  Ok(call.this())
};

/// The digest, and what it was made of gone.
fn finish(ctx: &Ctx<'_>, hashing: &Class<'_, Hashing>) -> Result<Vec<u8>> {
  let state = std::mem::replace(&mut hashing.borrow_mut().state, State::Over);
  match state {
    State::Digest(digest) => {
      let mut bytes = crate::utils::alloc::zeroed(ctx, "outputLength", digest.length())?;
      digest.finish(&mut bytes);
      Ok(bytes)
    },
    State::Mac(mac) => Ok(mac.finish()),
    State::Over => Err(over(ctx)),
  }
}

const DIGEST: Native = |call| {
  let ctx = call.ctx();
  let hashing = of_this(&call)?;
  if let Some(bytes) = hashing.borrow_mut().flushed.take() {
    return encoded(ctx, bytes, output_encoding(ctx, &call.arg(0))?.as_ref());
  }
  if matches!(hashing.borrow().state, State::Over) {
    return Err(over(ctx));
  }
  let encoding = output_encoding(ctx, &call.arg(0))?;
  encoded(ctx, finish(ctx, &hashing)?, encoding.as_ref())
};

const DIGEST_MAC: Native = |call| {
  let ctx = call.ctx();
  let hashing = of_this(&call)?;
  if matches!(hashing.borrow().state, State::Over) {
    crate::node::util::warn_once(ctx, "DEP0206", "Calling Hmac.digest() more than once is deprecated.")?;
    return encoded(ctx, Vec::new(), output_encoding(ctx, &call.arg(0))?.as_ref());
  }
  let encoding = output_encoding(ctx, &call.arg(0))?;
  encoded(ctx, finish(ctx, &hashing)?, encoding.as_ref())
};

const COPY: Native = |call| {
  let ctx = call.ctx();
  let hashing = of_this(&call)?;
  let options = call.arg(0);
  let asked = asked_length(ctx, &options, "options.outputLength")?;
  let copy = match &hashing.borrow().state {
    State::Digest(digest) => digest.copy(asked).map_err(|_| wrong_length(ctx))?,
    _ => return Err(over(ctx)),
  };
  let made = Class::instance_proto(Hashing::new(State::Digest(copy)), crypto(ctx)?.hash.clone())?;
  with_options(&made, &options)?;
  Ok(made.into_value())
};

const TRANSFORM: Native = |call| {
  let ctx = call.ctx();
  let hashing = of_this(&call)?;
  let undefined = call.engine().undefined();
  let updated = with_bytes(ctx, &call.arg(0), &call.arg(1), "chunk", given::VIEW, |bytes| {
    match &mut hashing.borrow_mut().state {
      State::Digest(digest) => digest.update(bytes),
      State::Mac(mac) => mac.update(bytes),
      State::Over => return false,
    }
    true
  })?;
  if updated {
    call.arg_ref(2).call(undefined.by_ref(), &[])?;
  } else {
    let error = coded(ctx, "Error", "ERR_CRYPTO_HASH_UPDATE_FAILED", "Hash update failed");
    let error = crate::utils::native::caught(ctx, error)?;
    call.arg_ref(2).call(undefined.by_ref(), &[Ref::of(&error)])?;
  }
  call.undefined()
};

const FLUSH: Native = |call| {
  let ctx = call.ctx();
  let hashing = of_this(&call)?;
  let bytes = if matches!(hashing.borrow().state, State::Over) {
    Vec::new()
  } else {
    let bytes = finish(ctx, &hashing)?;
    // Node leaves a `Hash` one to ask for its digest again.
    hashing.borrow_mut().flushed = Some(bytes.clone());
    bytes
  };
  let bytes = encoded(ctx, bytes, None)?;
  crate::node::net::args::invoke(&hashing, "push", &[bytes])?;
  let undefined = call.engine().undefined();
  call.arg_ref(0).call(undefined.by_ref(), &[])?;
  call.undefined()
};

const FLUSH_MAC: Native = |call| {
  let ctx = call.ctx();
  let hashing = of_this(&call)?;
  let bytes = if matches!(hashing.borrow().state, State::Over) {
    Vec::new()
  } else {
    finish(ctx, &hashing)?
  };
  let bytes = encoded(ctx, bytes, None)?;
  crate::node::net::args::invoke(&hashing, "push", &[bytes])?;
  let undefined = call.engine().undefined();
  call.arg_ref(0).call(undefined.by_ref(), &[])?;
  call.undefined()
};

/// `crypto.hash(algorithm, input[, options])`
pub(super) const ONE_SHOT: Native = |call| {
  let ctx = call.ctx();
  let (algorithm, input, options) = (call.arg(0), call.arg(1), call.arg(2));
  check::string(ctx, &algorithm, "algorithm")?;
  if !input.is_string() && !given::is_view(&input) {
    return Err(check::invalid_type(ctx, "input", given::VIEW, &input));
  }
  let mut encoding = Some(crate::encoding::Encoder::Hex);
  let mut length = None;
  if !options.is_undefined() {
    let asked = if options.is_string() {
      options.clone()
    } else {
      check::object(ctx, &options, "options")?;
      length = asked_length(ctx, &options, "outputLength")?;
      no_customization(ctx, &options)?;
      given::member(&options, "outputEncoding")?
    };
    if !asked.is_undefined() && !asked.is_null() {
      check::string(ctx, &asked, "outputEncoding")?;
      let name = text_of(&asked)?;
      encoding = if name.eq_ignore_ascii_case("buffer") {
        None
      } else {
        let wrong = |_| check::invalid_value(ctx, "TypeError", "outputEncoding", &asked, "is invalid");
        Some(crate::encoding::Encoder::from_str(&name).map_err(wrong)?)
      };
    }
  }
  let name = text_of(&algorithm)?;
  let kind =
    Kind::named(&name).ok_or_else(|| Fault::plain(format!("Digest method {name} is not supported")).throw(ctx))?;
  let mut digest = Digest::new(kind, length).map_err(|_| wrong_length(ctx))?;
  let mut bytes = crate::utils::alloc::zeroed(ctx, "outputLength", digest.length())?;
  with_bytes(ctx, &input, &call.arg(9), "input", given::VIEW, |input| {
    digest.update(input);
  })?;
  digest.finish(&mut bytes);
  encoded(ctx, bytes, encoding.as_ref())
};

pub(super) const GET_HASHES: Native = |call| {
  let names = Array::new(call.ctx().clone())?;
  for (index, (name, _)) in NAMES.iter().enumerate() {
    names.set(index, *name)?;
  }
  names.into_js(call.ctx())
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, module: &Object<'js>, hash: &Object<'js>, hmac: &Object<'js>) -> Result<()> {
  module.set("Hash", class(ctx, "Hash", 2, hash, &[], HASH)?)?;
  methods(
    hash,
    true,
    &[
      ("copy", 1, COPY),
      ("_transform", 3, TRANSFORM),
      ("_flush", 1, FLUSH),
      ("update", 2, UPDATE),
      ("digest", 1, DIGEST),
    ],
  )?;
  module.set("Hmac", class(ctx, "Hmac", 3, hmac, &[], HMAC)?)?;
  hmac.set("update", hash.get::<_, Value<'js>>("update")?)?;
  methods(hmac, true, &[("digest", 1, DIGEST_MAC), ("_flush", 1, FLUSH_MAC)])?;
  hmac.set("_transform", hash.get::<_, Value<'js>>("_transform")?)
}
