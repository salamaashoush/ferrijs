//! What every Node module here is served by.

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
      crate::utils::userdata::keep(ctx, Instance(object.clone()));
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
