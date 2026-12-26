//! The attributes of `ferrijs`, which re-exports them: see `ferrijs::class`,
//! `ferrijs::methods` and `ferrijs::mixin` there.
//!
//! What they write names nothing but `::ferrijs`, so a host depends on that crate
//! alone.

mod binding;
mod class;
mod methods;
mod names;

use proc_macro::TokenStream;

/// Make a struct or an enum a class that a script can be given.
///
/// ```ignore
/// #[ferrijs::class]
/// pub struct PageJs<'js> {
///   page: Arc<Page>,
///   on_close: Option<Function<'js>>,
/// }
/// ```
///
/// Its name in a script is that of the type without a `Js` at the end, or
/// `rename = "..."`. `frozen` makes it one that is never borrowed mutably.
///
/// A field holds values of a script only if `'js` is in its type. Those are traced
/// for the collector. Every other field must be `'static`, and nothing has to be
/// said about it.
#[proc_macro_attribute]
pub fn class(options: TokenStream, item: TokenStream) -> TokenStream {
  answer(class::expand(options.into(), item.into()))
}

/// Give a class its methods, from one `impl` block.
///
/// ```ignore
/// #[ferrijs::methods]
/// impl<'js> PageJs<'js> {
///   #[js(constructor)]
///   pub fn new(url: String) -> Self { ... }
///
///   #[js(get)]
///   pub fn title(&self) -> String { ... }
///
///   /// `page.waitFor(ms)`, which answers with a promise.
///   pub async fn wait_for(&self, ms: u32) { ... }
/// }
/// ```
///
/// Names become `camelCase`, unless `rename_all` says otherwise or a method has
/// `#[js(rename = "...")]`. The others for a method are `get`, `set`, `static`,
/// `constructor`, `prop`, and `skip` for one that no script sees.
///
/// An argument that does not fit is a `TypeError` that names it, as the parameter is named
/// in `camelCase`: `value: expected string, got number`. `#[js(name = "...")]` on a
/// parameter gives it another name. What is left out is `undefined`, as it is to a function
/// of a script. An `async` method answers with a promise that is rejected with that.
///
/// A `Vec<u8>` does not compile, going in or out: a script has bytes as a `Uint8Array`,
/// which `ferrijs::js::Bytes` is.
///
/// `with(LocatorQueries, Closing)` adds the methods of every
/// [`mixin`](macro@mixin) named.
#[proc_macro_attribute]
pub fn methods(options: TokenStream, item: TokenStream) -> TokenStream {
  answer(methods::expand(options.into(), item.into()))
}

/// Methods that several classes have, written once.
///
/// ```ignore
/// #[ferrijs::mixin]
/// impl Closing {
///   pub async fn close(&self) -> Result<()> { self.inner.close().await }
/// }
///
/// #[ferrijs::methods(with(Closing))]
/// impl PageJs { ... }
/// ```
///
/// There is no type `Closing`: each class gets the methods as if they were written
/// in its own block, so they may use what all of those classes have. Another module
/// of the crate reaches it by its path.
#[proc_macro_attribute]
pub fn mixin(options: TokenStream, item: TokenStream) -> TokenStream {
  answer(methods::mixin(options.into(), item.into()))
}

fn answer(made: syn::Result<proc_macro2::TokenStream>) -> TokenStream {
  made.unwrap_or_else(|error| error.to_compile_error()).into()
}
