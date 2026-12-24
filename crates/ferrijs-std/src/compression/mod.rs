// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

#[cfg(feature = "zstd")]
pub mod zstd {
  use std::io::{BufReader, Read, Result};

  pub use zstd::DEFAULT_COMPRESSION_LEVEL;
  use zstd::stream::read::{Decoder as ZstdDecoder, Encoder as ZstdEncoder};

  pub fn encoder<R: Read>(r: R, level: i32) -> Result<ZstdEncoder<'static, BufReader<R>>> {
    ZstdEncoder::new(r, level)
  }

  pub fn decoder<R: Read>(r: R) -> Result<ZstdDecoder<'static, BufReader<R>>> {
    ZstdDecoder::new(r)
  }
}

pub mod deflate {
  use std::io::Read;

  pub use flate2::Compression;
  use flate2::read::{DeflateDecoder, DeflateEncoder};

  pub fn encoder<R: Read>(r: R, level: Compression) -> DeflateEncoder<R> {
    DeflateEncoder::new(r, level)
  }

  pub fn decoder<R: Read>(r: R) -> DeflateDecoder<R> {
    DeflateDecoder::new(r)
  }
}

pub mod gz {
  use std::io::Read;

  pub use flate2::Compression;
  use flate2::read::{GzDecoder, GzEncoder};

  pub fn encoder<R: Read>(r: R, level: Compression) -> GzEncoder<R> {
    GzEncoder::new(r, level)
  }

  pub fn decoder<R: Read>(r: R) -> GzDecoder<R> {
    GzDecoder::new(r)
  }
}

pub mod zlib {
  use std::io::Read;

  pub use flate2::Compression;
  use flate2::read::{ZlibDecoder, ZlibEncoder};

  pub fn encoder<R: Read>(r: R, level: Compression) -> ZlibEncoder<R> {
    ZlibEncoder::new(r, level)
  }

  pub fn decoder<R: Read>(r: R) -> ZlibDecoder<R> {
    ZlibDecoder::new(r)
  }
}

#[cfg(feature = "brotli")]
pub mod brotli {
  use std::io::Read;

  use brotli::{CompressorReader as BrotliEncoder, Decompressor as BrotliDecoder};

  pub fn encoder<R: Read>(r: R) -> BrotliEncoder<R> {
    BrotliEncoder::new(r, 8_096, 11, 22)
  }

  pub fn decoder<R: Read>(r: R) -> BrotliDecoder<R> {
    BrotliDecoder::new(r, 8_096)
  }
}
