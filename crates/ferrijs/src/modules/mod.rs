//! How a realm finds the modules a program imports.
//!
//! Three sources, consulted in order: the [`ModuleRegistry`] of native
//! modules (the standard library plus whatever extensions serve), any
//! resolver/loader pairs the host chained in, and finally files on disk
//! under a [`ModulePolicy`]. The same registry backs `require()`, so the
//! CommonJS and ES forms of a native module cannot drift.

mod cjs;
mod esm;
pub mod file;
pub mod registry;
pub mod require;
pub mod staged;
mod times;

pub use cjs::{CJS_PREFIX, RUNTIME as CJS_RUNTIME, is_script_running};
pub(crate) use esm::run_file;
#[doc(hidden)]
pub use ferrijs_std::lowered::SPECIFIER as LOWERED;
pub use file::{FileLoader, FileResolver, ModulePolicy};
pub use registry::{DeclareFn, ModuleRegistry, NamespaceFn, NativeLoader, NativeModule, NativeResolver, ObjectModule};
pub use require::RequireHook;
pub(crate) use require::admit;
pub use staged::{ModuleGraph, StagedLoader, StagedModule, StagedResolver, stage_graph};
pub use times::{ModuleTime, eval_timed};

use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{Ctx, Module};

/// A resolver a host supplies at runtime, erased so the builder can
/// hold any number of them.
pub type BoxResolver = Box<dyn Resolver + Send>;
/// A loader a host supplies at runtime.
pub type BoxLoader = Box<dyn Loader + Send>;

/// A chain of host-supplied resolvers, tried in order.
pub struct ResolverChain(pub Vec<BoxResolver>);

impl Resolver for ResolverChain {
  fn resolve<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    base: &str,
    name: &str,
    attributes: Option<ImportAttributes<'js>>,
  ) -> rquickjs::Result<String> {
    let mut last = rquickjs::Error::new_resolving(base, name);
    for resolver in &mut self.0 {
      match resolver.resolve(ctx, base, name, attributes.clone()) {
        Ok(resolved) => return Ok(resolved),
        Err(e) => last = e,
      }
    }
    Err(last)
  }
}

/// A chain of host-supplied loaders, tried in order.
pub struct LoaderChain(pub Vec<BoxLoader>);

impl Loader for LoaderChain {
  fn load<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    name: &str,
    attributes: Option<ImportAttributes<'js>>,
  ) -> rquickjs::Result<Module<'js>> {
    let mut last = rquickjs::Error::new_loading(name);
    for loader in &mut self.0 {
      match loader.load(ctx, name, attributes.clone()) {
        Ok(module) => return Ok(module),
        Err(e) => last = e,
      }
    }
    Err(last)
  }
}

/// What a module of the host's is written with where an [`ObjectModule`] does not
/// do: exports that are declared one by one, and specifiers that are worked out.
pub mod define {
  pub use rquickjs::Module;
  pub use rquickjs::loader::{ImportAttributes, Loader, Resolver};
  pub use rquickjs::module::{Declarations, Evaluated, Exports, ModuleDef};
}

/// The names under which each module of the standard library is there, the shorter first:
/// `["fs", "node:fs"]`. For a host that takes one name for another, or lists them.
#[must_use]
pub fn standard_names() -> Vec<&'static [&'static str]> {
  let modules = ferrijs_std::modules::modules();
  modules.into_iter().map(|module| module.specifiers).collect()
}
