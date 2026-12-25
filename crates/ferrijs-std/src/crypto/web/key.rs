//! `CryptoKey`.

use std::sync::Arc;

use rquickjs::atom::PredefinedAtom;
use rquickjs::class::{Trace, Tracer};
use rquickjs::{Array, Class, Ctx, IntoJs as _, Object, Result, TypedArray, Value};

use super::names::{Asked, Name, USAGES};
use crate::crypto::digest::Kind;
use crate::crypto::pair::{self, Pair};
use crate::exceptions::DOMException;
use crate::node::coded;

/// What a key is made of.
#[derive(Clone)]
pub(crate) enum Stuff {
  Secret(Arc<[u8]>),
  Pair(Arc<Pair>),
}

impl Stuff {
  pub fn is_private(&self) -> bool {
    matches!(self, Self::Pair(pair) if pair.is_private())
  }

  pub fn kind(&self) -> &'static str {
    match self {
      Self::Secret(_) => "secret",
      Self::Pair(pair) if pair.is_private() => "private",
      Self::Pair(_) => "public",
    }
  }
}

#[rquickjs::class]
#[derive(rquickjs::JsLifetime)]
pub struct CryptoKey<'js> {
  pub(crate) name: Name,
  pub(crate) stuff: Stuff,
  pub(crate) extractable: bool,
  pub(crate) usages: u16,
  pub(crate) hash: Option<Kind>,
  /// How long an HMAC key is, in bits.
  pub(crate) length: Option<u32>,
  shown: Option<Object<'js>>,
  listed: Option<Value<'js>>,
}

impl<'js> Trace<'js> for CryptoKey<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    if let Some(shown) = &self.shown {
      shown.trace(tracer);
    }
    if let Some(listed) = &self.listed {
      listed.trace(tracer);
    }
  }
}

fn hash_object<'js>(ctx: &Ctx<'js>, kind: Kind) -> Result<Object<'js>> {
  let hash = Object::new(ctx.clone())?;
  hash.set("name", Name::hash_text(kind))?;
  Ok(hash)
}

#[rquickjs::methods]
impl<'js> CryptoKey<'js> {
  #[qjs(constructor)]
  fn constructor(ctx: Ctx<'_>) -> Result<Self> {
    Err(coded(
      &ctx,
      "TypeError",
      "ERR_ILLEGAL_CONSTRUCTOR",
      "Illegal constructor",
    ))
  }

  #[qjs(get, rename = "type")]
  #[must_use]
  pub fn kind(&self) -> &'static str {
    self.stuff.kind()
  }

  #[qjs(get)]
  #[must_use]
  pub fn extractable(&self) -> bool {
    self.extractable
  }

  #[qjs(get)]
  pub fn algorithm(&mut self, ctx: Ctx<'js>) -> Result<Object<'js>> {
    if let Some(shown) = &self.shown {
      return Ok(shown.clone());
    }
    let shown = Object::new(ctx.clone())?;
    shown.set("name", self.name.text())?;
    match &self.stuff {
      Stuff::Secret(bytes) if self.name.is_aes() => shown.set("length", bytes.len() * 8)?,
      Stuff::Secret(_) => {
        if let Some(length) = self.length {
          shown.set("length", length)?;
        }
      },
      Stuff::Pair(pair) => match pair.algorithm {
        pair::Algorithm::Rsa => {
          let exponent = pair.rsa_numbers().map_or(&[][..], |(_, e)| e);
          shown.set("modulusLength", pair.modulus_bits())?;
          shown.set("publicExponent", TypedArray::<u8>::new(ctx.clone(), exponent)?)?;
        },
        pair::Algorithm::Ec(curve) => shown.set("namedCurve", curve.name())?,
        _ => {},
      },
    }
    if let Some(hash) = self.hash {
      shown.set("hash", hash_object(&ctx, hash)?)?;
    }
    self.shown = Some(shown.clone());
    Ok(shown)
  }

  #[qjs(get, rename = "usages")]
  pub fn listed(&mut self, ctx: Ctx<'js>) -> Result<Value<'js>> {
    if let Some(listed) = &self.listed {
      return Ok(listed.clone());
    }
    let listed = usage_list(&ctx, self.usages)?.into_value();
    self.listed = Some(listed.clone());
    Ok(listed)
  }

  #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
  #[must_use]
  pub fn to_string_tag() -> &'static str {
    "CryptoKey"
  }
}

pub(super) fn usage_list<'js>(ctx: &Ctx<'js>, set: u16) -> Result<Array<'js>> {
  let list = Array::new(ctx.clone())?;
  let names = USAGES.iter().enumerate().filter(|(bit, _)| set & (1 << bit) != 0);
  for (index, (_, name)) in names.enumerate() {
    list.set(index, *name)?;
  }
  Ok(list)
}

/// A key that is still to be handed to a script. It may be made on any thread.
#[derive(Clone)]
pub(crate) struct Made {
  pub name: Name,
  pub stuff: Stuff,
  pub extractable: bool,
  pub usages: u16,
  pub hash: Option<Kind>,
  pub length: Option<u32>,
}

impl Made {
  pub fn new(asked: &Asked, stuff: Stuff, extractable: bool, usages: u16) -> Self {
    let length = match &stuff {
      Stuff::Secret(bytes) if asked.name() == Name::Hmac => {
        asked.length.or_else(|| u32::try_from(bytes.len() * 8).ok())
      },
      _ => None,
    };
    Self {
      name: asked.name(),
      stuff,
      extractable,
      usages,
      hash: asked.hash,
      length,
    }
  }

  pub fn into_js<'js>(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    let key = CryptoKey {
      name: self.name,
      stuff: self.stuff,
      extractable: self.extractable,
      usages: self.usages,
      hash: self.hash,
      length: self.length,
      shown: None,
      listed: None,
    };
    Class::instance(ctx.clone(), key)?.into_js(ctx)
  }
}

impl CryptoKey<'_> {
  /// What it takes to make another just like it.
  pub(crate) fn made(&self) -> Made {
    Made {
      name: self.name,
      stuff: self.stuff.clone(),
      extractable: self.extractable,
      usages: self.usages,
      hash: self.hash,
      length: self.length,
    }
  }

  pub(crate) fn pair(&self) -> Option<&Arc<Pair>> {
    match &self.stuff {
      Stuff::Pair(pair) => Some(pair),
      Stuff::Secret(_) => None,
    }
  }

  pub(crate) fn secret(&self) -> &[u8] {
    match &self.stuff {
      Stuff::Secret(bytes) => bytes,
      Stuff::Pair(_) => &[],
    }
  }

  /// Refuse what the key was not made for: another algorithm, and then another
  /// use.
  pub(super) fn allow(&self, ctx: &Ctx<'_>, name: Name, usage: u16, refusal: &str) -> Result<()> {
    if self.name != name {
      return Err(DOMException::invalid_access_error(ctx, "Key algorithm mismatch"));
    }
    if self.usages & usage == 0 {
      return Err(DOMException::invalid_access_error(ctx, refusal));
    }
    Ok(())
  }
}
