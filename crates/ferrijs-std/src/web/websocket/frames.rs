//! What goes over the connection of a `WebSocket`, after RFC 6455: the client's side.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// The most that one message can have. The other side says how long one is, and is not
/// to say how much memory a realm uses.
pub const MOST: usize = 128 << 20;

const TEXT: u8 = 1;
const BINARY: u8 = 2;
const CLOSE: u8 = 8;
const PING: u8 = 9;
const PONG: u8 = 10;

/// Why a connection ends that the other side did not close: the code to tell it, and
/// what was wrong.
pub type Broken = (u16, &'static str);

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
  Text(String),
  Binary(Vec<u8>),
  Ping(Vec<u8>),
  Pong,
  /// Without a code when it came without.
  Close(Option<(u16, String)>),
}

/// The bytes that came, until they are whole messages.
#[derive(Default)]
pub struct Incoming {
  pub bytes: Vec<u8>,
  /// How many of them were understood already.
  read: usize,
  /// What a message is of whose end has not come, and its parts.
  begun: Option<(u8, Vec<u8>)>,
}

struct Frame {
  is_last: bool,
  kind: u8,
  start: usize,
  end: usize,
}

impl Incoming {
  fn frame(&self) -> Result<Option<Frame>, Broken> {
    let bytes = &self.bytes[self.read..];
    let [first, second, ..] = bytes else {
      return Ok(None);
    };
    if first & 0x70 != 0 {
      return Err((1002, "an extension that was not agreed on"));
    }
    if second & 0x80 != 0 {
      return Err((1002, "a masked frame from a server"));
    }
    let (kind, is_last) = (first & 0x0F, first & 0x80 != 0);
    let short = second & 0x7F;
    let (length, header) = match short {
      126 => match bytes.get(2..4) {
        Some(length) => (u64::from(u16::from_be_bytes([length[0], length[1]])), 4),
        None => return Ok(None),
      },
      127 => match bytes.get(2..10).and_then(|length| length.try_into().ok()) {
        Some(length) => (u64::from_be_bytes(length), 10),
        None => return Ok(None),
      },
      short => (u64::from(short), 2),
    };
    if kind >= CLOSE && (!is_last || short > 125) {
      return Err((1002, "a control frame that is too long or in parts"));
    }
    let so_far = self.begun.as_ref().map_or(0, |(_, parts)| parts.len());
    let length = usize::try_from(length)
      .ok()
      .filter(|length| length.saturating_add(so_far) <= MOST);
    let Some(length) = length else {
      return Err((1009, "a message that is too long"));
    };
    if bytes.len() < header + length {
      return Ok(None);
    }
    let start = self.read + header;
    Ok(Some(Frame {
      is_last,
      kind,
      start,
      end: start + length,
    }))
  }

  /// The next message, or `None` when more has to come.
  pub fn next(&mut self) -> Result<Option<Message>, Broken> {
    while let Some(frame) = self.frame()? {
      self.read = frame.end;
      let payload = &self.bytes[frame.start..frame.end];
      match frame.kind {
        PING => return Ok(Some(Message::Ping(payload.to_vec()))),
        PONG => return Ok(Some(Message::Pong)),
        CLOSE => return closing(payload).map(|why| Some(Message::Close(why))),
        TEXT | BINARY if self.begun.is_some() => return Err((1002, "a message within another")),
        TEXT | BINARY if frame.is_last => return whole(frame.kind, payload.to_vec()).map(Some),
        TEXT | BINARY => self.begun = Some((frame.kind, payload.to_vec())),
        0 => {
          let Some((kind, mut parts)) = self.begun.take() else {
            return Err((1002, "the rest of a message that never began"));
          };
          parts.extend_from_slice(payload);
          if frame.is_last {
            return whole(kind, parts).map(Some);
          }
          self.begun = Some((kind, parts));
        },
        _ => return Err((1002, "a frame of no known kind")),
      }
    }
    self.bytes.drain(..self.read);
    self.read = 0;
    Ok(None)
  }
}

fn whole(kind: u8, payload: Vec<u8>) -> Result<Message, Broken> {
  if kind == BINARY {
    return Ok(Message::Binary(payload));
  }
  String::from_utf8(payload)
    .map(Message::Text)
    .map_err(|_| (1007, "text that is not UTF-8"))
}

fn closing(payload: &[u8]) -> Result<Option<(u16, String)>, Broken> {
  match payload {
    [] => Ok(None),
    [high, low, reason @ ..] => {
      let code = u16::from_be_bytes([*high, *low]);
      if !matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999) {
        return Err((1002, "a code that nobody may send"));
      }
      let reason = std::str::from_utf8(reason).map_err(|_| (1007, "a reason that is not UTF-8"))?;
      Ok(Some((code, reason.to_owned())))
    },
    [_] => Err((1002, "half a code")),
  }
}

/// A frame of the client's, whose payload is masked: a proxy that does not know the
/// protocol must not take it for a request.
fn framed(kind: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
  let mut frame = Vec::with_capacity(payload.len() + 14);
  frame.push(0x80 | kind);
  let length = payload.len();
  if let Some(short) = u8::try_from(length).ok().filter(|short| *short < 126) {
    frame.push(0x80 | short);
  } else if let Ok(length) = u16::try_from(length) {
    frame.push(0xFE);
    frame.extend_from_slice(&length.to_be_bytes());
  } else {
    frame.push(0xFF);
    frame.extend_from_slice(&(length as u64).to_be_bytes());
  }
  frame.extend_from_slice(&mask);
  let start = frame.len();
  frame.extend_from_slice(payload);
  let wide = u64::from_ne_bytes([mask, mask].concat().try_into().unwrap_or_default());
  let (eights, rest) = frame[start..].as_chunks_mut::<8>();
  for eight in eights {
    *eight = (u64::from_ne_bytes(*eight) ^ wide).to_ne_bytes();
  }
  for (byte, mask) in rest.iter_mut().zip(mask.into_iter().cycle()) {
    *byte ^= mask;
  }
  frame
}

pub fn text(payload: &str) -> Vec<u8> {
  framed(TEXT, payload.as_bytes(), rand::random())
}

pub fn binary(payload: &[u8]) -> Vec<u8> {
  framed(BINARY, payload, rand::random())
}

pub fn pong(payload: &[u8]) -> Vec<u8> {
  framed(PONG, payload, rand::random())
}

pub fn close(why: Option<(u16, &str)>) -> Vec<u8> {
  let mut payload = Vec::new();
  if let Some((code, reason)) = why {
    payload.extend_from_slice(&code.to_be_bytes());
    payload.extend_from_slice(reason.as_bytes());
  }
  framed(CLOSE, &payload, rand::random())
}

/// What the client asks with, new for each connection.
pub fn key() -> String {
  STANDARD.encode(rand::random::<[u8; 16]>())
}

/// What a server that speaks the protocol answers to that.
pub fn accepted(key: &str) -> String {
  STANDARD.encode(sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes()))
}

/// SHA-1, which the protocol has as a check of understanding and not for safety. The
/// crypto library is optional and a `WebSocket` needs no other part of it.
fn sha1(message: &[u8]) -> [u8; 20] {
  let mut padded = message.to_vec();
  padded.push(0x80);
  while padded.len() % 64 != 56 {
    padded.push(0);
  }
  padded.extend_from_slice(&(message.len() as u64 * 8).to_be_bytes());
  let mut state: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
  for block in padded.as_chunks::<64>().0 {
    let mut words = [0u32; 80];
    for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
      *word = u32::from_be_bytes(*bytes);
    }
    for at in 16..80 {
      words[at] = (words[at - 3] ^ words[at - 8] ^ words[at - 14] ^ words[at - 16]).rotate_left(1);
    }
    let mut now = state;
    for (at, word) in words.iter().enumerate() {
      let [a, b, c, d, last] = now;
      let (mixed, constant) = match at / 20 {
        0 => ((b & c) | (!b & d), 0x5A82_7999_u32),
        1 => (b ^ c ^ d, 0x6ED9_EBA1),
        2 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
        _ => (b ^ c ^ d, 0xCA62_C1D6),
      };
      let next = a
        .rotate_left(5)
        .wrapping_add(mixed)
        .wrapping_add(last)
        .wrapping_add(constant)
        .wrapping_add(*word);
      now = [next, a, b.rotate_left(30), c, d];
    }
    for (kept, new) in state.iter_mut().zip(now) {
      *kept = kept.wrapping_add(new);
    }
  }
  let mut digest = [0; 20];
  for (bytes, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
    *bytes = word.to_be_bytes();
  }
  digest
}

#[cfg(test)]
mod tests {
  #![allow(clippy::unwrap_used)]
  use super::*;

  #[test]
  fn the_key_is_answered_as_the_specification_shows() {
    assert_eq!(accepted("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
  }

  #[test]
  fn a_payload_is_masked_whatever_its_length() {
    // The specification's own example.
    let hello = framed(TEXT, b"Hello", [0x37, 0xfa, 0x21, 0x3d]);
    assert_eq!(
      hello,
      [0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58]
    );
    for length in [0, 7, 8, 9, 125, 126, 65_535, 65_536] {
      let payload = vec![7; length];
      let frame = framed(BINARY, &payload, [1, 2, 3, 4]);
      let start = frame.len() - length;
      let clear: Vec<u8> = frame[start..]
        .iter()
        .zip([1u8, 2, 3, 4].iter().cycle())
        .map(|(a, b)| a ^ b)
        .collect();
      assert_eq!(clear, payload);
    }
  }

  fn all(bytes: &[u8], at_once: usize) -> Result<Vec<Message>, Broken> {
    let (mut incoming, mut messages) = (Incoming::default(), Vec::new());
    for part in bytes.chunks(at_once) {
      incoming.bytes.extend_from_slice(part);
      while let Some(message) = incoming.next()? {
        messages.push(message);
      }
    }
    Ok(messages)
  }

  #[test]
  fn messages_come_in_any_parts() {
    // Two frames of one message with a ping between, a short one, one of 200 bytes.
    let mut bytes = vec![
      0x01, 2, b'a', b'b', 0x89, 1, b'p', 0x80, 1, b'c', 0x82, 1, 9, 0x82, 126, 0, 200,
    ];
    bytes.extend_from_slice(&[5; 200]);
    bytes.extend_from_slice(&[0x88, 4, 0x03, 0xE8, b'o', b'k']);
    for at_once in [1, 2, 3, 1000] {
      let expected = vec![
        Message::Ping(vec![b'p']),
        Message::Text("abc".into()),
        Message::Binary(vec![9]),
        Message::Binary(vec![5; 200]),
        Message::Close(Some((1000, "ok".into()))),
      ];
      assert_eq!(all(&bytes, at_once), Ok(expected));
    }
  }

  #[test]
  fn what_breaks_the_protocol_ends_the_connection() {
    let code = |bytes: &[u8]| all(bytes, 1000).unwrap_err().0;
    assert_eq!(code(&[0x81, 0x81, 0, 0, 0, 0, 1]), 1002); // Masked.
    assert_eq!(code(&[0xC1, 0]), 1002); // A bit of an extension.
    assert_eq!(code(&[0x83, 0]), 1002); // No such kind.
    assert_eq!(code(&[0x80, 0]), 1002); // Goes on with nothing.
    assert_eq!(code(&[0x01, 0, 0x81, 0]), 1002); // Begins within another.
    assert_eq!(code(&[0x09, 0]), 1002); // A ping in parts.
    assert_eq!(code(&[0x89, 126, 0, 200]), 1002); // A long ping.
    assert_eq!(code(&[0x88, 1, 3]), 1002); // Half a code.
    assert_eq!(code(&[0x88, 2, 0x03, 0xED]), 1002); // 1005.
    assert_eq!(code(&[0x81, 1, 0xFF]), 1007); // No text.
    assert_eq!(code(&[0x82, 127, 0, 0, 0, 1, 0, 0, 0, 0]), 1009); // 4 GiB, of which nothing came.
  }
}
