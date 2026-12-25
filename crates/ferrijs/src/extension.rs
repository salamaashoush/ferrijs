//! How a host adds its own API to a realm.
//!
//! An extension is a unit of host surface: the native modules it serves,
//! the globals it installs, and any module sources or `require` answers
//! it contributes. The runtime asks each extension in the order they
//! were added, but for one that others name in [`Extension::requires`],
//! which comes before them.
//!
//! Extensions install once, at realm creation. What one declares in
//! [`Extension::globals`] is made when a script first reads it, so a realm
//! pays for no more than its script uses. A host that must refresh a global
//! per run (a handle that changes between calls) does so in the body it
//! hands to [`crate::Runtime::run`], where it has the context anyway.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rquickjs::class::JsClass;
use rquickjs::{Ctx, Value};

use crate::modules::{BoxLoader, BoxResolver, ModuleRegistry, RequireHook};

/// A unit of host surface.
pub trait Extension: Send + Sync {
  /// For diagnostics.
  fn name(&self) -> &str;

  /// The names of the extensions that are to be there before this one. A realm
  /// that has not got one of them is not built.
  fn requires(&self) -> &[&str] {
    &[]
  }

  /// The globals this extension adds, each made when it is first read.
  fn globals(&self, _globals: &mut Globals) {}

  /// Native modules this extension serves. Registered before the realm
  /// exists, so a bundler and the loader see one table.
  ///
  /// # Errors
  ///
  /// A specifier already served (see [`ModuleRegistry::register`]).
  fn modules(&self, _registry: &mut ModuleRegistry) -> Result<(), String> {
    Ok(())
  }

  /// Resolver/loader pairs consulted after the native registry and
  /// before the file loader.
  fn loaders(&self) -> Vec<(BoxResolver, BoxLoader)> {
    Vec::new()
  }

  /// Something that answers `require()` ahead of the registry.
  fn require_hook(&self) -> Option<Arc<dyn RequireHook>> {
    None
  }

  /// Install globals, once per realm. The synchronous form; most
  /// extensions need nothing else.
  ///
  /// # Errors
  ///
  /// Propagates the installs.
  fn install(&self, _ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    Ok(())
  }

  /// [`Self::install`] for an extension whose install awaits (one that
  /// evaluates a module, say). Runs on the VM loop; the default calls
  /// the synchronous form.
  fn install_async<'js>(&self, ctx: Ctx<'js>) -> Pin<Box<dyn Future<Output = rquickjs::Result<()>> + 'js>> {
    let out = self.install(&ctx);
    Box::pin(async move { out })
  }
}

type Maker = Arc<dyn for<'js> Fn(&Ctx<'js>) -> rquickjs::Result<Value<'js>> + Send + Sync>;

/// What an [`Extension`] adds to the global object.
///
/// ```
/// use ferrijs::js::{Function, IntoJs};
///
/// struct Acme;
///
/// impl ferrijs::Extension for Acme {
///   fn name(&self) -> &str {
///     "acme"
///   }
///
///   fn globals(&self, globals: &mut ferrijs::Globals) {
///     globals.add("greet", |ctx| {
///       Function::new(ctx.clone(), |name: String| format!("hello {name}"))?.into_js(ctx)
///     });
///   }
/// }
/// ```
#[derive(Default)]
pub struct Globals(Vec<(String, Maker)>);

impl Globals {
  /// Add `name`, which is what `make` answers with. It is asked once at most.
  pub fn add<F>(&mut self, name: impl Into<String>, make: F)
  where
    F: for<'js> Fn(&Ctx<'js>) -> rquickjs::Result<Value<'js>> + Send + Sync + 'static,
  {
    self.0.push((name.into(), Arc::new(make)));
  }

  /// Add a class by its own name, for scripts to construct.
  pub fn class<C>(&mut self)
  where
    C: for<'js> JsClass<'js> + 'static,
  {
    self.add(
      <C as JsClass<'static>>::NAME,
      |ctx| match rquickjs::Class::<C>::create_constructor(ctx)? {
        Some(class) => Ok(class.into_value()),
        None => Ok(Value::new_undefined(ctx.clone())),
      },
    );
  }

  pub(crate) fn install(self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    for (name, make) in self.0 {
      let own = name.clone();
      crate::lazy::define(ctx, &[name.as_str()], move |ctx| {
        ctx.globals().set(own.as_str(), make(ctx)?)
      })?;
    }
    Ok(())
  }
}

/// The extensions with each after those it requires, and otherwise as they were
/// added.
pub(crate) fn ordered(given: &[Arc<dyn Extension>]) -> Result<Vec<Arc<dyn Extension>>, String> {
  let mut left: Vec<_> = given.to_vec();
  let mut done: Vec<Arc<dyn Extension>> = Vec::with_capacity(left.len());
  while !left.is_empty() {
    let is_there = |name: &str| done.iter().any(|extension| extension.name() == name);
    let next = left
      .iter()
      .position(|extension| extension.requires().iter().all(|name| is_there(name)));
    let Some(next) = next else {
      let first = &left[0];
      let wanted = |name: &&&str| !is_there(name);
      let missing = first.requires().iter().find(wanted).copied().unwrap_or_default();
      let is_given = given.iter().any(|extension| extension.name() == missing);
      let why = if is_given {
        "which requires it in turn"
      } else {
        "which was not added"
      };
      return Err(format!("extension `{}` requires `{missing}`, {why}", first.name()));
    };
    done.push(left.remove(next));
  }
  Ok(done)
}

/// An extension made of closures, for a host with one global to add.
pub struct FnExtension<F> {
  name: String,
  install: F,
}

impl<F> FnExtension<F>
where
  F: for<'js> Fn(&Ctx<'js>) -> rquickjs::Result<()> + Send + Sync,
{
  pub fn new(name: impl Into<String>, install: F) -> Self {
    Self {
      name: name.into(),
      install,
    }
  }
}

impl<F> Extension for FnExtension<F>
where
  F: for<'js> Fn(&Ctx<'js>) -> rquickjs::Result<()> + Send + Sync,
{
  fn name(&self) -> &str {
    &self.name
  }

  fn install(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    (self.install)(ctx)
  }
}
