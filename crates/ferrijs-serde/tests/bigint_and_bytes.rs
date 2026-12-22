#![allow(clippy::unwrap_used)]

use std::fmt;

use rquickjs::{Context, Ctx, Runtime, Value};
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize, Serializer};

/// Bytes that go through `serialize_bytes` / `deserialize_byte_buf`, as
/// `serde_bytes` makes them; a plain `Vec<u8>` is a sequence.
#[derive(Debug, PartialEq)]
struct Bytes(Vec<u8>);

impl Serialize for Bytes {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bytes(&self.0)
  }
}

impl<'de> Deserialize<'de> for Bytes {
  fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    struct BytesVisitor;
    impl<'de> Visitor<'de> for BytesVisitor {
      type Value = Bytes;
      fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("bytes")
      }
      fn visit_byte_buf<E: de::Error>(self, v: Vec<u8>) -> Result<Bytes, E> {
        Ok(Bytes(v))
      }
      fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Bytes, A::Error> {
        let mut out = Vec::new();
        while let Some(b) = seq.next_element()? {
          out.push(b);
        }
        Ok(Bytes(out))
      }
    }
    deserializer.deserialize_byte_buf(BytesVisitor)
  }
}

fn with_ctx<R>(f: impl FnOnce(Ctx<'_>) -> R) -> R {
  let rt = Runtime::new().unwrap();
  let ctx = Context::full(&rt).unwrap();
  ctx.with(f)
}

/// What `typeof` and `String` make of a serialized value.
fn describe<T: Serialize>(value: T) -> (String, String) {
  with_ctx(|ctx| {
    let value = ferrijs_serde::to_value(ctx.clone(), value).unwrap();
    let describe: rquickjs::Function<'_> = ctx.eval("v => [typeof v, String(v)]").unwrap();
    let pair: Vec<String> = describe.call((value,)).unwrap();
    (pair[0].clone(), pair[1].clone())
  })
}

fn from_js<T: serde::de::DeserializeOwned>(source: &str) -> Result<T, String> {
  with_ctx(|ctx| {
    let value: Value<'_> = ctx.eval(source).unwrap();
    ferrijs_serde::from_value::<T>(value).map_err(|e| e.to_string())
  })
}

#[test]
fn wide_integers_are_numbers_while_safe_and_big_ints_past_that() {
  let safe = ferrijs_serde::MAX_SAFE_INTEGER;
  assert_eq!(describe(safe), ("number".into(), "9007199254740991".into()));
  assert_eq!(describe(-safe), ("number".into(), "-9007199254740991".into()));
  assert_eq!(describe(safe + 1), ("bigint".into(), "9007199254740992".into()));
  assert_eq!(describe(-safe - 1), ("bigint".into(), "-9007199254740992".into()));
  assert_eq!(describe(i64::MIN), ("bigint".into(), i64::MIN.to_string()));
  assert_eq!(describe(u64::MAX), ("bigint".into(), u64::MAX.to_string()));
  assert_eq!(describe(42u64), ("number".into(), "42".into()));
  assert_eq!(describe(42i128), ("number".into(), "42".into()));
  assert_eq!(describe(u128::from(u64::MAX)), ("bigint".into(), u64::MAX.to_string()));
  assert_eq!(describe(i128::MIN), ("bigint".into(), i128::MIN.to_string()));
  assert_eq!(describe(u128::MAX), ("bigint".into(), u128::MAX.to_string()));
}

#[test]
fn every_wide_integer_round_trips_exactly() {
  for v in [0, 1, -1, i64::MAX, i64::MIN, ferrijs_serde::MAX_SAFE_INTEGER + 1] {
    let back: i64 = with_ctx(|ctx| ferrijs_serde::from_value(ferrijs_serde::to_value(ctx, v).unwrap()).unwrap());
    assert_eq!(back, v);
  }
  for v in [0, u64::MAX, u64::MAX - 1] {
    let back: u64 = with_ctx(|ctx| ferrijs_serde::from_value(ferrijs_serde::to_value(ctx, v).unwrap()).unwrap());
    assert_eq!(back, v);
  }
  for v in [0, -7, i128::MAX, i128::MIN, i128::from(i64::MIN) - 1] {
    let back: i128 = with_ctx(|ctx| ferrijs_serde::from_value(ferrijs_serde::to_value(ctx, v).unwrap()).unwrap());
    assert_eq!(back, v);
  }
  for v in [0, u128::MAX, u128::from(u64::MAX) + 1] {
    let back: u128 = with_ctx(|ctx| ferrijs_serde::from_value(ferrijs_serde::to_value(ctx, v).unwrap()).unwrap());
    assert_eq!(back, v);
  }
}

#[test]
fn big_ints_deserialize_into_every_integer_type_with_a_range_check() {
  assert_eq!(from_js::<u8>("255n"), Ok(255));
  assert_eq!(from_js::<i8>("-128n"), Ok(-128));
  assert_eq!(from_js::<i32>("7n"), Ok(7));
  assert_eq!(from_js::<u64>("18446744073709551615n"), Ok(u64::MAX));
  assert_eq!(
    from_js::<i128>("-170141183460469231731687303715884105728n"),
    Ok(i128::MIN)
  );
  assert_eq!(
    from_js::<u128>("340282366920938463463374607431768211455n"),
    Ok(u128::MAX)
  );
  assert_eq!(from_js::<Option<u64>>("({ a: 1n }).a"), Ok(Some(1)));

  assert_eq!(
    from_js::<u8>("256n"),
    Err("BigInt 256n is out of range for u8".to_string())
  );
  assert_eq!(
    from_js::<u64>("-1n"),
    Err("BigInt -1n is out of range for u64".to_string())
  );
  assert_eq!(
    from_js::<i64>("9223372036854775808n"),
    Err("BigInt 9223372036854775808n is out of range for i64".to_string())
  );
  assert_eq!(
    from_js::<u128>("340282366920938463463374607431768211456n"),
    Err("BigInt 340282366920938463463374607431768211456n is out of range for u128".to_string())
  );
}

#[test]
fn numbers_still_deserialize_into_wide_integers() {
  assert_eq!(from_js::<i128>("-5"), Ok(-5));
  assert_eq!(from_js::<u128>("9007199254740991"), Ok(9_007_199_254_740_991));
  assert_eq!(from_js::<u64>("4294967296"), Ok(4_294_967_296));
}

#[test]
fn big_ints_inside_structures_reach_their_fields() {
  #[derive(Debug, Deserialize, Serialize, PartialEq)]
  struct Amounts {
    small: u64,
    large: u64,
    signed: i128,
    list: Vec<u128>,
  }
  let parsed: Amounts = from_js("({ small: 3, large: 18446744073709551615n, signed: -2n, list: [1n, 2] })").unwrap();
  assert_eq!(
    parsed,
    Amounts {
      small: 3,
      large: u64::MAX,
      signed: -2,
      list: vec![1, 2]
    }
  );
  let back: Amounts =
    with_ctx(|ctx| ferrijs_serde::from_value(ferrijs_serde::to_value(ctx, &parsed).unwrap()).unwrap());
  assert_eq!(back, parsed);
}

#[test]
fn bytes_serialize_to_a_uint8_array() {
  let (kind, shown) = with_ctx(|ctx| {
    let value = ferrijs_serde::to_value(ctx.clone(), Bytes(vec![1, 2, 255])).unwrap();
    let describe: rquickjs::Function<'_> = ctx
      .eval("v => [Object.prototype.toString.call(v), Array.from(v).join(',')]")
      .unwrap();
    let pair: Vec<String> = describe.call((value,)).unwrap();
    (pair[0].clone(), pair[1].clone())
  });
  assert_eq!((kind.as_str(), shown.as_str()), ("[object Uint8Array]", "1,2,255"));
}

#[test]
fn byte_views_and_buffers_deserialize_to_bytes() {
  assert_eq!(from_js::<Bytes>("new Uint8Array([1, 2, 3])"), Ok(Bytes(vec![1, 2, 3])));
  assert_eq!(
    from_js::<Bytes>("new Uint8Array([0, 1, 2, 3]).subarray(1, 3)"),
    Ok(Bytes(vec![1, 2]))
  );
  assert_eq!(from_js::<Bytes>("new Uint8Array([9, 8]).buffer"), Ok(Bytes(vec![9, 8])));
  assert_eq!(from_js::<Bytes>("[4, 5]"), Ok(Bytes(vec![4, 5])));
  let round: Bytes =
    with_ctx(|ctx| ferrijs_serde::from_value(ferrijs_serde::to_value(ctx, Bytes(vec![0, 128, 255])).unwrap()).unwrap());
  assert_eq!(round, Bytes(vec![0, 128, 255]));
}
