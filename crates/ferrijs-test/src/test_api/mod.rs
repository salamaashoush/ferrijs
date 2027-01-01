//! Playwright-shaped test registration surface
//! (`import { test, describe, expect } from 'ferrijs/test'`).
//!
//! `test`/`describe` and every modifier (`skip`/`fixme`/`fail`/`slow`/
//! `only`/`each`/`use`/`extend`/hooks) are native Rust functions — no JS
//! glue. Registrations land in a Rust `TestRegistry` held as context
//! userdata (single-threaded VM, `RefCell`). Test bodies are kept as
//! `Persistent` functions; the test-runner glue crate snapshots the
//! registry after the bundled test module evaluates ([`collect_tests`])
//! and invokes bodies by registration index.
//!
//! No business logic here: filtering, retries, worker scheduling and
//! reporting all stay in the `ferrijs-test-runner` core.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use rquickjs::function::Rest;
use rquickjs::prelude::Async;
use rquickjs::promise::MaybePromise;
use rquickjs::{CatchResultExt, Ctx, Function, JsLifetime, Object, Persistent, Promise, Value};
use rustc_hash::FxHashMap;

use ferrijs_test_runner::fixture::FixtureScope;
use ferrijs_test_runner::fixture_graph::{self, FixtureSlot};
use ferrijs_test_runner::host::{TestHostBridge, TestInfoData, TestWorldData};
use ferrijs_test_runner::model::StepLocation;
use ferrijs_test_runner::step::{StepBodyError, StepExpectation, StepFrame, StepOptions, StepSpec};

use crate::call_site;
use crate::convert::throw_named;
use crate::convert::{as_function, serde_from_js_as, throw_script_error};
use ferrijs::ScriptError;

/// Prefix of the sentinel error a runtime `test.skip()` throws to abort
/// the body; the `ferrijs-test-runner` worker recognizes it and marks the
/// test Skipped instead of Failed.
pub const TEST_SKIP_SENTINEL: &str = ferrijs_test_runner::worker::RUNTIME_SKIP_MARKER;

mod builders;
mod collect;
mod fixtures;
mod interrupt;
mod phases;
mod realm_test;
mod registry;
mod step;
mod test_info;
mod thrown;

pub(crate) use builders::optional_bridge;
pub(crate) use builders::{BASE_FIXTURE_SET, DetailsHost, add_base_fixtures, add_host_fixture, may_extend_base};
pub use builders::{base_is_sealed, current_test, fixture_set_of, install_test, namespace, seal_base_fixtures};
pub use collect::{
  CollectedFileAnnotation, CollectedFileConfigure, CollectedFileUse, CollectedFixture, CollectedModifier,
  CollectedSuite, CollectedTest, CollectedTestHook, CollectedTests, collect_tests,
};
pub(crate) use collect::{count_registered, follow_plan};
pub use registry::{CollectedAnnotation, CollectedSuiteMode};

pub use fixtures::teardown_worker_fixtures;
pub(crate) use fixtures::{Automatic, teardown_worker_fixtures_within};
pub(crate) use interrupt::Interrupt;
pub(crate) use phases::{
  Budget, Opening, Phase, PhaseProgress, TestCode, TestSpec, close_test, run_phase, run_suite_hook,
};
pub use realm_test::RealmTest;
pub use thrown::Thrown;

/// What the host of a realm says of its tests.
pub(crate) fn configure(
  ctx: &Ctx<'_>,
  script_globals: &'static [&'static str],
  runs_no_tests: bool,
  interrupt: Interrupt,
) {
  let _ = registry::with_test_registry(ctx, |r| {
    r.script_globals = script_globals;
    r.runs_no_tests = runs_no_tests;
    r.interrupt = interrupt;
  });
}
