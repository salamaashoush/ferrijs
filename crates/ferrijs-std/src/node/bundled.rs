//! A module of our own JavaScript, compiled to bytecode once per process
//! and evaluated into a realm only when the realm first asks for it, so a
//! realm that never imports it pays nothing.

#[cfg(any(feature = "crypto", feature = "net"))]
use std::sync::OnceLock;

#[cfg(any(feature = "crypto", feature = "net"))]
use rquickjs::{Ctx, Module, Result, Value, WriteOptions, WriteOptionsEndianness};

#[cfg(any(feature = "crypto", feature = "net"))]
pub(crate) struct Bundled {
  name: &'static str,
  source: &'static str,
  /// Loaded with `JS_READ_OBJ_ROM_DATA`, so the engine may point into
  /// these bytes for as long as a realm lives: the process, here.
  bytecode: OnceLock<Vec<u8>>,
}

#[cfg(any(feature = "crypto", feature = "net"))]
impl Bundled {
  pub(crate) const fn new(name: &'static str, source: &'static str) -> Self {
    Self {
      name,
      source,
      bytecode: OnceLock::new(),
    }
  }

  fn bytecode(&'static self, ctx: &Ctx<'_>) -> Result<&'static [u8]> {
    if let Some(bytes) = self.bytecode.get() {
      return Ok(bytes);
    }
    let module = Module::declare(ctx.clone(), self.name, self.source)?;
    let bytes = module.write(WriteOptions {
      endianness: WriteOptionsEndianness::Native,
      // A realm reads back every byte it loads, and the source text and
      // line tables are a tenth of what `node:crypto`'s loading costs.
      // Stacks through these modules keep their function names.
      strip_source: true,
      strip_debug: true,
      ..WriteOptions::default()
    })?;
    Ok(self.bytecode.get_or_init(|| bytes))
  }

  /// The module's default export, from a fresh evaluation in `ctx`. The
  /// caller keeps it, since a second call evaluates the module again.
  pub(crate) fn evaluate<'js>(&'static self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    let bytes = self.bytecode(ctx)?;
    // SAFETY: the bytes were written by this process's own engine a moment
    // or a realm ago, so the bytecode ABI matches by construction, and they
    // live in a process-wide static, as ROM data must.
    #[allow(unsafe_code)]
    let declared = unsafe { Module::load(ctx.clone(), bytes) }?;
    let (module, _promise) = declared.eval()?;
    module.namespace()?.get("default")
  }
}

/// A Node module over an object built once per realm: the `ModuleDef` with
/// `default` and each named export, and a `namespace` for `require`, both
/// handing out that one object.
macro_rules! bundled_module {
  ($(#[$doc:meta])* $module:ident, $build:path, [$($name:literal),+ $(,)?]) => {
    const EXPORTS: &[&str] = &[$($name),+];

    #[derive(rquickjs::JsLifetime)]
    struct Instance<'js>(rquickjs::Object<'js>);

    pub(crate) fn namespace<'js>(ctx: &rquickjs::Ctx<'js>) -> rquickjs::Result<rquickjs::Object<'js>> {
      if let Some(instance) = ctx.userdata::<Instance<'js>>() {
        return Ok(instance.0.clone());
      }
      let object = $build(ctx)?;
      let _ = ctx.store_userdata(Instance(object.clone()));
      Ok(object)
    }

    $(#[$doc])*
    pub struct $module;

    impl rquickjs::module::ModuleDef for $module {
      fn declare(declare: &rquickjs::module::Declarations<'_>) -> rquickjs::Result<()> {
        declare.declare("default")?;
        for name in EXPORTS {
          declare.declare(*name)?;
        }
        Ok(())
      }

      fn evaluate<'js>(
        ctx: &rquickjs::Ctx<'js>,
        exports: &rquickjs::module::Exports<'js>,
      ) -> rquickjs::Result<()> {
        let object = namespace(ctx)?;
        for name in EXPORTS {
          exports.export(*name, object.get::<_, rquickjs::Value<'js>>(*name)?)?;
        }
        exports.export("default", object)?;
        Ok(())
      }
    }
  };
}
pub(crate) use bundled_module;
