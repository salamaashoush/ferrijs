//! A test that a host goes through itself, for one whose steps are called from Rust.

use std::future::Future;

use rquickjs::Object;

use super::fixtures::{fixture_slots, set_up_fixtures};
use super::interrupt::Interrupt;
use super::phases::close_current;
use super::registry::with_test_registry;
use super::test_info::{open_current, se};
use super::{Arc, Automatic, Ctx, ScriptError, TestHostBridge, TestWorldData, Thrown, fixture_graph};

/// The test that a realm is in, with the fixtures and the `testInfo` that `test()` has but
/// no body: the host calls what it consists of. The realm has it from [`Self::open`] to
/// [`Self::close`], over as many entries into the realm as that takes, and
/// [`Self::current`] finds it again in each.
pub struct RealmTest<'js> {
  ctx: Ctx<'js>,
  fixtures: Object<'js>,
  interrupt: Interrupt,
}

impl<'js> RealmTest<'js> {
  /// Begin a test, whose fixtures are those of `fixture_set`, what
  /// [`fixture_set_of`](super::fixture_set_of) says of a `test` object.
  ///
  /// # Errors
  ///
  /// When the realm is in a test already, has no test API or not this set.
  pub fn open(
    ctx: &Ctx<'js>,
    world: TestWorldData,
    bridge: Arc<dyn TestHostBridge>,
    fixture_set: usize,
  ) -> Result<Self, ScriptError> {
    let (is_open, has_set) = with_test_registry(ctx, |r| {
      (r.current.is_some(), r.fixture_sets.get(fixture_set).is_some())
    })?;
    if is_open {
      return Err(se("the realm is in a test already"));
    }
    if !has_set {
      return Err(se(format!("no fixture set {fixture_set}")));
    }
    open_current(ctx, world, bridge)?;
    with_test_registry(ctx, |r| {
      if let Some(current) = r.current.as_mut() {
        current.fixture_set = fixture_set;
      }
    })?;
    Self::current(ctx)?.ok_or_else(|| se("no current test"))
  }

  /// The test that the realm is in.
  ///
  /// # Errors
  ///
  /// When the realm has no test API.
  pub fn current(ctx: &Ctx<'js>) -> Result<Option<Self>, ScriptError> {
    let current = with_test_registry(ctx, |r| {
      let world = r.current.as_ref()?.world.clone();
      Some((world, r.interrupt.clone()))
    })?;
    let Some((world, interrupt)) = current else {
      return Ok(None);
    };
    Ok(Some(Self {
      ctx: ctx.clone(),
      fixtures: world.restore(ctx).map_err(se)?,
      interrupt,
    }))
  }

  /// The object that the functions of the test take their fixtures from, `{ testInfo }` to
  /// begin with. What is set on it before [`Self::set_up`] is there for the fixtures too.
  #[must_use]
  pub fn fixtures(&self) -> &Object<'js> {
    &self.fixtures
  }

  /// Set up the automatic fixtures, those of `requested` and what they take, less what is
  /// there already. `label` names the code in an error that has no place of its own.
  ///
  /// # Errors
  ///
  /// What a fixture threw, what nothing caught in the meantime, or that nobody has one of
  /// `requested`. The test is still to be
  /// closed, for the fixtures before it.
  pub async fn set_up(&self, requested: &[String], label: &str) -> Result<(), Thrown> {
    with_test_registry(&self.ctx, |r| {
      let set = r.current.as_ref().map_or(0, |current| current.fixture_set);
      let is_there = |name: &str| self.fixtures.contains_key(name).unwrap_or(false);
      fixture_graph::validate_requested(&fixture_slots(r, set), requested, &is_there, "Test")
    })?
    .map_err(se)?;
    let setting_up = set_up_fixtures(&self.ctx, &self.fixtures, requested, Automatic::All, label, || {});
    self.race(setting_up).await
  }

  /// Run a part of the test, which ends early with an error that nothing caught, as that of
  /// an `expect()` in a listener. The realm has to be one that
  /// [`TestExtension::add_to`](crate::TestExtension::add_to) made.
  ///
  /// # Errors
  ///
  /// That error, or the part's own.
  pub async fn race<T>(&self, part: impl Future<Output = Result<T, Thrown>>) -> Result<T, Thrown> {
    self.interrupt.race(part).await
  }

  /// End the test: tear down its fixtures, the last first. Answers what failed, and what
  /// nothing caught since the last part.
  pub async fn close(self) -> Vec<Thrown> {
    close_current(&self.ctx).await
  }
}
