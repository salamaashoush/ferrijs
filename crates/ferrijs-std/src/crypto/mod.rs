// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

pub(crate) mod digest;
pub(crate) mod hash;
mod own;
pub(crate) mod provider;
pub(crate) mod random;
pub(crate) mod subtle;

use std::sync::LazyLock;

use rquickjs::atom::PredefinedAtom;
use rquickjs::prelude::{Async, Func};
use rquickjs::{Class, Ctx, Exception, Result};

use crate::utils::native::{Native, methods};
pub(crate) use random::bytes as random_byte_array;
pub use subtle::CryptoKey;
use subtle::{
  SubtleCrypto, subtle_decapsulate_bits, subtle_decapsulate_key, subtle_decrypt, subtle_derive_bits, subtle_derive_key,
  subtle_digest, subtle_encapsulate_bits, subtle_encapsulate_key, subtle_encrypt, subtle_export_key,
  subtle_generate_key, subtle_import_key, subtle_sign, subtle_unwrap_key, subtle_verify, subtle_wrap_key,
};

pub(crate) static CRYPTO_PROVIDER: LazyLock<provider::DefaultProvider> = LazyLock::new(|| provider::DefaultProvider {});

#[rquickjs::class]
#[derive(rquickjs::JsLifetime, rquickjs::class::Trace)]
struct Crypto {}

#[rquickjs::methods]
impl Crypto {
  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'_>) -> Result<Self> {
    Err(Exception::throw_type(&ctx, "Illegal constructor"))
  }

  #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
  pub fn to_string_tag() -> &'static str {
    stringify!(Crypto)
  }
}

pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();

  Class::<Crypto>::define(&globals)?;
  let crypto = Class::instance(ctx.clone(), Crypto {})?;

  if let Some(prototype) = Class::<Crypto>::prototype(ctx)? {
    const FUNCTIONS: &[(&str, i32, Native)] = &[
      ("getRandomValues", 1, crate::node::crypto::random::VALUES),
      ("randomUUID", 0, |call| call.answer(random::uuid())),
    ];
    methods(&prototype, true, FUNCTIONS)?;
  }

  Class::<SubtleCrypto>::define(&globals)?;
  Class::<CryptoKey<'_>>::define(&globals)?;

  let subtle = Class::instance(ctx.clone(), SubtleCrypto {})?;
  subtle.set("decapsulateBits", Func::from(Async(subtle_decapsulate_bits)))?;
  subtle.set("decapsulateKey", Func::from(Async(subtle_decapsulate_key)))?;
  subtle.set("decrypt", Func::from(Async(subtle_decrypt)))?;
  subtle.set("deriveKey", Func::from(Async(subtle_derive_key)))?;
  subtle.set("deriveBits", Func::from(Async(subtle_derive_bits)))?;
  subtle.set("digest", Func::from(Async(subtle_digest)))?;
  subtle.set("encrypt", Func::from(Async(subtle_encrypt)))?;
  subtle.set("encapsulateBits", Func::from(Async(subtle_encapsulate_bits)))?;
  subtle.set("encapsulateKey", Func::from(Async(subtle_encapsulate_key)))?;
  subtle.set("exportKey", Func::from(Async(subtle_export_key)))?;
  subtle.set("generateKey", Func::from(Async(subtle_generate_key)))?;
  subtle.set("importKey", Func::from(Async(subtle_import_key)))?;
  subtle.set("sign", Func::from(Async(subtle_sign)))?;
  subtle.set("verify", Func::from(Async(subtle_verify)))?;
  subtle.set("wrapKey", Func::from(Async(subtle_wrap_key)))?;
  subtle.set("unwrapKey", Func::from(Async(subtle_unwrap_key)))?;
  crypto.set("subtle", subtle)?;

  globals.set("crypto", crypto)?;

  Ok(())
}
