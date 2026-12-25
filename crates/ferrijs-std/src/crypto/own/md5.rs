//! MD5, by RFC 1321. For checksums and old protocols; it is no protection.

use super::blocks;

const SHIFTS: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];

/// `floor(2^32 * abs(sin(i + 1)))`
const SINES: [u32; 64] = [
  0xd76a_a478,
  0xe8c7_b756,
  0x2420_70db,
  0xc1bd_ceee,
  0xf57c_0faf,
  0x4787_c62a,
  0xa830_4613,
  0xfd46_9501,
  0x6980_98d8,
  0x8b44_f7af,
  0xffff_5bb1,
  0x895c_d7be,
  0x6b90_1122,
  0xfd98_7193,
  0xa679_438e,
  0x49b4_0821,
  0xf61e_2562,
  0xc040_b340,
  0x265e_5a51,
  0xe9b6_c7aa,
  0xd62f_105d,
  0x0244_1453,
  0xd8a1_e681,
  0xe7d3_fbc8,
  0x21e1_cde6,
  0xc337_07d6,
  0xf4d5_0d87,
  0x455a_14ed,
  0xa9e3_e905,
  0xfcef_a3f8,
  0x676f_02d9,
  0x8d2a_4c8a,
  0xfffa_3942,
  0x8771_f681,
  0x6d9d_6122,
  0xfde5_380c,
  0xa4be_ea44,
  0x4bde_cfa9,
  0xf6bb_4b60,
  0xbebf_bc70,
  0x289b_7ec6,
  0xeaa1_27fa,
  0xd4ef_3085,
  0x0488_1d05,
  0xd9d4_d039,
  0xe6db_99e5,
  0x1fa2_7cf8,
  0xc4ac_5665,
  0xf429_2244,
  0x432a_ff97,
  0xab94_23a7,
  0xfc93_a039,
  0x655b_59c3,
  0x8f0c_cc92,
  0xffef_f47d,
  0x8584_5dd1,
  0x6fa8_7e4f,
  0xfe2c_e6e0,
  0xa301_4314,
  0x4e08_11a1,
  0xf753_7e82,
  0xbd3a_f235,
  0x2ad7_d2bb,
  0xeb86_d391,
];

pub(crate) const LENGTH: usize = 16;
const BLOCK: usize = 64;

#[derive(Clone)]
pub(crate) struct Md5 {
  state: [u32; 4],
  held: [u8; BLOCK],
  filled: usize,
  length: u64,
}

impl Md5 {
  pub fn new() -> Self {
    Self {
      state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
      held: [0; BLOCK],
      filled: 0,
      length: 0,
    }
  }

  pub fn update(&mut self, data: &[u8]) {
    self.length = self.length.wrapping_add(data.len() as u64);
    let state = &mut self.state;
    blocks(&mut self.held, &mut self.filled, data, false, |block| {
      compress(state, block);
    });
  }

  pub fn finish(mut self) -> [u8; LENGTH] {
    let bits = self.length.wrapping_mul(8);
    let mut end = [0; BLOCK + 8];
    end[0] = 0x80;
    let zeros = (BLOCK + 55 - self.filled) % BLOCK;
    self.update(&end[..=zeros]);
    self.update(&bits.to_le_bytes());
    let mut digest = [0; LENGTH];
    for (place, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
      *place = word.to_le_bytes();
    }
    digest
  }
}

fn compress(state: &mut [u32; 4], block: &[u8; BLOCK]) {
  let mut words = [0u32; 16];
  for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
    *word = u32::from_le_bytes(*bytes);
  }
  let [mut a, mut b, mut c, mut d] = *state;
  // One loop for each round, so that what differs is no choice made at a step.
  macro_rules! round {
    ($round:literal, $mix:expr, $index:expr) => {
      for step in 0..16 {
        let sum = a
          .wrapping_add($mix(b, c, d))
          .wrapping_add(SINES[$round * 16 + step])
          .wrapping_add(words[$index(step) % 16]);
        a = d;
        d = c;
        c = b;
        b = b.wrapping_add(sum.rotate_left(SHIFTS[$round][step % 4]));
      }
    };
  }
  round!(0, |b: u32, c: u32, d: u32| d ^ (b & (c ^ d)), |step: usize| step);
  round!(1, |b: u32, c: u32, d: u32| c ^ (d & (b ^ c)), |step: usize| 5 * step
    + 1);
  round!(2, |b: u32, c: u32, d: u32| b ^ c ^ d, |step: usize| 3 * step + 5);
  round!(3, |b: u32, c: u32, d: u32| c ^ (b | !d), |step: usize| 7 * step);
  for (word, add) in state.iter_mut().zip([a, b, c, d]) {
    *word = word.wrapping_add(add);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::encoding::bytes_to_hex_string as hex;

  fn of(data: &[u8]) -> String {
    let mut digest = Md5::new();
    digest.update(data);
    hex(&digest.finish())
  }

  #[test]
  fn digests_are_those_of_the_rfc() {
    assert_eq!(of(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(of(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(
      of(b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"),
      "57edf4a22be3c955ac49da2e2107b67a"
    );
  }

  #[test]
  fn input_may_come_in_any_pieces() {
    let data: Vec<u8> = (0..=255).cycle().take(300).collect();
    for size in [1, 7, 63, 64, 65, 128, 299] {
      let mut digest = Md5::new();
      data.chunks(size).for_each(|part| digest.update(part));
      assert_eq!(hex(&digest.finish()), of(&data), "{size}");
    }
  }
}
