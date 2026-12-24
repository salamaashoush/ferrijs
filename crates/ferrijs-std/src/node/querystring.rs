//! `node:querystring` (`querystring.js`).

use rquickjs::{Ctx, Function, Object, Result, Value, prelude::Opt};

use super::bundled::{Bundled, bundled_module};
use crate::buffer::Buffer;

static QUERYSTRING: Bundled = Bundled::new("ferrijs:querystring", include_str!("querystring.js"));

/// Percent-decode what is well formed and keep the rest as it stands,
/// which is what `decodeURIComponent` refuses to do.
fn unescape_buffer(text: String, decode_spaces: Opt<Value<'_>>) -> Buffer {
  let mut bytes = text.into_bytes();
  if decode_spaces.0.and_then(|value| value.as_bool()) == Some(true) {
    for byte in &mut bytes {
      if *byte == b'+' {
        *byte = b' ';
      }
    }
  }
  Buffer(percent_encoding::percent_decode(&bytes).collect())
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let factory: Function<'js> = QUERYSTRING.evaluate(ctx)?.get()?;
  factory.call((Function::new(ctx.clone(), unescape_buffer)?.with_name("unescapeBuffer")?,))
}

bundled_module!(
  /// `import querystring from 'node:querystring'`.
  QuerystringModule,
  build,
  [
    "decode",
    "encode",
    "escape",
    "parse",
    "stringify",
    "unescape",
    "unescapeBuffer"
  ]
);
