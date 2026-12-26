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
pub(crate) mod convert;
pub mod expect_api;
pub mod frontend;
pub mod host;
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

/// A caught JS error as a [`ferrijs::ScriptError`], with no source map applied.
pub(crate) fn caught_to_script_error(caught: rquickjs::CaughtError<'_>, source: &str) -> ferrijs::ScriptError {
  ferrijs::ScriptError::from_caught_unmapped(caught, source, 0)
}
