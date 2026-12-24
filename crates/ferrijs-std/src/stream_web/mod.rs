// The Streams Standard asserts what must hold at a step; so does this, with the same words.
#![allow(clippy::expect_used)]

use crate::utils::{
  module::export_default,
  primordials::{BasePrimordials, Primordial},
};
use queuing_strategy::{ByteLengthQueuingStrategy, CountQueuingStrategy};
use readable::{
  ReadableByteStreamController, ReadableStreamBYOBReader, ReadableStreamBYOBRequest, ReadableStreamDefaultController,
  ReadableStreamDefaultReader,
};
use rquickjs::{
  Class, Ctx, Object, Result,
  module::{Declarations, Exports, ModuleDef},
};
pub(crate) use writable::{WritableStream, WritableStreamDefaultController, WritableStreamDefaultWriter};

use crate::stream_web::{
  readable::{ArrayConstructorPrimordials, IteratorPrimordials},
  transform::{TransformStream, TransformStreamDefaultController},
  utils::promise::PromisePrimordials,
  writable::WritableStreamDefaultControllerPrimordials,
};

mod queuing_strategy;
pub mod readable;
mod readable_writable_pair;
mod transform;
pub mod utils;
mod writable;

// Public API for creating streams from Rust
pub use readable::stream::ReadableStream;
pub(crate) use readable::stream::ReadableStreamState;
pub use readable::stream::lock_readable_stream;
pub use readable::stream::tee_readable_stream;
pub use readable::stream::try_sync_drain_closed_stream;
pub use readable::{CancelAlgorithm, PullAlgorithm, ReadableStreamControllerClass, StartAlgorithm};
pub use readable::{NativePull, NativePullFn, NativePullResult};
pub use readable::{
  ReadableByteStreamControllerClass, ReadableStreamDefaultControllerClass,
  readable_byte_stream_controller_close_stream, readable_byte_stream_controller_enqueue_bytes,
  readable_byte_stream_controller_enqueue_bytes_borrowed, readable_stream_default_controller_close_stream,
  readable_stream_default_controller_enqueue_value, readable_stream_default_controller_error_stream,
};
pub(crate) use writable::WritableStreamState;

/// Creates a transform stream using the built-in Web Streams implementation.
///
/// This does not consult the global `TransformStream` binding.
pub fn create_transform_stream<'js>(ctx: &Ctx<'js>, transformer: Object<'js>) -> Result<Object<'js>> {
  init_primordials(ctx)?;
  Ok(TransformStream::from_transformer(ctx.clone(), transformer)?.into_inner())
}

/// Reserve the slot of every primordial [`init_primordials`]
/// makes, for a realm that installs the streams lazily. See
/// `crate::utils::primordials::Reserved`.
///
/// `PromisePrimordials` is made now rather than reserved. It holds a
/// resolved promise for the realm's life, and `QuickJS` keeps an object
/// shape cached only while some object has it: without a long-lived
/// promise, every async run builds the Promise shape afresh and frees it
/// at the end, about 200 instructions a run.
pub(crate) fn reserve_primordials(ctx: &Ctx<'_>) -> Result<()> {
  PromisePrimordials::init(ctx)?;
  ArrayConstructorPrimordials::reserve(ctx);
  WritableStreamDefaultControllerPrimordials::reserve(ctx);
  IteratorPrimordials::reserve(ctx);
  Ok(())
}

fn init_primordials(ctx: &Ctx<'_>) -> Result<()> {
  BasePrimordials::init(ctx)?;
  PromisePrimordials::init(ctx)?;
  ArrayConstructorPrimordials::init(ctx)?;
  WritableStreamDefaultControllerPrimordials::init(ctx)?;
  IteratorPrimordials::init(ctx)?;
  Ok(())
}

/// Defines web streams, which are exposed through the "stream/web" Node import, but also at the global scope
/// Web streams consist of Readable, Writable, and Transform streams. Transform is currently unimplemented.
///
/// <https://developer.mozilla.org/en-US/docs/Web/API/Streams_API>
///
/// # `ReadableStream`
/// `ReadableStream` knows how to 'pull' objects or bytes from an underlying source, generally a user-defined function or an async iterator.
/// A source enqueues data to the stream via a controller, either `ReadableStreamDefaultController` or a `ReadableByteStreamController` optionally for byte data.
/// The controller is created at stream initialisation and cannot change.
///
/// Data is read from the stream using a reader, which is obtained using `stream.getReader()`. A reader 'locks' the stream for reading, preventing
/// other readers from being created. When a reader is released with `reader.releaseLock()`, the stream goes back to having no reader and a new one can be created.
/// In the case of `ReadableByteStreamController`, a special reader `ReadableStreamBYOBReader` may be used, which allows users to provide their own
/// buffer to fill bytes into when reading. Otherwise, `ReadableStreamDefaultReader` is used by default, and this may also be used with byte streams.
///
/// A `ReadableStream` can be 'tee'd', which splits it into two readable streams which both read the same underlying data, potentially at different
/// paces. This is an area of substantial complexity for the implementation, particularly in the case of byte streams as the alternative reader types
/// must be handled correctly.
///
/// # `WritableStream`
/// `WritableStream` knows how to 'push' objects into an underlying sink, generally a user-defined function. It has no special casing for bytes, and so
/// only has one type of controller, `WritableStreamDefaultController`, and only one type of writer `WritableStreamDefaultWriter`. The controller is only needed for
/// error handling because writes are signalled via a function call to a user-defined 'write' method which receives the chunk directly.
///
/// Data is written to the stream using a `WritableStreamDefaultWriter`, which is obtained using `stream.getWriter()`. A writer 'locks' the stream for writing,
/// preventing other writers from being created. When a writer is released with `writer.releaseLock()`, the stream goes back to having no writer and a new one can be created.
pub struct StreamWebModule;

// https://nodejs.org/api/webstreams.html
impl ModuleDef for StreamWebModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    declare.declare(stringify!(ReadableStream))?;
    declare.declare(stringify!(ReadableStreamDefaultReader))?;
    declare.declare(stringify!(ReadableStreamBYOBReader))?;
    declare.declare(stringify!(ReadableStreamDefaultController))?;
    declare.declare(stringify!(ReadableByteStreamController))?;
    declare.declare(stringify!(ReadableStreamBYOBRequest))?;

    declare.declare(stringify!(WritableStream))?;
    declare.declare(stringify!(WritableStreamDefaultWriter))?;
    declare.declare(stringify!(WritableStreamDefaultController))?;

    declare.declare(stringify!(TransformStream))?;
    declare.declare(stringify!(TransformStreamDefaultController))?;

    declare.declare(stringify!(ByteLengthQueuingStrategy))?;
    declare.declare(stringify!(CountQueuingStrategy))?;

    declare.declare("default")?;
    Ok(())
  }

  #[inline]
  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export_default(ctx, exports, |default| {
      Class::<ReadableStream<'_>>::define(default)?;
      Class::<ReadableStreamDefaultReader<'_>>::define(default)?;
      Class::<ReadableStreamBYOBReader<'_>>::define(default)?;
      Class::<ReadableStreamDefaultController<'_>>::define(default)?;
      Class::<ReadableByteStreamController<'_>>::define(default)?;
      Class::<ReadableStreamBYOBRequest<'_>>::define(default)?;

      Class::<WritableStream<'_>>::define(default)?;
      Class::<WritableStreamDefaultWriter<'_>>::define(default)?;
      Class::<WritableStreamDefaultController<'_>>::define(default)?;

      Class::<ByteLengthQueuingStrategy<'_>>::define(default)?;
      Class::<CountQueuingStrategy<'_>>::define(default)?;

      Class::<TransformStream<'_>>::define(default)?;
      Class::<TransformStreamDefaultController<'_>>::define(default)?;

      Ok(())
    })?;

    Ok(())
  }
}

pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  let globals = &ctx.globals();

  init_primordials(ctx)?;

  // https://min-common-api.proposal.wintertc.org/#api-index
  Class::<ByteLengthQueuingStrategy<'_>>::define(globals)?;
  Class::<CountQueuingStrategy<'_>>::define(globals)?;

  Class::<ReadableByteStreamController<'_>>::define(globals)?;
  Class::<ReadableStream<'_>>::define(globals)?;
  Class::<ReadableStreamBYOBReader<'_>>::define(globals)?;
  Class::<ReadableStreamBYOBRequest<'_>>::define(globals)?;
  Class::<ReadableStreamDefaultController<'_>>::define(globals)?;
  Class::<ReadableStreamDefaultReader<'_>>::define(globals)?;

  Class::<WritableStream<'_>>::define(globals)?;
  Class::<WritableStreamDefaultController<'_>>::define(globals)?;

  // This is exposed globally by Node even though its not in the min-common-api
  Class::<WritableStreamDefaultWriter<'_>>::define(globals)?;

  Class::<TransformStream<'_>>::define(globals)?;
  Class::<TransformStreamDefaultController<'_>>::define(globals)?;

  Ok(())
}
