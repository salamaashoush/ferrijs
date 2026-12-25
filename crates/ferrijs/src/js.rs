//! What a script has, for the Rust that a script calls: values, functions, classes
//! and how to go between them and the types of Rust.
//!
//! A host needs nothing beside this and the attributes [`class`](crate::class),
//! [`methods`](crate::methods) and [`mixin`](crate::mixin). There is no other crate
//! for it to name.
//!
//! ```
//! use ferrijs::js::{Class, Ctx, Function, Object, Opt, Result};
//!
//! /// `new Counter(1).add(2)`
//! #[ferrijs::class]
//! pub struct Counter {
//!   count: i32,
//! }
//!
//! #[ferrijs::methods]
//! impl Counter {
//!   #[js(constructor)]
//!   pub fn new(from: Opt<i32>) -> Self {
//!     Self { count: from.0.unwrap_or(0) }
//!   }
//!
//!   pub fn add(&mut self, more: i32) -> i32 {
//!     self.count += more;
//!     self.count
//!   }
//! }
//!
//! fn install(ctx: &Ctx<'_>) -> Result<()> {
//!   Class::<Counter>::define(&ctx.globals())
//! }
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! let realm = ferrijs::Runtime::builder()
//!   .extension(ferrijs::FnExtension::new("counter", install))
//!   .build()
//!   .await
//!   .expect("a realm");
//! let run = realm.eval_script("return new Counter(1).add(2)", &[], Default::default()).await;
//! assert_eq!(run.result.expect("runs"), 3);
//! # }
//! ```

/// What it can take beside values.
pub use crate::params::{Bytes, CallSite, CallStack, Options, Pattern, RegExp};
pub use crate::source_map::Position;
/// `result.or_throw(&ctx)?` for a failure of the host's own.
pub use crate::value::OrThrow;
pub use ferrijs_std::abort::{CallSignal, Signal};
/// Bytes that a script has as Node's `Buffer`.
pub use ferrijs_std::buffer::Buffer;
pub use ferrijs_std::exceptions::DOMExceptionName;
/// The instance of a class that a value is, if it is one. For most values, which are
/// none, this costs the look at one number.
pub use ferrijs_std::utils::instance::instance;
/// Values.
pub use rquickjs::{
  Array, ArrayBuffer, Atom, BigInt, Ctx, Exception, Function, Null, Object, Promise, String, Symbol, Type, TypedArray,
  Undefined, Value, function::Constructor,
};
/// Failures. A function of a script's that throws leaves [`Error::Exception`], and
/// what it threw with the context.
pub use rquickjs::{CatchResultExt, CaughtError, Error, Result};
/// Classes. [`class`](crate::class) writes what these ask for.
pub use rquickjs::{
  Class, JsLifetime,
  class::{JsClass, Trace, Tracer},
};
/// How a value of Rust becomes one of a script, and the other way round.
pub use rquickjs::{FromIteratorJs, FromJs, IntoAtom, IntoJs, IteratorJs, convert::Coerced};
/// Properties with more to them than a value.
pub use rquickjs::{
  atom::PredefinedAtom as WellKnown,
  object::{Accessor, Filter, Property},
};
/// What a function takes and is called with.
pub use rquickjs::{
  function::{Args, FromParam, Func, IntoArgs, IntoJsFunc, Opt, ParamRequirement, ParamsAccessor, Rest, This},
  prelude::Async,
  promise::{MaybePromise, Promised},
};

/// Run `body` in an engine of its own that has nothing of a realm: no web classes, no
/// timers, no event loop and no policy. For the unit test of a function that takes a
/// [`Ctx`]. What a script is to run in is a [`Runtime`](crate::Runtime).
///
/// ```
/// let sum = ferrijs::js::bare(|ctx| ctx.eval::<i32, _>("1 + 2"));
/// assert_eq!(sum.expect("an engine").expect("runs"), 3);
/// ```
///
/// # Errors
///
/// When there is no memory for one.
pub fn bare<R>(body: impl for<'js> FnOnce(Ctx<'js>) -> R) -> Result<R> {
  let runtime = rquickjs::Runtime::new()?;
  Ok(rquickjs::Context::full(&runtime)?.with(body))
}
