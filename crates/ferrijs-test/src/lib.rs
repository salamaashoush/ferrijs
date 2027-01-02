//! Playwright's `test` and `expect` for TypeScript and JavaScript. `ferrijs-test-runner`
//! runs the tests.
//!
//! Test files are bundled once to bytecode, evaluated in a collection
//! realm that snapshots every `test` / `describe` registration, turned
//! into the runner's plan, and executed by index in one realm per
//! worker. The realm comes from the host, so its own extensions and
//! permissions are what the tests run with.

pub mod bundle;
pub(crate) mod call_site;
pub mod changed;
pub(crate) mod convert;
pub mod expect_api;
pub mod frontend;
pub mod host;
mod imports;
pub mod loads;
pub mod test_api;
pub mod translate;

/// Type declarations for `ferrijs/test` (and `@playwright/test`), for a host
/// to write where a project's editor and type checker find them.
pub const TYPES: &str = include_str!("../types/test.d.ts");

pub use frontend::{
  JsFrontend, JsTestSession, Realm, RealmFactory, ScriptSource, SessionPool, TEST_MODULE_SPECIFIERS, TestConsole,
  TestExtension, TestFiles, TsTestSource,
};
pub use host::{FixtureFuture, FixtureRequest, HostFixture, ParkedClock, TestApi};
pub use loads::LoadReport;

/// A caught JS error as a [`ferrijs::ScriptError`], with no source map applied.
pub(crate) fn caught_to_script_error(caught: rquickjs::CaughtError<'_>, source: &str) -> ferrijs::ScriptError {
  let causes = match &caught {
    rquickjs::CaughtError::Exception(error) => causes_of(error.as_object()),
    _ => String::new(),
  };
  let mut error = ferrijs::ScriptError::from_caught_unmapped(caught, source, 0);
  if !causes.is_empty() {
    let stack = error.stack.get_or_insert_default();
    stack.truncate(stack.trim_end().len());
    stack.push_str(&causes);
  }
  error
}

/// What `error` came of, and that of, as Playwright and Node write it after the stack.
fn causes_of(error: &rquickjs::Object<'_>) -> String {
  use std::fmt::Write as _;
  // They may go round.
  const DEEP: usize = 5;
  let mut told = String::new();
  let mut next: Option<rquickjs::Value<'_>> = error.get("cause").ok();
  for _ in 0..DEEP {
    let Some(cause) = next.take().filter(|cause| !cause.is_undefined() && !cause.is_null()) else {
      break;
    };
    let Some(cause) = cause.as_object().filter(|cause| cause.is_error()).cloned() else {
      let shown = match cause.as_string().and_then(|text| text.to_string().ok()) {
        Some(text) => text,
        None => ferrijs::value::value_to_json(&cause.ctx().clone(), cause).map_or_default(|value| value.to_string()),
      };
      let _ = write!(told, "\n[cause]: {shown}");
      break;
    };
    let text = |name: &str| cause.get::<_, String>(name).unwrap_or_default();
    let _ = write!(told, "\n[cause]: {}: {}", text("name"), text("message"));
    let stack = text("stack");
    if !stack.trim().is_empty() {
      let _ = write!(told, "\n{}", stack.trim_end());
    }
    next = cause.get("cause").ok();
  }
  told
}
