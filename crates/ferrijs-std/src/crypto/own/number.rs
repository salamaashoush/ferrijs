//! Powers of large numbers, for what the library does with none of its keys: RSA
//! without padding, Diffie-Hellman in a field, primes, and points with one
//! coordinate.
//!
//! What is done with an exponent takes the same time whatever it is, by its
//! length alone: it may be a secret.

const WORD: usize = 8;

/// An odd number that others are taken modulo of, by Montgomery's method.
pub(crate) struct Modulus {
  /// Its words, the least first, of which the last may be zero.
  n: Vec<u64>,
  /// What cancels the lowest word.
  inverse: u64,
  /// The square of what Montgomery's form multiplies by.
  square: Vec<u64>,
  length: usize,
}

fn words(bytes: &[u8]) -> Vec<u64> {
  let word = |chunk: &[u8]| chunk.iter().fold(0, |word, byte| word << 8 | u64::from(*byte));
  bytes.rchunks(WORD).map(word).collect()
}

fn bytes(words: &[u64]) -> Vec<u8> {
  words.iter().rev().flat_map(|word| word.to_be_bytes()).collect()
}

/// The low word and the high one.
#[allow(clippy::cast_possible_truncation)] // Each is taken apart here.
fn halves(both: u128) -> (u64, u64) {
  (both as u64, (both >> 64) as u64)
}

/// `a * b + more + carry`, which always fits.
#[inline]
fn join(a: u64, b: u64, more: u64, carry: u64) -> (u64, u64) {
  halves(u128::from(a) * u128::from(b) + u128::from(more) + u128::from(carry))
}

/// `a - b`, and 1 where that is below zero.
fn take(a: &[u64], b: &[u64], out: &mut [u64]) -> u64 {
  let mut borrow = 0;
  for ((out, a), b) in out.iter_mut().zip(a).zip(b) {
    let (part, first) = a.overflowing_sub(*b);
    let (part, second) = part.overflowing_sub(borrow);
    *out = part;
    borrow = u64::from(first | second);
  }
  borrow
}

/// Take what is there or `other`, by a mask of all ones or none.
fn choose(value: &mut [u64], other: &[u64], mask: u64) {
  for (value, other) in value.iter_mut().zip(other) {
    *value = (*value & !mask) | (other & mask);
  }
}

impl Modulus {
  /// `None` for a number that is even or 1.
  pub fn new(bytes: &[u8]) -> Option<Self> {
    let start = bytes.iter().position(|byte| *byte != 0)?;
    let bytes = &bytes[start..];
    if bytes.last()? & 1 == 0 || bytes == [1] {
      return None;
    }
    let n = words(bytes);
    // Each round doubles how many of its low bits are right.
    let inverse = (0..6).fold(1u64, |x, _| x.wrapping_mul(2u64.wrapping_sub(n[0].wrapping_mul(x))));
    let mut modulus = Self {
      square: vec![0; n.len()],
      length: bytes.len(),
      inverse: inverse.wrapping_neg(),
      n,
    };
    let mut square = vec![0; modulus.n.len()];
    square[0] = 1;
    for _ in 0..2 * 64 * modulus.n.len() {
      modulus.double(&mut square, 0);
    }
    modulus.square = square;
    Some(modulus)
  }

  /// How many bytes it takes.
  pub fn length(&self) -> usize {
    self.length
  }

  /// The product of two.
  pub fn product(&self, a: &[u8], b: &[u8]) -> Vec<u8> {
    let (a, b) = (self.enter(&self.reduced(a)), self.enter(&self.reduced(b)));
    self.leave(&self.multiply(&a, &b))
  }

  /// `a - b`.
  pub fn difference(&self, a: &[u8], b: &[u8]) -> Vec<u8> {
    let (a, b) = (self.reduced(a), self.reduced(b));
    let (mut apart, mut other) = (vec![0; a.len()], vec![0; a.len()]);
    let borrow = take(&a, &b, &mut apart);
    take(&self.n, &b, &mut other);
    let mut carry = 0;
    for (other, a) in other.iter_mut().zip(&a) {
      (*other, carry) = halves(u128::from(*other) + u128::from(*a) + u128::from(carry));
    }
    choose(&mut apart, &other, borrow.wrapping_neg());
    self.shown(&apart)
  }

  /// What is left of a number.
  pub fn reduced_bytes(&self, bytes: &[u8]) -> Vec<u8> {
    self.shown(&self.reduced(bytes))
  }

  fn shown(&self, value: &[u64]) -> Vec<u8> {
    let bytes = bytes(value);
    bytes[bytes.len() - self.length..].to_vec()
  }

  /// Twice as much and `bit`, for something that is below the modulus.
  fn double(&self, value: &mut [u64], bit: u64) {
    let mut carry = bit;
    for word in value.iter_mut() {
      (*word, carry) = (*word << 1 | carry, *word >> 63);
    }
    self.lower(value, carry);
  }

  /// Bring it below the modulus, which it is less than twice of.
  fn lower(&self, value: &mut [u64], carry: u64) {
    let mut lowered = vec![0; value.len()];
    let borrow = take(value, &self.n, &mut lowered);
    choose(value, &lowered, (carry | (1 - borrow)).wrapping_neg());
  }

  /// Montgomery's product: that of the two by what the form multiplies by.
  fn multiply(&self, a: &[u64], b: &[u64]) -> Vec<u64> {
    let n = &self.n[..];
    let mut sum = vec![0u64; n.len()];
    let mut above = 0;
    for word in b {
      let (first, mut carry) = join(*word, a[0], sum[0], 0);
      let by = first.wrapping_mul(self.inverse);
      let (_, mut other) = join(by, n[0], first, 0);
      for at in 1..n.len() {
        let low;
        (low, carry) = join(*word, a[at], sum[at], carry);
        (sum[at - 1], other) = join(by, n[at], low, other);
      }
      let top = u128::from(above) + u128::from(carry) + u128::from(other);
      (sum[n.len() - 1], above) = halves(top);
    }
    self.lower(&mut sum, above);
    sum
  }

  fn reduced(&self, bytes: &[u8]) -> Vec<u64> {
    let mut value = vec![0; self.n.len()];
    if bytes.len() < self.length {
      let given = words(bytes);
      value[..given.len()].copy_from_slice(&given);
      return value;
    }
    for byte in bytes {
      for bit in (0..8).rev() {
        self.double(&mut value, u64::from(byte >> bit & 1));
      }
    }
    value
  }

  fn enter(&self, value: &[u64]) -> Vec<u64> {
    self.multiply(value, &self.square)
  }

  fn leave(&self, value: &[u64]) -> Vec<u8> {
    let mut one = vec![0; self.n.len()];
    one[0] = 1;
    let plain = self.multiply(value, &one);
    self.shown(&plain)
  }

  /// `base` to the power of `exponent`, as long as the modulus is.
  pub fn power(&self, base: &[u8], exponent: &[u8]) -> Vec<u8> {
    let mut one = vec![0; self.n.len()];
    one[0] = 1;
    let base = self.enter(&self.reduced(base));
    let mut table = vec![self.enter(&one)];
    for at in 1..16 {
      table.push(self.multiply(&table[at - 1], &base));
    }
    let mut value = table[0].clone();
    for byte in exponent {
      for part in [byte >> 4, byte & 15] {
        for _ in 0..4 {
          value = self.multiply(&value, &value);
        }
        // Every one of them is read, so that memory does not tell which it was.
        let mut factor = vec![0; self.n.len()];
        for (at, power) in (0u8..).zip(&table) {
          let mask = (u64::from(at ^ part).wrapping_sub(1) >> 63).wrapping_neg();
          choose(&mut factor, power, mask);
        }
        value = self.multiply(&value, &factor);
      }
    }
    self.leave(&value)
  }

  /// `a³ + factor·a + rest`, for the points of a curve.
  fn cubic(&self, a: &[u8], factor: &[u8], rest: &[u8]) -> Vec<u8> {
    let [a, factor, rest] = [a, factor, rest].map(|bytes| self.enter(&self.reduced(bytes)));
    let mut inner = self.multiply(&a, &a);
    self.add(&mut inner, &factor);
    let mut whole = self.multiply(&inner, &a);
    self.add(&mut whole, &rest);
    self.leave(&whole)
  }

  fn add(&self, value: &mut [u64], other: &[u64]) {
    let mut carry = 0;
    for (value, other) in value.iter_mut().zip(other) {
      let (part, first) = value.overflowing_add(*other);
      let (part, second) = part.overflowing_add(carry);
      *value = part;
      carry = u64::from(first | second);
    }
    self.lower(value, carry);
  }

  /// The other coordinate of the point at `x` on the curve `y² = x³ - 3x + b`,
  /// odd or even as asked. The modulus is a prime one less than a multiple of 4.
  pub fn point(&self, x: &[u8], b: &[u8], odd: bool) -> Option<Vec<u8>> {
    let own = self.bytes();
    if x.len() != self.length || x >= &own[..] {
      return None;
    }
    let square = self.cubic(x, &minus(&own, 3), b);
    let mut y = self.power(&square, &quarter(&own));
    if self.power(&y, &[2]) != square {
      return None;
    }
    if (y.last()? & 1 == 1) != odd {
      let (own, given) = (words(&own), words(&y));
      let mut other = vec![0; own.len()];
      take(&own, &given, &mut other);
      y = self.shown(&other);
    }
    Some(y)
  }

  pub fn bytes(&self) -> Vec<u8> {
    self.shown(&self.n)
  }
}

/// A number less a small one that it is more than.
pub(crate) fn minus(number: &[u8], small: u8) -> Vec<u8> {
  let mut out = number.to_vec();
  let mut borrow = small;
  for byte in out.iter_mut().rev() {
    let (part, under) = byte.overflowing_sub(borrow);
    *byte = part;
    borrow = u8::from(under);
  }
  out
}

/// `one + other`, one byte longer where it has to be.
pub(crate) fn sum(one: &[u8], other: &[u8]) -> Vec<u8> {
  let mut out = one.to_vec();
  if out.len() < other.len() {
    out.splice(..0, std::iter::repeat_n(0, other.len() - one.len()));
  }
  let mut carry = 0;
  let others = other.iter().rev().chain(std::iter::repeat(&0));
  for (byte, other) in out.iter_mut().rev().zip(others) {
    let [high, low] = (u16::from(*byte) + u16::from(*other) + carry).to_be_bytes();
    (*byte, carry) = (low, u16::from(high));
  }
  if carry > 0 {
    out.insert(0, 1);
  }
  out
}

/// `one - other`, which is not below zero.
pub(crate) fn less(one: &[u8], other: &[u8]) -> Vec<u8> {
  let mut out = one.to_vec();
  let mut borrow = false;
  let others = other.iter().rev().chain(std::iter::repeat(&0));
  for (byte, other) in out.iter_mut().rev().zip(others) {
    let (part, first) = byte.overflowing_sub(*other);
    let (part, second) = part.overflowing_sub(u8::from(borrow));
    (*byte, borrow) = (part, first || second);
  }
  out
}

pub(crate) fn times(one: &[u8], other: &[u8]) -> Vec<u8> {
  let (one, other) = (words(one), words(other));
  let mut out = vec![0; one.len() + other.len()];
  for (at, a) in one.iter().enumerate() {
    let mut carry = 0;
    for (b, place) in other.iter().zip(&mut out[at..]) {
      (*place, carry) = join(*a, *b, *place, carry);
    }
    out[at + other.len()] = carry;
  }
  bytes(&out)
}

/// What is left of a number that is divided by another, which is not zero, as long
/// as that is or a few bytes longer.
pub(crate) fn remainder(number: &[u8], by: &[u8]) -> Vec<u8> {
  let by = words(by);
  let mut left = vec![0; by.len()];
  let mut lowered = left.clone();
  for bit in number
    .iter()
    .flat_map(|byte| (0..8).rev().map(move |at| byte >> at & 1))
  {
    let mut carry = u64::from(bit);
    for word in &mut left {
      (*word, carry) = (*word << 1 | carry, *word >> 63);
    }
    let borrow = take(&left, &by, &mut lowered);
    choose(&mut left, &lowered, (carry | (1 - borrow)).wrapping_neg());
  }
  bytes(&left)
}

/// What a small odd number is multiplied by to be 1 modulo a large one, which they
/// have no divisor in common with.
///
/// One more than a multiple of the large number is a multiple of the small one, and
/// which multiple that is can be told with small numbers only.
pub(crate) fn inverse(small: u64, modulus: &[u8]) -> Option<Vec<u8>> {
  let left = words(&remainder(modulus, &small.to_be_bytes()))[0];
  let by = u128::from(small);
  // Euclid's algorithm, which finds what undoes `left` on its way.
  let (mut old, mut now) = ((i128::from(small), 0i128), (i128::from(left), 1i128));
  while now.0 != 0 {
    let whole = old.0 / now.0;
    (old, now) = (now, (old.0 - whole * now.0, old.1 - whole * now.1));
  }
  if old.0 != 1 {
    return None;
  }
  let back = u64::try_from(old.1.rem_euclid(i128::from(small))).ok()?;
  let times_so_many = small - back;
  let mut whole = sum(&times(modulus, &times_so_many.to_be_bytes()), &[1]);
  let mut above = 0u128;
  for byte in &mut whole {
    let part = above << 8 | u128::from(*byte);
    *byte = u8::try_from(part / by).ok()?;
    above = part % by;
  }
  (above == 0).then_some(whole)
}

pub(crate) fn stripped(number: &[u8]) -> &[u8] {
  let start = number.iter().position(|byte| *byte != 0).unwrap_or(number.len());
  &number[start..]
}

/// Whether one number is below another, where neither has zeros before it.
pub(crate) fn is_below(one: &[u8], other: &[u8]) -> bool {
  (one.len(), one) < (other.len(), other)
}

/// A quarter of a number and 1, which is a whole one.
fn quarter(number: &[u8]) -> Vec<u8> {
  let mut out = number.to_vec();
  let mut carry = true;
  for byte in out.iter_mut().rev() {
    if carry {
      (*byte, carry) = byte.overflowing_add(1);
    }
  }
  let mut above = u8::from(carry);
  for byte in &mut out {
    (*byte, above) = (*byte >> 2 | above << 6, *byte & 3);
  }
  out
}

/// Whether a number is a prime, as sure as `rounds` of Miller and Rabin's test
/// are: each leaves less than one in four of the others.
pub(crate) fn is_prime(number: &[u8], rounds: usize) -> bool {
  const SMALL: [u16; 53] = [
    3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97, 101, 103, 107, 109,
    113, 127, 131, 137, 139, 149, 151, 157, 163, 167, 173, 179, 181, 191, 193, 197, 199, 211, 223, 227, 229, 233, 239,
    241, 251,
  ];
  let start = number.iter().position(|byte| *byte != 0).unwrap_or(number.len());
  let number = &number[start..];
  if let [small] = number {
    return *small == 2 || SMALL.contains(&u16::from(*small));
  }
  let Some(modulus) = Modulus::new(number) else {
    return false;
  };
  let left = |by: u16| {
    number
      .iter()
      .fold(0, |left, byte| (left << 8 | u32::from(*byte)) % u32::from(by))
  };
  if SMALL.iter().any(|small| left(*small) == 0) {
    return false;
  }
  let below = minus(number, 1);
  let mut odd = words(&below);
  let mut halves = 0;
  while odd[0] & 1 == 0 {
    for at in 0..odd.len() {
      odd[at] = odd[at] >> 1 | odd.get(at + 1).map_or(0, |next| next << 63);
    }
    halves += 1;
  }
  let odd = bytes(&odd);
  let is_one = |value: &[u8]| {
    value
      .split_last()
      .is_some_and(|(last, rest)| *last == 1 && rest.iter().all(|b| *b == 0))
  };
  (0..rounds.max(1)).all(|_| {
    let base = crate::crypto::random::bytes(number.len());
    let mut value = modulus.power(&base, &odd);
    // Of the few that say nothing, being multiples of it, none is ever drawn.
    if is_one(&value) || value == below || value.iter().all(|byte| *byte == 0) {
      return true;
    }
    (1..halves).any(|_| {
      value = modulus.power(&value, &[2]);
      value == below
    })
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn big(number: u128) -> Vec<u8> {
    number.to_be_bytes().to_vec()
  }

  #[test]
  fn powers_are_those_of_ordinary_arithmetic() {
    let modulus = 0xffff_ffff_ffff_ffc5u128;
    let own = Modulus::new(&big(modulus)).expect("odd");
    for (base, exponent) in [
      (2u128, 10u128),
      (3, 1000),
      (modulus - 1, 3),
      (0, 5),
      (7, 0),
      (1 << 70, 65537),
    ] {
      let (mut value, mut square, mut left) = (1, base % modulus, exponent);
      while left > 0 {
        if left & 1 == 1 {
          value = value * square % modulus;
        }
        square = square * square % modulus;
        left >>= 1;
      }
      assert_eq!(
        own.power(&big(base), &big(exponent)),
        big(value)[8..],
        "{base}^{exponent}"
      );
    }
  }

  #[test]
  fn primes_are_told_from_others() {
    let by_hand = |number: u32| {
      number > 1
        && (2..number)
          .take_while(|by| by * by <= number)
          .all(|by| !number.is_multiple_of(by))
    };
    for number in (0..2000u32).chain(65_500..66_000) {
      assert_eq!(is_prime(&number.to_be_bytes(), 20), by_hand(number), "{number}");
    }
    assert!(is_prime(&big((1 << 127) - 1), 20));
    assert!(!is_prime(&big(((1 << 61) - 1) * ((1 << 31) - 1)), 20));
  }

  #[test]
  fn there_is_none_of_an_even_number() {
    assert!(
      [&[0u8][..], &[], &[1], &[0, 6], &[1, 0]]
        .iter()
        .all(|bytes| Modulus::new(bytes).is_none())
    );
  }
}
