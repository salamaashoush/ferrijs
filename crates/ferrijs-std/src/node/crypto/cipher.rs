//! `Cipheriv` and `Decipheriv`, after Node 27's `lib/internal/crypto/cipher.js`.

use rquickjs::class::Trace;
use rquickjs::{Class, Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use super::fault::{Fault, PROVIDER};
use super::given::{self, bytes_as, encoded, member, output_encoding, with_bytes};
use super::hash::{whole_text, with_options};
use super::{crypto, new_target, objects};
use crate::crypto::running::{LIST, Listed, Running, Wrong};
use crate::encoding::Encoder;
use crate::node::net::args::invoke;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, class, methods};

/// Bytes on their way out as text, of which only whole characters go.
struct Writer {
  name: String,
  encoder: Encoder,
  held: Vec<u8>,
}

impl Writer {
  fn write(&mut self, bytes: Vec<u8>, last: bool) -> std::result::Result<String, String> {
    self.held.extend(bytes);
    let whole = if last {
      self.held.len()
    } else {
      match &self.encoder {
        Encoder::Base64 | Encoder::Base64Url => self.held.len() / 3 * 3,
        Encoder::Utf16le | Encoder::Utf16be => self.held.len() / 2 * 2,
        Encoder::Utf8 => whole_characters(&self.held),
        _ => self.held.len(),
      }
    };
    let rest = self.held.split_off(whole);
    let out = std::mem::replace(&mut self.held, rest);
    self.encoder.encode_to_string(&out, true)
  }
}

/// How much of some UTF-8 there is without the character it may stop in.
fn whole_characters(bytes: &[u8]) -> usize {
  for back in 1..=bytes.len().min(3) {
    let at = bytes.len() - back;
    let long = match bytes[at] {
      0xc2..=0xdf => 2,
      0xe0..=0xef => 3,
      0xf0..=0xf4 => 4,
      0x80..=0xbf => continue,
      _ => break,
    };
    return if back < long { at } else { bytes.len() };
  }
  bytes.len()
}

/// What a `Cipheriv` or a `Decipheriv` is, below its prototype.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
pub struct Ciphering {
  #[qjs(skip_trace)]
  running: Option<Running>,
  #[qjs(skip_trace)]
  encrypts: bool,
  #[qjs(skip_trace)]
  sealed: bool,
  /// How long its tag is, where that was said.
  #[qjs(skip_trace)]
  tag_length: Option<usize>,
  #[qjs(skip_trace)]
  tag: Option<Vec<u8>>,
  #[qjs(skip_trace)]
  writer: Option<Writer>,
}

fn of_this<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, Ciphering>> {
  Class::from_value(&call.this()).map_err(|_| rquickjs::Exception::throw_type(call.ctx(), "Illegal invocation"))
}

fn invalid_state(ctx: &Ctx<'_>, operation: &str) -> rquickjs::Error {
  let message = format!("Invalid state for operation {operation}");
  coded(ctx, "Error", "ERR_CRYPTO_INVALID_STATE", &message)
}

fn wrong_tag(ctx: &Ctx<'_>, length: usize) -> rquickjs::Error {
  let message = format!("Invalid authentication tag length: {length}");
  coded(ctx, "TypeError", "ERR_CRYPTO_INVALID_AUTH_TAG", &message)
}

fn is_tag_length(length: usize) -> bool {
  matches!(length, 4 | 8 | 12..=16)
}

fn new_cipher<'js>(call: &Call<'_, 'js>, prototype: Object<'js>, encrypts: bool) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (name, key, iv, options) = (call.arg(0), call.arg(1), call.arg(2), call.arg(3));
  check::string(ctx, &name, "cipher")?;
  let undefined = call.undefined()?;
  let encoding = member(&options, "encoding")?;
  let encoding = if encoding.is_null() {
    undefined.clone()
  } else {
    encoding
  };
  let key = objects::with_secret(ctx, &key, &encoding, <[u8]>::to_vec)?;
  let iv = if iv.is_null() {
    None
  } else {
    Some(bytes_as(ctx, &iv, &undefined, "iv", given::BYTES)?)
  };
  let asked = member(&options, "authTagLength")?;
  let tag_length = match asked.as_number() {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A small whole number.
    Some(length) if length.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&length) => Some(length as usize),
    None if asked.is_undefined() || asked.is_null() => None,
    _ => {
      let name = "options.authTagLength";
      return Err(check::invalid_value(ctx, "TypeError", name, &asked, "is invalid"));
    },
  };

  let cipher = Listed::named(&text_of(&name)?)
    .ok_or_else(|| coded(ctx, "Error", "ERR_CRYPTO_UNKNOWN_CIPHER", "Unknown cipher"))?;
  if key.len() != cipher.key {
    return Err(coded(
      ctx,
      "RangeError",
      "ERR_CRYPTO_INVALID_KEYLEN",
      "Invalid key length",
    ));
  }
  let iv = iv.unwrap_or_default();
  if !cipher.takes_iv(iv.len()) {
    let message = "Invalid initialization vector";
    return Err(coded(ctx, "TypeError", "ERR_CRYPTO_INVALID_IV", message));
  }
  let sealed = cipher.mode.is_sealed();
  if sealed && let Some(length) = tag_length.filter(|length| !is_tag_length(*length)) {
    return Err(wrong_tag(ctx, length));
  }
  let running = Running::new(cipher, encrypts, &key, &iv).map_err(|_| bad_decrypt(ctx, Wrong::Message))?;
  let made = Class::instance_proto(
    Ciphering {
      running: Some(running),
      encrypts,
      sealed,
      tag_length,
      tag: None,
      writer: None,
    },
    prototype,
  )?;
  with_options(&made, &options)?;
  Ok(made.into_value())
}

const CIPHER: Native = |call| {
  let prototype = new_target(&call, &crypto(call.ctx())?.cipher)?;
  new_cipher(&call, prototype, true)
};

const DECIPHER: Native = |call| {
  let prototype = new_target(&call, &crypto(call.ctx())?.decipher)?;
  new_cipher(&call, prototype, false)
};

pub(super) const CREATE_CIPHER: Native = |call| new_cipher(&call, crypto(call.ctx())?.cipher.clone(), true);
pub(super) const CREATE_DECIPHER: Native = |call| new_cipher(&call, crypto(call.ctx())?.decipher.clone(), false);

fn bad_decrypt(ctx: &Ctx<'_>, wrong: Wrong) -> rquickjs::Error {
  let (reason, text) = match wrong {
    Wrong::Length => (107, "wrong final block length"),
    Wrong::Message => (100, "bad decrypt"),
    Wrong::NoTag => (119, "tag not set"),
  };
  Fault::openssl(PROVIDER, reason, text).throw(ctx)
}

/// The bytes that came out, or what of them is text already.
fn given_out<'js>(
  ctx: &Ctx<'js>,
  ciphering: &Class<'js, Ciphering>,
  bytes: Vec<u8>,
  encoding: &Value<'js>,
  last: bool,
) -> Result<Value<'js>> {
  let Some(encoder) = output_encoding(ctx, encoding)? else {
    return encoded(ctx, bytes, None);
  };
  let mut ciphering = ciphering.borrow_mut();
  let name = text_of(encoding)?;
  if let Some(writer) = &ciphering.writer
    && std::mem::discriminant(&writer.encoder) != std::mem::discriminant(&encoder)
  {
    let reason = format!("cannot be changed from '{}'", writer.name);
    return Err(check::invalid_value(
      ctx,
      "TypeError",
      "outputEncoding",
      encoding,
      &reason,
    ));
  }
  let writer = ciphering.writer.get_or_insert_with(|| Writer {
    name,
    encoder,
    held: Vec::new(),
  });
  let text = writer.write(bytes, last);
  text
    .map_err(|message| rquickjs::Exception::throw_message(ctx, &message))?
    .into_js(ctx)
}

fn pass<'js>(ctx: &Ctx<'js>, ciphering: &Class<'js, Ciphering>, data: &[u8]) -> Result<Vec<u8>> {
  let mut ciphering = ciphering.borrow_mut();
  let Some(running) = &mut ciphering.running else {
    return Err(Fault::plain("Trying to add data in unsupported state").throw(ctx));
  };
  running
    .update(data)
    .map_err(|_| Fault::plain("Trying to add data in unsupported state").throw(ctx))
}

const UPDATE: Native = |call| {
  let ctx = call.ctx();
  let ciphering = of_this(&call)?;
  let (data, encoding, output) = (call.arg(0), call.arg(1), call.arg(2));
  whole_text(ctx, &data, &encoding)?;
  output_encoding(ctx, &output)?;
  let out = with_bytes(ctx, &data, &encoding, "data", given::VIEW, |data| {
    pass(ctx, &ciphering, data)
  })??;
  given_out(ctx, &ciphering, out, &output, false)
};

fn finish<'js>(ctx: &Ctx<'js>, ciphering: &Class<'js, Ciphering>) -> Result<Vec<u8>> {
  let mut ciphering = ciphering.borrow_mut();
  let running = ciphering
    .running
    .take()
    .ok_or_else(|| coded(ctx, "Error", "ERR_CRYPTO_INVALID_STATE", "Invalid state"))?;
  let (out, mut tag) = running.finish().map_err(|wrong| bad_decrypt(ctx, wrong))?;
  if ciphering.sealed && ciphering.encrypts {
    // A shorter one is the first bytes of the whole.
    tag.truncate(ciphering.tag_length.unwrap_or(16));
    ciphering.tag = Some(tag);
  }
  Ok(out)
}

const FINAL: Native = |call| {
  let ctx = call.ctx();
  let ciphering = of_this(&call)?;
  let out = finish(ctx, &ciphering)?;
  given_out(ctx, &ciphering, out, &call.arg(0), true)
};

const TRANSFORM: Native = |call| {
  let ctx = call.ctx();
  let ciphering = of_this(&call)?;
  let out = with_bytes(ctx, &call.arg(0), &call.arg(1), "chunk", given::VIEW, |data| {
    pass(ctx, &ciphering, data)
  })??;
  let out = encoded(ctx, out, None)?;
  invoke(&ciphering, "push", &[out])?;
  crate::utils::native::apply(&call.arg(2), &call.undefined()?, &[])
};

const FLUSH: Native = |call| {
  let ctx = call.ctx();
  let ciphering = of_this(&call)?;
  let undefined = call.undefined()?;
  match finish(ctx, &ciphering).and_then(|out| encoded(ctx, out, None)) {
    Ok(out) => {
      invoke(&ciphering, "push", &[out])?;
      crate::utils::native::apply(&call.arg(0), &undefined, &[])
    },
    Err(error) => {
      let error = crate::utils::native::caught(ctx, error)?;
      crate::utils::native::apply(&call.arg(0), &undefined, &[error])
    },
  }
};

const SET_AUTO_PADDING: Native = |call| {
  let ciphering = of_this(&call)?;
  let on = call.arg(0).as_bool() != Some(false) && (call.count() == 0 || check::truthy(&call.arg(0))?);
  match &mut ciphering.borrow_mut().running {
    Some(running) => running.pad(on),
    None => return Err(invalid_state(call.ctx(), "setAutoPadding")),
  }
  Ok(call.this())
};

const GET_AUTH_TAG: Native = |call| {
  let ctx = call.ctx();
  let tag = of_this(&call)?.borrow().tag.clone();
  encoded(ctx, tag.ok_or_else(|| invalid_state(ctx, "getAuthTag"))?, None)
};

const SET_AUTH_TAG: Native = |call| {
  let ctx = call.ctx();
  let ciphering = of_this(&call)?;
  let tag = bytes_as(ctx, &call.arg(0), &call.arg(1), "buffer", given::BYTES)?;
  let mut ciphering = ciphering.borrow_mut();
  if !ciphering.sealed || ciphering.tag.is_some() || ciphering.running.is_none() {
    return Err(invalid_state(ctx, "setAuthTag"));
  }
  if ciphering.tag_length.is_some_and(|length| length != tag.len()) || !is_tag_length(tag.len()) {
    return Err(wrong_tag(ctx, tag.len()));
  }
  if tag.len() != 16 && ciphering.tag_length.is_none() {
    // A short tag that nobody asked for is easier to guess than its owner thinks.
    crate::node::util::warn_once(
      ctx,
      "DEP0182",
      "Using AES-GCM authentication tags of less than 128 bits without specifying the authTagLength option when initializing decryption is deprecated.",
    )?;
  }
  if let Some(running) = &mut ciphering.running {
    running.expect(tag.clone());
  }
  ciphering.tag = Some(tag);
  Ok(call.this())
};

const SET_AAD: Native = |call| {
  let ctx = call.ctx();
  let ciphering = of_this(&call)?;
  let encoding = member(&call.arg(1), "encoding")?;
  let data = bytes_as(ctx, &call.arg(0), &encoding, "aadbuf", given::BYTES)?;
  let mut ciphering = ciphering.borrow_mut();
  let sealed = ciphering.sealed;
  match &mut ciphering.running {
    Some(running) if sealed && !running.has_begun() => running.associate(&data),
    _ => return Err(invalid_state(ctx, "setAAD")),
  }
  drop(ciphering);
  Ok(call.this())
};

pub(super) const GET_CIPHERS: Native = |call| {
  let mut names: Vec<&str> = LIST
    .iter()
    .flat_map(|cipher| [cipher.name, cipher.alias])
    .filter(|name| !name.is_empty() && !name.ends_with("cfb128"))
    .collect();
  names.sort_unstable();
  call.answer(names)
};

pub(super) const GET_CIPHER_INFO: Native = |call| {
  let ctx = call.ctx();
  let (which, options) = (call.arg(0), call.arg(1));
  let cipher = if which.is_number() {
    LIST.iter().find(|cipher| check::int(&which) == Some(cipher.number))
  } else if which.is_string() {
    Listed::named(&text_of(&which)?)
  } else {
    let expected = "one of type string or number";
    return Err(check::invalid_type(ctx, "nameOrNid", expected, &which));
  };
  let mut asked = [None; 2];
  if !options.is_undefined() {
    check::object(ctx, &options, "options")?;
    for (place, name) in asked.iter_mut().zip(["keyLength", "ivLength"]) {
      let length = member(&options, name)?;
      if !length.is_undefined() {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
        let length = check::between(ctx, &length, &format!("options.{name}"), 0.0, 2_147_483_647.0)? as usize;
        *place = Some(length);
      }
    }
  }
  let Some(cipher) = cipher else {
    return call.undefined();
  };
  let [key, iv] = asked;
  if key.is_some_and(|key| key != cipher.key) || iv.is_some_and(|iv| !cipher.takes_iv(iv)) {
    return call.undefined();
  }
  let info = Object::new(ctx.clone())?;
  info.set("mode", cipher.mode.name())?;
  info.set("name", cipher.name)?;
  info.set("nid", cipher.number)?;
  info.set("keyLength", cipher.key)?;
  if let Some(block) = cipher.block() {
    info.set("blockSize", block)?;
  }
  let iv = iv.unwrap_or_else(|| cipher.iv());
  if iv > 0 {
    info.set("ivLength", iv)?;
  }
  call.answer(info)
};

pub(super) fn define<'js>(
  ctx: &Ctx<'js>,
  module: &Object<'js>,
  cipher: &Object<'js>,
  decipher: &Object<'js>,
) -> Result<()> {
  const BOTH: &[(&str, i32, Native)] = &[
    ("_transform", 3, TRANSFORM),
    ("_flush", 1, FLUSH),
    ("update", 3, UPDATE),
    ("final", 1, FINAL),
    ("setAutoPadding", 1, SET_AUTO_PADDING),
    ("setAAD", 2, SET_AAD),
  ];
  module.set("Cipheriv", class(ctx, "Cipheriv", 4, cipher, &[], CIPHER)?)?;
  methods(cipher, true, BOTH)?;
  methods(cipher, true, &[("getAuthTag", 0, GET_AUTH_TAG)])?;
  module.set("Decipheriv", class(ctx, "Decipheriv", 4, decipher, &[], DECIPHER)?)?;
  methods(decipher, true, BOTH)?;
  methods(decipher, true, &[("setAuthTag", 2, SET_AUTH_TAG)])
}

#[cfg(test)]
mod tests {
  use super::whole_characters;

  #[test]
  fn a_character_is_not_cut() {
    let text = "a\u{e9}\u{20ac}\u{1f600}".as_bytes();
    let whole: Vec<usize> = (0..=text.len()).map(|end| whole_characters(&text[..end])).collect();
    assert_eq!(whole, [0, 1, 1, 3, 3, 3, 6, 6, 6, 6, 10]);
  }
}
