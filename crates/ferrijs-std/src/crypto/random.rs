//! Random bytes, from AWS-LC's generator.

use std::cell::RefCell;

/// How much is drawn at once for those who want little: a call into the
/// generator costs as much for sixteen bytes as for this many.
const POOL: usize = 4096;

/// The most that is taken from there.
const FEW: usize = 256;

struct Pool {
  bytes: [u8; POOL],
  used: usize,
}

thread_local! {
  static LEFT: RefCell<Pool> = const {
    RefCell::new(Pool {
      bytes: [0; POOL],
      used: POOL,
    })
  };
}

fn draw(room: &mut [u8]) {
  let filled = aws_lc_rs::rand::fill(room);
  // There is no going on without: a system that has no randomness to give is no
  // place to make keys in.
  assert!(filled.is_ok(), "the system has no random bytes to give");
}

/// Fill `room` with bytes that nobody else is ever given.
pub(crate) fn fill(room: &mut [u8]) {
  if room.len() > FEW {
    return draw(room);
  }
  LEFT.with_borrow_mut(|pool| {
    if POOL - pool.used < room.len() {
      draw(&mut pool.bytes);
      pool.used = 0;
    }
    let taken = &mut pool.bytes[pool.used..pool.used + room.len()];
    room.copy_from_slice(taken);
    taken.fill(0);
    pool.used += room.len();
  });
}

fn few<const N: usize>() -> [u8; N] {
  let mut out = [0; N];
  fill(&mut out);
  out
}

pub(crate) fn bytes(length: usize) -> Vec<u8> {
  let mut out = vec![0; length];
  fill(&mut out);
  out
}

/// A number below `end`, each as likely as any other.
pub(crate) fn below(end: u64) -> u64 {
  // Those past the last whole multiple would favour the low numbers.
  let limit = u64::MAX - u64::MAX % end;
  loop {
    let drawn = u64::from_le_bytes(few());
    if drawn < limit {
      return drawn % end;
    }
  }
}

fn spelled(mut bytes: [u8; 16], version: u8) -> String {
  const DIGITS: &[u8; 16] = b"0123456789abcdef";
  bytes[6] = (bytes[6] & 0x0f) | (version << 4);
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  let mut text = String::with_capacity(36);
  for (index, byte) in bytes.iter().enumerate() {
    if matches!(index, 4 | 6 | 8 | 10) {
      text.push('-');
    }
    text.push(char::from(DIGITS[usize::from(byte >> 4)]));
    text.push(char::from(DIGITS[usize::from(byte & 15)]));
  }
  text
}

/// A UUID that is all random.
pub(crate) fn uuid() -> String {
  spelled(few(), 4)
}

/// One that begins with the time, so that later ones sort after it.
pub(crate) fn uuid_of_now() -> String {
  let now = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map_or(0, |time| time.as_millis());
  let mut bytes: [u8; 16] = few();
  bytes[..6].copy_from_slice(&now.to_be_bytes()[10..]);
  spelled(bytes, 7)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn numbers_stay_below_and_reach_everything() {
    let mut seen = [false; 5];
    for _ in 0..500 {
      seen[usize::try_from(below(5)).expect("small")] = true;
    }
    assert_eq!(seen, [true; 5]);
  }

  #[test]
  fn few_bytes_are_never_the_same_again() {
    let drawn: std::collections::HashSet<[u8; 16]> = (0..1000).map(|_| few()).collect();
    assert_eq!(drawn.len(), 1000);
  }

  #[test]
  fn uuids_say_their_version() {
    let (random, timed) = (uuid(), uuid_of_now());
    assert_eq!((random.len(), &random[14..15]), (36, "4"));
    assert_eq!((timed.len(), &timed[14..15]), (36, "7"));
    assert!("89ab".contains(&random[19..20]));
  }
}
