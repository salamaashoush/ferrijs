//! `BLAKE2b` and `BLAKE2s` at their full lengths and without a key, by RFC 7693.

use super::blocks;

const SIGMA: [[usize; 16]; 10] = [
  [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
  [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
  [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
  [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
  [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
  [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
  [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
  [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
  [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
  [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

macro_rules! blake2 {
  ($name:ident, $word:ty, $block:literal, $length:literal, $rounds:literal, $turns:expr, $start:expr) => {
    #[derive(Clone)]
    pub(crate) struct $name {
      state: [$word; 8],
      held: [u8; $block],
      filled: usize,
      length: u128,
    }

    impl $name {
      const START: [$word; 8] = $start;

      pub fn new() -> Self {
        let mut state = Self::START;
        // A digest of the full length, no key, one leaf.
        state[0] ^= 0x0101_0000 ^ $length;
        Self {
          state,
          held: [0; $block],
          filled: 0,
          length: 0,
        }
      }

      pub fn update(&mut self, data: &[u8]) {
        let Self {
          state,
          held,
          filled,
          length,
        } = self;
        blocks(held, filled, data, true, |block| {
          *length += $block;
          Self::compress(state, block, *length, false);
        });
      }

      pub fn finish(mut self) -> [u8; $length] {
        self.held[self.filled..].fill(0);
        let length = self.length + self.filled as u128;
        Self::compress(&mut self.state, &self.held, length, true);
        let mut digest = [0; $length];
        for (place, word) in digest.chunks_exact_mut(size_of::<$word>()).zip(self.state) {
          place.copy_from_slice(&word.to_le_bytes());
        }
        digest
      }

      #[allow(clippy::cast_possible_truncation)] // The length goes in as two words.
      fn compress(state: &mut [$word; 8], block: &[u8; $block], length: u128, last: bool) {
        const TURNS: [u32; 4] = $turns;
        let mut words = [0; 16];
        for (word, bytes) in words.iter_mut().zip(block.chunks_exact(size_of::<$word>())) {
          *word = bytes
            .iter()
            .rev()
            .fold(0, |all: $word, byte| (all << 8) | <$word>::from(*byte));
        }
        let mut v = [0; 16];
        v[..8].copy_from_slice(state);
        v[8..].copy_from_slice(&Self::START);
        v[12] ^= length as $word;
        v[13] ^= (length >> <$word>::BITS) as $word;
        if last {
          v[14] = !v[14];
        }
        let mut mix = |a: usize, b: usize, c: usize, d: usize, x: $word, y: $word| {
          v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
          v[d] = (v[d] ^ v[a]).rotate_right(TURNS[0]);
          v[c] = v[c].wrapping_add(v[d]);
          v[b] = (v[b] ^ v[c]).rotate_right(TURNS[1]);
          v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
          v[d] = (v[d] ^ v[a]).rotate_right(TURNS[2]);
          v[c] = v[c].wrapping_add(v[d]);
          v[b] = (v[b] ^ v[c]).rotate_right(TURNS[3]);
        };
        for round in 0..$rounds {
          let order = &SIGMA[round % 10];
          for lane in 0..4 {
            mix(
              lane,
              lane + 4,
              lane + 8,
              lane + 12,
              words[order[2 * lane]],
              words[order[2 * lane + 1]],
            );
          }
          for lane in 0..4 {
            let (b, c, d) = ((lane + 1) % 4 + 4, (lane + 2) % 4 + 8, (lane + 3) % 4 + 12);
            mix(lane, b, c, d, words[order[2 * lane + 8]], words[order[2 * lane + 9]]);
          }
        }
        for (index, word) in state.iter_mut().enumerate() {
          *word ^= v[index] ^ v[index + 8];
        }
      }
    }
  };
}

blake2!(
  Blake2b512,
  u64,
  128,
  64,
  12,
  [32, 24, 16, 63],
  [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
  ]
);

blake2!(
  Blake2s256,
  u32,
  64,
  32,
  10,
  [16, 12, 8, 7],
  [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
  ]
);

#[cfg(test)]
mod tests {
  use super::*;
  use crate::encoding::bytes_to_hex_string as hex;

  #[test]
  fn digests_are_those_of_the_rfc() {
    let mut digest = Blake2b512::new();
    digest.update(b"abc");
    assert_eq!(
      hex(&digest.finish()),
      "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
    );
    let mut digest = Blake2s256::new();
    digest.update(b"abc");
    assert_eq!(
      hex(&digest.finish()),
      "508c5e8c327c14e2e1a72ba34eeb452f37458b209ed63a294d999b4c86675982"
    );
  }

  #[test]
  fn a_last_block_that_is_full_is_still_the_last() {
    for length in [0, 1, 127, 128, 129, 256, 300] {
      let data = vec![7; length];
      let mut whole = Blake2b512::new();
      whole.update(&data);
      let mut parts = Blake2b512::new();
      data.chunks(3).for_each(|part| parts.update(part));
      assert_eq!(whole.finish(), parts.finish(), "{length}");
    }
  }
}
