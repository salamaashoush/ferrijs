//! What both kinds of attribute need of names.

use proc_macro2::{Ident, TokenStream};
use quote::{format_ident, quote};
use syn::Attribute;

/// The engine under a name of its own in the module of the host: its macros take
/// one word for where they are, and no path.
pub fn engine(kind: &str, of: &Ident) -> (Ident, TokenStream) {
  let name = format_ident!("__ferrijs_{}_{}", kind, of);
  let import = quote! {
    #[doc(hidden)]
    #[allow(unused_imports, non_snake_case)]
    use ::ferrijs::__engine as #name;
  };
  (name, import)
}

/// `#[js(...)]` is what the engine's macros read as `#[qjs(...)]`.
pub fn translate(attrs: &mut [Attribute]) {
  for attr in attrs {
    let path = match &mut attr.meta {
      syn::Meta::Path(path) => path,
      syn::Meta::List(list) => &mut list.path,
      syn::Meta::NameValue(pair) => &mut pair.path,
    };
    if path.is_ident("js") {
      *path = format_ident!("qjs").into();
    }
  }
}

/// Take the option `name` out of the list of an attribute, and answer with its
/// value, which is nothing for a bare word.
pub fn take(options: &mut Vec<syn::Meta>, name: &str) -> Option<syn::Meta> {
  let at = options.iter().position(|option| option.path().is_ident(name))?;
  Some(options.remove(at))
}

pub fn parse(options: TokenStream) -> syn::Result<Vec<syn::Meta>> {
  use syn::parse::Parser as _;
  let list = syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated.parse2(options)?;
  Ok(list.into_iter().collect())
}

pub fn has(options: &[syn::Meta], name: &str) -> bool {
  options.iter().any(|option| option.path().is_ident(name))
}
