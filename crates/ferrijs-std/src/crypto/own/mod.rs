//! The few algorithms AWS-LC's Rust interface does not have, none of which is
//! worth a crate of its own in a host's binary.

pub(crate) mod blake2;
pub(crate) mod chacha;
pub(crate) mod keccak;
pub(crate) mod md5;
pub(crate) mod ml_kem;
pub(crate) mod number;
pub(crate) mod rsa;
pub(crate) mod scrypt;

/// Gather input into whole blocks: `block` is called with each full one, but
/// for the last where `keep_last`, which the end of the input may need to be.
pub(super) fn blocks<const N: usize>(
  held: &mut [u8; N],
  filled: &mut usize,
  mut data: &[u8],
  keep_last: bool,
  mut block: impl FnMut(&[u8; N]),
) {
  let full = |left: usize| if keep_last { left > 0 } else { true };
  if *filled > 0 {
    let take = data.len().min(N - *filled);
    held[*filled..*filled + take].copy_from_slice(&data[..take]);
    *filled += take;
    data = &data[take..];
    if *filled < N || !full(data.len()) {
      return;
    }
    block(held);
    *filled = 0;
  }
  while let Some((first, rest)) = data.split_first_chunk::<N>() {
    if !full(rest.len()) {
      break;
    }
    block(first);
    data = rest;
  }
  held[..data.len()].copy_from_slice(data);
  *filled = data.len();
}
