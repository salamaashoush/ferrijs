//! What a host adds to the test API of its realms: fixtures, options, exports.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use ferrijs_test_runner::FixturePool;
use ferrijs_test_runner::fixture::FixtureScope;
use rquickjs::{Ctx, Object, Value};

/// What a [`HostFixture`] is made from.
pub struct FixtureRequest<'js> {
  pub ctx: Ctx<'js>,
  /// The fixtures of the test that are there already, those among them that this one takes.
  pub fixtures: Object<'js>,
  /// The runner's fixtures of the test, those of its [`WorkerHost`] and [`AttemptHost`]
  /// among them. What is resolved here is torn down by the runner.
  ///
  /// [`WorkerHost`]: ferrijs_test_runner::host::WorkerHost
  /// [`AttemptHost`]: ferrijs_test_runner::host::AttemptHost
  pub pool: Option<FixturePool>,
  /// The `use` options in effect for the test.
  pub use_options: Arc<serde_json::Value>,
}

pub type FixtureFuture<'js> = Pin<Box<dyn Future<Output = rquickjs::Result<Value<'js>>> + 'js>>;

/// A fixture of `test` itself that is made in Rust, most often what a script is to see of
/// one of the runner's. A suite asks for it, overrides it and extends it like any other.
#[derive(Clone, Copy)]
pub struct HostFixture {
  pub name: &'static str,
  pub scope: FixtureScope,
  /// For one of a worker that is not the same in every test, such as an engine that goes by
  /// the options of the test: it is made again for each test that has it, and fixtures of
  /// the worker may still take it. What they keep of it has to stay good, so it should be
  /// the same object each time. It says nothing for a fixture of a test.
  pub each_test: bool,
  /// Whether setting it up is a step of the test that reports show.
  pub is_step: bool,
  /// The fixtures of `test` that it takes, options too. They are set up first, as a suite
  /// has them if it overrides one.
  pub takes: &'static [&'static str],
  /// The fixtures of the runner that it takes. Those that a worker keeps are set up before
  /// the time of the first test that asks for this one begins.
  pub needs: &'static [&'static str],
  pub make: for<'js> fn(FixtureRequest<'js>) -> FixtureFuture<'js>,
}

/// The test API of a realm that no test file has seen yet.
pub struct TestApi<'a, 'js> {
  pub(crate) ctx: &'a Ctx<'js>,
  pub(crate) test: Object<'js>,
}

impl<'a, 'js> TestApi<'a, 'js> {
  /// The test API of the realm of `ctx`, for an extension that is installed after
  /// `ferrijs-test`, which it says with
  /// [`Extension::requires`](ferrijs::Extension::requires).
  ///
  /// # Errors
  ///
  /// When the realm has no test API, or test files have seen it already.
  pub fn of(ctx: &'a Ctx<'js>) -> rquickjs::Result<Self> {
    crate::test_api::may_extend_base(ctx)?;
    Ok(Self {
      ctx,
      test: crate::frontend::TestModule::members(ctx)?,
    })
  }

  #[must_use]
  pub fn ctx(&self) -> &Ctx<'js> {
    self.ctx
  }

  /// `test`, which is the module as well: what is set on it can be imported, if
  /// [`RealmFactory::test_exports`](crate::RealmFactory::test_exports) names it.
  #[must_use]
  pub fn test(&self) -> &Object<'js> {
    &self.test
  }

  /// Add fixtures as `test.extend` takes them, `[value, { option: true }]` for an option,
  /// but to `test` itself.
  ///
  /// # Errors
  ///
  /// Throws what `test.extend` does for an entry that is none.
  pub fn add_fixtures(&self, fixtures: &Object<'js>) -> rquickjs::Result<()> {
    crate::test_api::add_base_fixtures(self.ctx, fixtures)
  }

  /// # Errors
  ///
  /// When the scope is another than that of a fixture of this name.
  pub fn add_fixture(&self, fixture: HostFixture) -> rquickjs::Result<()> {
    crate::test_api::add_host_fixture(self.ctx, fixture)
  }
}

/// [`pause`](ferrijs_test_runner::pause) as a realm's clock, which its own limit then stands
/// still by. For a host whose tests may be held, since every run of such a realm costs more.
#[derive(Debug, Clone, Copy, Default)]
pub struct ParkedClock;

impl ferrijs::PauseClock for ParkedClock {
  fn parked_now(&self) -> std::time::Duration {
    ferrijs_test_runner::pause::parked()
  }
}
