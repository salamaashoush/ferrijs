//! A Playwright-compatible test runner core.
//!
//! The runner owns what a test run is: the plan of suites and tests, the
//! workers that execute it, fixtures with test, worker and global scope,
//! hooks, retries, sharding, snapshots and reporters. It knows nothing of
//! what a test drives. A host (a browser automation library, a blockchain
//! toolkit) contributes fixtures and extensions, and a frontend turns test
//! files into a plan; the JavaScript one runs `*.test.ts` on ferrijs.

/// Result type for fixture bodies and other test helpers.
pub type Result<T> = std::result::Result<T, model::TestFailure>;

pub mod artifacts;
pub mod budget;
pub mod code_frame;
mod commit_info;
pub mod config;
mod config_schema;
pub mod discovery;
pub mod dispatcher;
pub mod exit;
pub mod expect;
pub mod fixture;
pub mod fixture_graph;
pub mod git_ignore;
pub mod git_info;
pub mod host;
pub mod identity;
pub mod listing;
pub mod locks;
pub mod model;
pub mod panics;
pub mod pattern;
pub use ferrijs_expect::pause;
pub mod redact;
pub mod remote;
pub mod reporter;
pub mod retry;
mod retry_rules;
pub mod runner;
pub mod scope;
mod scratch;
pub mod shard;
pub mod snapshot;
pub mod snapshot_path;
pub mod snapshot_record;
pub mod step;
pub(crate) mod timings;
pub mod worker;

pub use config::{CliOverrides, TestConfig};
pub use fixture::{FixtureDef, FixturePool, FixtureScope};
pub use model::{
  HookDef, HookKind, HookOwner, HookPhase, HookRegistration, HookScope, SuiteDef, SuiteMode, TestAnnotation, TestCase,
  TestFailure, TestFn, TestId, TestInfo, TestModifiers, TestOutcome, TestPlan, TestPlanBuilder, TestStatus, TestStep,
};
pub use reporter::{EventBus, Reporter, ReporterEvent};
