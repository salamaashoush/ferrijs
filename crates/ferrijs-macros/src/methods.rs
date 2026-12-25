//! `#[ferrijs::methods]` and `#[ferrijs::mixin]`

use proc_macro2::{Ident, TokenStream, TokenTree};
use quote::{ToTokens as _, quote};
use syn::{Error, ImplItem, ItemImpl, Path, Result, Type};

use crate::names;

fn name_of(ty: &Type) -> Result<Ident> {
  if let Type::Path(path) = ty
    && let Some(last) = path.path.segments.last()
  {
    return Ok(last.ident.clone());
  }
  Err(Error::new_spanned(
    ty,
    "the methods of a class go in an `impl` of its type",
  ))
}

/// The mixins in `with(...)`, in order.
fn mixins(options: &mut Vec<syn::Meta>) -> Result<Vec<Path>> {
  let mut all = Vec::new();
  while let Some(option) = names::take(options, "with") {
    let syn::Meta::List(list) = option else {
      return Err(Error::new_spanned(option, "expected `with(Mixin, ...)`"));
    };
    let paths = list.parse_args_with(syn::punctuated::Punctuated::<Path, syn::Token![,]>::parse_terminated)?;
    all.extend(paths);
  }
  Ok(all)
}

pub fn expand(options: TokenStream, item: TokenStream) -> Result<TokenStream> {
  let mut options = names::parse(options)?;
  let mut item: ItemImpl = syn::parse2(item)?;
  let name = name_of(&item.self_ty)?;

  let mut mixins = mixins(&mut options)?;
  if !mixins.is_empty() {
    // Its macro puts what it has in the block and comes back here with the rest.
    let first = mixins.remove(0);
    return Ok(quote!(#first! { [#(#options,)* with(#(#mixins),*)] #item }));
  }

  for item in &mut item.items {
    if let ImplItem::Fn(method) = item {
      names::translate(&mut method.attrs);
      let is_skipped = |attr: &syn::Attribute| attr.to_token_stream().to_string().contains("skip");
      if !method.attrs.iter().any(is_skipped) {
        refuse_arrays_of_bytes(&method.sig)?;
      }
    }
  }
  if !names::has(&options, "rename_all") {
    options.push(syn::parse_quote!(rename_all = "camelCase"));
  }
  let (engine, import) = names::engine("methods", &name);
  let place = engine.to_string();
  options.push(syn::parse_quote!(crate = #place));
  // The caller is a script, which reads no documentation of errors, may leave an
  // answer alone, and is given what the signature says whether it is used or not.
  item.attrs.push(syn::parse_quote! {
    #[allow(
      clippy::missing_errors_doc,
      clippy::missing_panics_doc,
      clippy::must_use_candidate,
      clippy::needless_pass_by_value,
      clippy::new_without_default,
      clippy::unused_async_trait_impl,
      clippy::unused_self,
    )]
  });
  Ok(quote! {
    #import
    #[#engine::methods(#(#options),*)]
    #item
  })
}

/// `Vec<u8>` somewhere in a type.
fn vec_of_bytes(tokens: TokenStream) -> Option<TokenTree> {
  let tokens: Vec<TokenTree> = tokens.into_iter().collect();
  let shown: Vec<String> = tokens.iter().map(ToString::to_string).collect();
  let at = shown.windows(4).position(|four| four == ["Vec", "<", "u8", ">"]);
  at.map(|at| tokens[at].clone()).or_else(|| {
    tokens.into_iter().find_map(|token| match token {
      TokenTree::Group(group) => vec_of_bytes(group.stream()),
      _ => None,
    })
  })
}

/// A script would get a plain array with a number for each byte, and could pass
/// nothing else: no `Uint8Array`, and at some thirty times the memory.
fn refuse_arrays_of_bytes(signature: &syn::Signature) -> Result<()> {
  if let Some(token) = vec_of_bytes(signature.output.to_token_stream()) {
    let message = "a script gets an array of numbers for this: answer with `ferrijs::js::Bytes` for a \
                   `Uint8Array`, or `ferrijs::js::Buffer`";
    return Err(Error::new_spanned(token, message));
  }
  for input in &signature.inputs {
    if let syn::FnArg::Typed(input) = input
      && let Some(token) = vec_of_bytes(input.ty.to_token_stream())
    {
      let message = "a script can only pass an array of numbers for this: take `ferrijs::js::Bytes`";
      return Err(Error::new_spanned(token, message));
    }
  }
  Ok(())
}

fn dollar(tokens: TokenStream) -> Option<TokenTree> {
  tokens.into_iter().find_map(|token| match token {
    TokenTree::Punct(ref punct) if punct.as_char() == '$' => Some(token),
    TokenTree::Group(group) => dollar(group.stream()),
    _ => None,
  })
}

pub fn mixin(options: TokenStream, item: TokenStream) -> Result<TokenStream> {
  if !options.is_empty() {
    return Err(Error::new_spanned(options, "a mixin takes no options"));
  }
  let item: ItemImpl = syn::parse2(item)?;
  let name = name_of(&item.self_ty)?;
  if let Some(token) = dollar(item.to_token_stream()) {
    return Err(Error::new_spanned(token, "a mixin cannot have a `$` in it"));
  }
  let (attrs, items) = (&item.attrs, &item.items);
  let docs = attrs.iter().filter(|attr| attr.path().is_ident("doc"));
  Ok(quote! {
    #(#docs)*
    #[allow(unused_macros)]
    macro_rules! #name {
      ([$($option:tt)*] $(#[$attr:meta])* impl $(<$life:lifetime>)? $class:ident $(<$of:lifetime>)? { $($own:tt)* }) => {
        #[::ferrijs::methods($($option)*)]
        $(#[$attr])*
        impl $(<$life>)? $class $(<$of>)? {
          #(#items)*
          $($own)*
        }
      };
    }
    #[allow(unused_imports)]
    pub(crate) use #name;
  })
}
