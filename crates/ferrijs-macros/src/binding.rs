//! How a script calls the methods of an `impl` block.
//!
//! The engine's own macro does this as well, but keeps the names of the parameters to
//! itself, and has an `async` method throw where a promise is to be rejected.

use convert_case::{Case, Casing as _};
use proc_macro2::{Ident, TokenStream, TokenTree};
use quote::{ToTokens as _, format_ident, quote};
use syn::ext::IdentExt as _;
use syn::parse::{Parse, ParseStream};
use syn::{Attribute, Error, Expr, FnArg, ImplItem, ImplItemFn, ItemImpl, Pat, ReceiverKind, Result, Type};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Kind {
  #[default]
  Method,
  Constructor,
  Getter,
  Setter,
  /// A plain member, which has what the method answers once.
  Prop,
}

/// What `#[js(...)]` on a method can say.
#[derive(Default)]
struct Said {
  kind: Kind,
  is_static: bool,
  is_skipped: bool,
  configurable: Option<bool>,
  enumerable: Option<bool>,
  writable: Option<bool>,
  rename: Option<Expr>,
}

/// `name` or `name = value`, where the name may be a keyword.
struct Word {
  name: Ident,
  value: Option<Expr>,
}

impl Parse for Word {
  fn parse(input: ParseStream<'_>) -> Result<Self> {
    let name = input.call(Ident::parse_any)?;
    let value = if input.peek(syn::Token![=]) {
      input.parse::<syn::Token![=]>()?;
      Some(input.parse()?)
    } else {
      None
    };
    Ok(Self { name, value })
  }
}

impl Word {
  fn flag(&self) -> Result<bool> {
    match &self.value {
      None => Ok(true),
      Some(Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Bool(flag),
        ..
      })) => Ok(flag.value),
      Some(other) => Err(Error::new_spanned(other, "expected `true` or `false`")),
    }
  }
}

/// Whether no script is to see it.
pub fn is_skipped(method: &ImplItemFn) -> bool {
  Said::of(&mut method.clone()).is_ok_and(|said| said.is_skipped)
}

fn is_ours(attr: &Attribute) -> bool {
  attr.path().is_ident("js") || attr.path().is_ident("qjs")
}

/// Take our attributes off, and answer with the words in them.
fn words(attrs: &mut Vec<Attribute>) -> Result<Vec<Word>> {
  let mut words = Vec::new();
  for attr in attrs.iter().filter(|attr| is_ours(attr)) {
    let list = syn::punctuated::Punctuated::<Word, syn::Token![,]>::parse_terminated;
    words.extend(attr.parse_args_with(list)?);
  }
  attrs.retain(|attr| !is_ours(attr));
  Ok(words)
}

impl Said {
  fn set_kind(&mut self, kind: Kind, word: &Word) -> Result<()> {
    if self.kind != Kind::Method {
      let message = "a method is one of `constructor`, `get`, `set` and `prop`";
      return Err(Error::new_spanned(&word.name, message));
    }
    self.kind = kind;
    Ok(())
  }

  fn of(method: &mut ImplItemFn) -> Result<Self> {
    let mut said = Self::default();
    for word in words(&mut method.attrs)? {
      match word.name.to_string().as_str() {
        "constructor" | "get" | "set" | "prop" if !word.flag()? => {},
        "constructor" => said.set_kind(Kind::Constructor, &word)?,
        "get" => said.set_kind(Kind::Getter, &word)?,
        "set" => said.set_kind(Kind::Setter, &word)?,
        "prop" => said.set_kind(Kind::Prop, &word)?,
        "static" => said.is_static = word.flag()?,
        "skip" => said.is_skipped = word.flag()?,
        "configurable" => said.configurable = Some(word.flag()?),
        "enumerable" => said.enumerable = Some(word.flag()?),
        "writable" => said.writable = Some(word.flag()?),
        "rename" => {
          let missing = || Error::new_spanned(&word.name, "expected `rename = \"...\"`");
          said.rename = Some(word.value.clone().ok_or_else(missing)?);
        },
        _ => return Err(Error::new_spanned(&word.name, "this is nothing a method can be")),
      }
    }
    let refuse = |message: &str| Err(Error::new_spanned(&method.sig.ident, message));
    if said.kind == Kind::Constructor && said.rename.is_some() {
      return refuse("a constructor has the name of its class");
    }
    if said.is_static && said.kind == Kind::Prop {
      return refuse("a `prop` cannot be `static`");
    }
    if said.writable.is_some() && matches!(said.kind, Kind::Getter | Kind::Setter) {
      return refuse("a getter or a setter has no `writable`");
    }
    Ok(said)
  }
}

/// How a method is given an argument.
enum Lent {
  Value,
  Borrowed,
  Mutable,
}

struct Param {
  ty: TokenStream,
  name: String,
  lent: Lent,
  is_this: bool,
}

/// The name in a pattern that has one: `value`, `mut value`, `Opt(value)`.
fn name_in(pattern: &Pat) -> Option<String> {
  match pattern {
    Pat::Ident(name) => Some(name.ident.unraw().to_string()),
    Pat::TupleStruct(inner) if inner.elems.len() == 1 => name_in(&inner.elems[0]),
    Pat::Paren(inner) => name_in(&inner.pat),
    _ => None,
  }
}

impl Param {
  fn of(input: &mut FnArg) -> Result<Self> {
    match input {
      FnArg::Receiver(receiver) => {
        let (ty, lent) = match &receiver.kind {
          ReceiverKind::Reference(_, _, Some(_)) => (quote!(Self), Lent::Mutable),
          ReceiverKind::Reference(..) => (quote!(Self), Lent::Borrowed),
          ReceiverKind::Value => (quote!(Self), Lent::Value),
          ReceiverKind::Typed(_, ty) => (ty.to_token_stream(), Lent::Value),
          _ => {
            return Err(Error::new_spanned(
              receiver,
              "a script cannot call a method of this kind",
            ));
          },
        };
        Ok(Self {
          ty,
          name: String::new(),
          lent,
          is_this: true,
        })
      },
      FnArg::Typed(input) => {
        let mut name = name_in(&input.pat);
        for word in words(&mut input.attrs)? {
          let Some(Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(text),
            ..
          })) = word.value.as_ref().filter(|_| word.name == "name")
          else {
            return Err(Error::new_spanned(&word.name, "expected `name = \"...\"`"));
          };
          name = Some(text.value());
        }
        let name = name.map_or_else(String::new, |name| {
          let name = name.trim_start_matches('_');
          if name.contains('_') {
            name.to_case(Case::Camel)
          } else {
            name.to_owned()
          }
        });
        let (ty, lent) = match &*input.ty {
          Type::Reference(reference) => {
            let lent = if reference.mutability.is_some() {
              Lent::Mutable
            } else {
              Lent::Borrowed
            };
            (reference.elem.to_token_stream(), lent)
          },
          other => (other.to_token_stream(), Lent::Value),
        };
        Ok(Self {
          ty,
          name,
          lent,
          is_this: false,
        })
      },
    }
  }

  /// What it is read as.
  fn read_as(&self, engine: &TokenStream, this: &TokenStream) -> TokenStream {
    let ty = with_self(self.ty.clone(), this);
    let ty = match self.lent {
      Lent::Value => ty,
      Lent::Borrowed => quote!(#engine::class::OwnedBorrow<'js, #ty>),
      Lent::Mutable => quote!(#engine::class::OwnedBorrowMut<'js, #ty>),
    };
    if self.is_this {
      quote!(#engine::function::This<#ty>)
    } else {
      ty
    }
  }

  fn pass(&self, at: &Ident) -> TokenStream {
    let value = if self.is_this { quote!(#at.0) } else { quote!(#at) };
    match self.lent {
      Lent::Value => value,
      Lent::Borrowed => quote!(&*#value),
      Lent::Mutable => quote!(&mut *#value),
    }
  }
}

/// `Self` is another type where this ends up.
fn with_self(tokens: TokenStream, this: &TokenStream) -> TokenStream {
  tokens
    .into_iter()
    .flat_map(|token| match token {
      TokenTree::Ident(ident) if ident == "Self" => this.clone(),
      TokenTree::Group(group) => {
        let mut changed = proc_macro2::Group::new(group.delimiter(), with_self(group.stream(), this));
        changed.set_span(group.span());
        TokenTree::Group(changed).into()
      },
      other => other.into(),
    })
    .collect()
}

struct Method {
  said: Said,
  name: Ident,
  /// The type that stands for it.
  carrier: Ident,
  /// `#[cfg(...)]`, which what is made of it has to have too.
  conditions: Vec<Attribute>,
  params: Vec<Param>,
  is_async: bool,
}

impl Method {
  fn of(method: &mut ImplItemFn) -> Result<Self> {
    let said = Said::of(method)?;
    let signature = &mut method.sig;
    if !said.is_skipped {
      if let syn::Safety::Unsafe(token) = &signature.safety {
        return Err(Error::new_spanned(token, "a script cannot call what is `unsafe`"));
      }
      if signature.abi.is_some() || signature.variadic.is_some() {
        return Err(Error::new_spanned(
          &signature.ident,
          "a script can only call a plain function",
        ));
      }
    }
    let params = if said.is_skipped {
      Vec::new()
    } else {
      signature.inputs.iter_mut().map(Param::of).collect::<Result<_>>()?
    };
    let conditions = method.attrs.iter().filter(|attr| attr.path().is_ident("cfg"));
    Ok(Self {
      conditions: conditions.cloned().collect(),
      carrier: format_ident!("Js_{}", signature.ident.unraw()),
      name: signature.ident.clone(),
      is_async: signature.asyncness.is_some(),
      params,
      said,
    })
  }

  fn shown(&self, case: Option<Case<'static>>) -> TokenStream {
    if let Some(rename) = &self.said.rename {
      return rename.to_token_stream();
    }
    let name = self.name.unraw().to_string();
    let name = case.map_or(name.clone(), |case| name.to_case(case));
    quote!(#name)
  }

  /// The calls that set what is said of a property.
  fn flags(&self) -> TokenStream {
    let is_method = matches!(self.said.kind, Kind::Method | Kind::Constructor);
    let mut flags = TokenStream::new();
    if self.said.configurable.unwrap_or(is_method) {
      flags.extend(quote!(.configurable()));
    }
    if self.said.enumerable.unwrap_or(false) {
      flags.extend(quote!(.enumerable()));
    }
    if self.said.writable.unwrap_or(is_method) {
      flags.extend(quote!(.writable()));
    }
    flags
  }

  /// The type that stands for it, and how that is called.
  fn call(&self, engine: &TokenStream, this: &TokenStream) -> TokenStream {
    let Self {
      name,
      carrier,
      conditions,
      params,
      ..
    } = self;
    let at: Vec<Ident> = (0..params.len()).map(|index| format_ident!("arg{index}")).collect();
    let types: Vec<TokenStream> = params.iter().map(|param| param.read_as(engine, this)).collect();
    let names = params.iter().map(|param| &param.name);
    let bind: Vec<TokenStream> = params
      .iter()
      .zip(&at)
      .map(|(param, at)| {
        let is_mutable = matches!(param.lent, Lent::Mutable).then(|| quote!(mut));
        quote!(#is_mutable #at)
      })
      .collect();
    let pass = params.iter().zip(&at).map(|(param, at)| param.pass(at));
    let read = quote! {
      let mut from = Arguments::new(params, &needs)?;
      #(let #bind = (&&Argument::<#types>::new()).take(&mut from, #names)?;)*
    };
    let body = if self.is_async {
      quote! {
        let read = move || -> #engine::Result<_> {
          #read
          Ok((#(#at,)*))
        };
        match read() {
          Ok((#(#bind,)*)) => {
            let ended = async move { <#this>::#name(#(#pass),*).await };
            #engine::IntoJs::into_js(#engine::promise::Promised(ended), &ctx)
          },
          Err(error) => ::ferrijs::__arguments::rejected(&ctx, error),
        }
      }
    } else {
      quote! {
        #read
        #engine::IntoJs::into_js(<#this>::#name(#(#pass),*), &ctx)
      }
    };
    quote! {
      #(#conditions)*
      struct #carrier;

      #(#conditions)*
      impl #carrier {
        fn needs<'js>() -> #engine::function::ParamRequirement {
          #engine::function::ParamRequirement::none()
            #(.combine((&&Argument::<#types>::new()).needs()))*
        }
      }

      #(#conditions)*
      impl<'js> #engine::function::IntoJsFunc<'js, ()> for #carrier {
        // The engine's bindings refuse a call with fewer, and say how many. Which one is
        // missing is said here.
        fn param_requirements() -> #engine::function::ParamRequirement {
          #engine::function::ParamRequirement::none()
        }

        fn call<'a>(&self, params: #engine::function::Params<'a, 'js>) -> #engine::Result<#engine::Value<'js>> {
          let ctx = params.ctx().clone();
          let needs = Self::needs();
          #body
        }
      }
    }
  }
}

/// A getter, a setter, or both, of one name.
struct Accessor<'a> {
  name: TokenStream,
  get: Option<&'a Method>,
  set: Option<&'a Method>,
}

impl<'a> Accessor<'a> {
  fn all(methods: &'a [Method], case: Option<Case<'static>>) -> Result<Vec<Self>> {
    let mut all: Vec<Self> = Vec::new();
    for method in methods
      .iter()
      .filter(|method| matches!(method.said.kind, Kind::Getter | Kind::Setter))
    {
      let name = method.shown(case);
      let known = all.iter_mut().find(|known| known.name.to_string() == name.to_string());
      let accessor = if let Some(known) = known {
        known
      } else {
        let (get, set) = (None, None);
        all.push(Self { name, get, set });
        all.last_mut().unwrap_or_else(|| unreachable!("one was pushed"))
      };
      let slot = if method.said.kind == Kind::Getter {
        &mut accessor.get
      } else {
        &mut accessor.set
      };
      if slot.replace(method).is_some() {
        return Err(Error::new_spanned(&method.name, "there is one for this name already"));
      }
      if let (Some(get), Some(set)) = (accessor.get, accessor.set) {
        let differ =
          |of: fn(&Said) -> Option<bool>| matches!((of(&get.said), of(&set.said)), (Some(a), Some(b)) if a != b);
        if get.said.is_static != set.said.is_static
          || differ(|said| said.configurable)
          || differ(|said| said.enumerable)
        {
          return Err(Error::new_spanned(
            &method.name,
            "the getter and the setter of a name are one property: say the same of both",
          ));
        }
      }
    }
    Ok(all)
  }

  fn is_static(&self) -> bool {
    self.get.or(self.set).is_some_and(|method| method.said.is_static)
  }

  fn define(&self, engine: &TokenStream, on: &TokenStream) -> TokenStream {
    let name = &self.name;
    let made = match (self.get, self.set) {
      (Some(get), Some(set)) => {
        let (get, set) = (&get.carrier, &set.carrier);
        quote!(Accessor::new(#get, #set))
      },
      (Some(get), None) => {
        let get = &get.carrier;
        quote!(Accessor::new_get(#get))
      },
      (None, set) => {
        let set = set.map(|set| &set.carrier);
        quote!(Accessor::new_set(#set))
      },
    };
    let said = |of: fn(&Said) -> Option<bool>| {
      let mut both = [self.get, self.set].into_iter().flatten();
      both.find_map(|method| of(&method.said)).unwrap_or(false)
    };
    let configurable = said(|said| said.configurable).then(|| quote!(.configurable()));
    let enumerable = said(|said| said.enumerable).then(|| quote!(.enumerable()));
    let conditions = self.get.or(self.set).map(|method| &method.conditions);
    let conditions = conditions.into_iter().flatten();
    quote! {
      #(#conditions)*
      #on.prop(#name, #engine::object::#made #configurable #enumerable)?;
    }
  }
}

fn define(method: &Method, engine: &TokenStream, on: &TokenStream, case: Option<Case<'static>>) -> TokenStream {
  let (name, carrier, flags, conditions) = (method.shown(case), &method.carrier, method.flags(), &method.conditions);
  quote! {
    #(#conditions)*
    #on.prop(
      #name,
      #engine::object::Property::from(
        #engine::Function::new(#on.ctx().clone(), #carrier)?.with_length(#carrier::needs().min())?
      ) #flags,
    )?;
  }
}

/// `rename_all = "..."`.
pub fn case(options: &mut Vec<syn::Meta>) -> Result<Option<Case<'static>>> {
  let Some(option) = crate::names::take(options, "rename_all") else {
    return Ok(Some(Case::Camel));
  };
  let syn::Meta::NameValue(pair) = &option else {
    return Err(Error::new_spanned(option, "expected `rename_all = \"...\"`"));
  };
  let name = pair.value.to_token_stream().to_string();
  Ok(Some(match name.trim_matches('"') {
    "lowercase" => Case::Lower,
    "UPPERCASE" => Case::Upper,
    "camelCase" => Case::Camel,
    "PascalCase" => Case::Pascal,
    "snake_case" => Case::Snake,
    "SCREAMING_SNAKE" => Case::Constant,
    _ => {
      return Err(Error::new_spanned(
        &pair.value,
        "one of `lowercase`, `UPPERCASE`, `camelCase`, `PascalCase`, `snake_case` and `SCREAMING_SNAKE`",
      ));
    },
  }))
}

/// The class itself, with what is `static`.
fn constructor(
  methods: &[Method],
  accessors: &[Accessor<'_>],
  engine: &TokenStream,
  this: &TokenStream,
  case: Option<Case<'static>>,
) -> Result<Option<TokenStream>> {
  let mut constructors = methods.iter().filter(|method| method.said.kind == Kind::Constructor);
  let constructor = constructors.next();
  if let Some(second) = constructors.next() {
    return Err(Error::new_spanned(&second.name, "a class has one constructor"));
  }
  Ok(constructor.map(|constructor| {
    let carrier = &constructor.carrier;
    let made = quote!(made);
    let functions = methods
      .iter()
      .filter(|method| method.said.kind == Kind::Method)
      .filter(|method| method.said.is_static)
      .map(|method| define(method, engine, &made, case));
    let accessors = accessors
      .iter()
      .filter(|accessor| accessor.is_static())
      .map(|accessor| accessor.define(engine, &made));
    quote! {
      impl<'js> #engine::class::impl_::ConstructorCreator<'js, #this>
        for #engine::class::impl_::ConstructorCreate<#this>
      {
        fn create_constructor(
          &self,
          ctx: &#engine::Ctx<'js>,
        ) -> #engine::Result<Option<#engine::function::Constructor<'js>>> {
          let made = #engine::function::Constructor::new_class::<#this, _, _>(ctx.clone(), #carrier)?;
          made.set_length(#carrier::needs().min())?;
          #(#functions)*
          #(#accessors)*
          Ok(Some(made))
        }
      }
    }
  }))
}

/// What makes the methods of `item` those of a class. Its own attributes are taken off.
pub fn bind(item: &mut ItemImpl, case: Option<Case<'static>>) -> Result<TokenStream> {
  if let Some(part) = &item.trait_ {
    return Err(Error::new_spanned(
      &part.0,
      "a script has the methods of a type, and of no trait",
    ));
  }
  let methods = item.items.iter_mut().filter_map(|item| match item {
    ImplItem::Fn(method) => Some(Method::of(method)),
    _ => None,
  });
  let mut methods: Vec<Method> = methods.collect::<Result<_>>()?;
  methods.retain(|method| !method.said.is_skipped);

  let engine = quote!(::ferrijs::__engine);
  let this = item.self_ty.to_token_stream();
  let generics = &item.generics;
  let accessors = Accessor::all(&methods, case)?;
  let calls = methods
    .iter()
    .filter(|method| method.said.kind != Kind::Prop)
    .map(|method| method.call(&engine, &this));

  let proto = quote!(proto);
  let on_proto = methods
    .iter()
    .filter(|method| method.said.kind == Kind::Method)
    .filter(|method| !method.said.is_static)
    .map(|method| define(method, &engine, &proto, case));
  let accessors_on_proto = accessors
    .iter()
    .filter(|accessor| !accessor.is_static())
    .map(|accessor| accessor.define(&engine, &proto));
  let props = methods
    .iter()
    .filter(|method| method.said.kind == Kind::Prop)
    .map(|method| {
      let (shown, name, flags, conditions) = (method.shown(case), &method.name, method.flags(), &method.conditions);
      quote! {
        #(#conditions)*
        proto.prop(#shown, #engine::object::Property::from(<#this>::#name()) #flags)?;
      }
    });

  let constructor = constructor(&methods, &accessors, &engine, &this, case)?;
  Ok(quote! {
    #[allow(
      clippy::all,
      clippy::nursery,
      clippy::pedantic,
      clippy::restriction,
      deprecated,
      non_camel_case_types,
      single_use_lifetimes,
      unused,
      unused_qualifications,
    )]
    const _: () = {
      use ::ferrijs::__arguments::{Argument, Arguments, TakeList as _, TakeOptional as _, TakeParam as _, TakeValue as _};

      #(#calls)*

      impl #generics #engine::class::impl_::MethodImplementor<#this> for #engine::class::impl_::MethodImpl<#this> {
        fn implement<'of>(&self, proto: &#engine::Object<'of>) -> #engine::Result<()> {
          #(#on_proto)*
          #(#accessors_on_proto)*
          #(#props)*
          Ok(())
        }
      }

      #constructor
    };
  })
}
