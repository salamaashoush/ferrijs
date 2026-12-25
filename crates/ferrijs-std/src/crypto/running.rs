//! Ciphers a message goes through in pieces, as `node:crypto` has them.

use aws_lc_rs::cipher::{DecryptingKey, DecryptionContext, EncryptingKey, EncryptionContext};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::iv::FixedLength;

use super::cipher::{BLOCK, Blocks, Failed, Hashed, cbc, key_of, unwrap, wrap};
use super::own::chacha::{ChaCha, Poly};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
  Cbc,
  Ecb,
  Ctr,
  Cfb,
  Gcm,
  ChaCha,
  Wrap,
}

impl Mode {
  /// Whether a message has a tag, which says that nobody changed it.
  pub fn is_sealed(self) -> bool {
    matches!(self, Self::Gcm | Self::ChaCha)
  }

  pub fn name(self) -> &'static str {
    match self {
      Self::Cbc => "cbc",
      Self::Ecb => "ecb",
      Self::Ctr => "ctr",
      Self::Cfb => "cfb",
      Self::Gcm => "gcm",
      Self::ChaCha => "stream",
      Self::Wrap => "wrap",
    }
  }
}

/// A cipher as OpenSSL lists it. Lengths are in bytes.
pub(crate) struct Listed {
  pub name: &'static str,
  /// What else it goes by.
  pub alias: &'static str,
  pub number: i32,
  pub mode: Mode,
  pub key: usize,
}

const fn listed(name: &'static str, alias: &'static str, number: i32, mode: Mode, key: usize) -> Listed {
  Listed {
    name,
    alias,
    number,
    mode,
    key,
  }
}

pub(crate) const LIST: &[Listed] = &[
  listed("aes-128-cbc", "aes128", 419, Mode::Cbc, 16),
  listed("aes-128-cfb", "aes-128-cfb128", 421, Mode::Cfb, 16),
  listed("aes-128-ctr", "", 904, Mode::Ctr, 16),
  listed("aes-128-ecb", "", 418, Mode::Ecb, 16),
  listed("id-aes128-gcm", "aes-128-gcm", 895, Mode::Gcm, 16),
  listed("id-aes128-wrap", "aes128-wrap", 788, Mode::Wrap, 16),
  listed("aes-192-cbc", "aes192", 423, Mode::Cbc, 24),
  listed("aes-192-cfb", "aes-192-cfb128", 425, Mode::Cfb, 24),
  listed("aes-192-ctr", "", 905, Mode::Ctr, 24),
  listed("aes-192-ecb", "", 422, Mode::Ecb, 24),
  listed("id-aes192-gcm", "aes-192-gcm", 898, Mode::Gcm, 24),
  listed("id-aes192-wrap", "aes192-wrap", 789, Mode::Wrap, 24),
  listed("aes-256-cbc", "aes256", 427, Mode::Cbc, 32),
  listed("aes-256-cfb", "aes-256-cfb128", 429, Mode::Cfb, 32),
  listed("aes-256-ctr", "", 906, Mode::Ctr, 32),
  listed("aes-256-ecb", "", 426, Mode::Ecb, 32),
  listed("id-aes256-gcm", "aes-256-gcm", 901, Mode::Gcm, 32),
  listed("id-aes256-wrap", "aes256-wrap", 790, Mode::Wrap, 32),
  listed("chacha20-poly1305", "", 1018, Mode::ChaCha, 32),
];

impl Listed {
  pub fn named(name: &str) -> Option<&'static Self> {
    LIST
      .iter()
      .find(|one| one.name.eq_ignore_ascii_case(name) || (!name.is_empty() && one.alias.eq_ignore_ascii_case(name)))
  }

  /// How long its IV is where nobody says, and 0 where it has none.
  pub fn iv(&self) -> usize {
    match self.mode {
      Mode::Ecb => 0,
      Mode::Gcm | Mode::ChaCha => 12,
      Mode::Wrap => 8,
      _ => BLOCK,
    }
  }

  pub fn takes_iv(&self, length: usize) -> bool {
    match self.mode {
      Mode::Gcm => length > 0,
      Mode::ChaCha => (1..=12).contains(&length),
      _ => length == self.iv(),
    }
  }

  pub fn block(&self) -> Option<usize> {
    match self.mode {
      Mode::Cbc | Mode::Ecb => Some(BLOCK),
      Mode::Wrap => Some(8),
      Mode::ChaCha => None,
      _ => Some(1),
    }
  }
}

/// Why the end of a message is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wrong {
  /// It is not made of whole blocks.
  Length,
  /// Its padding or its tag is not that of the message.
  Message,
  NoTag,
}

impl From<Failed> for Wrong {
  fn from(_: Failed) -> Self {
    Self::Message
  }
}

/// A key stream that goes on where it stopped, within a block too.
struct Counting {
  key: EncryptingKey,
  blocks: Blocks,
  counter: u128,
  /// How much of the counter counts, in bits.
  bits: u32,
  used: usize,
}

impl Counting {
  fn new(key: &[u8], counter: u128, bits: u32) -> Result<Self, Failed> {
    Ok(Self {
      key: EncryptingKey::ctr(key_of(key)?)?,
      blocks: Blocks::new(key)?,
      counter,
      bits,
      used: 0,
    })
  }

  fn apply(&mut self, data: &[u8]) -> Result<Vec<u8>, Failed> {
    if data.is_empty() {
      return Ok(Vec::new());
    }
    // From the start of the block it stopped in.
    let mut all = Vec::with_capacity(self.used + data.len());
    all.resize(self.used, 0);
    all.extend_from_slice(data);
    let counts = u128::MAX >> (128 - self.bits);
    let whole = (all.len() / BLOCK) as u128;
    if self.bits == 128 || (self.counter & counts) + whole < counts {
      let start = EncryptionContext::Iv128(FixedLength::from(self.counter.to_be_bytes()));
      self.key.less_safe_encrypt(&mut all, start)?;
    } else {
      self.blocks.count(self.counter, self.bits, &mut all)?;
    }
    self.counter = (self.counter & !counts) | (self.counter.wrapping_add(whole) & counts);
    let skipped = self.used;
    self.used = all.len() % BLOCK;
    all.drain(..skipped);
    Ok(all)
  }
}

/// GCM's counter after this one, of which 32 bits count.
fn after(counter: u128) -> u128 {
  (counter & !0xffff_ffff) | (counter.wrapping_add(1) & 0xffff_ffff)
}

/// AES-GCM, whose tag is made as the message goes by.
struct Galois {
  stream: Counting,
  hash: Hashed,
  first: u128,
}

impl Galois {
  fn new(key: &[u8], iv: &[u8]) -> Result<Self, Failed> {
    let hash = Hashed::new(key)?;
    let first = hash.first(iv);
    Ok(Self {
      stream: Counting::new(key, after(first), 32)?,
      hash,
      first,
    })
  }

  fn tag(self) -> Result<Vec<u8>, Failed> {
    let mut tag = self.hash.finish().to_be_bytes().to_vec();
    self.stream.blocks.count(self.first, 32, &mut tag)?;
    Ok(tag)
  }
}

enum State {
  Blocks { chain: Option<[u8; BLOCK]> },
  Counting(Box<Counting>),
  Feedback { last: [u8; BLOCK], used: usize },
  Galois(Box<Galois>),
  ChaCha(Box<(ChaCha, Poly)>),
  Wrap([u8; 8]),
}

/// A message on its way through a cipher.
pub(crate) struct Running {
  encrypt: bool,
  key: Vec<u8>,
  state: State,
  /// What is no whole block yet, or is the last one for all that is known.
  rest: Vec<u8>,
  pads: bool,
  aad: Vec<u8>,
  length: u64,
  tag: Option<Vec<u8>>,
}

impl Running {
  /// `iv` is one that `cipher` takes.
  pub fn new(cipher: &Listed, encrypt: bool, key: &[u8], iv: &[u8]) -> Result<Self, Failed> {
    let block = |iv: &[u8]| <[u8; BLOCK]>::try_from(iv).map_err(|_| Failed);
    let state = match cipher.mode {
      Mode::Ecb => State::Blocks { chain: None },
      Mode::Cbc => State::Blocks {
        chain: Some(block(iv)?),
      },
      Mode::Ctr => State::Counting(Box::new(Counting::new(key, u128::from_be_bytes(block(iv)?), 128)?)),
      Mode::Cfb => State::Feedback {
        last: block(iv)?,
        used: BLOCK,
      },
      Mode::Gcm => State::Galois(Box::new(Galois::new(key, iv)?)),
      Mode::Wrap => State::Wrap(iv.try_into().map_err(|_| Failed)?),
      Mode::ChaCha => {
        let key: &[u8; 32] = key.try_into().map_err(|_| Failed)?;
        // A shorter one is filled up from the front.
        let mut nonce = [0; 12];
        nonce[12 - iv.len()..].copy_from_slice(iv);
        let mut once = [0; 64];
        ChaCha::new(key, &nonce, 0).apply(&mut once);
        let poly = Poly::new(&std::array::from_fn(|at| once[at]));
        State::ChaCha(Box::new((ChaCha::new(key, &nonce, 1), poly)))
      },
    };
    Ok(Self {
      encrypt,
      key: key.to_vec(),
      state,
      rest: Vec::new(),
      pads: true,
      aad: Vec::new(),
      length: 0,
      tag: None,
    })
  }

  pub fn pad(&mut self, on: bool) {
    self.pads = on;
  }

  /// The tag that a message to be decrypted came with.
  pub fn expect(&mut self, tag: Vec<u8>) {
    self.tag = Some(tag);
  }

  pub fn has_begun(&self) -> bool {
    self.length > 0
  }

  /// More of what is not encrypted but may not be changed either. It comes before
  /// the message.
  pub fn associate(&mut self, data: &[u8]) {
    self.aad.extend_from_slice(data);
  }

  /// The associated data is all there, as the message begins or ends.
  fn begin(&mut self) {
    match &mut self.state {
      State::Galois(galois) => galois.hash.begin(&self.aad),
      State::ChaCha(parts) => {
        parts.1.update(&self.aad);
        parts.1.pad();
      },
      _ => {},
    }
  }

  pub fn update(&mut self, data: &[u8]) -> Result<Vec<u8>, Failed> {
    if data.is_empty() {
      return Ok(Vec::new());
    }
    if self.length == 0 {
      self.begin();
    }
    self.length += data.len() as u64;
    let encrypt = self.encrypt;
    match &mut self.state {
      State::Blocks { .. } => {
        let mut all = std::mem::take(&mut self.rest);
        all.extend_from_slice(data);
        // The last block has the padding in it, and only the end says which that is.
        let kept = if self.pads && !encrypt && all.len().is_multiple_of(BLOCK) {
          BLOCK
        } else {
          all.len() % BLOCK
        };
        self.rest = all.split_off(all.len() - kept);
        self.blocks(all)
      },
      State::Counting(counting) => counting.apply(data),
      State::Feedback { last, used } => feed_back(encrypt, &self.key, last, used, data),
      State::Galois(galois) => {
        let out = galois.stream.apply(data)?;
        galois.hash.update_fast(&self.key, if encrypt { &out } else { data })?;
        Ok(out)
      },
      State::ChaCha(parts) => {
        let mut out = data.to_vec();
        parts.0.apply(&mut out);
        parts.1.update(if encrypt { &out } else { data });
        Ok(out)
      },
      State::Wrap(start) => {
        if encrypt {
          wrap(&self.key, *start, data)
        } else {
          unwrap(&self.key, *start, data)
        }
      },
    }
  }

  /// Whole blocks, each on its own or chained to the one before.
  fn blocks(&mut self, mut data: Vec<u8>) -> Result<Vec<u8>, Failed> {
    let State::Blocks { chain } = &mut self.state else {
      return Err(Failed);
    };
    let Some(end) = data.last_chunk::<BLOCK>().copied() else {
      return Ok(data);
    };
    match (chain, self.encrypt) {
      (None, true) => Blocks::new(&self.key)?.encrypt(&mut data)?,
      (None, false) => {
        DecryptingKey::ecb(key_of(&self.key)?)?.decrypt(&mut data, DecryptionContext::None)?;
      },
      (Some(chain), true) => {
        // The library pads what it chains, which is one block more.
        let length = data.len();
        data = cbc(true, &self.key, chain, &data)?;
        data.truncate(length);
        *chain = *data.last_chunk().ok_or(Failed)?;
      },
      (Some(chain), false) => {
        let sent = data.clone();
        DecryptingKey::ecb(key_of(&self.key)?)?.decrypt(&mut data, DecryptionContext::None)?;
        for (byte, before) in data.iter_mut().zip(chain.iter().chain(&sent)) {
          *byte ^= before;
        }
        *chain = end;
      },
    }
    Ok(data)
  }

  /// The end of the message, and its tag where it was encrypted and has one.
  pub fn finish(mut self) -> Result<(Vec<u8>, Vec<u8>), Wrong> {
    if self.length == 0 {
      self.begin();
    }
    if let State::Blocks { .. } = self.state {
      return Ok((self.last_block()?, Vec::new()));
    }
    let lengths = (self.aad.len() as u64, self.length);
    let tag = match self.state {
      State::Galois(mut galois) => {
        galois.hash.lengths(lengths.0, lengths.1);
        galois.tag()?
      },
      State::ChaCha(parts) => {
        let mut poly = parts.1;
        poly.pad();
        poly.update(&lengths.0.to_le_bytes());
        poly.update(&lengths.1.to_le_bytes());
        poly.finish().to_vec()
      },
      _ => return Ok((Vec::new(), Vec::new())),
    };
    if self.encrypt {
      return Ok((Vec::new(), tag));
    }
    let expected = self.tag.ok_or(Wrong::NoTag)?;
    let same = tag.get(..expected.len()).ok_or(Wrong::Message)?;
    verify_slices_are_equal(same, &expected).map_err(|_| Wrong::Message)?;
    Ok((Vec::new(), Vec::new()))
  }

  fn last_block(&mut self) -> Result<Vec<u8>, Wrong> {
    let mut rest = std::mem::take(&mut self.rest);
    if !self.pads {
      return if rest.is_empty() { Ok(rest) } else { Err(Wrong::Length) };
    }
    if self.encrypt {
      let padding = BLOCK - rest.len();
      rest.resize(BLOCK, u8::try_from(padding).unwrap_or(0));
      return Ok(self.blocks(rest)?);
    }
    if rest.len() != BLOCK {
      return Err(Wrong::Length);
    }
    let mut out = self.blocks(rest)?;
    let padding = usize::from(out[BLOCK - 1]);
    let well_formed = (1..=BLOCK).contains(&padding)
      && out[BLOCK - padding.min(BLOCK)..]
        .iter()
        .all(|byte| usize::from(*byte) == padding);
    if !well_formed {
      return Err(Wrong::Message);
    }
    out.truncate(BLOCK - padding);
    Ok(out)
  }
}

/// CFB: each block's key stream is made of the block sent before it.
fn feed_back(
  encrypt: bool,
  key: &[u8],
  last: &mut [u8; BLOCK],
  used: &mut usize,
  data: &[u8],
) -> Result<Vec<u8>, Failed> {
  let blocks = Blocks::new(key)?;
  let mut out = Vec::with_capacity(data.len());
  for byte in data {
    if *used == BLOCK {
      blocks.encrypt(last)?;
      *used = 0;
    }
    let made = byte ^ last[*used];
    last[*used] = if encrypt { made } else { *byte };
    out.push(made);
    *used += 1;
  }
  Ok(out)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Whatever the pieces, a message comes out as if it were whole.
  #[test]
  fn the_pieces_do_not_matter() {
    let message: Vec<u8> = (0..200u8).cycle().take(5000).collect();
    for cipher in LIST.iter().filter(|cipher| cipher.mode != Mode::Wrap) {
      let (key, iv) = (vec![7; cipher.key], vec![9; cipher.iv()]);
      let run = |encrypt: bool, data: &[u8], size: usize, tag: &[u8]| {
        let mut running = Running::new(cipher, encrypt, &key, &iv).expect("cipher");
        running.associate(b"beside");
        running.expect(tag.to_vec());
        let mut out = Vec::new();
        for part in data.chunks(size) {
          out.extend(running.update(part).expect("part"));
        }
        let (end, tag) = running
          .finish()
          .unwrap_or_else(|wrong| panic!("{} {wrong:?}", cipher.name));
        out.extend(end);
        (out, tag)
      };
      let (whole, tag) = run(true, &message, 5000, &[]);
      for size in [1, 7, 16, 17, 33, 64, 200, 1030, 2048, 4999] {
        assert_eq!(
          run(true, &message, size, &[]),
          (whole.clone(), tag.clone()),
          "{} {size}",
          cipher.name
        );
        assert_eq!(run(false, &whole, size, &tag).0, message, "{} {size}", cipher.name);
      }
    }
  }

  /// What is made here in pieces is what the library makes of the whole.
  #[test]
  fn it_is_what_the_library_makes() {
    for length in [0usize, 1, 15, 16, 17, 512, 1024, 1500, 5000] {
      let message = crate::crypto::random::bytes(length);
      let (key, iv, aad) = (
        crate::crypto::random::bytes(32),
        crate::crypto::random::bytes(12),
        crate::crypto::random::bytes(length % 40),
      );
      for name in ["aes-256-gcm", "chacha20-poly1305"] {
        let how = super::super::cipher::Sealed {
          iv: &iv,
          aad: &aad,
          tag: 16,
        };
        let whole = if name == "aes-256-gcm" {
          super::super::cipher::gcm(true, &key, &how, &message)
        } else {
          super::super::cipher::chacha(true, &key, &how, &message)
        };
        let cipher = Listed::named(name).expect(name);
        let mut running = Running::new(cipher, true, &key, &iv).expect(name);
        running.associate(&aad);
        let (first, rest) = message.split_at(length / 3);
        let mut out = running.update(first).expect(name);
        out.extend(running.update(rest).expect(name));
        out.extend(running.finish().expect(name).1);
        assert_eq!(out, whole.expect(name), "{name} {length}");
      }
    }
  }
}
