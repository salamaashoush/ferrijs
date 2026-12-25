//! Keys that a secret is sent by: ML-KEM, and its pairs with a curve.

use aws_lc_rs::agreement;
use aws_lc_rs::kem::{self, DecapsulationKey, EncapsulationKey};

use super::digest::{Kind, digest};
use super::own::keccak::{Sponge, Strength};
use super::own::ml_kem;
use super::pair::{Answer, Curve, Refused, agree};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kem {
  Of512,
  Of768,
  Of1024,
  WithP256,
  WithX25519,
  WithP384,
}

use Refused::Malformed;

/// What a pair has beside ML-KEM.
struct Beside {
  algorithm: &'static agreement::Algorithm,
  /// How long a private key is, and how many bytes one is looked for in.
  width: usize,
  drawn: usize,
  /// How long a public one is.
  public: usize,
  label: &'static [u8],
}

impl Kem {
  pub const ALL: [Self; 6] = [
    Self::Of512,
    Self::Of768,
    Self::Of1024,
    Self::WithP256,
    Self::WithX25519,
    Self::WithP384,
  ];

  pub fn name(self) -> &'static str {
    match self {
      Self::Of512 => "ML-KEM-512",
      Self::Of768 => "ML-KEM-768",
      Self::Of1024 => "ML-KEM-1024",
      Self::WithP256 => "MLKEM768-P256",
      Self::WithX25519 => "MLKEM768-X25519",
      Self::WithP384 => "MLKEM1024-P384",
    }
  }

  /// `None` for the pairs, which have no encoding but their own bytes.
  pub fn oid(self) -> Option<&'static [u8]> {
    match self {
      Self::Of512 => Some(&[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x04, 0x01]),
      Self::Of768 => Some(&[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x04, 0x02]),
      Self::Of1024 => Some(&[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x04, 0x03]),
      _ => None,
    }
  }

  fn beside(self) -> Option<Beside> {
    let (curve, drawn, label): (_, _, &'static [u8]) = match self {
      Self::WithP256 => (Curve::P256, 128, b"MLKEM768-P256"),
      Self::WithP384 => (Curve::P384, 48, b"MLKEM1024-P384"),
      Self::WithX25519 => {
        return Some(Beside {
          algorithm: &agreement::X25519,
          width: 32,
          drawn: 32,
          public: 32,
          label: b"\\.//^\\",
        });
      },
      _ => return None,
    };
    Some(Beside {
      algorithm: curve.agreement(),
      width: curve.width(),
      drawn,
      public: 1 + 2 * curve.width(),
      label,
    })
  }

  /// How wide ML-KEM's matrix is.
  fn rank(self) -> u8 {
    match self {
      Self::Of512 => 2,
      Self::Of768 | Self::WithP256 | Self::WithX25519 => 3,
      Self::Of1024 | Self::WithP384 => 4,
    }
  }

  fn lattice(self) -> &'static kem::Algorithm<kem::AlgorithmId> {
    match self.rank() {
      2 => &kem::ML_KEM_512,
      3 => &kem::ML_KEM_768,
      _ => &kem::ML_KEM_1024,
    }
  }

  /// ML-KEM's part of a public key.
  fn lattice_public(self) -> usize {
    usize::from(self.rank()) * 384 + 32
  }

  /// And of what is sent.
  fn lattice_sent(self) -> usize {
    match self.rank() {
      2 => 768,
      3 => 1088,
      _ => 1568,
    }
  }

  pub fn seed_length(self) -> usize {
    if self.beside().is_some() { 32 } else { ml_kem::SEED }
  }

  /// The two private keys that a seed stands for: ML-KEM's own seed, and that of
  /// what is beside it.
  fn parts(self, seed: &[u8]) -> Answer<([u8; ml_kem::SEED], Vec<u8>)> {
    let Some(beside) = self.beside() else {
      return Ok((seed.try_into().map_err(|_| Malformed)?, Vec::new()));
    };
    if seed.len() != 32 {
      return Err(Malformed);
    }
    let mut bytes = vec![0; ml_kem::SEED + beside.drawn];
    let mut sponge = Sponge::shake(Strength::Of256);
    sponge.absorb(seed);
    sponge.squeeze(&mut bytes);
    let (own, drawn) = bytes.split_at(ml_kem::SEED);
    Ok((own.try_into().map_err(|_| Malformed)?, beside.first_of(drawn)?))
  }

  /// The private key as the library takes it.
  pub fn expanded(self, seed: &[u8]) -> Answer<Vec<u8>> {
    let (own, _) = self.parts(seed)?;
    Ok(ml_kem::expanded(self.rank(), &own).1)
  }

  pub fn public_of(self, seed: &[u8]) -> Answer<Vec<u8>> {
    let (own, other) = self.parts(seed)?;
    let (mut public, _) = ml_kem::expanded(self.rank(), &own);
    if let Some(beside) = self.beside() {
      public.extend(beside.public_of(&other)?);
    }
    Ok(public)
  }

  pub fn check_public(self, bytes: &[u8]) -> Answer<Vec<u8>> {
    let beside = self.beside();
    let length = self.lattice_public() + beside.as_ref().map_or(0, |beside| beside.public);
    if bytes.len() != length {
      return Err(Malformed);
    }
    let (own, other) = bytes.split_at(self.lattice_public());
    EncapsulationKey::new(self.lattice(), own).map_err(|_| Malformed)?;
    if let Some(beside) = beside {
      let other = agreement::UnparsedPublicKey::new(beside.algorithm, other);
      agreement::ParsedPublicKey::try_from(other).map_err(|_| Malformed)?;
    }
    Ok(bytes.to_vec())
  }

  /// What to send to whoever has the private key, and the secret both then have.
  pub fn encapsulate(self, public: &[u8]) -> Answer<(Vec<u8>, Vec<u8>)> {
    let public = self.check_public(public)?;
    let (own, other) = public.split_at(self.lattice_public());
    let key = EncapsulationKey::new(self.lattice(), own).map_err(|_| Malformed)?;
    let (sent, secret) = key.encapsulate().map_err(|_| Malformed)?;
    let (mut sent, secret) = (sent.as_ref().to_vec(), secret.as_ref().to_vec());
    let Some(beside) = self.beside() else {
      return Ok((sent, secret));
    };
    let private = beside.first_of(&super::random::bytes(beside.width * 4))?;
    let ours = beside.public_of(&private)?;
    let shared = agree(beside.algorithm, &private, other)?;
    let secret = beside.joined(&secret, &shared, &ours, other);
    sent.extend_from_slice(&ours);
    Ok((sent, secret))
  }

  pub fn decapsulate(self, seed: &[u8], sent: &[u8]) -> Answer<Vec<u8>> {
    let beside = self.beside();
    if sent.len() != self.lattice_sent() + beside.as_ref().map_or(0, |beside| beside.public) {
      return Err(Malformed);
    }
    let (own_seed, private) = self.parts(seed)?;
    let (own, theirs) = sent.split_at(self.lattice_sent());
    let (_, expanded) = ml_kem::expanded(self.rank(), &own_seed);
    let key = DecapsulationKey::new(self.lattice(), &expanded).map_err(|_| Malformed)?;
    let secret = key.decapsulate(own.into()).map_err(|_| Malformed)?;
    let Some(beside) = beside else {
      return Ok(secret.as_ref().to_vec());
    };
    let shared = agree(beside.algorithm, &private, theirs)?;
    Ok(beside.joined(secret.as_ref(), &shared, theirs, &beside.public_of(&private)?))
  }
}

impl Beside {
  /// The first of `drawn` that is a private key. On a curve not every number is
  /// one, though all but a very few are.
  fn first_of(&self, drawn: &[u8]) -> Answer<Vec<u8>> {
    drawn
      .chunks_exact(self.width)
      .find(|part| agreement::PrivateKey::from_private_key(self.algorithm, part).is_ok())
      .map(<[u8]>::to_vec)
      .ok_or(Malformed)
  }

  fn public_of(&self, private: &[u8]) -> Answer<Vec<u8>> {
    let key = agreement::PrivateKey::from_private_key(self.algorithm, private).map_err(|_| Malformed)?;
    let public = key.compute_public_key().map_err(|_| Malformed)?;
    Ok(public.as_ref().to_vec())
  }

  fn joined(&self, lattice: &[u8], shared: &[u8], sent: &[u8], public: &[u8]) -> Vec<u8> {
    digest(Kind::Sha3Of256, &[lattice, shared, sent, public, self.label].concat())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn what_is_sent_is_what_is_received() {
    for kem in Kem::ALL {
      let seed = vec![5; kem.seed_length()];
      let public = kem.public_of(&seed).expect("public key");
      let (sent, secret) = kem.encapsulate(&public).expect("encapsulated");
      assert_eq!(
        kem.decapsulate(&seed, &sent).expect("decapsulated"),
        secret,
        "{}",
        kem.name()
      );
      assert!(kem.decapsulate(&seed, &sent[1..]).is_err());
    }
  }
}
