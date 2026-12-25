//! AES in the modes that the web and Node have, and `ChaCha20-Poly1305`.

use aws_lc_rs::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::cipher::{
  AES_128, AES_192, AES_256, DecryptingKey, DecryptionContext, EncryptingKey, EncryptionContext,
  PaddedBlockDecryptingKey, PaddedBlockEncryptingKey, UnboundCipherKey,
};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::iv::FixedLength;

/// It did not work. What is wrong with an encrypted message is nobody's business.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Failed;

impl From<aws_lc_rs::error::Unspecified> for Failed {
  fn from(_: aws_lc_rs::error::Unspecified) -> Self {
    Self
  }
}

type Outcome = Result<Vec<u8>, Failed>;

pub(crate) const BLOCK: usize = 16;
const FULL_TAG: usize = 16;

fn key_of(key: &[u8]) -> Result<UnboundCipherKey, Failed> {
  let algorithm = match key.len() {
    16 => &AES_128,
    24 => &AES_192,
    32 => &AES_256,
    _ => return Err(Failed),
  };
  Ok(UnboundCipherKey::new(algorithm, key)?)
}

fn vector(iv: &[u8]) -> Result<FixedLength<BLOCK>, Failed> {
  <[u8; BLOCK]>::try_from(iv).map(FixedLength::from).map_err(|_| Failed)
}

pub(crate) fn cbc(encrypt: bool, key: &[u8], iv: &[u8], data: &[u8]) -> Outcome {
  let mut out = data.to_vec();
  if encrypt {
    let key = PaddedBlockEncryptingKey::cbc_pkcs7(key_of(key)?)?;
    key.less_safe_encrypt(&mut out, EncryptionContext::Iv128(vector(iv)?))?;
  } else {
    let key = PaddedBlockDecryptingKey::cbc_pkcs7(key_of(key)?)?;
    let length = key.decrypt(&mut out, DecryptionContext::Iv128(vector(iv)?))?.len();
    out.truncate(length);
  }
  Ok(out)
}

/// The cipher itself, on whole blocks, for what is built on it here.
struct Blocks(EncryptingKey);

impl Blocks {
  fn new(key: &[u8]) -> Result<Self, Failed> {
    Ok(Self(EncryptingKey::ecb(key_of(key)?)?))
  }

  fn encrypt(&self, blocks: &mut [u8]) -> Result<(), Failed> {
    self.0.less_safe_encrypt(blocks, EncryptionContext::None)?;
    Ok(())
  }

  /// Counter mode, of whose counter the last `bits` count, and come round to zero
  /// without a carry into the rest.
  fn count(&self, mut counter: u128, bits: u32, data: &mut [u8]) -> Result<(), Failed> {
    const AT_ONCE: usize = 256;
    let counting = u128::MAX >> (128 - bits);
    let mut stream = [0; BLOCK * AT_ONCE];
    for part in data.chunks_mut(stream.len()) {
      let stream = &mut stream[..part.len().div_ceil(BLOCK) * BLOCK];
      for block in stream.as_chunks_mut::<BLOCK>().0 {
        *block = counter.to_be_bytes();
        counter = (counter & !counting) | (counter.wrapping_add(1) & counting);
      }
      self.encrypt(stream)?;
      part.iter_mut().zip(stream).for_each(|(byte, key)| *byte ^= *key);
    }
    Ok(())
  }
}

/// AES-CTR, with a counter that is `bits` long: 1 to 128. Encrypts and decrypts.
pub(crate) fn ctr(key: &[u8], counter: &[u8], bits: u32, data: &[u8]) -> Outcome {
  let start = u128::from_be_bytes(<[u8; BLOCK]>::try_from(counter).map_err(|_| Failed)?);
  let mut out = data.to_vec();
  if bits == 128 {
    let key = EncryptingKey::ctr(key_of(key)?)?;
    key.less_safe_encrypt(
      &mut out,
      EncryptionContext::Iv128(FixedLength::from(start.to_be_bytes())),
    )?;
    return Ok(out);
  }
  // More blocks than there are counters would use one twice.
  if !(1..=128).contains(&bits) || (bits < 64 && data.len().div_ceil(BLOCK) as u64 > 1 << bits) {
    return Err(Failed);
  }
  Blocks::new(key)?.count(start, bits, &mut out)?;
  Ok(out)
}

const WRAP_START: [u8; 8] = [0xa6; 8];

/// AES-KW, by RFC 3394.
pub(crate) fn wrap(key: &[u8], data: &[u8]) -> Outcome {
  if data.len() < 16 || !data.len().is_multiple_of(8) {
    return Err(Failed);
  }
  let cipher = Blocks::new(key)?;
  let mut out = [&WRAP_START, data].concat();
  let (check, parts) = out.split_at_mut(8);
  let mut step = 0u64;
  let mut block = [0; BLOCK];
  for _ in 0..6 {
    for part in parts.as_chunks_mut::<8>().0 {
      step += 1;
      block[..8].copy_from_slice(check);
      block[8..].copy_from_slice(part);
      cipher.encrypt(&mut block)?;
      for (byte, (made, step)) in check.iter_mut().zip(block.iter().zip(step.to_be_bytes())) {
        *byte = made ^ step;
      }
      part.copy_from_slice(&block[8..]);
    }
  }
  Ok(out)
}

pub(crate) fn unwrap(key: &[u8], data: &[u8]) -> Outcome {
  if data.len() < 24 || !data.len().is_multiple_of(8) {
    return Err(Failed);
  }
  let cipher = DecryptingKey::ecb(key_of(key)?)?;
  let (check, parts) = data.split_at(8);
  let (mut check, mut parts) = (check.to_vec(), parts.to_vec());
  let mut step = 6 * (parts.len() as u64 / 8);
  let mut block = [0; BLOCK];
  for _ in 0..6 {
    for part in parts.as_chunks_mut::<8>().0.iter_mut().rev() {
      for (byte, (check, step)) in block.iter_mut().zip(check.iter().zip(step.to_be_bytes())) {
        *byte = check ^ step;
      }
      block[8..].copy_from_slice(part);
      cipher.decrypt(&mut block, DecryptionContext::None)?;
      check.copy_from_slice(&block[..8]);
      part.copy_from_slice(&block[8..]);
      step -= 1;
    }
  }
  verify_slices_are_equal(&check, &WRAP_START)?;
  Ok(parts)
}

/// What a message is encrypted with beside the key, and how long its tag is.
pub(crate) struct Sealed<'a> {
  pub iv: &'a [u8],
  pub aad: &'a [u8],
  pub tag: usize,
}

fn sealing(algorithm: &'static aead::Algorithm, key: &[u8]) -> Result<LessSafeKey, Failed> {
  Ok(LessSafeKey::new(UnboundKey::new(algorithm, key)?))
}

fn seal(key: &LessSafeKey, how: &Sealed<'_>, data: &[u8]) -> Outcome {
  let mut out = Vec::with_capacity(data.len() + FULL_TAG);
  out.extend_from_slice(data);
  let nonce = Nonce::try_assume_unique_for_key(how.iv)?;
  key.seal_in_place_append_tag(nonce, Aad::from(how.aad), &mut out)?;
  // A shorter tag is the first bytes of the whole one.
  out.truncate(data.len() + how.tag);
  Ok(out)
}

fn open(key: &LessSafeKey, how: &Sealed<'_>, data: &[u8]) -> Outcome {
  let mut out = data.to_vec();
  let nonce = Nonce::try_assume_unique_for_key(how.iv)?;
  let length = key.open_in_place(nonce, Aad::from(how.aad), &mut out)?.len();
  out.truncate(length);
  Ok(out)
}

pub(crate) fn chacha(encrypt: bool, key: &[u8], how: &Sealed<'_>, data: &[u8]) -> Outcome {
  let key = sealing(&aead::CHACHA20_POLY1305, key)?;
  if encrypt {
    seal(&key, how, data)
  } else {
    open(&key, how, data)
  }
}

pub(crate) fn gcm(encrypt: bool, key: &[u8], how: &Sealed<'_>, data: &[u8]) -> Outcome {
  if how.iv.len() != 12 {
    return gcm_of_any_iv(encrypt, key, how, data);
  }
  let algorithm = match key.len() {
    16 => &aead::AES_128_GCM,
    24 => &aead::AES_192_GCM,
    _ => &aead::AES_256_GCM,
  };
  let sealer = sealing(algorithm, key)?;
  if encrypt {
    return seal(&sealer, how, data);
  }
  if how.tag == FULL_TAG {
    return open(&sealer, how, data);
  }
  // The library checks no tag but a whole one, so that is made anew.
  let length = data.len().checked_sub(how.tag).ok_or(Failed)?;
  let mut start = [0; BLOCK];
  start[..12].copy_from_slice(how.iv);
  start[15] = 2;
  let mut out = data[..length].to_vec();
  Blocks::new(key)?.count(u128::from_be_bytes(start), 32, &mut out)?;
  verify_slices_are_equal(&seal(&sealer, how, &out)?[length..], &data[length..])?;
  Ok(out)
}

/// The product in GCM's field, in the same time whatever the two are.
fn product(a: u128, mut b: u128) -> u128 {
  let mut sum = 0;
  for bit in (0..128).rev() {
    sum ^= b & (a >> bit & 1).wrapping_neg();
    b = (b >> 1) ^ ((b & 1).wrapping_neg() & (0xe1 << 120));
  }
  sum
}

fn hash_blocks(key: u128, mut state: u128, data: &[u8]) -> u128 {
  for part in data.chunks(BLOCK) {
    let mut block = [0; BLOCK];
    block[..part.len()].copy_from_slice(part);
    state = product(state ^ u128::from_be_bytes(block), key);
  }
  state
}

/// By SP 800-38D. The library has GCM for IVs of 96 bits only, as nearly
/// everyone has them.
fn gcm_of_any_iv(encrypt: bool, key: &[u8], how: &Sealed<'_>, data: &[u8]) -> Outcome {
  if how.iv.is_empty() {
    return Err(Failed);
  }
  let cipher = Blocks::new(key)?;
  let mut zero = [0; BLOCK];
  cipher.encrypt(&mut zero)?;
  let hash_key = u128::from_be_bytes(zero);
  let bits = |bytes: &[u8]| bytes.len() as u128 * 8;
  let start = product(hash_blocks(hash_key, 0, how.iv) ^ bits(how.iv), hash_key);
  let first = (start & !0xffff_ffff) | (start.wrapping_add(1) & 0xffff_ffff);

  let tag_of = |sent: &[u8]| -> Outcome {
    let state = hash_blocks(hash_key, hash_blocks(hash_key, 0, how.aad), sent);
    let state = product(state ^ (bits(how.aad) << 64 | bits(sent)), hash_key);
    let mut tag = state.to_be_bytes().to_vec();
    cipher.count(start, 32, &mut tag)?;
    tag.truncate(how.tag);
    Ok(tag)
  };
  if encrypt {
    let mut out = data.to_vec();
    cipher.count(first, 32, &mut out)?;
    let tag = tag_of(&out)?;
    out.extend_from_slice(&tag);
    return Ok(out);
  }
  let (sent, tag) = data.split_at(data.len().checked_sub(how.tag).ok_or(Failed)?);
  verify_slices_are_equal(&tag_of(sent)?, tag)?;
  let mut out = sent.to_vec();
  cipher.count(first, 32, &mut out)?;
  Ok(out)
}
