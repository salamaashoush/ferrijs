//! `node:string_decoder`, after Node 27's: text out of bytes that come in pieces, without
//! cutting a character in two.

use rquickjs::class::Trace;
use rquickjs::function::Constructor;
use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::object::Property;
use rquickjs::{Class, Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use crate::buffer::Buffer;
use crate::buffer::coding::{Coding, decoded};
use crate::node::check;
use crate::utils::chars::Units;
use crate::utils::instance::instance;
use crate::utils::literal::Literal as _;
use crate::utils::module::export_default;
use crate::utils::native::{Call, Native, class, getter, methods};
use crate::utils::raw::{Engine, Own, Ref};

/// Where a decoder keeps its [`Pending`].
const PENDING: &str = "_decoder";

/// Bytes that come in pieces, on their way to text.
pub(crate) struct Pieces {
  pub coding: Coding,
  /// Those at the end that are part of something longer.
  held: Vec<u8>,
}

/// What a `StringDecoder` keeps them in.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
struct Pending {
  #[qjs(skip_trace)]
  pieces: Pieces,
}

/// How many bytes the character has that begins with this one.
fn whole(first: u8) -> usize {
  match first {
    0xC0..=0xDF => 2,
    0xE0..=0xEF => 3,
    0xF0..=0xF7 => 4,
    _ => 1,
  }
}

/// How many bytes at the end have to wait for more, and for how many. The first
/// `carried` have waited already.
fn unfinished(bytes: &[u8], coding: Coding, carried: usize) -> (usize, usize) {
  let length = bytes.len();
  match coding {
    Coding::Utf8 => {
      for back in 1..=length.min(3) {
        let byte = bytes[length - back];
        if byte & 0xC0 != 0x80 {
          let missing = whole(byte).saturating_sub(back);
          return if missing > 0 { (back, missing) } else { (0, 0) };
        }
      }
      (0, 0)
    },
    Coding::Ucs2 => {
      let odd = length % 2;
      // What waited has all that it waited for, and goes, be it only half a character.
      if carried > 0 && length > carried && length == carried + 2 - carried % 2 {
        return (0, 0);
      }
      // With an odd byte after it, half a character waits on only if it did before.
      let is_half =
        length >= 2 + odd && bytes[length - 1 - odd] & 0xFC == 0xD8 && (odd == 0 || length - odd <= carried);
      match (is_half, odd) {
        (false, 0) => (0, 0),
        (true, 0) => (2, 2),
        (is_half, _) => (1 + 2 * usize::from(is_half), 1),
      }
    },
    Coding::Base64 | Coding::Base64Url => match length % 3 {
      0 => (0, 0),
      rest => (rest, 3 - rest),
    },
    _ => (0, 0),
  }
}

impl Pieces {
  pub fn new(coding: Coding) -> Self {
    Self {
      coding,
      held: Vec::new(),
    }
  }

  pub fn write<'c>(&mut self, engine: Engine<'c>, bytes: &[u8]) -> Result<Own<'c>> {
    let joined;
    let carried = self.held.len();
    let bytes = if carried == 0 {
      bytes
    } else {
      joined = [std::mem::take(&mut self.held).as_slice(), bytes].concat();
      &joined
    };
    let (ready, rest) = bytes.split_at(bytes.len() - unfinished(bytes, self.coding, carried).0);
    self.held.extend_from_slice(rest);
    decoded(engine, ready, self.coding)
  }

  /// The last of them, whether or not anything finished it.
  pub fn end<'c>(&mut self, engine: Engine<'c>, bytes: &[u8]) -> Result<Own<'c>> {
    let mut all = std::mem::take(&mut self.held);
    all.extend_from_slice(bytes);
    decoded(engine, &all, self.coding)
  }

  fn unfinished(&self) -> (usize, usize) {
    unfinished(&self.held, self.coding, self.held.len())
  }
}

fn pending<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, Pending>> {
  let this = call.this();
  let kept: Option<Value<'js>> = match this.as_object() {
    Some(this) => Some(this.read(PENDING)?),
    None => None,
  };
  kept
    .as_ref()
    .and_then(instance)
    .ok_or_else(|| check::invalid_this(call.ctx(), "StringDecoder"))
}

fn write<'js>(call: &Call<'_, 'js>, chunk: &Value<'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  if chunk.is_string() {
    return Ok(chunk.clone());
  }
  if let Some(bytes) = Ref::of(chunk).bytes() {
    let text = pending(call)?.borrow_mut().pieces.write(call.engine(), bytes)?;
    return Ok(call.give(text));
  }
  let is_view = chunk.is_object() && !chunk.as_object().is_some_and(rquickjs::Object::is_array_buffer);
  if !is_view || !crate::text::is_buffer_source(chunk) {
    let expected = "an instance of Buffer, TypedArray, or DataView";
    return Err(check::invalid_type(ctx, "buf", expected, chunk));
  }
  let bytes = crate::node::bytes::buffer_source_bytes(ctx, chunk)?;
  let text = pending(call)?.borrow_mut().pieces.write(call.engine(), &bytes)?;
  Ok(call.give(text))
}

const DECODER: Native = |call| {
  let ctx = call.ctx();
  let prototype: Object<'_> = call.held_as(0)?;
  let Some(made) = call.made(&prototype)? else {
    return call.undefined();
  };
  let coding = call.arg_ref(0);
  let coding = if coding.is_true() {
    Coding::of(ctx, coding)?
  } else {
    Coding::Utf8
  };
  made.set("encoding", coding.name())?;
  let pending = Class::instance(
    ctx.clone(),
    Pending {
      pieces: Pieces::new(coding),
    },
  )?;
  made.prop(PENDING, Property::from(pending).writable().configurable())?;
  Ok(made.into_value())
};

const METHODS: &[(&str, i32, Native)] = &[
  ("write", 1, |call| write(&call, &call.arg(0))),
  ("end", 1, |call| {
    let chunk = call.arg(0);
    let text = if chunk.is_undefined() {
      call.answer("")?
    } else {
      write(&call, &chunk)?
    };
    let pending = pending(&call)?;
    if pending.borrow().pieces.held.is_empty() {
      return Ok(text);
    }
    let rest = pending.borrow_mut().pieces.end(call.engine(), &[])?;
    if Ref::of(&text).is_empty_text() {
      return Ok(call.give(rest));
    }
    let (text, rest) = (Units::of(Ref::of(&text))?, Units::of(rest.by_ref())?);
    let all = [text.all(), rest.all()].concat();
    Ok(call.give(call.engine().units(&all)?))
  }),
  ("text", 2, |call| {
    pending(&call)?.borrow_mut().pieces.held.clear();
    let chunk = call.arg_ref(0);
    let slice = crate::utils::literal::literal(call.ctx(), "slice")?;
    let part = chunk.invoke(slice, &[call.arg_ref(1)])?.into_value(call.ctx());
    write(&call, &part)
  }),
];

/// `import { StringDecoder } from 'node:string_decoder'`
pub struct StringDecoderModule;

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let prototype = Object::new(ctx.clone())?;
  methods(&prototype, true, METHODS)?;
  // Not documented, and read all the same.
  getter(&prototype, true, "lastChar", |call| {
    let mut bytes = pending(&call)?.borrow().pieces.held.clone();
    bytes.resize(4, 0);
    Buffer(bytes).into_js(call.ctx())
  })?;
  getter(&prototype, true, "lastNeed", |call| {
    let pending = pending(&call)?;
    let missing = pending.borrow().pieces.unfinished().1;
    call.answer(missing)
  })?;
  getter(&prototype, true, "lastTotal", |call| {
    let pending = pending(&call)?;
    let (there, missing) = pending.borrow().pieces.unfinished();
    call.answer(there + missing)
  })?;
  class(ctx, "StringDecoder", 1, &prototype, &[], DECODER)?
    .into_value()
    .get()
}

#[derive(JsLifetime)]
struct Loaded<'js>(Object<'js>);

fn decoder<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Ok(loaded.0.clone());
  }
  let made = build(ctx)?;
  crate::utils::userdata::keep(ctx, Loaded(made.clone()));
  Ok(made)
}

/// `new StringDecoder(encoding)`
pub(crate) fn make<'js>(ctx: &Ctx<'js>, encoding: &str) -> Result<Value<'js>> {
  let class: Constructor<'js> = decoder(ctx)?.into_value().get()?;
  class.construct((encoding,))
}

impl ModuleDef for StringDecoderModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare("StringDecoder")?;
    declare.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export_default(ctx, exports, |default| default.set("StringDecoder", decoder(ctx)?))
  }
}

#[cfg(test)]
mod tests {
  use crate::test::{ModuleEvaluator, call_test, test_async_with};

  use super::*;

  #[test]
  fn a_character_is_not_cut() {
    let text = "a\u{e9}\u{20ac}\u{1f600}".as_bytes();
    let whole: Vec<usize> = (0..=text.len())
      .map(|end| end - unfinished(&text[..end], Coding::Utf8, 0).0)
      .collect();
    assert_eq!(whole, [0, 1, 1, 3, 3, 3, 6, 6, 6, 6, 10]);
  }

  #[tokio::test]
  async fn test_utf_8() {
    test_async_with(|ctx| {
      Box::pin(async move {
        crate::buffer::init(&ctx).unwrap();
        ModuleEvaluator::eval_rust::<StringDecoderModule>(ctx.clone(), "string_decoder")
          .await
          .unwrap();

        let module = ModuleEvaluator::eval_js(
          ctx.clone(),
          "test",
          r"
                        import { StringDecoder } from 'string_decoder';

                        export async function test() {
                            const decoder = new StringDecoder('utf-8');

                            const cent = Buffer.from([0xC2, 0xA2]);

                            return decoder.write(cent);
                        }
                    ",
        )
        .await
        .unwrap();
        let result = call_test::<String, _>(&ctx, &module, ()).await;
        assert_eq!(result, "¢");
      })
    })
    .await;
  }

  #[tokio::test]
  async fn test_utf8_byte_by_byte() {
    test_async_with(|ctx| {
      Box::pin(async move {
        crate::buffer::init(&ctx).unwrap();
        ModuleEvaluator::eval_rust::<StringDecoderModule>(ctx.clone(), "string_decoder")
          .await
          .unwrap();

        let module = ModuleEvaluator::eval_js(
          ctx.clone(),
          "test",
          r#"
                        import { StringDecoder } from 'string_decoder';

                        export async function test() {
                            const decoder = new StringDecoder('utf8');
                            const data = Buffer.from("☃💩");

                            let res = "";
                            for (let i = 0; i < data.length; i++) {
                                res += decoder.write(data.slice(i, i + 1));
                            }
                            res += decoder.end();

                            return res;
                        }
                    "#,
        )
        .await
        .unwrap();
        let result = call_test::<String, _>(&ctx, &module, ()).await;
        assert_eq!(result, "☃💩");
      })
    })
    .await;
  }

  #[tokio::test]
  async fn test_base64() {
    test_async_with(|ctx| {
      Box::pin(async move {
        crate::buffer::init(&ctx).unwrap();
        ModuleEvaluator::eval_rust::<StringDecoderModule>(ctx.clone(), "string_decoder")
          .await
          .unwrap();

        let module = ModuleEvaluator::eval_js(
          ctx.clone(),
          "test",
          r#"
                        import { StringDecoder } from 'string_decoder';

                        export async function test() {
                            const decoder = new StringDecoder('base64');
                            let res = "";
                            res += decoder.write(Buffer.of(0x61));
                            res += decoder.end();
                            res += decoder.write(Buffer.of());
                            res += decoder.end();
                            return res;
                        }
                    "#,
        )
        .await
        .unwrap();
        let result = call_test::<String, _>(&ctx, &module, ()).await;
        assert_eq!(result, "YQ==");
      })
    })
    .await;
  }

  #[tokio::test]
  async fn test_utf16le() {
    test_async_with(|ctx| {
      Box::pin(async move {
        crate::buffer::init(&ctx).unwrap();
        ModuleEvaluator::eval_rust::<StringDecoderModule>(ctx.clone(), "string_decoder")
          .await
          .unwrap();

        let module = ModuleEvaluator::eval_js(
          ctx.clone(),
          "test",
          r#"
                        import { StringDecoder } from 'string_decoder';

                        export async function test() {
                            const decoder = new StringDecoder('utf16le');
                            let res = "";
                            res += decoder.write(Buffer.of(0x61, 0x00));
                            res += decoder.end();
                            res += decoder.write(Buffer.of());
                            res += decoder.end();
                            return res;
                        }
                    "#,
        )
        .await
        .unwrap();
        let result = call_test::<String, _>(&ctx, &module, ()).await;
        assert_eq!(result, "a");
      })
    })
    .await;
  }

  #[tokio::test]
  async fn test_utf16le_invalid_high_surrogate() {
    test_async_with(|ctx| {
      Box::pin(async move {
        crate::buffer::init(&ctx).unwrap();
        ModuleEvaluator::eval_rust::<StringDecoderModule>(ctx.clone(), "string_decoder")
          .await
          .unwrap();

        let module = ModuleEvaluator::eval_js(
          ctx.clone(),
          "test",
          r#"
                        import { StringDecoder } from 'string_decoder';

                        export async function test() {
                            const decoder = new StringDecoder('utf16le');
                            let res = "";
                            res += decoder.write(Buffer.of(0x3d, 0xd8));
                            res += decoder.write(Buffer.of(0x61, 0x00));
                            res += decoder.end();
                            return escape(res);
                        }
                    "#,
        )
        .await
        .unwrap();
        let result = call_test::<String, _>(&ctx, &module, ()).await;
        assert_eq!(result, "%uD83Da");
      })
    })
    .await;
  }

  #[tokio::test]
  async fn test_utf16le_byte_by_byte() {
    test_async_with(|ctx| {
      Box::pin(async move {
        crate::buffer::init(&ctx).unwrap();
        ModuleEvaluator::eval_rust::<StringDecoderModule>(ctx.clone(), "string_decoder")
          .await
          .unwrap();

        let module = ModuleEvaluator::eval_js(
          ctx.clone(),
          "test",
          r#"
                        import { StringDecoder } from 'string_decoder';

                        export async function test() {
                            const decoder = new StringDecoder('utf16le');

                            let res = "";

                            res += decoder.write(Buffer.of(0x3d, 0xd8, 0x4d));
                            res += decoder.write(Buffer.of(0xdc));
                            res += decoder.end();

                            res += decoder.write(Buffer.of(0x3d, 0xd8));
                            res += decoder.write(Buffer.of(0x4d));
                            res += decoder.write(Buffer.of(0xdc));
                            res += decoder.end();

                            res += decoder.write(Buffer.of(0x3d));
                            res += decoder.write(Buffer.of(0xd8));
                            res += decoder.write(Buffer.of(0x4d));
                            res += decoder.write(Buffer.of(0xdc));
                            res += decoder.end();

                            res += decoder.write(Buffer.of(0x3d));
                            res += decoder.write(Buffer.of(0xd8, 0x4d));
                            res += decoder.write(Buffer.of(0xdc));
                            res += decoder.end();

                            res += decoder.write(Buffer.of(0x3d));
                            res += decoder.write(Buffer.of(0xd8));
                            res += decoder.write(Buffer.of(0x4d, 0xdc));
                            res += decoder.end();

                            res += decoder.write(Buffer.of(0x3d));
                            res += decoder.write(Buffer.of(0xd8, 0x4d, 0Xdc));
                            res += decoder.end();

                            return res;
                        }
                    "#,
        )
        .await
        .unwrap();
        let result = call_test::<String, _>(&ctx, &module, ()).await;
        assert_eq!(result, "👍👍👍👍👍👍");
      })
    })
    .await;
  }
}
