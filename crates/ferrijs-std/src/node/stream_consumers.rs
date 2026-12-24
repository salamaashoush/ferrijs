//! `node:stream/consumers` (`stream_consumers.js`): a whole stream, Node's
//! or the web's, as one value.

use rquickjs::{Ctx, Function, Object, Result};

use super::bundled::{Bundled, bundled_module};

static STREAM_CONSUMERS: Bundled = Bundled::new("ferrijs:stream_consumers", include_str!("stream_consumers.js"));

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let factory: Function<'js> = STREAM_CONSUMERS.evaluate(ctx)?.get()?;
  factory.call((ctx.globals(),))
}

bundled_module!(
  /// `import { text } from 'node:stream/consumers'`.
  StreamConsumersModule,
  build,
  ["arrayBuffer", "blob", "buffer", "bytes", "json", "text"]
);
