//! RSA for what the library's interface leaves out: PSS with any salt, any digest,
//! keys below 2048 bits or with another exponent. By RFC 8017.
//!
//! What is done with a private key takes the same time whatever the key is, and
//! what came out of it is checked, so that a fault in it gives nothing away.

use super::number::{Modulus, inverse, is_below, is_prime, less, minus, remainder, stripped, sum, times};
use crate::crypto::digest::{Digest, Kind, digest};
use crate::crypto::random;

/// The fewest bits a key may have, and the most.
pub(crate) const BITS: std::ops::RangeInclusive<usize> = 512..=16_384;

/// `n`, `e`, `d`, `p`, `q`, `dp`, `dq` and `qi`, as they stand in a key.
#[derive(Clone, Copy)]
pub(crate) struct Numbers<'a> {
  pub n: &'a [u8],
  pub e: &'a [u8],
  pub secrets: [&'a [u8]; 6],
}

impl Numbers<'_> {
  /// Whether they belong together.
  pub fn fit(self) -> bool {
    let [d, p, q, dp, dq, qi] = self.secrets;
    let one = |number: &[u8]| stripped(number) == [1];
    let halves = [(p, dp), (q, dq)].iter().all(|(prime, exponent)| {
      let below = minus(prime, 1);
      !stripped(&below).is_empty()
        && one(&remainder(&times(d, self.e), &below))
        && one(&remainder(&times(exponent, self.e), &below))
    });
    let product = times(p, q);
    halves && stripped(&product) == self.n && !stripped(p).is_empty() && one(&remainder(&times(q, qi), p))
  }

  /// `input` to the power of `d`, by way of the two primes.
  pub fn private(self, input: &[u8]) -> Option<Vec<u8>> {
    let [d, p, q, dp, dq, qi] = self.secrets;
    let whole = Modulus::new(self.n)?;
    let by_primes = || {
      let (p, second) = (Modulus::new(p)?, Modulus::new(q)?.power(input, dq));
      let apart = p.difference(&p.power(input, dp), &second);
      Some(sum(&times(&p.product(&apart, qi), q), &second))
    };
    let made = by_primes().and_then(|made| crate::crypto::der::padded(stripped(&made), whole.length()));
    let given = whole.reduced_bytes(input);
    match made {
      Some(made) if whole.power(&made, self.e) == given => Some(made),
      _ => {
        let made = whole.power(input, d);
        (whole.power(&made, self.e) == given).then_some(made)
      },
    }
  }
}

/// A key nobody has had before: `n`, `e` and the six secrets.
pub(crate) fn generate(bits: usize, public: u64) -> Option<[Vec<u8>; 8]> {
  if !BITS.contains(&bits) || public < 3 || public.is_multiple_of(2) {
    return None;
  }
  let own = |number: Vec<u8>| stripped(&number).to_vec();
  let exponent = own(public.to_be_bytes().to_vec());
  let draw = |bits: usize| {
    let length = bits.div_ceil(8);
    let spare = length * 8 - bits;
    loop {
      let mut drawn = random::bytes(length);
      // The two bits at the top are set, so that the product has all it is to have.
      let top = 0xc000_u16 >> spare;
      let [first, second] = top.to_be_bytes();
      drawn[0] = drawn[0] & (0xff >> spare) | first;
      drawn[1] |= second;
      drawn[length - 1] |= 1;
      let coprime = {
        let left = remainder(&minus(&drawn, 1), &exponent);
        let left = left.iter().fold(0u64, |number, byte| number << 8 | u64::from(*byte));
        divisor(left, public) == 1
      };
      if coprime && is_prime(&drawn, 1) && is_prime(&drawn, 20) {
        return drawn;
      }
    }
  };
  loop {
    let (mut p, mut q) = (draw(bits.div_ceil(2)), draw(bits / 2));
    if is_below(stripped(&p), stripped(&q)) {
      std::mem::swap(&mut p, &mut q);
    }
    // As far apart as FIPS 186-5 wants them, which chance has them be.
    let apart = less(&p, &q);
    if stripped(&apart).len() * 8 + 100 < p.len() * 8 {
      continue;
    }
    let (below_p, below_q) = (minus(&p, 1), minus(&q, 1));
    let d = inverse(public, &times(&below_p, &below_q))?;
    let qi = Modulus::new(&p)?.power(&q, &minus(&p, 2));
    let (dp, dq) = (remainder(&d, &below_p), remainder(&d, &below_q));
    let n = times(&p, &q);
    return Some([n, exponent, d, p, q, dp, dq, qi].map(own));
  }
}

fn divisor(mut a: u64, mut b: u64) -> u64 {
  while b > 0 {
    (a, b) = (b, a % b);
  }
  a
}

// ---- padding

/// What stands before a digest in a signature: that of which kind it is.
fn named(kind: Kind, digest: &[u8]) -> Option<Vec<u8>> {
  use crate::crypto::der;
  const NIST: [u8; 8] = [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02];
  let last = match kind {
    Kind::Md5 => None,
    Kind::Sha1 => None,
    Kind::Sha256 => Some(1),
    Kind::Sha384 => Some(2),
    Kind::Sha512 => Some(3),
    Kind::Sha224 => Some(4),
    Kind::Sha512Of256 => Some(6),
    Kind::Sha3Of224 => Some(7),
    Kind::Sha3Of256 => Some(8),
    Kind::Sha3Of384 => Some(9),
    Kind::Sha3Of512 => Some(10),
    _ => return None,
  };
  let oid = match last {
    Some(last) => [&NIST[..], &[last]].concat(),
    None if kind == Kind::Sha1 => vec![0x2b, 0x0e, 0x03, 0x02, 0x1a],
    None => vec![0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x05],
  };
  let kind = der::sequence(&[&der::tlv(der::OID, &oid), &[5, 0]]);
  Some(der::sequence(&[&kind, &der::tlv(der::OCTET_STRING, digest)]))
}

/// A digest as PKCS #1 v1.5 has it signed, `width` bytes long.
pub(crate) fn pkcs1(kind: Kind, digest: &[u8], width: usize) -> Option<Vec<u8>> {
  let named = named(kind, digest)?;
  let filling = width.checked_sub(named.len() + 3).filter(|filling| *filling >= 8)?;
  Some([&[0, 1], &vec![0xff; filling][..], &[0], &named].concat())
}

/// MGF1: put a mask made of `seed` over `data`.
fn mask(kind: Kind, seed: &[u8], data: &mut [u8]) -> Option<()> {
  for (index, part) in (0u32..).zip(data.chunks_mut(kind.length()?)) {
    let mut made = Digest::new(kind, None).ok()?;
    made.update(seed);
    made.update(&index.to_be_bytes());
    let mut bytes = vec![0; made.length()];
    made.finish(&mut bytes);
    part.iter_mut().zip(bytes).for_each(|(byte, mask)| *byte ^= mask);
  }
  Some(())
}

/// A digest as PSS has it signed, for a modulus of `bits`.
pub(crate) fn pss(kind: Kind, by: Kind, digest: &[u8], salt: usize, bits: usize) -> Option<Vec<u8>> {
  // One bit less than the modulus, so that it is below it.
  let length = (bits - 1).div_ceil(8);
  let start = length.checked_sub(digest.len() + salt + 2)?;
  let salt = random::bytes(salt);
  let hash = crate::crypto::digest::digest(kind, &[&[0; 8], digest, &salt].concat());
  let mut whole = vec![0; start];
  whole.push(1);
  whole.extend_from_slice(&salt);
  mask(by, &hash, &mut whole)?;
  whole[0] &= 0xff >> (8 * length - (bits - 1));
  whole.extend_from_slice(&hash);
  whole.push(0xbc);
  Some(whole)
}

/// Whether what a signature opens to is this digest. `salt` is `None` for one of
/// any length.
pub(crate) fn is_pss(kind: Kind, by: Kind, digest: &[u8], salt: Option<usize>, bits: usize, opened: &[u8]) -> bool {
  let check = || {
    let length = (bits - 1).div_ceil(8);
    let (zeros, whole) = opened.split_at_checked(opened.len().checked_sub(length)?)?;
    let (body, hash) = whole
      .strip_suffix(&[0xbc])?
      .split_at_checked(length.checked_sub(digest.len() + 1)?)?;
    let above = !(0xff >> (8 * length - (bits - 1)));
    if zeros.iter().any(|byte| *byte != 0) || body.first()? & above != 0 {
      return None;
    }
    let mut body = body.to_vec();
    mask(by, hash, &mut body)?;
    body[0] &= !above;
    let one = body.iter().position(|byte| *byte != 0)?;
    let found = &body[one + 1..];
    if body[one] != 1 || salt.is_some_and(|salt| salt != found.len()) {
      return None;
    }
    Some(crate::crypto::digest::digest(kind, &[&[0; 8], digest, found].concat()) == hash)
  };
  check().unwrap_or(false)
}

/// A message as OAEP has it encrypted. `None` where it is too long.
pub(crate) fn oaep(kind: Kind, by: Kind, label: &[u8], data: &[u8], width: usize) -> Option<Vec<u8>> {
  let length = kind.length()?;
  let filling = width.checked_sub(data.len() + 2 * length + 2)?;
  let mut body = [&digest(kind, label), &vec![0; filling][..], &[1], data].concat();
  let mut seed = random::bytes(length);
  mask(by, &seed, &mut body)?;
  mask(by, &body, &mut seed)?;
  Some([&[0], &seed[..], &body].concat())
}

/// And back. What is wrong with one is not said, nor does it take any longer.
pub(crate) fn from_oaep(kind: Kind, by: Kind, label: &[u8], opened: &[u8]) -> Option<Vec<u8>> {
  let length = kind.length()?;
  if opened.len() < 2 * length + 2 {
    return None;
  }
  let (mut seed, mut body) = (opened[1..=length].to_vec(), opened[length + 1..].to_vec());
  mask(by, &body, &mut seed)?;
  mask(by, &seed, &mut body)?;
  let mut wrong = opened[0];
  for (byte, label) in body.iter().zip(digest(kind, label)) {
    wrong |= byte ^ label;
  }
  // The first byte that is not zero is to be 1, and the message comes after it.
  let (mut looking, mut start) = (0xffu8, 0usize);
  for (at, byte) in body.iter().enumerate().skip(length) {
    let is_zero = (u16::from(*byte).wrapping_sub(1) >> 8).to_be_bytes()[1];
    let is_one = (u16::from(byte ^ 1).wrapping_sub(1) >> 8).to_be_bytes()[1];
    let found = looking & is_one;
    start |= (at + 1) & usize::from(found).wrapping_mul(usize::MAX / 0xff);
    wrong |= looking & !is_zero & !is_one;
    looking &= is_zero;
  }
  (std::hint::black_box(wrong | looking) == 0).then(|| body[start..].to_vec())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn keys_fit_and_undo_what_they_do() {
    for (bits, e) in [(512, 3), (1000, 17), (1024, 65537), (2048, 65537)] {
      let key = generate(bits, e).expect("key");
      let [n, e, secrets @ ..] = &key;
      let numbers = Numbers {
        n,
        e,
        secrets: secrets.each_ref().map(Vec::as_slice),
      };
      assert!(numbers.fit(), "{bits}");
      assert_eq!(n.len() * 8 - n[0].leading_zeros() as usize, bits);
      let message = [7; 40];
      let sealed = numbers.private(&message).expect("sealed");
      let opened = Modulus::new(n).expect("odd").power(&sealed, e);
      assert!(opened.ends_with(&message) && opened[..opened.len() - 40].iter().all(|byte| *byte == 0));
    }
  }

  #[test]
  fn paddings_are_read_as_they_were_written() {
    let hashed = digest(Kind::Sha256, b"message");
    for (bits, salt) in [(1024, 0), (1025, 32), (1031, 60)] {
      let made = pss(Kind::Sha256, Kind::Sha1, &hashed, salt, bits).expect("fits");
      for asked in [None, Some(salt)] {
        assert!(is_pss(Kind::Sha256, Kind::Sha1, &hashed, asked, bits, &made));
      }
      assert!(!is_pss(Kind::Sha256, Kind::Sha1, &hashed, Some(salt + 1), bits, &made));
      assert!(!is_pss(Kind::Sha256, Kind::Sha256, &hashed, None, bits, &made));
    }
    for data in [&b""[..], b"\0\0", b"\x01", &[9; 86]] {
      let made = oaep(Kind::Sha1, Kind::Sha1, b"label", data, 128).expect("fits");
      assert_eq!(
        from_oaep(Kind::Sha1, Kind::Sha1, b"label", &made).as_deref(),
        Some(data)
      );
      assert_eq!(from_oaep(Kind::Sha1, Kind::Sha1, b"other", &made), None);
    }
    assert_eq!(oaep(Kind::Sha1, Kind::Sha1, b"", &[9; 87], 128), None);
  }
}
