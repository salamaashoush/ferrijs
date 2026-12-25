//! `ChaCha20` and Poly1305 in pieces, by RFC 8439. The library has the two for a
//! message that is there whole, and a stream's is not.

const BLOCK: usize = 64;
/// How many blocks are made side by side.
const LANES: usize = 8;

fn quarter(state: &mut [u32; 16], [a, b, c, d]: [usize; 4]) {
  state[a] = state[a].wrapping_add(state[b]);
  state[d] = (state[d] ^ state[a]).rotate_left(16);
  state[c] = state[c].wrapping_add(state[d]);
  state[b] = (state[b] ^ state[c]).rotate_left(12);
  state[a] = state[a].wrapping_add(state[b]);
  state[d] = (state[d] ^ state[a]).rotate_left(8);
  state[c] = state[c].wrapping_add(state[d]);
  state[b] = (state[b] ^ state[c]).rotate_left(7);
}

fn word(bytes: &[u8], at: usize) -> u32 {
  u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The key stream, from the block that `counter` says.
pub(crate) struct ChaCha {
  state: [u32; 16],
  block: [u8; BLOCK],
  used: usize,
}

impl ChaCha {
  pub fn new(key: &[u8; 32], nonce: &[u8; 12], counter: u32) -> Self {
    let mut state = [0; 16];
    state[..4].copy_from_slice(&[0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574]);
    for at in 0..8 {
      state[4 + at] = word(key, at * 4);
    }
    state[12] = counter;
    for at in 0..3 {
      state[13 + at] = word(nonce, at * 4);
    }
    Self {
      state,
      block: [0; BLOCK],
      used: BLOCK,
    }
  }

  fn next(&mut self) {
    let mut mixed = self.state;
    for _ in 0..10 {
      for column in 0..4 {
        quarter(&mut mixed, [column, column + 4, column + 8, column + 12]);
      }
      for at in 0..4 {
        quarter(&mut mixed, [at, 4 + (at + 1) % 4, 8 + (at + 2) % 4, 12 + (at + 3) % 4]);
      }
    }
    for (place, (mixed, start)) in self
      .block
      .as_chunks_mut::<4>()
      .0
      .iter_mut()
      .zip(mixed.iter().zip(self.state))
    {
      *place = mixed.wrapping_add(start).to_le_bytes();
    }
    self.state[12] = self.state[12].wrapping_add(1);
    self.used = 0;
  }

  pub fn apply(&mut self, mut data: &mut [u8]) {
    let left = (BLOCK - self.used).min(data.len());
    let (first, rest) = data.split_at_mut(left);
    for (byte, key) in first.iter_mut().zip(&self.block[self.used..]) {
      *byte ^= key;
    }
    self.used += left;
    data = rest;
    let (many, rest) = data.as_chunks_mut::<{ BLOCK * LANES }>();
    for blocks in many {
      self.wide(blocks);
    }
    for part in rest.chunks_mut(BLOCK) {
      self.next();
      for (byte, key) in part.iter_mut().zip(&self.block) {
        *byte ^= key;
      }
      self.used = part.len();
    }
  }

  /// Several blocks side by side, written so that the compiler has the machine do
  /// them at once.
  fn wide(&mut self, blocks: &mut [u8; BLOCK * LANES]) {
    let mut start: [[u32; LANES]; 16] = self.state.map(|word| [word; LANES]);
    for (counter, lane) in start[12].iter_mut().zip(0..) {
      *counter = counter.wrapping_add(lane);
    }
    let mut x = start;
    for _ in 0..10 {
      for column in 0..4 {
        wide_quarter(&mut x, [column, column + 4, column + 8, column + 12]);
      }
      for at in 0..4 {
        wide_quarter(&mut x, [at, 4 + (at + 1) % 4, 8 + (at + 2) % 4, 12 + (at + 3) % 4]);
      }
    }
    for (lane, block) in blocks.as_chunks_mut::<BLOCK>().0.iter_mut().enumerate() {
      for (at, bytes) in block.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let key = x[at][lane].wrapping_add(start[at][lane]);
        *bytes = (u32::from_le_bytes(*bytes) ^ key).to_le_bytes();
      }
    }
    #[allow(clippy::cast_possible_truncation)] // A handful.
    let done = LANES as u32;
    self.state[12] = self.state[12].wrapping_add(done);
  }
}

#[inline(always)]
#[allow(clippy::inline_always)] // A call would undo what the lanes are for.
fn wide_quarter(x: &mut [[u32; LANES]; 16], at: [usize; 4]) {
  let mut half = |a: usize, b: usize, d: usize, by: u32| {
    let sum: [u32; LANES] = std::array::from_fn(|lane| x[a][lane].wrapping_add(x[b][lane]));
    x[a] = sum;
    x[d] = std::array::from_fn(|lane| (x[d][lane] ^ sum[lane]).rotate_left(by));
  };
  half(at[0], at[1], at[3], 16);
  half(at[2], at[3], at[1], 12);
  half(at[0], at[1], at[3], 8);
  half(at[2], at[3], at[1], 7);
}

/// Poly1305, over numbers in limbs of 44, 44 and 42 bits.
pub(crate) struct Poly {
  r: [u64; 3],
  sum: [u64; 3],
  end: u128,
  rest: Vec<u8>,
}

const LOW: u64 = (1 << 44) - 1;
const TOP: u64 = (1 << 42) - 1;

#[allow(clippy::cast_possible_truncation)] // Each has its bits taken out.
fn limbs(number: u128) -> [u64; 3] {
  [number as u64 & LOW, (number >> 44) as u64 & LOW, (number >> 88) as u64]
}

impl Poly {
  pub fn new(key: &[u8; 32]) -> Self {
    let half = |at: usize| u128::from_le_bytes(std::array::from_fn(|byte| key[at + byte]));
    Self {
      r: limbs(half(0) & 0x0fff_fffc_0fff_fffc_0fff_fffc_0fff_ffff),
      sum: [0; 3],
      end: half(16),
      rest: Vec::with_capacity(16),
    }
  }

  /// Bring every limb within its bits, but for a little in the second.
  #[allow(clippy::cast_possible_truncation)] // What is above goes into the next.
  fn carry(&mut self, [d0, d1, d2]: [u128; 3]) {
    let d1 = d1 + (d0 >> 44);
    let d2 = d2 + (d1 >> 44);
    // What is past 2^130 comes round as five times as much.
    let first = (d0 as u64 & LOW) + (d2 >> 42) as u64 * 5;
    self.sum = [first & LOW, (d1 as u64 & LOW) + (first >> 44), d2 as u64 & TOP];
  }

  fn block(&mut self, bytes: &[u8; 16], whole: bool) {
    let [a0, a1, a2] = limbs(u128::from_le_bytes(*bytes));
    let [h0, h1, h2] = [
      self.sum[0] + a0,
      self.sum[1] + a1,
      self.sum[2] + a2 + (u64::from(whole) << 40),
    ];
    let [r0, r1, r2] = self.r;
    // Five times as much, and the 4 that two of 44 bits have above one of 42.
    let (s1, s2) = (r1 * 20, r2 * 20);
    let product = |a: u64, b: u64| u128::from(a) * u128::from(b);
    self.carry([
      product(h0, r0) + product(h1, s2) + product(h2, s1),
      product(h0, r1) + product(h1, r0) + product(h2, s2),
      product(h0, r2) + product(h1, r1) + product(h2, r0),
    ]);
  }

  pub fn update(&mut self, mut data: &[u8]) {
    if !self.rest.is_empty() {
      let more = (16 - self.rest.len()).min(data.len());
      self.rest.extend_from_slice(&data[..more]);
      data = &data[more..];
      if self.rest.len() < 16 {
        return;
      }
      let block = std::array::from_fn(|at| self.rest[at]);
      self.block(&block, true);
      self.rest.clear();
    }
    let (blocks, rest) = data.as_chunks::<16>();
    for block in blocks {
      self.block(block, true);
    }
    self.rest.extend_from_slice(rest);
  }

  /// Fill up to a whole block with zeros.
  pub fn pad(&mut self) {
    if !self.rest.is_empty() {
      let zeros = [0; 16];
      self.update(&zeros[self.rest.len()..]);
    }
  }

  pub fn finish(mut self) -> [u8; 16] {
    if !self.rest.is_empty() {
      let mut block = [0; 16];
      block[..self.rest.len()].copy_from_slice(&self.rest);
      block[self.rest.len()] = 1;
      self.block(&block, false);
    }
    for _ in 0..2 {
      self.carry(self.sum.map(u128::from));
    }
    // Less 2^130 - 5 where it is that much, looked at in the same time either way.
    let less0 = self.sum[0] + 5;
    let less1 = self.sum[1] + (less0 >> 44);
    let less2 = self.sum[2] + (less1 >> 44);
    let is_past = (less2 >> 42).wrapping_neg();
    let less = [less0 & LOW, less1 & LOW, less2 & TOP];
    let limb = |at: usize| u128::from((less[at] & is_past) | (self.sum[at] & !is_past));
    let number = limb(0) | limb(1) << 44 | limb(2) << 88;
    number.wrapping_add(self.end).to_le_bytes()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::encoding::bytes_to_hex_string as hex;

  #[test]
  fn poly1305_is_that_of_rfc_8439() {
    let key: [u8; 32] = [
      0x85, 0xd6, 0xbe, 0x78, 0x57, 0x55, 0x6d, 0x33, 0x7f, 0x44, 0x52, 0xfe, 0x42, 0xd5, 0x06, 0xa8, 0x01, 0x03, 0x80,
      0x8a, 0xfb, 0x0d, 0xb2, 0xfd, 0x4a, 0xbf, 0xf6, 0xaf, 0x41, 0x49, 0xf5, 0x1b,
    ];
    let mut poly = Poly::new(&key);
    for part in b"Cryptographic Forum Research Group".chunks(5) {
      poly.update(part);
    }
    assert_eq!(hex(&poly.finish()), "a8061dc1305136c6c22b8baf0c0127a9");
  }
}
