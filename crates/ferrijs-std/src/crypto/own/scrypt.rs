//! scrypt, by RFC 7914.

use std::num::NonZeroU32;

use crate::crypto::digest::{Kind, pbkdf2};

/// How much work it is to be: `cost` a power of two, `block` and `parallel` at
/// least 1.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Work {
  pub cost: u64,
  pub block: u64,
  pub parallel: u64,
}

impl Work {
  /// Whether there is such a thing.
  pub fn is_valid(self) -> bool {
    let fits = self.block.checked_mul(self.parallel).is_some_and(|all| all < 1 << 30);
    self.cost > 1 && self.cost.is_power_of_two() && self.block > 0 && self.parallel > 0 && fits
  }

  /// How much memory it takes, in bytes, as OpenSSL counts it.
  pub fn memory(self) -> Option<u64> {
    let lane = self.block.checked_mul(128)?;
    let table = lane.checked_mul(self.cost.checked_add(2)?)?;
    lane.checked_mul(self.parallel)?.checked_add(table)
  }
}

/// Salsa20/8, on the one block of 16 words.
fn salsa(block: &mut [u32; 16]) {
  let mut x = *block;
  let mut mix = |a: usize, b: usize, c: usize, by: u32| x[a] ^= x[b].wrapping_add(x[c]).rotate_left(by);
  for _ in 0..4 {
    for at in 0..4 {
      let row = |step: usize| (at * 5 + step * 4) % 16;
      mix(row(1), row(0), row(3), 7);
      mix(row(2), row(1), row(0), 9);
      mix(row(3), row(2), row(1), 13);
      mix(row(0), row(3), row(2), 18);
    }
    for at in 0..4 {
      let line = |step: usize| at * 4 + (at + step) % 4;
      mix(line(1), line(0), line(3), 7);
      mix(line(2), line(1), line(0), 9);
      mix(line(3), line(2), line(1), 13);
      mix(line(0), line(3), line(2), 18);
    }
  }
  for (word, x) in block.iter_mut().zip(x) {
    *word = word.wrapping_add(x);
  }
}

fn mix_lane(lane: &mut [u32], spare: &mut [u32]) {
  let count = lane.len() / 16;
  let mut last: [u32; 16] = std::array::from_fn(|at| lane[lane.len() - 16 + at]);
  for (index, block) in lane.as_chunks::<16>().0.iter().enumerate() {
    last.iter_mut().zip(block).for_each(|(last, word)| *last ^= word);
    salsa(&mut last);
    // The even ones first, then the odd.
    let to = index / 2 + if index % 2 == 0 { 0 } else { count / 2 };
    spare[to * 16..(to + 1) * 16].copy_from_slice(&last);
  }
  lane.copy_from_slice(spare);
}

/// `None` where the memory cannot be had. The caller has bounded it.
pub(crate) fn scrypt(secret: &[u8], salt: &[u8], work: Work, length: usize) -> Option<Vec<u8>> {
  const ONCE: NonZeroU32 = NonZeroU32::MIN;
  let (cost, block) = (usize::try_from(work.cost).ok()?, usize::try_from(work.block).ok()?);
  let words = block * 32;
  let lanes = words * 4 * usize::try_from(work.parallel).ok()?;
  // `is_valid` keeps this far from overflowing, but not to what memory there is.
  if i32::try_from(lanes).is_err() {
    return None;
  }
  let mut lanes = pbkdf2(Kind::Sha256, secret, salt, ONCE, lanes)?;
  let mut table = Vec::new();
  table.try_reserve_exact(words.checked_mul(cost)?).ok()?;
  table.resize(words * cost, 0u32);
  let (mut lane, mut spare) = (vec![0u32; words], vec![0u32; words]);
  for bytes in lanes.chunks_exact_mut(words * 4) {
    for (word, bytes) in lane.iter_mut().zip(bytes.as_chunks::<4>().0) {
      *word = u32::from_le_bytes(*bytes);
    }
    for row in table.chunks_exact_mut(words) {
      row.copy_from_slice(&lane);
      mix_lane(&mut lane, &mut spare);
    }
    for _ in 0..cost {
      // The cost is a power of two and below 2^32 for any memory there is.
      let row = lane[words - 16] as usize & (cost - 1);
      let row = &table[row * words..(row + 1) * words];
      lane.iter_mut().zip(row).for_each(|(word, row)| *word ^= row);
      mix_lane(&mut lane, &mut spare);
    }
    for (bytes, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&lane) {
      *bytes = word.to_le_bytes();
    }
  }
  pbkdf2(Kind::Sha256, secret, &lanes, ONCE, length)
}

#[cfg(test)]
mod tests {
  use super::{Work, scrypt};
  use crate::encoding::bytes_to_hex_string as hex;

  #[test]
  fn it_is_that_of_rfc_7914() {
    let run = |secret: &str, salt: &str, [cost, block, parallel]: [u64; 3]| {
      let work = Work { cost, block, parallel };
      hex(&scrypt(secret.as_bytes(), salt.as_bytes(), work, 64).expect("memory"))
    };
    assert_eq!(
      run("", "", [16, 1, 1]),
      "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906"
    );
    assert_eq!(
      run("password", "NaCl", [1024, 8, 16]),
      "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b3731622eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640"
    );
  }
}
