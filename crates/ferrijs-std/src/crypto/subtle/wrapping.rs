// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use crate::exceptions::DOMException;
use crate::utils::{bytes::ObjectBytes, result::ResultExt};
use rquickjs::{Array, ArrayBuffer, Class, Ctx, FromJs, Result, Value};
use rquickjs::{CatchResultExt as _, Object};

use super::{
  EncryptionMode,
  crypto_key::CryptoKey,
  encryption::{self, encrypt_decrypt},
  encryption_algorithm::EncryptionAlgorithm,
  export_key::{ExportOutput, export_key},
  import_key::import_key,
  key_algorithm::{KeyFormat, KeyFormatData},
};

pub async fn subtle_wrap_key<'js>(
  ctx: Ctx<'js>,
  format: Value<'js>,
  key: Class<'js, CryptoKey<'js>>,
  wrapping_key: Class<'js, CryptoKey<'js>>,
  wrap_algo: EncryptionAlgorithm,
) -> Result<ArrayBuffer<'js>> {
  let format = KeyFormat::from_js(&ctx, format)?;
  let key = key.borrow();

  let export = export_key(&ctx, format, &key)?;

  let (bytes, padding) = match export {
    ExportOutput::Bytes(bytes) => (bytes, 0),
    ExportOutput::Object(value) => {
      let json = ctx
        .json_stringify(value)?
        .or_throw_msg(&ctx, "Key has no JSON form")?
        .to_string()?;
      (json.into_bytes(), b' ')
    },
  };

  let wrapping_key = wrapping_key.borrow();
  wrapping_key.check_validity("wrapKey").or_throw(&ctx)?;

  let bytes = encrypt_decrypt(
    &ctx,
    &wrap_algo,
    &wrapping_key,
    &bytes,
    EncryptionMode::Wrapping(padding),
    encryption::EncryptionOperation::Encrypt,
  )?;

  ArrayBuffer::new(ctx, bytes)
}

//cant take more than 7 args
pub async fn subtle_unwrap_key<'js>(
  format: Value<'js>,
  wrapped_key: Value<'js>,
  unwrapping_key: Class<'js, CryptoKey<'js>>,
  unwrap_algo: EncryptionAlgorithm,
  unwrapped_key_algo: Value<'js>,
  extractable: bool,
  key_usages: Array<'js>,
) -> Result<Class<'js, CryptoKey<'js>>> {
  let ctx = format.ctx().clone();
  let format = KeyFormat::from_js(&ctx, format)?;
  let unwrapping_key = unwrapping_key.borrow();
  unwrapping_key.check_validity("unwrapKey").or_throw(&ctx)?;

  let bytes = ObjectBytes::from(&ctx, &wrapped_key)?;
  let bytes = bytes.as_bytes(&ctx)?;

  let padding = match format {
    KeyFormat::Jwk => b' ',
    _ => 0,
  };

  let bytes = encrypt_decrypt(
    &ctx,
    &unwrap_algo,
    &unwrapping_key,
    bytes,
    EncryptionMode::Wrapping(padding),
    encryption::EncryptionOperation::Decrypt,
  )?;

  let key_format = match format {
    KeyFormat::Jwk => KeyFormatData::Jwk(parse_jwk(&ctx, &bytes)?),
    KeyFormat::Raw => KeyFormatData::Raw(ObjectBytes::Vec(bytes)),
    KeyFormat::RawPrivate => KeyFormatData::RawPrivate(ObjectBytes::Vec(bytes)),
    KeyFormat::RawPublic => KeyFormatData::RawPublic(ObjectBytes::Vec(bytes)),
    KeyFormat::RawSecret => KeyFormatData::RawSecret(ObjectBytes::Vec(bytes)),
    KeyFormat::RawSeed => KeyFormatData::RawSeed(ObjectBytes::Vec(bytes)),
    KeyFormat::Spki => KeyFormatData::Spki(ObjectBytes::Vec(bytes)),
    KeyFormat::Pkcs8 => KeyFormatData::Pkcs8(ObjectBytes::Vec(bytes)),
  };

  import_key(ctx, key_format, unwrapped_key_algo, extractable, key_usages)
}

fn parse_jwk<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Object<'js>> {
  let text = String::from_utf8_lossy(bytes).into_owned();
  match ctx.json_parse(text).catch(ctx) {
    Ok(value) if value.is_object() => Object::from_value(value),
    _ => Err(DOMException::data_error(ctx, "The wrapped key is not a JSON Web Key")),
  }
}
