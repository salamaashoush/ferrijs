// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
use crate::crypto::provider::CryptoError;

#[derive(Debug, Clone, Copy)]
pub enum HashAlgorithm {
  Sha1,
  Sha256,
  Sha384,
  Sha512,
}

impl TryFrom<&str> for HashAlgorithm {
  type Error = String;
  fn try_from(s: &str) -> std::result::Result<Self, Self::Error> {
    Ok(match s.to_ascii_uppercase().as_str() {
      "SHA1" => HashAlgorithm::Sha1,
      "SHA-1" => HashAlgorithm::Sha1,
      "SHA256" => HashAlgorithm::Sha256,
      "SHA-256" => HashAlgorithm::Sha256,
      "SHA384" => HashAlgorithm::Sha384,
      "SHA-384" => HashAlgorithm::Sha384,
      "SHA512" => HashAlgorithm::Sha512,
      "SHA-512" => HashAlgorithm::Sha512,
      _ => return Err(["'", s, "' not available"].concat()),
    })
  }
}

impl HashAlgorithm {
  pub fn class_name(self) -> &'static str {
    match self {
      HashAlgorithm::Sha1 => "Sha1",
      HashAlgorithm::Sha256 => "Sha256",
      HashAlgorithm::Sha384 => "Sha384",
      HashAlgorithm::Sha512 => "Sha512",
    }
  }

  pub fn as_str(self) -> &'static str {
    match self {
      HashAlgorithm::Sha1 => "SHA-1",
      HashAlgorithm::Sha256 => "SHA-256",
      HashAlgorithm::Sha384 => "SHA-384",
      HashAlgorithm::Sha512 => "SHA-512",
    }
  }

  pub fn as_numeric_str(self) -> &'static str {
    match self {
      HashAlgorithm::Sha1 => "1",
      HashAlgorithm::Sha256 => "256",
      HashAlgorithm::Sha384 => "384",
      HashAlgorithm::Sha512 => "512",
    }
  }

  pub fn digest_len(self) -> usize {
    match self {
      HashAlgorithm::Sha1 => 20,
      HashAlgorithm::Sha256 => 32,
      HashAlgorithm::Sha384 => 48,
      HashAlgorithm::Sha512 => 64,
    }
  }

  pub fn block_len(self) -> usize {
    match self {
      HashAlgorithm::Sha1 => 64,
      HashAlgorithm::Sha256 => 64,
      HashAlgorithm::Sha384 => 128,
      HashAlgorithm::Sha512 => 128,
    }
  }

  pub(super) fn from_strict_str(s: &str) -> std::result::Result<Self, CryptoError> {
    Ok(match s {
      "SHA-1" => HashAlgorithm::Sha1,
      "SHA-256" => HashAlgorithm::Sha256,
      "SHA-384" => HashAlgorithm::Sha384,
      "SHA-512" => HashAlgorithm::Sha512,
      _ => return Err(CryptoError::UnsupportedAlgorithm),
    })
  }
}

impl From<HashAlgorithm> for super::digest::Kind {
  fn from(algorithm: HashAlgorithm) -> Self {
    match algorithm {
      HashAlgorithm::Sha1 => Self::Sha1,
      HashAlgorithm::Sha256 => Self::Sha256,
      HashAlgorithm::Sha384 => Self::Sha384,
      HashAlgorithm::Sha512 => Self::Sha512,
    }
  }
}
