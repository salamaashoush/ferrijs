//! `node:perf_hooks`: the performance timeline, which is global as well.

use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::{Ctx, Object, Result, Value};

use crate::utils::module::export_default;

pub(crate) const MEMBERS: &[&str] = &[
  "Performance",
  "PerformanceEntry",
  "PerformanceMark",
  "PerformanceMeasure",
  "PerformanceObserver",
  "PerformanceObserverEntryList",
  "performance",
];

pub struct PerfHooksModule;

impl ModuleDef for PerfHooksModule {
  fn declare(declare: &Declarations<'_>) -> Result<()> {
    for name in MEMBERS {
      declare.declare(*name)?;
    }
    declare.declare("default")?;
    Ok(())
  }

  fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> Result<()> {
    export_default(ctx, exports, |default: &Object<'js>| {
      let globals = ctx.globals();
      for name in MEMBERS {
        default.set(*name, globals.get::<_, Value<'js>>(*name)?)?;
      }
      Ok(())
    })
  }
}
