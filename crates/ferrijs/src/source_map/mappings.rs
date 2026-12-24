//! The part of a version 3 source map that translating a position needs.

use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMap {
  version: u32,
  #[serde(default)]
  sources: Vec<Option<String>>,
  source_root: Option<String>,
  #[serde(default)]
  mappings: String,
  #[serde(default, rename = "x_ferrijs_identity")]
  identity: bool,
}

/// Where a run of generated code came from. All positions are 0-based.
struct Segment {
  line: u32,
  column: u32,
  /// `None` for generated code no source accounts for.
  origin: Option<Origin>,
}

#[derive(Clone, Copy)]
struct Origin {
  source: usize,
  line: u32,
  column: u32,
}

pub(super) struct Mappings {
  sources: Vec<String>,
  /// Sorted by generated position.
  segments: Vec<Segment>,
  /// The module runs as its one source was written, or with characters
  /// replaced one for one, so a position is its own origin. The segments of
  /// such a map name lines only and would lose the column.
  identity: bool,
}

impl Mappings {
  /// `None` for anything that is not a well-formed version 3 map.
  pub(super) fn parse(json: &str) -> Option<Self> {
    let raw: RawMap = serde_json::from_str(json).ok()?;
    if raw.version != 3 {
      return None;
    }
    let root = raw.source_root.filter(|root| !root.is_empty());
    let sources: Vec<String> = raw
      .sources
      .into_iter()
      .map(|source| under_root(root.as_deref(), source.unwrap_or_default()))
      .collect();

    if raw.identity && sources.len() == 1 {
      return Some(Self {
        sources,
        segments: Vec::new(),
        identity: true,
      });
    }

    let mut segments = Vec::with_capacity(raw.mappings.len() / 5);
    let (mut source, mut source_line, mut source_column) = (0_i64, 0_i64, 0_i64);
    for (line, group) in raw.mappings.split(';').enumerate() {
      let line = u32::try_from(line).ok()?;
      let mut column = 0_i64;
      for encoded in group.split(',').filter(|encoded| !encoded.is_empty()) {
        let (fields, count) = decode_segment(encoded)?;
        column += fields[0];
        let origin = match count {
          1 => None,
          4 | 5 => {
            source += fields[1];
            source_line += fields[2];
            source_column += fields[3];
            let index = usize::try_from(source).ok().filter(|index| *index < sources.len())?;
            Some(Origin {
              source: index,
              line: u32::try_from(source_line).ok()?,
              column: u32::try_from(source_column).ok()?,
            })
          },
          _ => return None,
        };
        segments.push(Segment {
          line,
          column: u32::try_from(column).ok()?,
          origin,
        });
      }
    }
    segments.sort_by_key(|segment| (segment.line, segment.column));
    Some(Self {
      sources,
      segments,
      identity: false,
    })
  }

  pub(super) fn sources(&self) -> &[String] {
    &self.sources
  }

  /// The source, line, and column the generated position came from: those of the last
  /// segment at or before it.
  pub(super) fn lookup(&self, line: u32, column: u32) -> Option<(&str, u32, u32)> {
    if self.identity {
      return Some((self.sources.first()?, line, column));
    }
    let position = (line, column);
    let after = self
      .segments
      .partition_point(|segment| (segment.line, segment.column) <= position);
    let nearest = self.segments.get(after.checked_sub(1)?)?;
    let first = self
      .segments
      .partition_point(|segment| (segment.line, segment.column) < (nearest.line, nearest.column));
    let origin = self.segments.get(first)?.origin?;
    Some((self.sources.get(origin.source)?, origin.line, origin.column))
  }
}

fn under_root(root: Option<&str>, source: String) -> String {
  match root {
    Some(root) if !["/", "http:", "https:"].iter().any(|prefix| source.starts_with(prefix)) => {
      format!("{}/{source}", root.strip_suffix('/').unwrap_or(root))
    },
    _ => source,
  }
}

/// The base64 VLQ numbers of one segment, and how many of them there are.
fn decode_segment(encoded: &str) -> Option<([i64; 5], usize)> {
  let mut fields = [0; 5];
  let mut count = 0;
  let (mut value, mut shift) = (0_i64, 0_u32);
  for byte in encoded.bytes() {
    let digit = i64::from(match byte {
      b'A'..=b'Z' => byte - b'A',
      b'a'..=b'z' => byte - b'a' + 26,
      b'0'..=b'9' => byte - b'0' + 52,
      b'+' => 62,
      b'/' => 63,
      _ => return None,
    });
    // Nothing a source map holds needs more than 32 bits.
    if shift > 30 {
      return None;
    }
    value |= (digit & 31) << shift;
    shift += 5;
    if digit & 32 == 0 {
      *fields.get_mut(count)? = if value & 1 == 0 { value >> 1 } else { -(value >> 1) };
      count += 1;
      (value, shift) = (0, 0);
    }
  }
  (shift == 0).then_some((fields, count))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn map(mappings: &str, extra: &str) -> Option<Mappings> {
    Mappings::parse(&format!(
      r#"{{"version":3,"sources":["a.ts","/b.ts"],"mappings":"{mappings}"{extra}}}"#
    ))
  }

  #[test]
  fn a_position_belongs_to_the_segment_before_it() {
    // Line 0: column 0 from a.ts 0:0, column 4 from a.ts 0:8. Line 2: column 0 from b.ts 1:0.
    let map = map("AAAA,IAAQ;;ACCR", "").unwrap();
    assert_eq!(map.lookup(0, 0), Some(("a.ts", 0, 0)));
    assert_eq!(map.lookup(0, 3), Some(("a.ts", 0, 0)));
    assert_eq!(map.lookup(0, 99), Some(("a.ts", 0, 8)));
    assert_eq!(map.lookup(1, 5), Some(("a.ts", 0, 8)));
    assert_eq!(map.lookup(2, 1), Some(("/b.ts", 1, 0)));
  }

  #[test]
  fn generated_code_has_no_origin() {
    let map = map("A,CAAA", "").unwrap();
    assert_eq!(map.lookup(0, 0), None);
    assert_eq!(map.lookup(0, 1), Some(("a.ts", 0, 0)));
  }

  #[test]
  fn relative_sources_are_under_the_root() {
    let map = map("AAAA", r#","sourceRoot":"src/""#).unwrap();
    assert_eq!(map.sources(), ["src/a.ts", "/b.ts"]);
  }

  #[test]
  fn broken_maps_are_refused() {
    for mappings in ["AA", "AAAAAA", "AEAA", "A!", "g", "ggggggggggA", "D"] {
      assert!(map(mappings, "").is_none(), "{mappings}");
    }
    assert!(Mappings::parse(r#"{"version":2,"mappings":""}"#).is_none());
    assert!(Mappings::parse("nonsense").is_none());
  }
}
