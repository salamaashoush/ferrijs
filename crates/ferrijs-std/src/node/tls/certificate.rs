//! What `getPeerCertificate` says of a certificate, and whether one is for a
//! name.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv6Addr};

use aws_lc_rs::digest;
use rquickjs::{Array, Ctx, IntoJs as _, Object, Result, Value};

use crate::buffer::Buffer;
use crate::node::net::parse_ip;
use crate::node::render::text_of;

/// One item of DER: its tag, what it holds, and all of it.
#[derive(Clone, Copy)]
struct Item<'a> {
  tag: u8,
  bytes: &'a [u8],
  whole: &'a [u8],
}

/// The items of `bytes`, as far as they can be read.
fn items(mut bytes: &[u8]) -> impl Iterator<Item = Item<'_>> {
  std::iter::from_fn(move || {
    let (&tag, rest) = bytes.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = if first < 0x80 {
      (usize::from(first), rest)
    } else {
      let count = usize::from(first & 0x7f);
      if count > 4 || rest.len() < count {
        return None;
      }
      let (digits, rest) = rest.split_at(count);
      let length = digits
        .iter()
        .fold(0_usize, |length, digit| length << 8 | usize::from(*digit));
      (length, rest)
    };
    let inside = rest.get(..length)?;
    let whole = &bytes[..bytes.len() - rest.len() + length];
    bytes = &rest[length..];
    Some(Item {
      tag,
      bytes: inside,
      whole,
    })
  })
}

fn first(bytes: &[u8]) -> Option<Item<'_>> {
  items(bytes).next()
}

/// The parts of the signed part of a certificate.
#[derive(Clone, Copy)]
struct Parts<'a> {
  serial: &'a [u8],
  issuer: &'a [u8],
  validity: &'a [u8],
  subject: &'a [u8],
  key: Item<'a>,
  extensions: Option<&'a [u8]>,
}

fn parts(certificate: &[u8]) -> Option<Parts<'_>> {
  let signed = first(first(certificate)?.bytes)?;
  // The version is the one part that may be missing before the rest.
  let mut all = items(signed.bytes).skip_while(|item| item.tag == 0xa0);
  let serial = all.next()?.bytes;
  let _signature = all.next()?;
  let (issuer, validity, subject, key) = (all.next()?.bytes, all.next()?.bytes, all.next()?.bytes, all.next()?);
  let extensions = all.find(|item| item.tag == 0xa3).map(|item| item.bytes);
  Some(Parts {
    serial,
    issuer,
    validity,
    subject,
    key,
    extensions,
  })
}

/// Where the certificates that were shown end, going from issuer to issuer.
pub(super) enum Top {
  /// At the first, which names itself, or somebody who is not there.
  OwnLeaf,
  Leaf,
  /// Further up, likewise.
  OwnIssuer,
  Issuer,
}

pub(super) fn top<C: AsRef<[u8]>>(leaf: &[u8], chain: &[C]) -> Top {
  let Some(mut at) = parts(leaf) else {
    return Top::Leaf;
  };
  let others: Vec<_> = chain.iter().filter_map(|one| parts(one.as_ref())).collect();
  // No more steps than there are, since they may go in a circle.
  for step in 0..=others.len() {
    let is_own = at.issuer == at.subject;
    let next = others.iter().find(|one| one.subject == at.issuer);
    match next {
      Some(next) if !is_own => at = *next,
      _ if step == 0 => return if is_own { Top::OwnLeaf } else { Top::Leaf },
      _ => return if is_own { Top::OwnIssuer } else { Top::Issuer },
    }
  }
  Top::Issuer
}

/// The key of a certificate, as it stands in there.
pub(super) fn key_of(certificate: &[u8]) -> Option<&[u8]> {
  parts(certificate).map(|parts| parts.key.whole)
}

/// What kind of key a certificate has, without the tag and length of that, and
/// the key.
pub(super) fn key_parts(certificate: &[u8]) -> Option<(&[u8], &[u8])> {
  let mut fields = items(parts(certificate)?.key.bytes);
  let (algorithm, key) = (fields.next()?, fields.next()?);
  Some((algorithm.bytes, key.bytes.strip_prefix(&[0])?))
}

fn oid(bytes: &[u8]) -> String {
  let mut shown = String::new();
  let mut value = 0_u64;
  for byte in bytes {
    value = value.wrapping_shl(7) | u64::from(byte & 0x7f);
    if *byte < 0x80 {
      if shown.is_empty() {
        let head = (value / 40).min(2);
        let _ = write!(shown, "{head}.{}", value - head * 40);
      } else {
        let _ = write!(shown, ".{value}");
      }
      value = 0;
    }
  }
  shown
}

fn short_name(oid: &str) -> Option<&'static str> {
  Some(match oid {
    "2.5.4.3" => "CN",
    "2.5.4.5" => "serialNumber",
    "2.5.4.6" => "C",
    "2.5.4.7" => "L",
    "2.5.4.8" => "ST",
    "2.5.4.9" => "street",
    "2.5.4.10" => "O",
    "2.5.4.11" => "OU",
    "1.2.840.113549.1.9.1" => "emailAddress",
    "0.9.2342.19200300.100.1.25" => "DC",
    _ => return None,
  })
}

fn text(item: Item<'_>) -> String {
  if item.tag == 0x1e {
    let units: Vec<u16> = item
      .bytes
      .as_chunks::<2>()
      .0
      .iter()
      .map(|pair| u16::from_be_bytes(*pair))
      .collect();
    return String::from_utf16_lossy(&units);
  }
  String::from_utf8_lossy(item.bytes).into_owned()
}

/// A name's parts by their short names, those that come again in a list.
fn name<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Object<'js>> {
  let shown = Object::new_proto(ctx.clone(), None)?;
  for pair in items(bytes).flat_map(|set| items(set.bytes)) {
    let mut fields = items(pair.bytes);
    let (Some(kind), Some(value)) = (fields.next(), fields.next()) else {
      continue;
    };
    let kind = oid(kind.bytes);
    let key = short_name(&kind).unwrap_or(&kind);
    let known: Value<'js> = shown.get(key)?;
    if known.is_undefined() {
      shown.set(key, text(value))?;
    } else if let Some(list) = known.as_array() {
      list.set(list.len(), text(value))?;
    } else {
      let list = Array::new(ctx.clone())?;
      list.set(0, known)?;
      list.set(1, text(value))?;
      shown.set(key, list)?;
    }
  }
  Ok(shown)
}

/// `Jan  2 03:04:05 2026 GMT`
fn time(item: Item<'_>) -> Option<String> {
  const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
  ];
  let text = std::str::from_utf8(item.bytes).ok()?.strip_suffix('Z')?;
  if !text.bytes().all(|byte| byte.is_ascii_digit()) {
    return None;
  }
  let (year, rest) = if item.tag == 0x17 {
    let (year, rest) = text.split_at_checked(2)?;
    let year: u32 = year.parse().ok()?;
    (if year < 50 { 2000 + year } else { 1900 + year }, rest)
  } else {
    let (year, rest) = text.split_at_checked(4)?;
    (year.parse().ok()?, rest)
  };
  let part = |at: usize| rest.get(at..at + 2);
  let month = MONTHS.get(part(0)?.parse::<usize>().ok()?.checked_sub(1)?)?;
  let day: u32 = part(2)?.parse().ok()?;
  Some(format!(
    "{month} {day:>2} {}:{}:{} {year} GMT",
    part(4)?,
    part(6)?,
    part(8)?
  ))
}

/// The other names of a certificate, as OpenSSL writes them.
fn other_names(bytes: &[u8]) -> String {
  let mut shown = Vec::new();
  for item in first(bytes).into_iter().flat_map(|list| items(list.bytes)) {
    let kind = match item.tag {
      0x82 => "DNS",
      0x81 => "email",
      0x86 => "URI",
      0x87 => {
        shown.push(match item.bytes.len() {
          4 => format!(
            "IP Address:{}.{}.{}.{}",
            item.bytes[0], item.bytes[1], item.bytes[2], item.bytes[3]
          ),
          16 => {
            let groups: Vec<String> = item
              .bytes
              .as_chunks::<2>()
              .0
              .iter()
              .map(|pair| format!("{:X}", u16::from_be_bytes(*pair)))
              .collect();
            format!("IP Address:{}", groups.join(":"))
          },
          _ => "IP Address:<invalid>".to_owned(),
        });
        continue;
      },
      _ => continue,
    };
    let text: String = item.bytes.iter().map(|byte| char::from(*byte)).collect();
    // One with a separator in it could pass for two.
    if text.contains(|c: char| matches!(c, ',' | '"' | '\'' | '\\') || c.is_control()) {
      shown.push(format!("{kind}:{}", serde_json::Value::from(text)));
    } else {
      shown.push(format!("{kind}:{text}"));
    }
  }
  shown.join(", ")
}

fn hex(bytes: &[u8]) -> String {
  let mut shown = String::with_capacity(bytes.len() * 2);
  for byte in bytes {
    let _ = write!(shown, "{byte:02X}");
  }
  shown
}

fn fingerprint(algorithm: &'static digest::Algorithm, certificate: &[u8]) -> String {
  let digest = digest::digest(algorithm, certificate);
  let pairs: Vec<String> = digest.as_ref().iter().map(|byte| format!("{byte:02X}")).collect();
  pairs.join(":")
}

/// What is in the key: that of RSA by its numbers, that of a curve by its name.
fn key<'js>(ctx: &Ctx<'js>, shown: &Object<'js>, key: Item<'_>) -> Result<()> {
  let mut fields = items(key.bytes);
  let (Some(algorithm), Some(bits)) = (fields.next(), fields.next()) else {
    return Ok(());
  };
  let mut algorithm = items(algorithm.bytes);
  let kind = algorithm.next().map_or_else(String::new, |kind| oid(kind.bytes));
  // A bit string says first how many bits of its last byte are not its own.
  let content = bits.bytes.get(1..).unwrap_or_default();
  match kind.as_str() {
    "1.2.840.113549.1.1.1" => {
      let mut numbers = items(first(content).map_or(&[], |list| list.bytes));
      let (Some(modulus), Some(exponent)) = (numbers.next(), numbers.next()) else {
        return Ok(());
      };
      let modulus = modulus.bytes.strip_prefix(&[0]).unwrap_or(modulus.bytes);
      let exponent = exponent
        .bytes
        .iter()
        .fold(0_u64, |value, byte| value << 8 | u64::from(*byte));
      shown.set("modulus", hex(modulus))?;
      shown.set("bits", modulus.len() * 8)?;
      shown.set("exponent", format!("0x{exponent:x}"))?;
      shown.set("pubkey", Buffer(key.whole.to_vec()).into_js(ctx)?)?;
    },
    "1.2.840.10045.2.1" => {
      let curve = algorithm.next().map_or_else(String::new, |curve| oid(curve.bytes));
      let known = match curve.as_str() {
        "1.2.840.10045.3.1.7" => Some((256, "prime256v1", "P-256")),
        "1.3.132.0.34" => Some((384, "secp384r1", "P-384")),
        "1.3.132.0.35" => Some((521, "secp521r1", "P-521")),
        _ => None,
      };
      if let Some((size, _, _)) = known {
        shown.set("bits", size)?;
      }
      shown.set("pubkey", Buffer(content.to_vec()).into_js(ctx)?)?;
      if let Some((_, name, nist)) = known {
        shown.set("asn1Curve", name)?;
        shown.set("nistCurve", nist)?;
      }
    },
    _ => {},
  }
  Ok(())
}

/// The object Node makes of a certificate.
pub(super) fn describe<'js>(ctx: &Ctx<'js>, certificate: &[u8]) -> Result<Object<'js>> {
  let shown = Object::new(ctx.clone())?;
  let Some(parts) = parts(certificate) else {
    shown.set("raw", Buffer(certificate.to_vec()).into_js(ctx)?)?;
    return Ok(shown);
  };
  shown.set("subject", name(ctx, parts.subject)?)?;
  shown.set("issuer", name(ctx, parts.issuer)?)?;
  let mut other = None;
  let mut uses = None;
  let mut is_authority = false;
  let extensions = parts.extensions.and_then(first).map_or(&[][..], |list| list.bytes);
  for extension in items(extensions) {
    let mut fields = items(extension.bytes);
    let Some(kind) = fields.next() else { continue };
    let Some(value) = fields.last() else { continue };
    match oid(kind.bytes).as_str() {
      "2.5.29.17" => other = Some(other_names(value.bytes)),
      "2.5.29.19" => {
        let says = first(value.bytes).and_then(|list| first(list.bytes));
        is_authority = says.is_some_and(|says| says.tag == 1 && says.bytes == [0xff]);
      },
      "2.5.29.37" => {
        let list = first(value.bytes).map_or(&[][..], |list| list.bytes);
        uses = Some(items(list).map(|item| oid(item.bytes)).collect::<Vec<_>>());
      },
      _ => {},
    }
  }
  if let Some(other) = other {
    shown.set("subjectaltname", other)?;
  }
  shown.set("ca", is_authority)?;
  key(ctx, &shown, parts.key)?;
  let mut dates = items(parts.validity);
  for name in ["valid_from", "valid_to"] {
    shown.set(name, dates.next().and_then(time))?;
  }
  shown.set(
    "fingerprint",
    fingerprint(&digest::SHA1_FOR_LEGACY_USE_ONLY, certificate),
  )?;
  shown.set("fingerprint256", fingerprint(&digest::SHA256, certificate))?;
  shown.set("fingerprint512", fingerprint(&digest::SHA512, certificate))?;
  if let Some(uses) = uses {
    shown.set("ext_key_usage", uses)?;
  }
  let serial = parts.serial.strip_prefix(&[0]).filter(|rest| !rest.is_empty());
  shown.set("serialNumber", hex(serial.unwrap_or(parts.serial)))?;
  shown.set("raw", Buffer(certificate.to_vec()).into_js(ctx)?)?;
  Ok(shown)
}

// ---- names

/// `host` without the dot that says there is nothing above it, in lower case.
fn plain(host: &str) -> String {
  host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

fn matches(host: &str, pattern: &str) -> bool {
  let (host, pattern) = (plain(host), plain(pattern));
  let labels: Vec<&str> = host.split('.').collect();
  let wanted: Vec<&str> = pattern.split('.').collect();
  if labels.len() != wanted.len() || wanted.contains(&"") || !pattern.bytes().all(|byte| byte.is_ascii_graphic()) {
    return false;
  }
  if labels[1..] != wanted[1..] {
    return false;
  }
  let Some((before, after)) = wanted[0].split_once('*').filter(|_| !wanted[0].contains("xn--")) else {
    return labels[0] == wanted[0];
  };
  // One star, and never right above the top.
  !after.contains('*')
    && wanted.len() > 2
    && labels[0].len() >= before.len() + after.len()
    && labels[0].starts_with(before)
    && labels[0].ends_with(after)
}

/// The other names of a certificate, taken apart again. `None` where they are
/// not written as they should be.
fn take_apart(names: &str) -> Option<Vec<String>> {
  let mut found = Vec::new();
  let mut current = String::new();
  let mut rest = names;
  loop {
    let (comma, quote) = (rest.find(','), rest.find('"'));
    match (comma, quote) {
      (comma, Some(quote)) if comma.is_none_or(|comma| quote < comma) => {
        current.push_str(&rest[..quote]);
        let mut read = serde_json::Deserializer::from_str(&rest[quote..]).into_iter::<String>();
        current.push_str(&read.next()?.ok()?);
        rest = &rest[quote + read.byte_offset()..];
      },
      (Some(comma), _) => {
        current.push_str(&rest[..comma]);
        found.push(std::mem::take(&mut current));
        rest = rest.get(comma + 2..).unwrap_or_default();
      },
      (None, _) => {
        current.push_str(rest);
        found.push(current);
        return Some(found);
      },
    }
  }
}

/// Why a certificate is not for `host`; `None` where it is.
fn mismatch<'js>(host: &str, certificate: &Object<'js>) -> Result<Option<String>> {
  let written: Value<'js> = certificate.get("subjectaltname")?;
  let written = if written.is_string() {
    text_of(&written)?
  } else {
    String::new()
  };
  let mut names = Vec::new();
  let mut addresses: Vec<IpAddr> = Vec::new();
  if !written.is_empty() {
    let Some(all) = take_apart(&written) else {
      return Ok(Some("Invalid subject alternative name string".to_owned()));
    };
    for name in all {
      if let Some(name) = name.strip_prefix("DNS:") {
        names.push(name.to_owned());
      } else if let Some(address) = name.strip_prefix("IP Address:") {
        addresses.extend(parse_ip(address));
      }
    }
  }
  let host = host.strip_suffix('.').unwrap_or(host);
  let inside = host.strip_prefix('[').and_then(|host| host.strip_suffix(']'));
  let address = inside
    .and_then(|inside| inside.parse::<Ipv6Addr>().ok().map(IpAddr::V6))
    .or_else(|| parse_ip(host));
  if let Some(address) = address {
    if addresses.contains(&address) {
      return Ok(None);
    }
    let known: Vec<String> = addresses.iter().map(IpAddr::to_string).collect();
    return Ok(Some(format!(
      "IP: {host} is not in the cert's list: {}",
      known.join(", ")
    )));
  }
  if host.contains(|c: char| c.is_control() || " #/:<>?@[\\]^|%".contains(c)) {
    return Ok(Some("Host contains a forbidden host code point".to_owned()));
  }
  let ascii = match url::Host::parse(host) {
    Ok(url::Host::Domain(name)) => name,
    Ok(_) => return Ok(Some("Host is a non-canonical IP address".to_owned())),
    Err(_) => host.to_owned(),
  };
  if !names.is_empty() {
    if names.iter().any(|name| matches(&ascii, name)) {
      return Ok(None);
    }
    return Ok(Some(format!("Host: {host}. is not in the cert's altnames: {written}")));
  }
  // The subject counts only where there are no other names.
  let subject: Value<'js> = certificate.get("subject")?;
  let common: Value<'js> = match subject.as_object() {
    Some(subject) => subject.get("CN")?,
    None => Value::new_undefined(certificate.ctx().clone()),
  };
  let commons: Vec<String> = match common.as_array() {
    Some(list) => list.iter::<String>().collect::<Result<_>>()?,
    None if common.is_string() => vec![text_of(&common)?],
    None => return Ok(Some("Cert does not contain a DNS name".to_owned())),
  };
  if commons.iter().any(|name| matches(&ascii, name)) {
    return Ok(None);
  }
  Ok(Some(format!("Host: {host}. is not cert's CN: {}", commons.join(","))))
}

/// `tls.checkServerIdentity(host, certificate)`: the error, or `undefined`.
pub(super) fn check_identity<'js>(ctx: &Ctx<'js>, host: &str, certificate: &Object<'js>) -> Result<Value<'js>> {
  let Some(reason) = mismatch(host, certificate)? else {
    return Ok(Value::new_undefined(ctx.clone()));
  };
  let message = format!("Hostname/IP does not match certificate's altnames: {reason}");
  let thrown = crate::node::coded(ctx, "Error", "ERR_TLS_CERT_ALTNAME_INVALID", &message);
  let error = crate::utils::native::caught(ctx, thrown)?;
  if let Some(error) = error.as_object() {
    error.set("reason", reason)?;
    error.set("host", host)?;
    error.set("cert", certificate.clone())?;
  }
  Ok(error)
}

#[cfg(test)]
mod tests {
  use super::{matches, take_apart};

  #[test]
  fn a_star_stands_for_part_of_the_first_label() {
    for (host, pattern, is) in [
      ("a.example.com", "*.example.com", true),
      ("a.example.com.", "A.Example.Com", true),
      ("a.b.example.com", "*.example.com", false),
      ("example.com", "*.com", false),
      ("web1.example.com", "web*.example.com", true),
      ("ab.example.com", "a*bb.example.com", false),
      ("a.example.com", "**.example.com", false),
      ("xn--a.example.com", "xn--*.example.com", false),
      ("a.example.com", "a..example.com", false),
    ] {
      assert_eq!(matches(host, pattern), is, "{host} and {pattern}");
    }
  }

  #[test]
  fn a_name_with_a_separator_in_it_is_one_name() {
    let names = take_apart(r#"DNS:"a.test, DNS:b.test", DNS:c.test"#).expect("names");
    assert_eq!(names, ["DNS:a.test, DNS:b.test", "DNS:c.test"]);
    assert!(take_apart(r#"DNS:"a.test"#).is_none());
  }
}
