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

pub(super) fn key_of(key: &[u8]) -> Result<UnboundCipherKey, Failed> {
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
pub(super) struct Blocks(EncryptingKey);

impl Blocks {
  pub fn new(key: &[u8]) -> Result<Self, Failed> {
    Ok(Self(EncryptingKey::ecb(key_of(key)?)?))
  }

  pub fn encrypt(&self, blocks: &mut [u8]) -> Result<(), Failed> {
    self.0.less_safe_encrypt(blocks, EncryptionContext::None)?;
    Ok(())
  }

  /// Counter mode, of whose counter the last `bits` count, and come round to zero
  /// without a carry into the rest.
  pub fn count(&self, mut counter: u128, bits: u32, data: &mut [u8]) -> Result<(), Failed> {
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

/// What a wrapped key begins with where nobody says.
pub(crate) const WRAP_START: [u8; 8] = [0xa6; 8];

/// AES-KW, by RFC 3394.
pub(crate) fn wrap(key: &[u8], start: [u8; 8], data: &[u8]) -> Outcome {
  if data.len() < 16 || !data.len().is_multiple_of(8) {
    return Err(Failed);
  }
  let cipher = Blocks::new(key)?;
  let mut out = [&start, data].concat();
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

pub(crate) fn unwrap(key: &[u8], start: [u8; 8], data: &[u8]) -> Outcome {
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
  verify_slices_are_equal(&check, &start)?;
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

/// The low half of the product of two polynomials over bits, in the same time
/// whatever they are: with the bits four apart, what an ordinary multiplication
/// carries stays clear of the next.
fn low_product(x: u64, y: u64) -> u64 {
  const APART: [u64; 4] = [
    0x1111_1111_1111_1111,
    0x2222_2222_2222_2222,
    0x4444_4444_4444_4444,
    0x8888_8888_8888_8888,
  ];
  let (x, y) = (APART.map(|mask| x & mask), APART.map(|mask| y & mask));
  let mut product = 0;
  for (at, mask) in APART.iter().enumerate() {
    let part = (0..4).fold(0, |sum, i| sum ^ x[i].wrapping_mul(y[(at + 4 - i) % 4]));
    product |= part & mask;
  }
  product
}

/// A number of GCM's field as something to multiply by: its halves and their sum,
/// and the same with the bits the other way round, which gives the high half of a
/// product.
#[derive(Clone, Copy)]
struct Factor([u64; 3], [u64; 3]);

impl Factor {
  fn new([low, high]: [u64; 2]) -> Self {
    let (low_reversed, high_reversed) = (low.reverse_bits(), high.reverse_bits());
    Self(
      [low, high, low ^ high],
      [low_reversed, high_reversed, low_reversed ^ high_reversed],
    )
  }

  fn times(&self, number: [u64; 2]) -> [u64; 2] {
    let Self(number, reversed) = Self::new(number);
    let mut lows: [u64; 3] = std::array::from_fn(|at| low_product(number[at], self.0[at]));
    let mut highs: [u64; 3] = std::array::from_fn(|at| low_product(reversed[at], self.1[at]));
    lows[2] ^= lows[0] ^ lows[1];
    highs[2] ^= highs[0] ^ highs[1];
    let highs = highs.map(|high| high.reverse_bits() >> 1);
    let whole = [lows[0], highs[0] ^ lows[2], lows[1] ^ highs[2], highs[1]];
    // The field's bits are the other way round, so the product is one bit short.
    let v0 = whole[0] << 1;
    let mut v1 = whole[1] << 1 | whole[0] >> 63;
    let mut v2 = whole[2] << 1 | whole[1] >> 63;
    let mut v3 = whole[3] << 1 | whole[2] >> 63;
    v2 ^= v0 ^ v0 >> 1 ^ v0 >> 2 ^ v0 >> 7;
    v1 ^= v0 << 63 ^ v0 << 62 ^ v0 << 57;
    v3 ^= v1 ^ v1 >> 1 ^ v1 >> 2 ^ v1 >> 7;
    v2 ^= v1 << 63 ^ v1 << 62 ^ v1 << 57;
    [v2, v3]
  }

  /// To the power of 2^128 - 2, by way of those of 2^n - 1 for the n that 127 begins
  /// with in binary.
  fn inverse(self) -> [u64; 2] {
    let square = |value: [u64; 2]| Self::new(value).times(value);
    let one = [0, 1 << 63];
    let start = self.times(one);
    let (mut value, mut ones) = (start, 1);
    for _ in 0..6 {
      let shifted = (0..ones).fold(value, |value, _| square(value));
      value = self.times(square(Self::new(value).times(shifted)));
      ones = 2 * ones + 1;
    }
    square(value)
  }

  /// To the power of `exponent`, which is no secret.
  fn power(self, exponent: u128) -> [u64; 2] {
    let one = [0, 1 << 63];
    (0..128 - exponent.leading_zeros()).rev().fold(one, |value, bit| {
      let square = Self::new(value).times(value);
      if exponent >> bit & 1 == 1 {
        self.times(square)
      } else {
        square
      }
    })
  }
}

#[allow(clippy::cast_possible_truncation)] // Its two halves.
fn apart(number: u128) -> [u64; 2] {
  [number as u64, (number >> 64) as u64]
}

/// The library's own GHASH, which has the machine's help and is not to be had but
/// in a tag: of a message that has nothing but associated data, that is
/// `(hash ^ lengths) * key ^ mask`.
struct Fast {
  key: LessSafeKey,
  mask: [u64; 2],
  /// What undoes a multiplication by the key.
  inverse: Factor,
}

/// From where on that is worth its while.
const MANY: usize = 2048;

impl Fast {
  fn new(key: &[u8], blocks: &Blocks, factor: Factor) -> Result<Self, Failed> {
    let algorithm = match key.len() {
      16 => &aead::AES_128_GCM,
      24 => &aead::AES_192_GCM,
      _ => &aead::AES_256_GCM,
    };
    let mut mask = [0; BLOCK];
    mask[BLOCK - 1] = 1;
    blocks.encrypt(&mut mask)?;
    Ok(Self {
      key: LessSafeKey::new(UnboundKey::new(algorithm, key)?),
      mask: apart(u128::from_be_bytes(mask)),
      inverse: Factor::new(factor.inverse()),
    })
  }

  /// The hash of whole blocks. The tag stays here, so it gives nothing away that
  /// the nonce is always the same.
  fn hash(&self, data: &[u8]) -> Result<[u64; 2], Failed> {
    let nonce = Nonce::assume_unique_for_key([0; 12]);
    let tag = self.key.seal_in_place_separate_tag(nonce, Aad::from(data), &mut [])?;
    let tag = apart(u128::from_be_bytes(tag.as_ref().try_into().map_err(|_| Failed)?));
    let before = self.inverse.times([tag[0] ^ self.mask[0], tag[1] ^ self.mask[1]]);
    Ok([before[0], before[1] ^ (data.len() as u64 * 8)])
  }
}

/// GHASH, by SP 800-38D: the key, and what has been hashed so far.
#[derive(Clone)]
pub(super) struct Hashed {
  factor: Factor,
  fast: Option<std::sync::Arc<Fast>>,
  state: [u64; 2],
  rest: Vec<u8>,
}

impl Hashed {
  pub fn new(key: &[u8]) -> Result<Self, Failed> {
    let mut zero = [0; BLOCK];
    Blocks::new(key)?.encrypt(&mut zero)?;
    Ok(Self {
      factor: Factor::new(apart(u128::from_be_bytes(zero))),
      fast: None,
      state: [0; 2],
      rest: Vec::new(),
    })
  }

  fn block(&mut self, block: &[u8; BLOCK]) {
    let [low, high] = apart(u128::from_be_bytes(*block));
    self.state = self.factor.times([self.state[0] ^ low, self.state[1] ^ high]);
  }

  /// The same as `update`, for much of it. `key` is the one it was made with.
  pub fn update_fast(&mut self, key: &[u8], mut data: &[u8]) -> Result<(), Failed> {
    if data.len() >= MANY {
      let (first, rest) = data.split_at((BLOCK - self.rest.len()) % BLOCK);
      self.update(first);
      let (whole, rest) = rest.split_at(rest.len() / BLOCK * BLOCK);
      let fast = match &self.fast {
        Some(fast) => fast,
        None => self
          .fast
          .insert(std::sync::Arc::new(Fast::new(key, &Blocks::new(key)?, self.factor)?)),
      };
      let made = fast.hash(whole)?;
      let moved = Factor::new(self.factor.power((whole.len() / BLOCK) as u128)).times(self.state);
      self.state = [moved[0] ^ made[0], moved[1] ^ made[1]];
      data = rest;
    }
    self.update(data);
    Ok(())
  }

  pub fn update(&mut self, mut data: &[u8]) {
    if !self.rest.is_empty() {
      let more = (BLOCK - self.rest.len()).min(data.len());
      self.rest.extend_from_slice(&data[..more]);
      data = &data[more..];
      if self.rest.len() < BLOCK {
        return;
      }
      self.pad();
    }
    let (blocks, rest) = data.as_chunks::<BLOCK>();
    for block in blocks {
      self.block(block);
    }
    self.rest.extend_from_slice(rest);
  }

  /// Fill up to a whole block with zeros.
  fn pad(&mut self) {
    if !self.rest.is_empty() {
      let mut block = [0; BLOCK];
      block[..self.rest.len()].copy_from_slice(&self.rest);
      self.rest.clear();
      self.block(&block);
    }
  }

  /// Hash what is only associated with a message, before that.
  pub fn begin(&mut self, aad: &[u8]) {
    self.update(aad);
    self.pad();
  }

  /// The end: how long the two were, in bytes.
  pub fn lengths(&mut self, aad: u64, message: u64) {
    self.pad();
    let block = ((u128::from(aad) * 8) << 64) | (u128::from(message) * 8);
    self.block(&block.to_be_bytes());
  }

  pub fn finish(&self) -> u128 {
    u128::from(self.state[1]) << 64 | u128::from(self.state[0])
  }

  /// The counter that a message with this IV begins at.
  pub fn first(&self, iv: &[u8]) -> u128 {
    if iv.len() == 12 {
      let mut start = [0; BLOCK];
      start[..12].copy_from_slice(iv);
      start[15] = 1;
      return u128::from_be_bytes(start);
    }
    let mut hash = self.clone();
    hash.begin(iv);
    hash.lengths(0, iv.len() as u64);
    hash.finish()
  }
}

/// By SP 800-38D. The library has GCM for IVs of 96 bits only, as nearly
/// everyone has them.
fn gcm_of_any_iv(encrypt: bool, key: &[u8], how: &Sealed<'_>, data: &[u8]) -> Outcome {
  if how.iv.is_empty() {
    return Err(Failed);
  }
  let cipher = Blocks::new(key)?;
  let hash = Hashed::new(key)?;
  let start = hash.first(how.iv);
  let first = (start & !0xffff_ffff) | (start.wrapping_add(1) & 0xffff_ffff);

  let tag_of = |sent: &[u8]| -> Outcome {
    let mut hash = hash.clone();
    hash.begin(how.aad);
    hash.update(sent);
    hash.lengths(how.aad.len() as u64, sent.len() as u64);
    let mut tag = hash.finish().to_be_bytes().to_vec();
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
