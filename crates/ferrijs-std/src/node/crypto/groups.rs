//! `DiffieHellman` over the numbers modulo a prime, and primes themselves, after
//! Node 27's `lib/internal/crypto/{diffiehellman,random}.js`.

use rquickjs::class::Trace;
use rquickjs::{ArrayBuffer, Class, Ctx, JsLifetime, Object, Result, Value};

use super::fault::{Fault, Library, Outcome};
use super::given::{self, bytes_as, encoded, member, output_encoding};
use super::{crypto, job, new_target};
use crate::crypto::own::number::{Modulus, is_prime, minus, remainder, sum};
use crate::crypto::random;
use crate::encoding::Encoder;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, class, methods};

const DH: Library = (5, "Diffie-Hellman routines", "DH_");
const BIGNUM: Library = (3, "bignum routines", "BN_");

/// The digits of pi that the groups of RFC 2409 and RFC 3526 are made of.
const PI: [u8; 1008] = [
  0xc9, 0x0f, 0xda, 0xa2, 0x21, 0x68, 0xc2, 0x34, 0xc4, 0xc6, 0x62, 0x8b, 0x80, 0xdc, 0x1c, 0xd1, 0x29, 0x02, 0x4e,
  0x08, 0x8a, 0x67, 0xcc, 0x74, 0x02, 0x0b, 0xbe, 0xa6, 0x3b, 0x13, 0x9b, 0x22, 0x51, 0x4a, 0x08, 0x79, 0x8e, 0x34,
  0x04, 0xdd, 0xef, 0x95, 0x19, 0xb3, 0xcd, 0x3a, 0x43, 0x1b, 0x30, 0x2b, 0x0a, 0x6d, 0xf2, 0x5f, 0x14, 0x37, 0x4f,
  0xe1, 0x35, 0x6d, 0x6d, 0x51, 0xc2, 0x45, 0xe4, 0x85, 0xb5, 0x76, 0x62, 0x5e, 0x7e, 0xc6, 0xf4, 0x4c, 0x42, 0xe9,
  0xa6, 0x37, 0xed, 0x6b, 0x0b, 0xff, 0x5c, 0xb6, 0xf4, 0x06, 0xb7, 0xed, 0xee, 0x38, 0x6b, 0xfb, 0x5a, 0x89, 0x9f,
  0xa5, 0xae, 0x9f, 0x24, 0x11, 0x7c, 0x4b, 0x1f, 0xe6, 0x49, 0x28, 0x66, 0x51, 0xec, 0xe4, 0x5b, 0x3d, 0xc2, 0x00,
  0x7c, 0xb8, 0xa1, 0x63, 0xbf, 0x05, 0x98, 0xda, 0x48, 0x36, 0x1c, 0x55, 0xd3, 0x9a, 0x69, 0x16, 0x3f, 0xa8, 0xfd,
  0x24, 0xcf, 0x5f, 0x83, 0x65, 0x5d, 0x23, 0xdc, 0xa3, 0xad, 0x96, 0x1c, 0x62, 0xf3, 0x56, 0x20, 0x85, 0x52, 0xbb,
  0x9e, 0xd5, 0x29, 0x07, 0x70, 0x96, 0x96, 0x6d, 0x67, 0x0c, 0x35, 0x4e, 0x4a, 0xbc, 0x98, 0x04, 0xf1, 0x74, 0x6c,
  0x08, 0xca, 0x18, 0x21, 0x7c, 0x32, 0x90, 0x5e, 0x46, 0x2e, 0x36, 0xce, 0x3b, 0xe3, 0x9e, 0x77, 0x2c, 0x18, 0x0e,
  0x86, 0x03, 0x9b, 0x27, 0x83, 0xa2, 0xec, 0x07, 0xa2, 0x8f, 0xb5, 0xc5, 0x5d, 0xf0, 0x6f, 0x4c, 0x52, 0xc9, 0xde,
  0x2b, 0xcb, 0xf6, 0x95, 0x58, 0x17, 0x18, 0x39, 0x95, 0x49, 0x7c, 0xea, 0x95, 0x6a, 0xe5, 0x15, 0xd2, 0x26, 0x18,
  0x98, 0xfa, 0x05, 0x10, 0x15, 0x72, 0x8e, 0x5a, 0x8a, 0xaa, 0xc4, 0x2d, 0xad, 0x33, 0x17, 0x0d, 0x04, 0x50, 0x7a,
  0x33, 0xa8, 0x55, 0x21, 0xab, 0xdf, 0x1c, 0xba, 0x64, 0xec, 0xfb, 0x85, 0x04, 0x58, 0xdb, 0xef, 0x0a, 0x8a, 0xea,
  0x71, 0x57, 0x5d, 0x06, 0x0c, 0x7d, 0xb3, 0x97, 0x0f, 0x85, 0xa6, 0xe1, 0xe4, 0xc7, 0xab, 0xf5, 0xae, 0x8c, 0xdb,
  0x09, 0x33, 0xd7, 0x1e, 0x8c, 0x94, 0xe0, 0x4a, 0x25, 0x61, 0x9d, 0xce, 0xe3, 0xd2, 0x26, 0x1a, 0xd2, 0xee, 0x6b,
  0xf1, 0x2f, 0xfa, 0x06, 0xd9, 0x8a, 0x08, 0x64, 0xd8, 0x76, 0x02, 0x73, 0x3e, 0xc8, 0x6a, 0x64, 0x52, 0x1f, 0x2b,
  0x18, 0x17, 0x7b, 0x20, 0x0c, 0xbb, 0xe1, 0x17, 0x57, 0x7a, 0x61, 0x5d, 0x6c, 0x77, 0x09, 0x88, 0xc0, 0xba, 0xd9,
  0x46, 0xe2, 0x08, 0xe2, 0x4f, 0xa0, 0x74, 0xe5, 0xab, 0x31, 0x43, 0xdb, 0x5b, 0xfc, 0xe0, 0xfd, 0x10, 0x8e, 0x4b,
  0x82, 0xd1, 0x20, 0xa9, 0x21, 0x08, 0x01, 0x1a, 0x72, 0x3c, 0x12, 0xa7, 0x87, 0xe6, 0xd7, 0x88, 0x71, 0x9a, 0x10,
  0xbd, 0xba, 0x5b, 0x26, 0x99, 0xc3, 0x27, 0x18, 0x6a, 0xf4, 0xe2, 0x3c, 0x1a, 0x94, 0x68, 0x34, 0xb6, 0x15, 0x0b,
  0xda, 0x25, 0x83, 0xe9, 0xca, 0x2a, 0xd4, 0x4c, 0xe8, 0xdb, 0xbb, 0xc2, 0xdb, 0x04, 0xde, 0x8e, 0xf9, 0x2e, 0x8e,
  0xfc, 0x14, 0x1f, 0xbe, 0xca, 0xa6, 0x28, 0x7c, 0x59, 0x47, 0x4e, 0x6b, 0xc0, 0x5d, 0x99, 0xb2, 0x96, 0x4f, 0xa0,
  0x90, 0xc3, 0xa2, 0x23, 0x3b, 0xa1, 0x86, 0x51, 0x5b, 0xe7, 0xed, 0x1f, 0x61, 0x29, 0x70, 0xce, 0xe2, 0xd7, 0xaf,
  0xb8, 0x1b, 0xdd, 0x76, 0x21, 0x70, 0x48, 0x1c, 0xd0, 0x06, 0x91, 0x27, 0xd5, 0xb0, 0x5a, 0xa9, 0x93, 0xb4, 0xea,
  0x98, 0x8d, 0x8f, 0xdd, 0xc1, 0x86, 0xff, 0xb7, 0xdc, 0x90, 0xa6, 0xc0, 0x8f, 0x4d, 0xf4, 0x35, 0xc9, 0x34, 0x02,
  0x84, 0x92, 0x36, 0xc3, 0xfa, 0xb4, 0xd2, 0x7c, 0x70, 0x26, 0xc1, 0xd4, 0xdc, 0xb2, 0x60, 0x26, 0x46, 0xde, 0xc9,
  0x75, 0x1e, 0x76, 0x3d, 0xba, 0x37, 0xbd, 0xf8, 0xff, 0x94, 0x06, 0xad, 0x9e, 0x53, 0x0e, 0xe5, 0xdb, 0x38, 0x2f,
  0x41, 0x30, 0x01, 0xae, 0xb0, 0x6a, 0x53, 0xed, 0x90, 0x27, 0xd8, 0x31, 0x17, 0x97, 0x27, 0xb0, 0x86, 0x5a, 0x89,
  0x18, 0xda, 0x3e, 0xdb, 0xeb, 0xcf, 0x9b, 0x14, 0xed, 0x44, 0xce, 0x6c, 0xba, 0xce, 0xd4, 0xbb, 0x1b, 0xdb, 0x7f,
  0x14, 0x47, 0xe6, 0xcc, 0x25, 0x4b, 0x33, 0x20, 0x51, 0x51, 0x2b, 0xd7, 0xaf, 0x42, 0x6f, 0xb8, 0xf4, 0x01, 0x37,
  0x8c, 0xd2, 0xbf, 0x59, 0x83, 0xca, 0x01, 0xc6, 0x4b, 0x92, 0xec, 0xf0, 0x32, 0xea, 0x15, 0xd1, 0x72, 0x1d, 0x03,
  0xf4, 0x82, 0xd7, 0xce, 0x6e, 0x74, 0xfe, 0xf6, 0xd5, 0x5e, 0x70, 0x2f, 0x46, 0x98, 0x0c, 0x82, 0xb5, 0xa8, 0x40,
  0x31, 0x90, 0x0b, 0x1c, 0x9e, 0x59, 0xe7, 0xc9, 0x7f, 0xbe, 0xc7, 0xe8, 0xf3, 0x23, 0xa9, 0x7a, 0x7e, 0x36, 0xcc,
  0x88, 0xbe, 0x0f, 0x1d, 0x45, 0xb7, 0xff, 0x58, 0x5a, 0xc5, 0x4b, 0xd4, 0x07, 0xb2, 0x2b, 0x41, 0x54, 0xaa, 0xcc,
  0x8f, 0x6d, 0x7e, 0xbf, 0x48, 0xe1, 0xd8, 0x14, 0xcc, 0x5e, 0xd2, 0x0f, 0x80, 0x37, 0xe0, 0xa7, 0x97, 0x15, 0xee,
  0xf2, 0x9b, 0xe3, 0x28, 0x06, 0xa1, 0xd5, 0x8b, 0xb7, 0xc5, 0xda, 0x76, 0xf5, 0x50, 0xaa, 0x3d, 0x8a, 0x1f, 0xbf,
  0xf0, 0xeb, 0x19, 0xcc, 0xb1, 0xa3, 0x13, 0xd5, 0x5c, 0xda, 0x56, 0xc9, 0xec, 0x2e, 0xf2, 0x96, 0x32, 0x38, 0x7f,
  0xe8, 0xd7, 0x6e, 0x3c, 0x04, 0x68, 0x04, 0x3e, 0x8f, 0x66, 0x3f, 0x48, 0x60, 0xee, 0x12, 0xbf, 0x2d, 0x5b, 0x0b,
  0x74, 0x74, 0xd6, 0xe6, 0x94, 0xf9, 0x1e, 0x6d, 0xbe, 0x11, 0x59, 0x74, 0xa3, 0x92, 0x6f, 0x12, 0xfe, 0xe5, 0xe4,
  0x38, 0x77, 0x7c, 0xb6, 0xa9, 0x32, 0xdf, 0x8c, 0xd8, 0xbe, 0xc4, 0xd0, 0x73, 0xb9, 0x31, 0xba, 0x3b, 0xc8, 0x32,
  0xb6, 0x8d, 0x9d, 0xd3, 0x00, 0x74, 0x1f, 0xa7, 0xbf, 0x8a, 0xfc, 0x47, 0xed, 0x25, 0x76, 0xf6, 0x93, 0x6b, 0xa4,
  0x24, 0x66, 0x3a, 0xab, 0x63, 0x9c, 0x5a, 0xe4, 0xf5, 0x68, 0x34, 0x23, 0xb4, 0x74, 0x2b, 0xf1, 0xc9, 0x78, 0x23,
  0x8f, 0x16, 0xcb, 0xe3, 0x9d, 0x65, 0x2d, 0xe3, 0xfd, 0xb8, 0xbe, 0xfc, 0x84, 0x8a, 0xd9, 0x22, 0x22, 0x2e, 0x04,
  0xa4, 0x03, 0x7c, 0x07, 0x13, 0xeb, 0x57, 0xa8, 0x1a, 0x23, 0xf0, 0xc7, 0x34, 0x73, 0xfc, 0x64, 0x6c, 0xea, 0x30,
  0x6b, 0x4b, 0xcb, 0xc8, 0x86, 0x2f, 0x83, 0x85, 0xdd, 0xfa, 0x9d, 0x4b, 0x7f, 0xa2, 0xc0, 0x87, 0xe8, 0x79, 0x68,
  0x33, 0x03, 0xed, 0x5b, 0xdd, 0x3a, 0x06, 0x2b, 0x3c, 0xf5, 0xb3, 0xa2, 0x78, 0xa6, 0x6d, 0x2a, 0x13, 0xf8, 0x3f,
  0x44, 0xf8, 0x2d, 0xdf, 0x31, 0x0e, 0xe0, 0x74, 0xab, 0x6a, 0x36, 0x45, 0x97, 0xe8, 0x99, 0xa0, 0x25, 0x5d, 0xc1,
  0x64, 0xf3, 0x1c, 0xc5, 0x08, 0x46, 0x85, 0x1d, 0xf9, 0xab, 0x48, 0x19, 0x5d, 0xed, 0x7e, 0xa1, 0xb1, 0xd5, 0x10,
  0xbd, 0x7e, 0xe7, 0x4d, 0x73, 0xfa, 0xf3, 0x6b, 0xc3, 0x1e, 0xcf, 0xa2, 0x68, 0x35, 0x90, 0x46, 0xf4, 0xeb, 0x87,
  0x9f, 0x92, 0x40, 0x09, 0x43, 0x8b, 0x48, 0x1c, 0x6c, 0xd7, 0x88, 0x9a, 0x00, 0x2e, 0xd5, 0xee, 0x38, 0x2b, 0xc9,
  0x19, 0x0d, 0xa6, 0xfc, 0x02, 0x6e, 0x47, 0x95, 0x58, 0xe4, 0x47, 0x56, 0x77, 0xe9, 0xaa, 0x9e, 0x30, 0x50, 0xe2,
  0x76, 0x56, 0x94, 0xdf, 0xc8, 0x1f, 0x56, 0xe8, 0x80, 0xb9, 0x6e, 0x71, 0x60, 0xc9, 0x80, 0xdd, 0x98, 0xa5, 0x73,
  0xea,
];

/// Each group: its name, how many bytes its prime has, and what is added to the
/// digits to make it one.
const GROUPS: &[(&str, usize, u32)] = &[
  ("modp1", 96, 149_685),
  ("modp2", 128, 129_092),
  ("modp5", 192, 741_803),
  ("modp14", 256, 124_475),
  ("modp15", 384, 1_690_313),
  ("modp16", 512, 240_903),
  ("modp17", 768, 929_483),
  ("modp18", 1024, 4_743_157),
];

fn prime_of((_, length, more): (&str, usize, u32)) -> Vec<u8> {
  let digits = sum(&PI[..length - 16], &more.to_be_bytes());
  [&[0xff; 8], &digits[..], &[0xff; 8]].concat()
}

const NOT_PRIME: i32 = 1;
const NOT_SAFE: i32 = 2;
const BAD_GENERATOR: i32 = 8;
const TOO_LARGE: i32 = 64;
const TOO_SMALL: i32 = 128;

/// As sure as OpenSSL is of a number that somebody else came with.
const ROUNDS: usize = 64;
/// And of one that was drawn, which nobody chose to look like a prime.
const ROUNDS_OF_DRAWN: usize = 24;
/// More bits than anybody has use for, and the most that is calculated with.
const MOST_BITS: usize = 16_384;

/// What a `DiffieHellman` is, below its prototype.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
pub struct Field {
  #[qjs(skip_trace)]
  prime: Vec<u8>,
  #[qjs(skip_trace)]
  generator: Vec<u8>,
  #[qjs(skip_trace)]
  private: Option<Vec<u8>>,
  #[qjs(skip_trace)]
  public: Option<Vec<u8>>,
}

fn stripped(number: &[u8]) -> &[u8] {
  let start = number.iter().position(|byte| *byte != 0).unwrap_or(number.len());
  &number[start..]
}

fn bits(number: &[u8]) -> usize {
  let number = stripped(number);
  number.len() * 8 - number.first().map_or(0, |first| first.leading_zeros() as usize)
}

/// Whether one number is below another, where neither has zeros before it.
fn is_below(one: &[u8], other: &[u8]) -> bool {
  (one.len(), one) < (other.len(), other)
}

/// What is wrong with a prime and its generator, in OpenSSL's bits.
fn wrong_with(prime: &[u8], generator: &[u8]) -> i32 {
  let mut wrong = 0;
  let length = bits(prime);
  if length < 512 {
    wrong |= TOO_SMALL;
  }
  if length > 10_000 {
    return wrong | TOO_LARGE;
  }
  if prime.is_empty() || is_below(generator, &[2]) || !is_below(generator, stripped(&minus(prime, 1))) {
    wrong |= BAD_GENERATOR;
  }
  if GROUPS
    .iter()
    .any(|group| group.1 == prime.len() && prime_of(*group) == prime)
  {
    return wrong;
  }
  if !is_prime(prime, ROUNDS) {
    return wrong | NOT_PRIME;
  }
  if !is_prime(&half(prime), ROUNDS) {
    wrong |= NOT_SAFE;
  }
  wrong
}

/// Half of a number, less what is odd about it.
fn half(number: &[u8]) -> Vec<u8> {
  let mut above = 0;
  number
    .iter()
    .map(|byte| {
      let halved = byte >> 1 | above << 7;
      above = byte & 1;
      halved
    })
    .collect()
}

fn of_this<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, Field>> {
  Class::from_value(&call.this()).map_err(|_| rquickjs::Exception::throw_type(call.ctx(), "Illegal invocation"))
}

fn made(prototype: Object<'_>, prime: Vec<u8>, generator: Vec<u8>) -> Result<Value<'_>> {
  let wrong = wrong_with(&prime, &generator);
  let field = Field {
    prime,
    generator,
    private: None,
    public: None,
  };
  let made = Class::instance_proto(field, prototype)?.into_value();
  if let Some(object) = made.as_object() {
    object.prop("verifyError", rquickjs::object::Property::from(wrong).enumerable())?;
  }
  Ok(made)
}

const NUMBER_OR_BYTES: &str =
  "one of type number or string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView";

fn new_field<'js>(call: &Call<'_, 'js>, prototype: Object<'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let size = call.arg(0);
  let (mut encoding, mut generator, mut generator_encoding) = (call.arg(1), call.arg(2), call.arg(3));
  if !size.is_number() && !given::is_bytes(&size)? {
    return Err(check::invalid_type(ctx, "sizeOrKey", NUMBER_OR_BYTES, &size));
  }
  if size.is_number() {
    check::between(ctx, &size, "sizeOrKey", -2_147_483_648.0, 2_147_483_647.0)?;
  }
  let is_encoding = encoding.is_string() && {
    let name = text_of(&encoding)?;
    name == "buffer" || Encoder::from_str(&name).is_ok()
  };
  if check::truthy(&encoding)? && !is_encoding {
    (generator, generator_encoding) = (encoding, generator);
    encoding = call.undefined()?;
  }
  let bad_generator = || Fault::openssl(DH, 101, "bad generator").throw(ctx);
  let generator = if !check::truthy(&generator)? {
    vec![2]
  } else if generator.is_number() {
    let number = check::between(ctx, &generator, "generator", -2_147_483_648.0, 2_147_483_647.0)?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
    let number = if number < 2.0 {
      return Err(bad_generator());
    } else {
      number as u32
    };
    stripped(&number.to_be_bytes()).to_vec()
  } else if given::is_bytes(&generator)? {
    let bytes = bytes_as(ctx, &generator, &generator_encoding, "generator", given::BYTES)?;
    let number = stripped(&bytes);
    if is_below(number, &[2]) {
      return Err(bad_generator());
    }
    number.to_vec()
  } else {
    return Err(check::invalid_type(ctx, "generator", NUMBER_OR_BYTES, &generator));
  };
  let Some(length) = size.as_number() else {
    let prime = bytes_as(ctx, &size, &encoding, "sizeOrKey", given::BYTES)?;
    if prime.is_empty() {
      return Err(coded(ctx, "Error", "ERR_CRYPTO_INVALID_STATE", "p is null"));
    }
    return made(prototype, stripped(&prime).to_vec(), generator);
  };
  if length < 2.0 {
    return Err(Fault::openssl(DH, 126, "modulus too small").throw(ctx));
  }
  if !(512.0..=10_000.0).contains(&length) {
    let message = "Invalid DH parameters";
    return Err(coded(ctx, "TypeError", "ERR_INVALID_ARG_VALUE", message));
  }
  // So that the generator is one of what there is half as much of.
  let (add, rem) = match generator[..] {
    [2] => (24, 23),
    [5] => (60, 59),
    _ => (12, 11),
  };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
  let asked = Asked {
    bits: length as usize,
    safe: true,
    add: Some(vec![add]),
    rem: Some(vec![rem]),
  };
  let prime = asked.draw().map_err(|fault| fault.throw(ctx))?;
  made(prototype, prime, generator)
}

const FIELD: Native = |call| {
  let prototype = new_target(&call, &crypto(call.ctx())?.field)?;
  new_field(&call, prototype)
};

pub(super) const CREATE: Native = |call| new_field(&call, crypto(call.ctx())?.field.clone());

fn new_group<'js>(call: &Call<'_, 'js>, prototype: Object<'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let name = text_of(&call.arg(0))?;
  let group = GROUPS.iter().find(|group| group.0.eq_ignore_ascii_case(&name));
  let group = group.ok_or_else(|| coded(ctx, "Error", "ERR_CRYPTO_UNKNOWN_DH_GROUP", "Unknown DH group"))?;
  made(prototype, prime_of(*group), vec![2])
}

const GROUP: Native = |call| {
  let prototype = new_target(&call, &crypto(call.ctx())?.group)?;
  new_group(&call, prototype)
};

pub(super) const CREATE_GROUP: Native = |call| new_group(&call, crypto(call.ctx())?.group.clone());

fn power(ctx: &Ctx<'_>, prime: &[u8], base: &[u8], exponent: &[u8]) -> Result<Vec<u8>> {
  let modulus = Modulus::new(prime).filter(|_| prime.len() <= MOST_BITS / 8);
  let modulus = modulus.ok_or_else(|| Fault::openssl(DH, 126, "modulus too small").throw(ctx))?;
  Ok(modulus.power(base, exponent))
}

fn answer<'js>(call: &Call<'_, 'js>, bytes: &[u8], at: usize) -> Result<Value<'js>> {
  let ctx = call.ctx();
  encoded(ctx, bytes.to_vec(), output_encoding(ctx, &call.arg(at))?.as_ref())
}

const GENERATE_KEYS: Native = |call| {
  let field = of_this(&call)?;
  let mut field = field.borrow_mut();
  let private = if let Some(private) = &field.private {
    private.clone()
  } else {
    // In one of the groups, twice as many bits as it is strong are enough.
    let known = GROUPS.iter().any(|group| group.1 == field.prime.len());
    let length = if known { 64 } else { field.prime.len() };
    let most = minus(&field.prime, 1);
    loop {
      let drawn = random::bytes(length);
      let number = stripped(&drawn);
      if !number.is_empty() && is_below(number, stripped(&most)) {
        break number.to_vec();
      }
    }
  };
  let public = power(call.ctx(), &field.prime, &field.generator, &private)?;
  let public = stripped(&public).to_vec();
  let shown = answer(&call, &public, 0)?;
  (field.private, field.public) = (Some(private), Some(public));
  Ok(shown)
};

fn missing(ctx: &Ctx<'_>, message: &str) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_CRYPTO_INVALID_STATE", message)
}

const COMPUTE_SECRET: Native = |call| {
  let ctx = call.ctx();
  let field = of_this(&call)?;
  let other = bytes_as(ctx, &call.arg(0), &call.arg(1), "otherPublicKey", given::BYTES)?;
  let other = stripped(&other);
  let field = field.borrow();
  let private = field.private.as_ref();
  let private = private.ok_or_else(|| missing(ctx, "Cannot compute shared secret without a private key"))?;
  let wrong = |message| coded(ctx, "RangeError", "ERR_CRYPTO_INVALID_KEYLEN", message);
  // With one of these everybody knows what comes out.
  if is_below(other, &[2]) {
    return Err(wrong("Supplied key is too small"));
  }
  if !is_below(other, stripped(&minus(&field.prime, 1))) {
    return Err(wrong("Supplied key is too large"));
  }
  let secret = power(ctx, &field.prime, other, private)?;
  answer(&call, &secret, 2)
};

const GET_PRIME: Native = |call| answer(&call, &of_this(&call)?.borrow().prime, 0);
const GET_GENERATOR: Native = |call| answer(&call, &of_this(&call)?.borrow().generator, 0);

const GET_PUBLIC_KEY: Native = |call| match &of_this(&call)?.borrow().public {
  Some(key) => answer(&call, key, 0),
  None => Err(missing(call.ctx(), "No public key - did you forget to generate one?")),
};

const GET_PRIVATE_KEY: Native = |call| match &of_this(&call)?.borrow().private {
  Some(key) => answer(&call, key, 0),
  None => Err(missing(call.ctx(), "No private key - did you forget to generate one?")),
};

const SET_PUBLIC_KEY: Native = |call| {
  let key = bytes_as(call.ctx(), &call.arg(0), &call.arg(1), "key", given::BYTES)?;
  of_this(&call)?.borrow_mut().public = Some(stripped(&key).to_vec());
  Ok(call.this())
};

const SET_PRIVATE_KEY: Native = |call| {
  let key = bytes_as(call.ctx(), &call.arg(0), &call.arg(1), "key", given::BYTES)?;
  of_this(&call)?.borrow_mut().private = Some(stripped(&key).to_vec());
  Ok(call.this())
};

// ---- primes

/// A prime as it is asked for: congruent to `rem` modulo `add`, if that is there.
struct Asked {
  bits: usize,
  /// Whether half of it is to be a prime as well.
  safe: bool,
  add: Option<Vec<u8>>,
  rem: Option<Vec<u8>>,
}

impl Asked {
  fn draw(&self) -> Outcome<Vec<u8>> {
    if self.bits > MOST_BITS {
      let message = "primes of that many bits are not supported";
      return Err(Fault::coded("Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message));
    }
    if self.bits < 2 || (self.safe && self.add.is_none() && self.bits < 3) {
      return Err(Fault::openssl(BIGNUM, 118, "bits too small"));
    }
    let length = self.bits.div_ceil(8);
    let spare = length * 8 - self.bits;
    let rem = match &self.rem {
      Some(rem) => rem.clone(),
      None if self.safe => vec![3],
      None => vec![1],
    };
    // One in a few hundred of the longest is a prime, and far fewer are safe; where
    // none of so many is, what was asked for has none.
    let tries = self.bits * if self.safe { self.bits.max(1000) } else { 1000 };
    for _ in 0..tries {
      let mut drawn = random::bytes(length);
      drawn[0] &= 0xff >> spare;
      drawn[0] |= 0x80 >> spare;
      if let Some(add) = &self.add {
        let left = remainder(&drawn, add);
        drawn = sum(&less(&drawn, &left), &rem);
        if bits(&drawn) != self.bits {
          continue;
        }
      } else if self.bits > 2 {
        drawn[length - 1] |= if self.safe && self.bits > 3 { 3 } else { 1 };
      }
      // Whether it is one at all is soon told for most, and only then how sure that is.
      let both = |rounds| is_prime(&drawn, rounds) && (!self.safe || is_prime(&half(&drawn), rounds));
      if both(1) && both(ROUNDS_OF_DRAWN) {
        return Ok(drawn);
      }
    }
    Err(Fault::coded(
      "Error",
      "ERR_CRYPTO_OPERATION_FAILED",
      "No such prime was found",
    ))
  }
}

/// `one - other`, which is not below zero.
fn less(one: &[u8], other: &[u8]) -> Vec<u8> {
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

const BIGINT_OR_BYTES: &str = "of type bigint or an instance of ArrayBuffer, TypedArray, Buffer, or DataView";

fn number_of<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<Vec<u8>> {
  if !value.is_big_int() {
    if value.is_string() || !given::is_bytes(value)? {
      return Err(check::invalid_type(ctx, name, BIGINT_OR_BYTES, value));
    }
    return given::bytes(ctx, value, name);
  }
  let digits = text_of(value)?;
  if digits.starts_with('-') {
    return Err(check::out_of_range(ctx, name, ">= 0", value));
  }
  if digits.len() > MOST_BITS {
    return Err(too_many_bits(ctx));
  }
  let mut number = vec![0u8; digits.len() / 2 + 1];
  for digit in digits.bytes() {
    let mut carry = u16::from(digit - b'0');
    for byte in number.iter_mut().rev() {
      let [high, low] = (u16::from(*byte) * 10 + carry).to_be_bytes();
      (*byte, carry) = (low, u16::from(high));
    }
  }
  Ok(stripped(&number).to_vec())
}

fn too_many_bits(ctx: &Ctx<'_>) -> rquickjs::Error {
  let message = "numbers of that many bits are not supported";
  coded(ctx, "Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message)
}

fn generated<'js>(call: &Call<'_, 'js>, waits: bool) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let size = check::between(ctx, &call.arg(0), "size", 1.0, 2_147_483_647.0)?;
  let (mut options, mut callback) = (call.arg(1), call.undefined()?);
  if !waits {
    callback = call.arg(2);
    if options.is_function() {
      (options, callback) = (call.undefined()?, options);
    }
    check::function(ctx, &callback, "callback")?;
  }
  if !options.is_undefined() || (!waits && call.count() > 2) {
    check::object(ctx, &options, "options")?;
  }
  let [safe, bigint] = ["safe", "bigint"].map(|name| {
    let value = member(&options, name)?;
    if value.is_undefined() {
      return Ok(false);
    }
    check::boolean(ctx, &value, &format!("options.{name}"))
  });
  let (safe, bigint) = (safe?, bigint?);
  let [add, rem] = ["add", "rem"].map(|name| {
    let value = member(&options, name)?;
    if value.is_undefined() {
      return Ok(None);
    }
    let number = number_of(ctx, &value, &format!("options.{name}"))?;
    rquickjs::Result::Ok(Some(stripped(&number).to_vec()))
  });
  let (add, rem) = (add?.filter(|add| !add.is_empty()), rem?);
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
  let size = size as usize;
  let invalid = |name: &str| {
    coded(
      ctx,
      "RangeError",
      "ERR_OUT_OF_RANGE",
      &format!("invalid options.{name}"),
    )
  };
  if let Some(add) = &add {
    if bits(add) > size {
      return Err(invalid("add"));
    }
    if rem.as_ref().is_some_and(|rem| !is_below(rem, add)) {
      return Err(invalid("rem"));
    }
  }
  let asked = Asked {
    bits: size,
    safe,
    add,
    rem,
  };
  let finish = move |ctx: &Ctx<'js>, prime: Vec<u8>| {
    if !bigint {
      return Ok(vec![ArrayBuffer::new(ctx.clone(), prime)?.into_value()]);
    }
    let big: rquickjs::Function<'js> = ctx.globals().get("BigInt")?;
    let digits = format!("0x{}", crate::encoding::bytes_to_hex_string(&prime));
    Ok(vec![big.call((digits,))?])
  };
  job(ctx, &callback, move || asked.draw(), finish)
}

pub(super) const GENERATE_PRIME: Native = |call| generated(&call, false);
pub(super) const GENERATE_PRIME_SYNC: Native = |call| generated(&call, true);

fn checked<'js>(call: &Call<'_, 'js>, waits: bool) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let candidate = number_of(ctx, &call.arg(0), "candidate")?;
  let (mut options, mut callback) = (call.arg(1), call.undefined()?);
  if !waits {
    callback = call.arg(2);
    if options.is_function() {
      (options, callback) = (call.undefined()?, options);
    }
    check::function(ctx, &callback, "callback")?;
  }
  let mut rounds = 0.0;
  if !options.is_undefined() {
    check::object(ctx, &options, "options")?;
    let asked = member(&options, "checks")?;
    if !asked.is_undefined() {
      rounds = check::between(ctx, &asked, "options.checks", 0.0, 2_147_483_647.0)?;
    }
  }
  if bits(&candidate) > MOST_BITS {
    return Err(too_many_bits(ctx));
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
  let rounds = if rounds == 0.0 { ROUNDS } else { rounds as usize };
  let run = move || Ok(is_prime(&candidate, rounds));
  job(ctx, &callback, run, |ctx, is| {
    Ok(vec![Value::new_bool(ctx.clone(), is)])
  })
}

pub(super) const CHECK_PRIME: Native = |call| checked(&call, false);
pub(super) const CHECK_PRIME_SYNC: Native = |call| checked(&call, true);

pub(super) fn define<'js>(
  ctx: &Ctx<'js>,
  module: &Object<'js>,
  field: &Object<'js>,
  group: &Object<'js>,
) -> Result<()> {
  const BOTH: &[(&str, i32, Native)] = &[
    ("generateKeys", 1, GENERATE_KEYS),
    ("computeSecret", 3, COMPUTE_SECRET),
    ("getPrime", 1, GET_PRIME),
    ("getGenerator", 1, GET_GENERATOR),
    ("getPublicKey", 1, GET_PUBLIC_KEY),
    ("getPrivateKey", 1, GET_PRIVATE_KEY),
  ];
  module.set("DiffieHellman", class(ctx, "DiffieHellman", 4, field, &[], FIELD)?)?;
  methods(field, true, BOTH)?;
  methods(
    field,
    true,
    &[
      ("setPublicKey", 2, SET_PUBLIC_KEY),
      ("setPrivateKey", 2, SET_PRIVATE_KEY),
    ],
  )?;
  let made = class(ctx, "DiffieHellmanGroup", 1, group, &[], GROUP)?;
  module.set("DiffieHellmanGroup", made)?;
  methods(group, true, BOTH)
}
