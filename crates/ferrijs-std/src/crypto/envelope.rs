//! Private keys under a passphrase: PKCS #8 by RFC 8018, and PEM the way OpenSSL
//! did it before there was that.

use std::num::NonZeroU32;

use super::der;
use super::digest::{Digest, Kind, pbkdf2};
use super::own::scrypt::{Work, scrypt};
use super::pair::{Answer, Refused};
use super::random;
use super::running::{Listed, Mode, Running};

use Refused::{Malformed, Unsupported};

const PBES2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d];
const PBKDF2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0c];
const SCRYPT: &[u8] = &[0x2b, 0x06, 0x01, 0x04, 0x01, 0xda, 0x47, 0x04, 0x0b];
/// What a MAC's name begins with, before the byte that says over which digest.
const HMAC: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02];
const AES: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01];

const ROUNDS: u32 = 2048;
/// More than anybody asks for: a key that wants it is there to keep a host busy.
const MOST_ROUNDS: u32 = 10_000_000;
const MOST_MEMORY: u64 = 1 << 28;

/// Why an encrypted key was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Locked {
  /// The passphrase is not the one, for all that can be told.
  Wrong,
  Refused(Refused),
}

impl From<Refused> for Locked {
  fn from(refused: Refused) -> Self {
    Self::Refused(refused)
  }
}

/// The last byte of a cipher's name. Those with a tag have nowhere to put that.
fn last_of(cipher: &Listed) -> Option<u8> {
  let of_mode = match cipher.mode {
    Mode::Ecb => 1,
    Mode::Cbc => 2,
    Mode::Cfb => 4,
    _ => return None,
  };
  let of_key = match cipher.key {
    16 => 0,
    24 => 20,
    _ => 40,
  };
  Some(of_mode + of_key)
}

fn named(oid: &[u8]) -> Option<&'static Listed> {
  let [last] = oid.strip_prefix(AES)? else {
    return None;
  };
  super::running::LIST
    .iter()
    .find(|cipher| last_of(cipher) == Some(*last))
}

/// Whether a key can be encrypted with it.
pub(crate) fn can_seal(cipher: &Listed) -> bool {
  last_of(cipher).is_some()
}

/// Whether some DER is that of an encrypted key.
pub(crate) fn is_sealed(bytes: &[u8]) -> bool {
  let parts = der::expect(bytes, der::SEQUENCE).and_then(|(content, _)| der::elements(content));
  matches!(parts.as_deref(), Some([(der::SEQUENCE, _), (der::OCTET_STRING, _), ..]))
}

fn number(content: &[u8]) -> Option<u64> {
  let bytes = der::magnitude(content);
  (bytes.len() <= 8).then(|| bytes.iter().fold(0, |number, byte| number << 8 | u64::from(*byte)))
}

/// The key of the cipher, by what the envelope says of how it is derived.
fn derive(oid: &[u8], how: &[u8], passphrase: &[u8], length: usize) -> Answer<Vec<u8>> {
  let parts = der::expect(how, der::SEQUENCE).and_then(|(content, _)| der::elements(content));
  let parts = parts.ok_or(Malformed)?;
  let numbers: Vec<u64> = parts
    .iter()
    .filter(|(tag, _)| *tag == der::INTEGER)
    .map_while(|(_, content)| number(content))
    .collect();
  let Some((der::OCTET_STRING, salt)) = parts.first() else {
    return Err(Malformed);
  };
  if oid == SCRYPT {
    let [cost, block, parallel, ..] = numbers[..] else {
      return Err(Malformed);
    };
    let work = Work { cost, block, parallel };
    if !work.is_valid() || work.memory().is_none_or(|memory| memory > MOST_MEMORY) {
      return Err(Malformed);
    }
    return scrypt(passphrase, salt, work, length).ok_or(Malformed);
  }
  if oid != PBKDF2 {
    return Err(Unsupported("this key derivation is not supported"));
  }
  let kind = match parts.iter().find(|(tag, _)| *tag == der::SEQUENCE) {
    None => Kind::Sha1,
    Some((_, content)) => {
      let parts = der::elements(content).ok_or(Malformed)?;
      let oid = parts.first().ok_or(Malformed)?.1;
      match oid.strip_prefix(HMAC) {
        Some([7]) => Kind::Sha1,
        Some([8]) => Kind::Sha224,
        Some([9]) => Kind::Sha256,
        Some([10]) => Kind::Sha384,
        Some([11]) => Kind::Sha512,
        _ => return Err(Unsupported("this key derivation is not supported")),
      }
    },
  };
  let rounds = numbers.first().and_then(|rounds| u32::try_from(*rounds).ok());
  let rounds = rounds.filter(|rounds| *rounds <= MOST_ROUNDS).and_then(NonZeroU32::new);
  pbkdf2(kind, passphrase, salt, rounds.ok_or(Malformed)?, length).ok_or(Malformed)
}

fn run(encrypt: bool, cipher: &Listed, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, Locked> {
  if !cipher.takes_iv(iv.len()) {
    return Err(Malformed.into());
  }
  let mut running = Running::new(cipher, encrypt, key, iv).map_err(|_| Malformed)?;
  let mut out = running.update(data).map_err(|_| Malformed)?;
  out.extend(running.finish().map_err(|_| Locked::Wrong)?.0);
  Ok(out)
}

/// The PKCS #8 in an encrypted one.
pub(crate) fn open(bytes: &[u8], passphrase: &[u8]) -> Result<Vec<u8>, Locked> {
  let pair = |content: &[u8]| -> Answer<(Vec<u8>, Vec<u8>)> {
    let (tag, oid, rest) = der::read(content).ok_or(Malformed)?;
    if tag == der::OID {
      Ok((oid.to_vec(), rest.to_vec()))
    } else {
      Err(Malformed)
    }
  };
  let content = der::expect(bytes, der::SEQUENCE).ok_or(Malformed)?.0;
  let parts = der::elements(content).ok_or(Malformed)?;
  let [(der::SEQUENCE, how), (der::OCTET_STRING, sent)] = parts[..] else {
    return Err(Malformed.into());
  };
  let (scheme, how) = pair(how)?;
  if scheme != PBES2 {
    return Err(Unsupported("this encryption of a private key is not supported").into());
  }
  let how = der::expect(&how, der::SEQUENCE).ok_or(Malformed)?.0;
  let parts = der::elements(how).ok_or(Malformed)?;
  let [(der::SEQUENCE, derivation), (der::SEQUENCE, cipher)] = parts[..] else {
    return Err(Malformed.into());
  };
  let ((derivation, by), (cipher, iv)) = (pair(derivation)?, pair(cipher)?);
  let cipher = named(&cipher).ok_or(Unsupported("this cipher is not supported for private keys"))?;
  let iv = der::expect(&iv, der::OCTET_STRING).map_or(&[][..], |(iv, _)| iv);
  let key = derive(&derivation, &by, passphrase, cipher.key)?;
  run(false, cipher, &key, iv, sent)
}

/// PKCS #8 in an envelope, which only the passphrase opens.
pub(crate) fn seal(inner: &[u8], cipher: &Listed, passphrase: &[u8]) -> Result<Vec<u8>, Locked> {
  let last = last_of(cipher).ok_or(Unsupported("this cipher is not supported for private keys"))?;
  let (salt, iv) = (random::bytes(16), random::bytes(cipher.iv()));
  let rounds = NonZeroU32::new(ROUNDS).ok_or(Malformed)?;
  let key = pbkdf2(Kind::Sha256, passphrase, &salt, rounds, cipher.key).ok_or(Malformed)?;
  let sent = run(true, cipher, &key, &iv, inner)?;
  let oid = |start: &[u8], last: &[u8]| der::tlv(der::OID, &[start, last].concat());
  let null = der::tlv(der::NULL, &[]);
  let by = der::sequence(&[
    &der::tlv(der::OCTET_STRING, &salt),
    &der::unsigned(&ROUNDS.to_be_bytes()),
    &der::sequence(&[&oid(HMAC, &[9]), &null]),
  ]);
  let how = der::sequence(&[
    &der::sequence(&[&oid(PBKDF2, &[]), &by]),
    &der::sequence(&[&oid(AES, &[last]), &der::tlv(der::OCTET_STRING, &iv)]),
  ]);
  Ok(der::sequence(&[
    &der::sequence(&[&oid(PBES2, &[]), &how]),
    &der::tlv(der::OCTET_STRING, &sent),
  ]))
}

/// The key that OpenSSL made of a passphrase and the start of the IV.
fn stretch(passphrase: &[u8], iv: &[u8], length: usize) -> Answer<Vec<u8>> {
  let salt = iv.get(..8).ok_or(Malformed)?;
  let mut key: Vec<u8> = Vec::with_capacity(length + 16);
  while key.len() < length {
    let mut digest = Digest::new(Kind::Md5, None).map_err(|_| Malformed)?;
    digest.update(&key[key.len().saturating_sub(16)..]);
    digest.update(passphrase);
    digest.update(salt);
    let mut block = [0; 16];
    digest.finish(&mut block);
    key.extend(block);
  }
  key.truncate(length);
  Ok(key)
}

/// The body of PEM whose header says `how`: the cipher, a comma, and the IV.
pub(crate) fn open_pem(how: &str, body: &[u8], passphrase: &[u8]) -> Result<Vec<u8>, Locked> {
  let (name, iv) = how.split_once(',').ok_or(Malformed)?;
  let cipher = Listed::named(name.trim()).filter(|cipher| cipher.iv() == 16 && can_seal(cipher));
  let cipher = cipher.ok_or(Unsupported("this cipher is not supported for private keys"))?;
  let iv = crate::encoding::bytes_from_hex(iv.trim().as_bytes()).map_err(|_| Malformed)?;
  run(false, cipher, &stretch(passphrase, &iv, cipher.key)?, &iv, body)
}

/// And back: what the header is to say, and the body.
pub(crate) fn seal_pem(inner: &[u8], cipher: &Listed, passphrase: &[u8]) -> Result<(String, Vec<u8>), Locked> {
  if cipher.iv() != 16 || !can_seal(cipher) {
    return Err(Unsupported("this cipher is not supported for private keys").into());
  }
  let iv = random::bytes(16);
  let body = run(true, cipher, &stretch(passphrase, &iv, cipher.key)?, &iv, inner)?;
  let iv = crate::encoding::bytes_to_hex_string(&iv).to_uppercase();
  Ok((format!("{},{iv}", cipher.name.to_uppercase()), body))
}
