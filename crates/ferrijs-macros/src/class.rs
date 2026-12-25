//! `#[ferrijs::class]`

use proc_macro2::{TokenStream, TokenTree};
use quote::{ToTokens as _, format_ident, quote};
use syn::{Data, DeriveInput, Error, Fields, Member, Result, Type};

use crate::names;

pub fn expand(options: TokenStream, item: TokenStream) -> Result<TokenStream> {
  let mut options = names::parse(options)?;
  let mut item: DeriveInput = syn::parse2(item)?;
  names::translate(&mut item.attrs);
  if let Data::Struct(data) = &item.data
    && matches!(data.fields, Fields::Unit)
  {
    let message = format!("a class needs braces: `struct {} {{}}`", item.ident);
    return Err(Error::new_spanned(&item.ident, message));
  }
  let name = item.ident.clone();
  let has_js = lifetime_of(&item)?;

  let (body, plain) = trace(&mut item)?;
  if !names::has(&options, "rename") {
    let shown = name.to_string();
    let shown = shown
      .strip_suffix("Js")
      .filter(|shown| !shown.is_empty())
      .unwrap_or(&shown);
    options.push(syn::parse_quote!(rename = #shown));
  }
  let (engine, import) = names::engine("class", &name);
  let place = engine.to_string();
  options.push(syn::parse_quote!(crate = #place));

  let (this, changed) = if has_js {
    (quote!(#name<'js>), quote!(#name<'to>))
  } else {
    (quote!(#name), quote!(#name))
  };
  Ok(quote! {
    #import
    #[#engine::class(#(#options),*)]
    #item

    impl<'js> ::ferrijs::__engine::class::Trace<'js> for #this {
      fn trace<'a>(&self, tracer: ::ferrijs::__engine::class::Tracer<'a, 'js>) {
        let _ = tracer;
        #body
      }
    }

    const _: () = {
      #[allow(dead_code)]
      const fn holds_nothing_of_a_script<T: 'static>() {}
      #(holds_nothing_of_a_script::<#plain>();)*
    };

    // SAFETY: what has `'js` in it is of the realm that lifetime stands for, and all
    // else is `'static`, as checked above, so to rename the one is to rename all.
    #[allow(unsafe_code)]
    unsafe impl<'js> ::ferrijs::__engine::JsLifetime<'js> for #this {
      type Changed<'to> = #changed;
    }
  })
}

/// Whether the type is generic over `'js`, which is all it may be.
fn lifetime_of(item: &DeriveInput) -> Result<bool> {
  let mut has_js = false;
  for param in &item.generics.params {
    match param {
      syn::GenericParam::Lifetime(lifetime) if lifetime.lifetime.ident == "js" => has_js = true,
      other => {
        let message = "a class of a script can be generic over `'js` and nothing else";
        return Err(Error::new_spanned(other, message));
      },
    }
  }
  Ok(has_js)
}

/// Whether `'js` is anywhere in a type.
fn is_of_script(ty: &Type) -> bool {
  fn any(tokens: TokenStream) -> bool {
    let mut quoted = false;
    tokens.into_iter().any(|token| match token {
      TokenTree::Punct(punct) => {
        quoted = punct.as_char() == '\'';
        false
      },
      TokenTree::Ident(ident) => std::mem::take(&mut quoted) && ident == "js",
      TokenTree::Group(group) => any(group.stream()),
      TokenTree::Literal(_) => false,
    })
  }
  any(ty.to_token_stream())
}

/// `RefCell<...>`, which the engine does not look into by itself.
fn is_cell(ty: &Type) -> bool {
  let Type::Path(path) = ty else { return false };
  path.path.segments.last().is_some_and(|last| last.ident == "RefCell")
}

fn visit(value: &TokenStream, ty: &Type) -> TokenStream {
  if is_cell(ty) {
    // One that is being changed is traced at the next collection.
    return quote! {
      if let Ok(inner) = #value.try_borrow() {
        ::ferrijs::__engine::class::Trace::trace(&*inner, tracer);
      }
    };
  }
  quote!(::ferrijs::__engine::class::Trace::trace(&#value, tracer);)
}

/// How to trace the fields that hold something of a script, and the types of those
/// that do not.
fn trace(item: &mut DeriveInput) -> Result<(TokenStream, Vec<Type>)> {
  let mut plain = Vec::new();
  let body = match &mut item.data {
    Data::Struct(data) => {
      let mut body = TokenStream::new();
      for (at, field) in data.fields.iter_mut().enumerate() {
        clean(&mut field.attrs);
        let member = field.ident.clone().map_or_else(|| Member::from(at), Member::from);
        if is_of_script(&field.ty) {
          body.extend(visit(&quote!(self.#member), &field.ty));
        } else {
          plain.push(field.ty.clone());
        }
      }
      body
    },
    Data::Enum(data) => {
      let mut arms = Vec::new();
      for variant in &mut data.variants {
        let (name, mut names, mut body) = (variant.ident.clone(), Vec::new(), TokenStream::new());
        for (at, field) in variant.fields.iter_mut().enumerate() {
          clean(&mut field.attrs);
          let bound = format_ident!("field{at}");
          let bound = if is_of_script(&field.ty) {
            body.extend(visit(&quote!((*#bound)), &field.ty));
            quote!(#bound)
          } else {
            plain.push(field.ty.clone());
            quote!(_)
          };
          names.push(match &field.ident {
            Some(name) => quote!(#name: #bound),
            None => bound,
          });
        }
        arms.push(match &variant.fields {
          Fields::Named(_) => quote!(Self::#name { #(#names),* } => { #body }),
          Fields::Unnamed(_) => quote!(Self::#name(#(#names),*) => { #body }),
          Fields::Unit => quote!(Self::#name => {}),
        });
      }
      quote!(match self { #(#arms),* })
    },
    Data::Union(data) => return Err(Error::new_spanned(data.union_token, "a union cannot be a class")),
  };
  Ok((body, plain))
}

/// `skip_trace` said what is known by now, so one that is left over does no harm.
fn clean(attrs: &mut Vec<syn::Attribute>) {
  names::translate(attrs);
  attrs.retain(|attr| {
    !(attr.path().is_ident("qjs")
      && attr
        .parse_args::<syn::Path>()
        .is_ok_and(|only| only.is_ident("skip_trace")))
  });
}
