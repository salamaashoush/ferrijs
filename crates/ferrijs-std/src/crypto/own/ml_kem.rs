//! The key pair that a seed stands for in ML-KEM, by FIPS 203.
//!
//! AWS-LC makes, uses and checks such keys, but takes a private one only in its
//! expanded form, and a seed is what they are stored and passed on as.

use super::keccak::{Sponge, Strength};
use crate::crypto::digest::{Kind, digest};

const Q: u16 = 3329;
const N: usize = 256;

type Poly = [u16; N];

/// `x mod Q` for any `x` below `3 * Q * Q`, in the same time whatever it is.
#[allow(clippy::cast_possible_truncation)] // Below `2 * Q` by then.
const fn reduce(x: u32) -> u16 {
  const FACTOR: u64 = (1 << 36) / Q as u64;
  let quotient = ((x as u64 * FACTOR) >> 36) as u32;
  below_q((x - quotient * Q as u32) as u16)
}

/// The same for one below `2 * Q`.
const fn below_q(x: u16) -> u16 {
  let less = x.wrapping_sub(Q);
  // All ones where that went below zero.
  let mask = (less >> 15).wrapping_neg();
  less.wrapping_add(Q & mask)
}

const fn times(a: u16, b: u16) -> u16 {
  reduce(a as u32 * b as u32)
}

/// `17^e`, for `e` the bits of each index backwards, times `scale` plus `add`.
const fn powers<const LENGTH: usize>(scale: u32, add: u32) -> [u16; LENGTH] {
  let mut table = [0; LENGTH];
  let mut index = 0;
  while index < LENGTH {
    let mut power = (index as u8).reverse_bits() as u32 / 2 * scale + add;
    let mut value = 1;
    while power > 0 {
      value = times(value, 17);
      power -= 1;
    }
    table[index] = value;
    index += 1;
  }
  table
}

static ZETAS: [u16; 128] = powers(1, 0);
static GAMMAS: [u16; 128] = powers(2, 1);

fn transform(poly: &mut Poly) {
  let mut next = 1;
  let mut length = 128;
  while length >= 2 {
    for block in poly.chunks_exact_mut(2 * length) {
      let zeta = ZETAS[next];
      next += 1;
      let (low, high) = block.split_at_mut(length);
      for (low, high) in low.iter_mut().zip(high) {
        let turned = times(zeta, *high);
        *high = below_q(*low + Q - turned);
        *low = below_q(*low + turned);
      }
    }
    length /= 2;
  }
}

/// Add the product of two transformed ones to `sum`.
fn add_product(sum: &mut Poly, a: &Poly, b: &Poly) {
  for (index, gamma) in GAMMAS.iter().enumerate() {
    let (even, odd) = (2 * index, 2 * index + 1);
    let high = u32::from(times(a[odd], b[odd]));
    let low = reduce(u32::from(a[even]) * u32::from(b[even]) + high * u32::from(*gamma));
    let cross = reduce(u32::from(a[even]) * u32::from(b[odd]) + u32::from(a[odd]) * u32::from(b[even]));
    sum[even] = below_q(sum[even] + low);
    sum[odd] = below_q(sum[odd] + cross);
  }
}

/// One entry of the public matrix, transformed already.
fn uniform(rho: &[u8], column: u8, row: u8) -> Poly {
  let mut sponge = Sponge::shake(Strength::Of128);
  sponge.absorb(rho);
  sponge.absorb(&[column, row]);
  // It takes about 480 of these. That so many do not do has a chance of 2^-261.
  let mut bytes = [0; 840];
  sponge.squeeze(&mut bytes);
  let mut poly = [0; N];
  let mut filled = 0;
  for three in bytes.as_chunks::<3>().0 {
    let [a, b, c] = three.map(u16::from);
    for value in [a | (b & 15) << 8, b >> 4 | c << 4] {
      if value < Q && filled < N {
        poly[filled] = value;
        filled += 1;
      }
    }
  }
  poly
}

/// Small coefficients: of `2 * eta` bits each, half of them less the others.
fn small(sigma: &[u8], number: u8, eta: usize) -> Poly {
  let mut sponge = Sponge::shake(Strength::Of256);
  sponge.absorb(sigma);
  sponge.absorb(&[number]);
  let mut bytes = [0; 64 * 3];
  let bytes = &mut bytes[..64 * eta];
  sponge.squeeze(bytes);
  let bit = |index: usize| u16::from(bytes[index / 8] >> (index % 8) & 1);
  let mut poly = [0; N];
  for (index, value) in poly.iter_mut().enumerate() {
    let first = 2 * eta * index;
    let ones: u16 = (first..first + eta).map(bit).sum();
    let less: u16 = (first + eta..first + 2 * eta).map(bit).sum();
    *value = below_q(Q + ones - less);
  }
  poly
}

fn encode(poly: &Poly, out: &mut Vec<u8>) {
  for [a, b] in poly.as_chunks::<2>().0 {
    let both = u32::from(*a) | u32::from(*b) << 12;
    out.extend_from_slice(&both.to_le_bytes()[..3]);
  }
}

pub(crate) const SEED: usize = 64;

/// The public key and the expanded private one that `seed` stands for, for a
/// matrix that is `rank` wide.
pub(crate) fn expanded(rank: u8, seed: &[u8; SEED]) -> (Vec<u8>, Vec<u8>) {
  let eta = if rank == 2 { 3 } else { 2 };
  let (d, z) = seed.split_at(32);
  let both = digest(Kind::Sha3Of512, &[d, &[rank]].concat());
  let (rho, sigma) = both.split_at(32);
  let vector = |first: u8| -> Vec<Poly> {
    let small = (first..first + rank).map(|number| {
      let mut poly = small(sigma, number, eta);
      transform(&mut poly);
      poly
    });
    small.collect()
  };
  let (secret, noise) = (vector(0), vector(rank));

  let mut public = Vec::with_capacity(usize::from(rank) * 384 + 32);
  for (row, mut sum) in (0..rank).zip(noise) {
    for (column, secret) in (0..rank).zip(&secret) {
      add_product(&mut sum, &uniform(rho, column, row), secret);
    }
    encode(&sum, &mut public);
  }
  public.extend_from_slice(rho);

  let mut private = Vec::with_capacity(usize::from(rank) * 768 + 96);
  for poly in &secret {
    encode(poly, &mut private);
  }
  private.extend_from_slice(&public);
  private.extend_from_slice(&digest(Kind::Sha3Of256, &public));
  private.extend_from_slice(z);
  (public, private)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn numbers_are_reduced_over_all_that_come() {
    for x in (0..3 * u32::from(Q) * u32::from(Q)).step_by(97) {
      assert_eq!(u32::from(reduce(x)), x % u32::from(Q));
    }
  }

  #[test]
  fn aws_lc_takes_what_a_seed_expands_to() {
    use aws_lc_rs::kem::{DecapsulationKey, EncapsulationKey, ML_KEM_512, ML_KEM_768, ML_KEM_1024};

    let mut seed = [0; SEED];
    for (rank, algorithm) in [(2, &ML_KEM_512), (3, &ML_KEM_768), (4, &ML_KEM_1024)] {
      seed[0] = rank;
      seed[63] = 7;
      let (public, private) = expanded(rank, &seed);
      let public = EncapsulationKey::new(algorithm, &public).expect("public key");
      let private = DecapsulationKey::new(algorithm, &private).expect("private key");
      let (sent, ours) = public.encapsulate().expect("encapsulated");
      let theirs = private.decapsulate(sent.as_ref().into()).expect("decapsulated");
      assert_eq!(ours.as_ref(), theirs.as_ref());
    }
  }
}
