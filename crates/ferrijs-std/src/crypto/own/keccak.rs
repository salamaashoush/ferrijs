//! What is squeezed out of Keccak at any length: SHAKE, cSHAKE, `TurboSHAKE`
//! and `KangarooTwelve`, by FIPS 202, SP 800-185 and RFC 9861.

const CONSTANTS: [u64; 24] = [
  0x0000_0000_0000_0001,
  0x0000_0000_0000_8082,
  0x8000_0000_0000_808a,
  0x8000_0000_8000_8000,
  0x0000_0000_0000_808b,
  0x0000_0000_8000_0001,
  0x8000_0000_8000_8081,
  0x8000_0000_0000_8009,
  0x0000_0000_0000_008a,
  0x0000_0000_0000_0088,
  0x0000_0000_8000_8009,
  0x0000_0000_8000_000a,
  0x0000_0000_8000_808b,
  0x8000_0000_0000_008b,
  0x8000_0000_0000_8089,
  0x8000_0000_0000_8003,
  0x8000_0000_0000_8002,
  0x8000_0000_0000_0080,
  0x0000_0000_0000_800a,
  0x8000_0000_8000_000a,
  0x8000_0000_8000_8081,
  0x8000_0000_0000_8080,
  0x0000_0000_8000_0001,
  0x8000_0000_8000_8008,
];

/// Where each lane goes, and how far it is turned on the way.
const MOVES: [(usize, u32); 24] = [
  (10, 1),
  (7, 3),
  (11, 6),
  (17, 10),
  (18, 15),
  (3, 21),
  (5, 28),
  (16, 36),
  (8, 45),
  (21, 55),
  (24, 2),
  (4, 14),
  (15, 27),
  (23, 41),
  (19, 56),
  (13, 8),
  (12, 25),
  (2, 43),
  (20, 62),
  (14, 18),
  (22, 39),
  (9, 61),
  (6, 20),
  (1, 44),
];

/// The last `rounds` of Keccak-f[1600]'s 24.
fn permute(state: &mut [u64; 25], rounds: usize) {
  for constant in &CONSTANTS[24 - rounds..] {
    let mut columns = [0; 5];
    for (x, column) in columns.iter_mut().enumerate() {
      *column = state[x] ^ state[x + 5] ^ state[x + 10] ^ state[x + 15] ^ state[x + 20];
    }
    for x in 0..5 {
      let mix = columns[(x + 4) % 5] ^ columns[(x + 1) % 5].rotate_left(1);
      for y in 0..5 {
        state[x + 5 * y] ^= mix;
      }
    }
    let mut moved = state[1];
    for (to, turn) in MOVES {
      let next = state[to];
      state[to] = moved.rotate_left(turn);
      moved = next;
    }
    for row in state.as_chunks_mut::<5>().0 {
      let old = *row;
      for x in 0..5 {
        row[x] = old[x] ^ (!old[(x + 1) % 5] & old[(x + 2) % 5]);
      }
    }
    state[0] ^= constant;
  }
}

/// How strong a function is, which says how much goes in at a time.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Strength {
  Of128,
  Of256,
}

impl Strength {
  const fn rate(self) -> usize {
    match self {
      Self::Of128 => 168,
      Self::Of256 => 136,
    }
  }
}

#[derive(Clone)]
pub(crate) struct Sponge {
  state: [u64; 25],
  rate: usize,
  at: usize,
  rounds: usize,
  /// The bits that tell one function from another, and the first of the padding.
  domain: u8,
}

impl Sponge {
  fn new(strength: Strength, rounds: usize, domain: u8) -> Self {
    Self {
      state: [0; 25],
      rate: strength.rate(),
      at: 0,
      rounds,
      domain,
    }
  }

  pub fn shake(strength: Strength) -> Self {
    Self::new(strength, 24, 0x1f)
  }

  /// The one of FIPS 202's digests that AWS-LC's interface leaves out.
  pub fn sha3_224() -> Self {
    Self {
      rate: 144,
      ..Self::new(Strength::Of256, 24, 0x06)
    }
  }

  /// cSHAKE, which with no name and no customization is SHAKE.
  pub fn cshake(strength: Strength, name: &[u8], customization: &[u8]) -> Self {
    if name.is_empty() && customization.is_empty() {
      return Self::shake(strength);
    }
    let mut sponge = Self::new(strength, 24, 0x04);
    sponge.absorb(&left_encoded(sponge.rate as u64));
    for text in [name, customization] {
      sponge.absorb(&left_encoded(text.len() as u64 * 8));
      sponge.absorb(text);
    }
    sponge.fill_block();
    sponge
  }

  pub fn turbo(strength: Strength, domain: u8) -> Self {
    Self::new(strength, 12, domain)
  }

  fn fill_block(&mut self) {
    if self.at > 0 {
      permute(&mut self.state, self.rounds);
      self.at = 0;
    }
  }

  fn put(&mut self, at: usize, byte: u8) {
    self.state[at / 8] ^= u64::from(byte) << (8 * (at % 8));
  }

  pub fn absorb(&mut self, mut data: &[u8]) {
    // Byte by byte up to a lane, and then by lanes.
    while !data.is_empty() {
      if self.at.is_multiple_of(8) {
        while let Some((lane, rest)) = data.split_first_chunk::<8>() {
          self.state[self.at / 8] ^= u64::from_le_bytes(*lane);
          self.at += 8;
          data = rest;
          if self.at == self.rate {
            self.fill_block();
          }
        }
      }
      let Some((byte, rest)) = data.split_first() else {
        return;
      };
      self.put(self.at, *byte);
      self.at += 1;
      data = rest;
      if self.at == self.rate {
        self.fill_block();
      }
    }
  }

  pub fn squeeze(mut self, out: &mut [u8]) {
    self.put(self.at, self.domain);
    self.put(self.rate - 1, 0x80);
    for block in out.chunks_mut(self.rate) {
      permute(&mut self.state, self.rounds);
      for (bytes, lane) in block.chunks_mut(8).zip(self.state) {
        bytes.copy_from_slice(&lane.to_le_bytes()[..bytes.len()]);
      }
    }
  }
}

/// SP 800-185's `left_encode`: a number, after how many bytes it has.
fn left_encoded(number: u64) -> Vec<u8> {
  let bytes = number.to_be_bytes();
  let skip = bytes.iter().take(7).take_while(|byte| **byte == 0).count();
  let mut out = vec![(8 - skip) as u8];
  out.extend_from_slice(&bytes[skip..]);
  out
}

/// RFC 9861's `length_encode`: the number, and then how many bytes it has.
fn length_encoded(number: u64) -> Vec<u8> {
  let bytes = number.to_be_bytes();
  let skip = bytes.iter().take_while(|byte| **byte == 0).count();
  let mut out = bytes[skip..].to_vec();
  out.push((8 - skip) as u8);
  out
}

/// `KT128` and `KT256`.
pub(crate) fn kangaroo_twelve(strength: Strength, message: &[u8], customization: &[u8], out: &mut [u8]) {
  const CHUNK: usize = 8192;
  let end = length_encoded(customization.len() as u64);
  // The message, the customization and its length are one input.
  let length = message.len() + customization.len() + end.len();
  let parts = [message, customization, &end];
  let absorb = |sponge: &mut Sponge, from: usize, to: usize| {
    let mut start = 0;
    for part in parts {
      let (first, last) = (from.max(start), to.min(start + part.len()));
      if first < last {
        sponge.absorb(&part[first - start..last - start]);
      }
      start += part.len();
    }
  };
  if length <= CHUNK {
    let mut sponge = Sponge::turbo(strength, 0x07);
    absorb(&mut sponge, 0, length);
    return sponge.squeeze(out);
  }
  let mut last = Sponge::turbo(strength, 0x06);
  absorb(&mut last, 0, CHUNK);
  last.absorb(&[3, 0, 0, 0, 0, 0, 0, 0]);
  let mut count = 0;
  for from in (CHUNK..length).step_by(CHUNK) {
    let mut leaf = Sponge::turbo(strength, 0x0b);
    absorb(&mut leaf, from, length.min(from + CHUNK));
    let mut value = [0; 64];
    let value = &mut value[..if strength == Strength::Of128 { 32 } else { 64 }];
    leaf.squeeze(value);
    last.absorb(value);
    count += 1;
  }
  last.absorb(&length_encoded(count));
  last.absorb(&[0xff, 0xff]);
  last.squeeze(out);
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::encoding::bytes_to_hex_string as hex;

  fn squeezed(sponge: Sponge, length: usize) -> String {
    let mut out = vec![0; length];
    sponge.squeeze(&mut out);
    hex(&out)
  }

  #[test]
  fn shake_is_that_of_fips_202() {
    assert_eq!(
      squeezed(Sponge::shake(Strength::Of128), 32),
      "7f9c2ba4e88f827d616045507605853ed73b8093f6efbc88eb1a6eacfa66ef26"
    );
    assert_eq!(
      &squeezed(Sponge::shake(Strength::Of256), 16),
      "46b9dd2b0ba88d13233b3feb743eeb24"
    );
  }

  #[test]
  fn cshake_is_that_of_sp_800_185() {
    let mut sponge = Sponge::cshake(Strength::Of128, b"", b"Email Signature");
    sponge.absorb(&[0, 1, 2, 3]);
    assert_eq!(
      squeezed(sponge, 32),
      "c1c36925b6409a04f1b504fcbca9d82b4017277cb5ed2b2065fc1d3814d5aaf5"
    );
  }

  #[test]
  fn turbo_and_kangaroo_are_those_of_rfc_9861() {
    assert_eq!(
      squeezed(Sponge::turbo(Strength::Of128, 0x1f), 32),
      "1e415f1c5983aff2169217277d17bb538cd945a397ddec541f1ce41af2c1b74c"
    );
    let mut out = [0; 32];
    kangaroo_twelve(Strength::Of128, b"", b"", &mut out);
    assert_eq!(
      hex(&out),
      "1ac2d450fc3b4205d19da7bfca1b37513c0803577ac7167f06fe2ce1f0ef39e5"
    );
  }

  #[test]
  fn input_may_come_in_any_pieces() {
    let data: Vec<u8> = (0..=255).cycle().take(700).collect();
    let mut whole = Sponge::shake(Strength::Of256);
    whole.absorb(&data);
    let whole = squeezed(whole, 300);
    for size in [1, 3, 8, 9, 135, 136, 137] {
      let mut parts = Sponge::shake(Strength::Of256);
      data.chunks(size).for_each(|part| parts.absorb(part));
      assert_eq!(squeezed(parts, 300), whole, "{size}");
    }
  }
}
